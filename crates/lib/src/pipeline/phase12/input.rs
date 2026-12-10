//! What phase12 learns from the input before routing: header-declared
//! enrichments, the coordinate source, the node store, and the bounded
//! block source both main passes and the relation replay read through.

use crate::node_index::NodeStore;
use crate::telemetry::{WAIT, wait_span};
use pbfhogg::{ElementKind, ElementKindSet, PrimitiveBlock};

use super::super::{PbfInput, PipelineError, RunPlan};

/// A way block plus the membership its plans resolve against.
pub(super) struct WayBlock {
    pub(super) block: PrimitiveBlock,
    pub(super) members: WayMembers,
}

/// One way block's membership source. Which variant a block gets is the
/// run's choice (the header either declares WayMembers-v1 or not); the
/// router builds it, so a way task never pairs a run mode with a block that
/// lacks what that mode needs.
pub(super) enum WayMembers {
    /// The block's own injected bitmap, validated against its ways.
    Injected(InjectedMembers),
    /// The relation plan's member-way set, shared by every block.
    Plan(std::sync::Arc<rustc_hash::FxHashSet<i64>>),
}

/// An injected way-members bitmap that has been checked against the block
/// it came with: its encoded count equals the block's decoded way count and
/// its length is that count rounded up to bytes. Only
/// `validate_and_take_members` constructs one.
pub(super) struct InjectedMembers(Box<[u8]>);

impl InjectedMembers {
    pub(super) fn bitmap(&self) -> &[u8] {
        &self.0
    }
}

/// The element kind a block is routed as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BlockKind {
    Nodes,
    Ways,
    Relations,
}

/// Classify a block for routing by the exact kind set pbfhogg records while
/// validating it (`element_kinds`, no walk); `None` for a block holding no
/// element elivagar reads (no groups, empty dense groups, or only changeset
/// or unknown groups). A block holding more than one kind is refused input.
/// The group label (`block_type`) is never read: it names only each group's
/// first field, so an empty dense group in front of ways, or a changeset
/// group beside them, would misname a ways-only block.
///
/// Every consumer can therefore rely on its block holding its kind alone. The
/// replay of spilled relation frames classifies again and refuses a frame
/// that no longer decodes as relations.
///
/// The second value counts the block's relations when `count_relations` is
/// set, for the main pass's cross-check against the relation prepass
/// (`check_prepass_relations`); it is zero otherwise. pbfhogg counts every
/// element at validation but keeps the count crate-private, so this is a
/// walk of the relations, and only the main pass pays it: replay discards it.
pub(super) fn routed_kind(
    block: &PrimitiveBlock,
    count_relations: bool,
) -> Result<(Option<BlockKind>, u64), PipelineError> {
    let kinds = block.element_kinds();
    let kind = match kinds.single() {
        Some(ElementKind::Node) => BlockKind::Nodes,
        Some(ElementKind::Way) => BlockKind::Ways,
        Some(ElementKind::Relation) => BlockKind::Relations,
        None if kinds.is_empty() => return Ok((None, 0)),
        None => return Err(mixed_kinds_error(kinds)),
    };
    let relations = if count_relations && kind == BlockKind::Relations {
        block
            .groups()
            .map(|group| group.relations().count() as u64)
            .sum()
    } else {
        0
    };
    Ok((Some(kind), relations))
}

fn mixed_kinds_error(kinds: ElementKindSet) -> PipelineError {
    let names: Vec<String> = kinds.iter().map(|kind| format!("{kind:?}")).collect();
    PipelineError::input(format!(
        "PBF block holds more than one element kind ({}); elivagar reads one kind per \
         block, as `pbfhogg sort` writes",
        names.join(", ")
    ))
}

/// A foreign element in a block routed by its exact kind set: routing
/// guarantees a consumer's block holds its kind alone, so this is a broken
/// invariant, not input.
pub(super) fn foreign_element_error(routed: BlockKind) -> PipelineError {
    PipelineError::internal(format!(
        "PBF block routed as {routed:?} by its exact kind set yielded an element of \
         another kind"
    ))
}

/// A decoded block, its routing kind and, for a way block under injected
/// membership, its validated bitmap; on the main locations pass, the byte
/// range of the frame it came from.
pub(super) struct Decoded {
    pub(super) block: PrimitiveBlock,
    pub(super) kind: Option<BlockKind>,
    /// Relations in the block, from the routing walk (`routed_kind`).
    pub(super) relations: u64,
    pub(super) members: Option<InjectedMembers>,
    pub(super) range: Option<FrameRange>,
}

type DecodedBlock = Result<Decoded, PipelineError>;

/// Injected-enrichment features declared by the PBF header.
pub(super) struct InjectedFeatures {
    pub(super) members: bool,
    pub(super) pins: bool,
}

pub(super) fn detect_injected_features(
    has_members: bool,
    has_pins: bool,
    has_locations: bool,
) -> Result<InjectedFeatures, PipelineError> {
    if (has_members || has_pins) && !has_locations {
        return Err(PipelineError::input(
            "injected WayMembers-v1 or SharedNodePins-v1 requires LocationsOnWays",
        ));
    }
    Ok(InjectedFeatures {
        members: has_members,
        pins: has_pins,
    })
}

/// Select inline way coordinates from the input PBF header's `LocationsOnWays`
/// declaration. `--locations-on-ways` asserts that this declaration is present.
/// The header declares a property of the explicitly named input. Archive
/// provenance records the hash of that input's bytes along with its features.
/// `elivagar inspect` reports the recorded PBF header features.
pub(in crate::pipeline) fn resolve_locations_on_ways(
    requested: bool,
    declared: bool,
) -> Result<bool, PipelineError> {
    if requested && !declared {
        return Err(PipelineError::input(
            "--locations-on-ways requires the input PBF header to declare LocationsOnWays",
        ));
    }
    Ok(declared)
}

fn validate_and_take_members(
    members: Option<(&[u8], u32)>,
    actual_way_count: usize,
) -> Result<InjectedMembers, PipelineError> {
    let (bitmap, encoded_count) = members
        .ok_or_else(|| PipelineError::input("injected way-members bitmap missing or malformed"))?;
    let actual_way_count_u64 = u64::try_from(actual_way_count)
        .map_err(|_| PipelineError::internal("decoded way count does not fit in u64"))?;
    if u64::from(encoded_count) != actual_way_count_u64 {
        return Err(PipelineError::input(format!(
            "injected way-members count mismatch: encoded {encoded_count}, decoded {actual_way_count}"
        )));
    }
    let expected_len = actual_way_count.div_ceil(8);
    if bitmap.len() != expected_len {
        return Err(PipelineError::input(format!(
            "injected way-members bitmap length mismatch: got {}, expected {expected_len}",
            bitmap.len()
        )));
    }
    Ok(InjectedMembers(bitmap.into()))
}

/// Counts a block's ways and, when `check_pins`, remembers the first way
/// whose injected pin bitmap is not its ref count rounded up to bytes, inside
/// pbfhogg's block validation: one walk serves both, and the ref count is
/// validation's own, so no refs are decoded. Calls come one per way message
/// in `groups().flat_map(ways())` order, the order the injected membership
/// bitmap and the way tasks index. They are provisional until the block is
/// accepted; pbfhogg hands the projection back only with an accepted block,
/// and `decode_blob` reads it only after routing, so a mismatch seen in a
/// block later refused is never reported.
#[derive(Default)]
struct WayCheck {
    check_pins: bool,
    count: usize,
    /// Way id, bitmap length and expected length of the first mismatch.
    pin_mismatch: Option<(i64, usize, usize)>,
}

impl pbfhogg::block::WayProjection for WayCheck {
    fn way(&mut self, way: &pbfhogg::block::ValidatedWay<'_>) {
        self.count += 1;
        if !self.check_pins || self.pin_mismatch.is_some() {
            return;
        }
        // An absent bitmap passes; a present one of the wrong length fails.
        if let Some(bitmap) = way.shared_node_pins() {
            let expected = way.ref_count().div_ceil(8);
            if bitmap.len() != expected {
                self.pin_mismatch = Some((way.id(), bitmap.len(), expected));
            }
        }
    }
}

impl WayCheck {
    fn pin_error(&self) -> Option<PipelineError> {
        self.pin_mismatch.map(|(id, got, expected)| {
            PipelineError::input(format!(
                "injected shared-node pins bitmap length mismatch for way {id}: got {got}, \
                 expected {expected}"
            ))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::pipeline) enum NodeStoreMode {
    None,
    Sorted,
    Flat { unsafe_override: bool },
}

fn unsorted_flat_guard_error(pbf_size: u64) -> PipelineError {
    PipelineError::input(format!(
        "PBF file is {:.1} GB but does not declare Sort.Type_then_ID.\n\
         The flat node index uses node IDs as direct file offsets and may need\n\
         many gigabytes even for a small extract. Choose an explicit option:\n\
         1. Use --force-sorted if the PBF is actually sorted (most Geofabrik extracts are)\n\
         2. Sort the PBF first with: pbfhogg sort input.pbf -o sorted.pbf\n\
         3. Alternative sorter: osmium sort input.pbf -o sorted.pbf\n\
         4. For expert debugging, use --allow-unsafe-flat-index (may require very large sparse storage)",
        pbf_size as f64 / (1024.0 * 1024.0 * 1024.0),
    ))
}

pub(in crate::pipeline) fn select_node_store_mode(
    locations_on_ways: bool,
    header_sorted: bool,
    force_sorted: bool,
    pbf_size: u64,
    allow_unsafe_flat_index: bool,
) -> Result<NodeStoreMode, PipelineError> {
    if locations_on_ways {
        return Ok(NodeStoreMode::None);
    }
    if header_sorted || force_sorted {
        return Ok(NodeStoreMode::Sorted);
    }
    if !allow_unsafe_flat_index {
        return Err(unsorted_flat_guard_error(pbf_size));
    }
    Ok(NodeStoreMode::Flat {
        unsafe_override: allow_unsafe_flat_index,
    })
}

/// Create the node store for the selected mode; `None` in locations mode,
/// where ways carry their own coordinates.
pub(super) fn create_node_store(
    mode: NodeStoreMode,
    config: &RunPlan,
    header_sorted: bool,
) -> Result<Option<NodeStore>, PipelineError> {
    Ok(match mode {
        NodeStoreMode::None => {
            eprintln!("  LocationsOnWays - skipping node store");
            None
        }
        NodeStoreMode::Sorted => {
            if config.force_sorted && !header_sorted {
                eprintln!("  --force-sorted: assuming sorted PBF (will abort if not)");
            } else {
                eprintln!("  PBF declares Sort.Type_then_ID - using compact node store");
            }
            Some(NodeStore::new_sorted())
        }
        NodeStoreMode::Flat { unsafe_override } => {
            if unsafe_override {
                eprintln!(
                    "  WARNING: unsafe flat index override enabled; bypassing the unsorted-input and flat-index-size safety guardrails"
                );
            }
            eprintln!("  PBF not sorted - using flat mmap node index");
            let path = config.tmp_dir.join("nodes.idx");
            Some(if unsafe_override {
                NodeStore::create_flat_unbounded(&path)?
            } else {
                NodeStore::create_flat(&path)?
            })
        }
    })
}

/// Bounded pipelined block source: one reader thread, a decode pool, and
/// delivery either as decodes complete (`spawn`, `spawn_replay`) or in file
/// order (`spawn_ordered`).
///
/// pbfhogg's `into_blocks_pipelined` bounds its decode window with permits
/// that stay with each item through reordering and delivery to the bounded
/// iterator queue. File-order delivery still holds completed blocks behind
/// a slow earlier decode. The iterator also adds a handoff from the reorder
/// thread to the caller, and its blocks do not carry the byte range of
/// their frame. This source records frame ranges on both main passes, so the
/// relation tail replays exactly the relation frames on every input shape:
/// on an input without blob index data, a filtered re-read would decode
/// every node and way blob again, and it would decide which blobs hold
/// relations from index metadata the main pass never trusted.
///
/// Locations mode consumes every block order-free - there is no node store,
/// the external sort erases way emission order, and relation blocks are
/// buffered or replayed - so blocks go out as decodes complete. The two
/// bounded channels, the decode workers, and the reader's frame lookahead
/// bound the source's in-flight block count independently of file size.
/// Backpressure propagates to the reader thread. Decode workers parked on
/// the decoded channel are that backpressure, not lost capacity: why the
/// pool stays separate from Rayon is in the `phase12` module doc.
///
/// The raw path needs file order (the node store seals at the first way
/// block and its sorted variant needs ascending ids), so `spawn_ordered`
/// numbers every data blob and the consumer reorders. A credit window bounds
/// that: the reader takes a credit before sending a blob, the credit rides
/// through decode, the decoded channel and the reorder map, and comes back
/// only when the consumer takes the block. The decoded channel holds every
/// credited result plus the reader's one terminal error, so the block the
/// consumer waits for can always be published even while the consumer is
/// stalled downstream.
///
/// Shutting the source down closes the credit window and drops the receiver
/// first - which unblocks the reader and every sender - and then joins the
/// reader and decode threads: explicitly via `finish` on success, or on drop
/// after an error return, so a failed run has stopped reading before it
/// returns.
pub(super) struct BlockSource {
    rx: Option<std::sync::mpsc::Receiver<Sequenced>>,
    order: Option<FileOrder>,
    reader_handle: Option<std::thread::JoinHandle<()>>,
    decode_handles: Vec<std::thread::JoinHandle<()>>,
}

/// A decoded block or a failure, with the data blob's position in the
/// stream. A reader failure takes the position after the last blob sent.
type Sequenced = (u64, DecodedBlock);

/// A blob handed to a decode worker: its stream position, and the byte range
/// its whole frame occupies in the input when the source tracks ranges.
type RawBlob = (u64, pbfhogg::Blob, Option<FrameRange>);

/// The consumer side of file-order delivery.
struct FileOrder {
    credits: std::sync::Arc<Credits>,
    next: u64,
    early: std::collections::BTreeMap<u64, DecodedBlock>,
}

/// What a main pass knows about its input: the file length that closes the
/// last frame's range, and the path decode errors are located in.
struct MainPass {
    len: u64,
    path: std::sync::Arc<std::path::Path>,
}

impl MainPass {
    fn of(input: &PbfInput, len: u64) -> Self {
        Self {
            len,
            path: std::sync::Arc::from(input.pin.path()),
        }
    }
}

/// The reorder window's credit count.
struct Credits {
    /// Free credits, and whether the window is closed.
    state: std::sync::Mutex<(usize, bool)>,
    freed: std::sync::Condvar,
}

impl Credits {
    fn new(window: usize) -> Self {
        Self {
            state: std::sync::Mutex::new((window, false)),
            freed: std::sync::Condvar::new(),
        }
    }

    /// Take a credit, waiting for one; false once the window is closed.
    fn acquire(&self) -> bool {
        let mut state = self.state.lock().expect("credit lock");
        loop {
            if state.1 {
                return false;
            }
            if state.0 > 0 {
                state.0 -= 1;
                return true;
            }
            state = self.freed.wait(state).expect("credit lock");
        }
    }

    fn release(&self) {
        self.state.lock().expect("credit lock").0 += 1;
        self.freed.notify_one();
    }

    fn close(&self) {
        self.state.lock().expect("credit lock").1 = true;
        self.freed.notify_all();
    }
}

impl BlockSource {
    /// The main locations-mode read, unordered: every decoded block carries
    /// the byte range of its frame.
    pub(super) fn spawn(
        input: &PbfInput,
        file_len: u64,
        decode_threads: usize,
        injected_members: bool,
        injected_pins: bool,
    ) -> Result<Self, PipelineError> {
        let mut reader = pbfhogg::BlobReader::open_with(&input.pin, false, &input.host)
            .map_err(|e| PipelineError::failed("failed to open PBF").with_cause(e))?;
        reader.set_parse_waymembers(injected_members);
        Ok(Self::spawn_reader(
            reader,
            Some(MainPass::of(input, file_len)),
            decode_threads,
            false,
            injected_members,
            injected_pins,
        ))
    }

    /// The main raw-mode read: blocks in file order, each carrying the byte
    /// range of its frame. Injected enrichments require locations on ways,
    /// so neither is parsed here.
    pub(super) fn spawn_ordered(
        input: &PbfInput,
        file_len: u64,
        decode_threads: usize,
    ) -> Result<Self, PipelineError> {
        let reader = pbfhogg::BlobReader::open_with(&input.pin, false, &input.host)
            .map_err(|e| PipelineError::failed("failed to open PBF").with_cause(e))?;
        Ok(Self::spawn_reader(
            reader,
            Some(MainPass::of(input, file_len)),
            decode_threads,
            true,
            false,
            false,
        ))
    }

    /// A source over the relation frames the main pass recorded, read back
    /// through `replay::FrameRuns`. Its blocks carry no ranges.
    pub(super) fn spawn_replay(runs: super::replay::FrameRuns, decode_threads: usize) -> Self {
        let reader = pbfhogg::BlobReader::new(std::io::BufReader::with_capacity(
            super::replay::READ_BUFFER_BYTES,
            runs,
        ));
        Self::spawn_reader(reader, None, decode_threads, false, false, false)
    }

    /// Reader thread plus decode pool over any blob stream. On a main pass
    /// the reader holds one blob back so the next blob's offset closes its
    /// frame range; every blob the reader yields - header and unknown blobs
    /// included - delimits a frame, so ranges are recorded before the
    /// OsmData filter discards the others.
    ///
    /// Error precedence: every blob handed to the decode pool keeps its
    /// stream position, so its decode error, or a refusal the consumer
    /// raises on its block, outranks anything later. The one exception is
    /// the blob held back for its range: when reading the next frame fails,
    /// that blob is dropped undecoded and the read error takes its position.
    /// The run fails on a true cause either way, and delivering the held
    /// blob would need a range the reader never learned.
    #[allow(clippy::too_many_lines)]
    fn spawn_reader<R: std::io::Read + Send + 'static>(
        reader: pbfhogg::BlobReader<R>,
        main: Option<MainPass>,
        decode_threads: usize,
        ordered: bool,
        injected_members: bool,
        injected_pins: bool,
    ) -> Self {
        let file_len = main.as_ref().map(|main| main.len);
        // Decode errors name their file and blob only on a main pass: replay
        // offsets count bytes of the replayed runs, not of the input.
        let locate = main.map(|main| main.path);
        let raw_cap = (decode_threads * 2).max(8);
        // Ordered: every credited result plus the reader's terminal error.
        let decoded_cap = if ordered { raw_cap + 1 } else { raw_cap };
        let credits = ordered.then(|| std::sync::Arc::new(Credits::new(raw_cap)));
        let (raw_tx, raw_rx) = std::sync::mpsc::sync_channel::<RawBlob>(raw_cap);
        let raw_rx = std::sync::Arc::new(std::sync::Mutex::new(raw_rx));
        let (decoded_tx, decoded_rx) = std::sync::mpsc::sync_channel::<Sequenced>(decoded_cap);

        let reader_err_tx = decoded_tx.clone();
        let reader_credits = credits.clone();
        let reader_handle = std::thread::spawn(move || {
            // The next data blob's stream position; a failure takes it.
            let seq = std::cell::Cell::new(0u64);
            let fail = |error: PipelineError| drop(reader_err_tx.send((seq.get(), Err(error))));
            let send = |blob: pbfhogg::Blob, range: Option<FrameRange>| -> bool {
                if !matches!(blob.get_type(), pbfhogg::BlobType::OsmData) {
                    return true;
                }
                if let Some(credits) = &reader_credits
                    && !credits.acquire()
                {
                    return false; // consumer gone, stop
                }
                let _wait = wait_span(&WAIT.read_raw_send);
                let sent = raw_tx.send((seq.get(), blob, range)).is_ok(); // false: consumer gone
                seq.set(seq.get() + 1);
                sent
            };
            let mut pending: Option<(pbfhogg::Blob, u64)> = None;
            for blob_result in reader {
                let blob = match blob_result {
                    Ok(blob) => blob,
                    Err(e) => {
                        fail(PipelineError::failed("PBF read failed").with_cause(e));
                        return;
                    }
                };
                if file_len.is_none() {
                    if !send(blob, None) {
                        return;
                    }
                    continue;
                }
                let Some(start) = blob.offset().map(|offset| offset.0) else {
                    fail(PipelineError::internal(
                        "PBF reader yielded a blob without its byte offset",
                    ));
                    return;
                };
                if let Some((prev, prev_start)) = pending.take() {
                    let Some(range) = FrameRange::new(prev_start, start) else {
                        fail(PipelineError::internal("PBF blob offsets do not increase"));
                        return;
                    };
                    if !send(prev, Some(range)) {
                        return;
                    }
                }
                pending = Some((blob, start));
            }
            if let (Some((last, start)), Some(len)) = (pending, file_len) {
                // The last frame runs to the end of the file. pbfhogg reads
                // a 1-3 byte partial length prefix there as a clean end; the
                // replay can include those bytes only because this range is
                // the last one the file has.
                let Some(range) = FrameRange::new(start, len) else {
                    fail(PipelineError::internal("PBF blob offset past end of file"));
                    return;
                };
                send(last, Some(range));
            }
            // raw_tx drops: decode workers drain the channel and exit.
        });

        let mut decode_handles = Vec::with_capacity(decode_threads);
        for _ in 0..decode_threads {
            let rx = std::sync::Arc::clone(&raw_rx);
            let tx = decoded_tx.clone();
            let locate = locate.clone();
            decode_handles.push(std::thread::spawn(move || {
                loop {
                    let blob = {
                        let guard = rx.lock().expect("raw blob channel lock");
                        guard.recv()
                    };
                    let Ok((seq, blob, range)) = blob else {
                        break; // reader done and channel drained
                    };
                    // Where panics unwind (tests, debug builds), a panic
                    // becomes this position's error: an ordered consumer
                    // would otherwise wait for it while the reader waits for
                    // the credit it holds. The release profile aborts.
                    let item = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        decode_blob(&blob, locate.as_ref(), injected_members, injected_pins)
                    }))
                    .unwrap_or_else(|_| Err(PipelineError::internal("PBF decode worker panicked")))
                    .map(|decoded| Decoded { range, ..decoded });
                    let _wait = wait_span(&WAIT.read_decoded_send);
                    if tx.send((seq, item)).is_err() {
                        break; // consumer gone
                    }
                }
            }));
        }
        drop(decoded_tx);

        Self {
            rx: Some(decoded_rx),
            order: credits.map(|credits| FileOrder {
                credits,
                next: 0,
                early: std::collections::BTreeMap::new(),
            }),
            reader_handle: Some(reader_handle),
            decode_handles,
        }
    }

    /// Next decoded block, or `None` once every sender is done. An ordered
    /// source delivers by stream position; a stream that ends with a later
    /// position received but an earlier one missing (a decode worker died)
    /// is refused rather than read as a clean end.
    pub(super) fn recv(&mut self) -> Option<DecodedBlock> {
        let _wait = wait_span(&WAIT.read_decoded_recv);
        let rx = self.rx.as_ref()?;
        let Some(order) = &mut self.order else {
            return rx.recv().ok().map(|(_, item)| item);
        };
        loop {
            if let Some(item) = order.early.remove(&order.next) {
                order.next += 1;
                order.credits.release();
                return Some(item);
            }
            match rx.recv() {
                Ok((seq, item)) => {
                    order.early.insert(seq, item);
                }
                Err(_) if order.early.is_empty() => return None,
                Err(_) => {
                    order.early.clear();
                    return Some(Err(PipelineError::internal(
                        "PBF source ended with a gap in block order",
                    )));
                }
            }
        }
    }
}

impl BlockSource {
    /// Stop the source and join its threads; true if any of them panicked.
    fn shut_down(&mut self) -> bool {
        if let Some(order) = &self.order {
            order.credits.close();
        }
        drop(self.rx.take());
        let mut panicked = self
            .reader_handle
            .take()
            .is_some_and(|handle| handle.join().is_err());
        for handle in self.decode_handles.drain(..) {
            panicked |= handle.join().is_err();
        }
        panicked
    }

    /// Success-path completion: a source-thread panic is reported here.
    pub(super) fn finish(mut self) {
        assert!(!self.shut_down(), "PBF source thread panicked");
    }
}

impl Drop for BlockSource {
    /// Error-path cleanup: quiesce without panicking, so the run's first
    /// error is the one returned.
    fn drop(&mut self) {
        // The panic flag is deliberately discarded: see above.
        let _panicked = self.shut_down();
    }
}

fn decode_blob(
    blob: &pbfhogg::Blob,
    locate: Option<&std::sync::Arc<std::path::Path>>,
    injected_members: bool,
    injected_pins: bool,
) -> DecodedBlock {
    let members = blob.way_members().zip(blob.way_member_count());
    // The way check rides on block validation whenever the header declares
    // an enrichment it serves, whatever the block turns out to hold: only
    // the exact kind set, known after construction, says a block is ways.
    let check = WayCheck {
        check_pins: injected_pins,
        ..WayCheck::default()
    };
    let (check, block) = blob.to_primitiveblock_projecting(check).map_err(|e| {
        let e = match locate {
            Some(path) => blob.locate_error(Some(path), e),
            None => e,
        };
        PipelineError::failed("PBF decode failed").with_cause(e)
    })?;
    // Refusal order: construction above, then a block of several kinds, then
    // a ways block's membership bitmap, then its first bad pin bitmap. A
    // single-kind block that is not ways has no way calls, so its check is
    // empty. The same classification routes the block, so the bitmap is
    // validated for exactly the blocks the way tasks receive. Only a main
    // pass (one that locates its errors) counts relations.
    let (kind, relations) = routed_kind(&block, locate.is_some())?;
    let members = if injected_members && kind == Some(BlockKind::Ways) {
        Some(validate_and_take_members(members, check.count)?)
    } else {
        None
    };
    if let Some(err) = check.pin_error() {
        return Err(err);
    }
    Ok(Decoded {
        block,
        kind,
        relations,
        members,
        range: None,
    })
}

/// The bytes one blob's whole frame (length prefix, `BlobHeader`, body)
/// occupies in the input: from its offset to the next frame's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FrameRange {
    pub(super) start: u64,
    pub(super) end: u64,
}

impl FrameRange {
    /// `None` unless `start < end`: a frame is never empty.
    pub(super) fn new(start: u64, end: u64) -> Option<Self> {
        (start < end).then_some(Self { start, end })
    }

    pub(super) fn len(self) -> u64 {
        self.end - self.start
    }
}

#[cfg(test)]
mod tests {
    use super::{
        NodeStoreMode, PbfInput, detect_injected_features, resolve_locations_on_ways,
        select_node_store_mode, validate_and_take_members,
    };

    #[test]
    fn readers_and_hashes_keep_the_pinned_generation_after_a_rename() {
        use crate::provenance::{BackgroundHash, hash_file, hash_input};
        use pbfhogg::block_builder::HeaderBuilder;
        use pbfhogg::read::input::InputFile;
        use pbfhogg::writer::{Compression, PbfWriter};
        use std::fs::File;

        let dir = crate::SCRATCH.dir(
            module_path!(),
            "readers_and_hashes_keep_the_pinned_generation_after_a_rename",
        );
        let path = dir.join("input.osm.pbf");
        let replacement = dir.join("replacement.osm.pbf");
        let write_pbf = |path: &std::path::Path, header: HeaderBuilder<'_>| {
            let file = File::create(path).expect("create PBF");
            let mut writer = PbfWriter::new(file, Compression::None);
            writer
                .write_header(&header.build().expect("build PBF header"))
                .expect("write PBF header");
            writer.flush().expect("flush PBF");
        };
        write_pbf(
            &path,
            HeaderBuilder::new().optional_feature("LocationsOnWays"),
        );
        write_pbf(&replacement, HeaderBuilder::new());

        let first = File::open(&path).expect("open original PBF");
        let input = PbfInput::open(&path).expect("pin PBF");
        let original_hash = hash_file(&path).expect("hash original PBF");
        std::fs::rename(&replacement, &path).expect("replace PBF");
        let Err(error) = PbfInput::pin_open_file(&path, &first) else {
            panic!("pinning a replacement after the first open must fail");
        };
        assert_eq!(error.kind(), crate::ErrorKind::InputRefused);
        assert!(error.to_string().contains("was replaced while pinning it"));
        let replaced = pbfhogg::ElementReader::from_path(&path).expect("open replacement PBF");
        assert!(!replaced.header().has_locations_on_ways());
        assert_ne!(
            hash_file(&path).expect("hash replacement PBF"),
            original_hash
        );

        let foreground = hash_input(&input.pin);
        let background = BackgroundHash::spawn_pinned(&input.pin).join();

        match input.reader() {
            Ok(reader) => {
                assert!(reader.header().has_locations_on_ways());
                assert_eq!(foreground.expect("hash pinned PBF"), original_hash);
                assert_eq!(
                    background.expect("hash pinned PBF in background"),
                    original_hash
                );
                // pbfhogg exposes no descriptor to compare inodes with. The
                // foreground hash above already read the pinned content
                // through the same open path; here the replay's size must be
                // the pin's, and the pin must be one that reopens by procfs.
                let replay = InputFile::open(&input.pin).expect("open pinned PBF for replay");
                let pinned = input.pin.metadata().expect("stat pinned input");
                assert_eq!(replay.size().expect("size replay input"), pinned.len());
                assert!(
                    input.pin.reopens_through_procfs(),
                    "a replay that survived replacement must have reopened through procfs"
                );
            }
            Err(e) => {
                // On Unix hosts without a usable procfs, the pin verifies
                // opens via the original pathname and refuses the new inode.
                assert!(matches!(e.kind(), pbfhogg::ErrorKind::InputReplaced), "{e}");
                let e =
                    InputFile::open(&input.pin).expect_err("replay must also refuse replacement");
                assert!(matches!(e.kind(), pbfhogg::ErrorKind::InputReplaced), "{e}");
                for hash in [foreground, background] {
                    let err = hash.expect_err("hash must also refuse replacement");
                    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
                }
            }
        }
    }

    #[test]
    fn detect_injected_features_requires_locations() {
        for (members, pins) in [(true, false), (false, true), (true, true)] {
            assert!(detect_injected_features(members, pins, false).is_err());
        }
        let both = detect_injected_features(true, true, true).expect("locations permits flags");
        assert!(both.members);
        assert!(both.pins);
        let neither = detect_injected_features(false, false, false).expect("no flags permitted");
        assert!(!neither.members);
        assert!(!neither.pins);
    }

    #[test]
    fn way_members_validation_rejects_missing_and_mismatched() {
        assert!(validate_and_take_members(None, 0).is_err());
        assert!(validate_and_take_members(Some((&[0], 9)), 9).is_err());
        assert!(validate_and_take_members(Some((&[0, 0], 9)), 10).is_err());
        assert_eq!(
            validate_and_take_members(Some((&[0x05], 3)), 3)
                .expect("valid bitmap")
                .bitmap(),
            &[0x05]
        );
    }

    #[test]
    fn locations_on_ways_flag_requires_header_feature() {
        assert!(resolve_locations_on_ways(true, false).is_err());
        assert!(resolve_locations_on_ways(true, true).expect("declared feature"));
        assert!(resolve_locations_on_ways(false, true).expect("header detection"));
        assert!(!resolve_locations_on_ways(false, false).expect("raw input"));
    }

    #[test]
    fn flat_index_guard_sorted_large_allowed() {
        let mode = select_node_store_mode(false, true, false, 50 * 1024 * 1024 * 1024, false)
            .expect("sorted input should be allowed");
        assert_eq!(mode, NodeStoreMode::Sorted);
    }

    #[test]
    fn flat_index_guard_unsorted_small_requires_explicit_override() {
        let err = select_node_store_mode(false, false, false, 512 * 1024 * 1024, false)
            .expect_err("even small unsorted input requires an explicit override");
        assert!(err.to_string().contains("--allow-unsafe-flat-index"));

        let mode = select_node_store_mode(false, false, true, 512 * 1024 * 1024, false)
            .expect("force-sorted selects the compact store without the header flag");
        assert_eq!(mode, NodeStoreMode::Sorted);
    }

    #[test]
    fn flat_index_guard_unsorted_large_rejected_with_stable_error() {
        let err = select_node_store_mode(false, false, false, 2 * 1024 * 1024 * 1024, false)
            .expect_err("large unsorted input should be rejected");
        let msg = err.to_string();
        assert!(msg.contains("does not declare Sort.Type_then_ID"));
        assert!(msg.contains("pbfhogg sort input.pbf -o sorted.pbf"));
        assert!(msg.contains("--force-sorted"));
    }

    #[test]
    fn explicit_override_admits_large_unsorted_input_with_a_flat_index() {
        let mode = select_node_store_mode(false, false, false, 2 * 1024 * 1024 * 1024, true)
            .expect("override should allow large unsorted input");
        assert_eq!(
            mode,
            NodeStoreMode::Flat {
                unsafe_override: true
            }
        );
    }
}
