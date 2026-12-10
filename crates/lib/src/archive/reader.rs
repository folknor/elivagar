//! The one PMTiles v3 reader.
//!
//! Consumers including verify, inspect, svg, diag, the ocean artifact and
//! the corpus gate read through [`Archive`]. It centralizes header decoding,
//! section bounds, directory traversal and metadata access.
//!
//! An archive reads from any [`Source`]. [`Archive::open`] builds a
//! [`FileSource`], which reads by position into owned buffers;
//! [`Archive::new`] takes a source the caller built, such as a
//! [`FileSource`] over a file it already holds or a [`MemSource`] over a
//! memory map it already holds, so a server can keep every read of one
//! archive on one inode. The ocean artifact uses a [`MemSource`] over a
//! crate-internal map to borrow tile blobs without copying.
//!
//! Opening decodes the header and nothing else, so a diagnostic can still
//! describe an archive whose sections or compression it cannot read. Every
//! later access is bounded on its own; [`Archive::check_layout`] is the
//! explicit whole-layout check for workflows that want to refuse up front.
//! Directory traversal checks that leaf pointers and tile runs stay within
//! their parent routing intervals, and that every leaf pointer and payload
//! lies inside its section and inside the source.
//!
//! Run lengths and payload lengths are full-width `u64`, as the spec's
//! varints are. Tile type and tile compression bind only the decoding
//! helpers ([`Archive::tile_decoder`], [`Archive::read_tile`]); directories,
//! metadata and [`Archive::raw_blob`] read archives of any tile type and
//! compression. Internal compression must be none or gzip.

use crate::{DecodeError, DecodeErrorKind};
use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Read};
use std::num::NonZeroU64;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::OnceLock;

use flate2::read::{GzDecoder, MultiGzDecoder};

use super::directory::{BlobRef, DirEntry, TileRun, TileRuns, decode_directory};
use super::header::{Compression, HEADER_LEN, Header, Section, TileDecoder};
use crate::tiling::{ARCHIVE_ID_END, TileId};

// ---------------------------------------------------------------------------
// Gzip
// ---------------------------------------------------------------------------

// A DEFLATE length/distance pair emits at most 258 bytes and consumes at
// least two bits, giving a conservative maximum of 1032 output bytes per
// compressed input byte. Gzip framing only makes the ratio smaller, and the
// bound sums across the members of a multi-member stream.
const GZIP_MAX_EXPANSION_PER_INPUT_BYTE: usize = 1032;

/// Decompress one gzip member within the maximum expansion DEFLATE permits.
/// This bounds output by the input rather than by a dataset-size policy, so
/// large directory leaves and metadata stay readable.
pub(crate) fn gzip_decompress(data: &[u8]) -> Result<Vec<u8>, DecodeError> {
    gzip_decompress_labeled(data, "gzip payload")
}

/// Tile payloads: the first gzip member only. Every tile consumer (verify,
/// render, the corpus decoders) shares these semantics, so they stay as
/// they are; directories and metadata read every member instead.
fn gzip_decompress_labeled(data: &[u8], label: &str) -> Result<Vec<u8>, DecodeError> {
    bounded_gunzip(GzDecoder::new(data), data.len(), label)
}

/// Internal sections (directories, metadata): every member of the stream,
/// so a directory split across members decodes whole and a trailing member
/// cannot hide behind a valid first one.
fn gzip_decompress_members(data: &[u8], label: &str) -> Result<Vec<u8>, DecodeError> {
    bounded_gunzip(MultiGzDecoder::new(data), data.len(), label)
}

fn bounded_gunzip(
    decoder: impl Read,
    input_len: usize,
    label: &str,
) -> Result<Vec<u8>, DecodeError> {
    let max_output = input_len.saturating_mul(GZIP_MAX_EXPANSION_PER_INPUT_BYTE);
    let mut out = Vec::new();
    // Read one byte beyond the limit so oversized output is distinguishable
    // from output that ends exactly at the limit.
    let probe_limit = u64::try_from(max_output)
        .map_err(|_| {
            DecodeError::new(
                DecodeErrorKind::Malformed,
                "archive",
                "gzip output limit too large",
            )
        })?
        .saturating_add(1);
    decoder
        .take(probe_limit)
        .read_to_end(&mut out)
        .map_err(|e| DecodeError::caused(label, e))?;
    if out.len() > max_output {
        return Err(DecodeError::new(
            DecodeErrorKind::Malformed,
            "archive",
            format!("decompressed {label} exceeds output limit"),
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Byte sources
// ---------------------------------------------------------------------------

/// Where an archive's bytes come from. `len` is fixed for the source's
/// life; `bytes(offset, length)` returns exactly `length` bytes or an error,
/// and never reads past `len`.
///
/// A source must be a stable view of one archive for as long as an
/// [`Archive`] holds it: the archive caches its header and its validated
/// root directory, and a run it validated is only as good as the bytes
/// behind it. Neither shipped source gives a snapshot: an archive modified
/// while it is read may yield inconsistent bytes. A file truncated under a
/// [`FileSource`] becomes an I/O error at the next read, which can come
/// after a lookup already answered from cached state.
pub trait Source {
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn bytes(&self, offset: u64, length: u64, label: &str) -> Result<Cow<'_, [u8]>, DecodeError>;
}

fn checked_range(
    offset: u64,
    length: u64,
    source_len: u64,
    label: &str,
) -> Result<usize, DecodeError> {
    let end = offset.checked_add(length).ok_or_else(|| {
        DecodeError::new(
            DecodeErrorKind::Malformed,
            label,
            format!("{label} range overflow"),
        )
    })?;
    if end > source_len {
        return Err(DecodeError::new(
            DecodeErrorKind::Malformed,
            label,
            format!("{label} outside archive"),
        ));
    }
    usize::try_from(length).map_err(|_| {
        DecodeError::new(
            DecodeErrorKind::Malformed,
            label,
            format!("{label} length does not fit address space"),
        )
    })
}

/// Positional reads (`pread`) into owned buffers, so concurrent reads never
/// contend on a file cursor. Safe for any file.
pub struct FileSource {
    file: File,
    len: u64,
}

impl FileSource {
    /// A source over a file the caller already holds; its length is
    /// captured now.
    pub fn new(file: File) -> io::Result<Self> {
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }
}

impl Source for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn bytes(&self, offset: u64, length: u64, label: &str) -> Result<Cow<'_, [u8]>, DecodeError> {
        let size = checked_range(offset, length, self.len, label)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|e| {
            let mut error = DecodeError::caused(format!("allocate {label} buffer"), e);
            error.set_kind(DecodeErrorKind::Failed);
            error
        })?;
        bytes.resize(size, 0);
        self.file
            .read_exact_at(&mut bytes, offset)
            .map_err(|error| {
                if error.raw_os_error().is_none() && error.kind() == io::ErrorKind::UnexpectedEof {
                    DecodeError::caused(label, error)
                } else {
                    DecodeError::from(error)
                }
            })?;
        Ok(Cow::Owned(bytes))
    }
}

/// Bytes already in memory, typically a memory map the caller made; reads
/// borrow them and allocate nothing. Building one is safe: whoever created a
/// file-backed map owns its safety obligation (nothing may modify or truncate
/// the mapped file while the map, or anything borrowed from it, is alive)
/// for as long as the map is used, here included.
pub struct MemSource<B: AsRef<[u8]>> {
    bytes: B,
}

impl<B: AsRef<[u8]>> MemSource<B> {
    pub fn new(bytes: B) -> Self {
        Self { bytes }
    }
}

impl<B: AsRef<[u8]>> Source for MemSource<B> {
    fn len(&self) -> u64 {
        self.bytes.as_ref().len() as u64
    }

    fn bytes(&self, offset: u64, length: u64, label: &str) -> Result<Cow<'_, [u8]>, DecodeError> {
        // One slice for both the check and the index: an `AsRef` impl may
        // answer differently on each call.
        let all = self.bytes.as_ref();
        let size = checked_range(offset, length, all.len() as u64, label)?;
        // checked_range bounded offset + size by the slice length, a usize.
        #[allow(clippy::cast_possible_truncation)]
        let start = offset as usize;
        Ok(Cow::Borrowed(&all[start..start + size]))
    }
}

// ---------------------------------------------------------------------------
// Archive
// ---------------------------------------------------------------------------

/// Directory levels a traversal follows, the root counting as the first.
/// The spec discourages nesting below one leaf level; deeper trees are
/// refused as an unsupported layout, not as malformed archives.
const MAX_DIRECTORY_LEVELS: u8 = 4;

/// A PMTiles v3 archive with a decoded header.
pub struct Archive<S: Source = FileSource> {
    source: S,
    header: Header,
    /// The root directory, cached once it has decoded and validated. A
    /// failure is never cached, so a transient I/O error does not stick.
    root: OnceLock<Vec<DirEntry>>,
}

impl Archive<FileSource> {
    /// Open an archive for reading. Decodes the header only.
    pub fn open(path: &Path) -> Result<Self, DecodeError> {
        Self::new(FileSource::new(File::open(path)?)?)
    }
}

impl Archive<MemSource<memmap2::Mmap>> {
    /// Open an archive as a memory map.
    ///
    /// # Safety
    ///
    /// The file must not be modified or truncated by any process while the
    /// returned archive, or anything borrowed from it, is alive: a mapped
    /// page changing or vanishing under a borrowed slice is undefined
    /// behavior (or SIGBUS), which no bounds check prevents. Nothing enforces
    /// this; the caller asserts it. Replacing the path is not a modification:
    /// this crate's archive writer publishes by renaming a fresh file over
    /// it, which leaves the mapped inode intact.
    pub(crate) unsafe fn open_mapped(path: &Path) -> Result<Self, DecodeError> {
        let file = File::open(path)?;
        if file.metadata()?.len() < HEADER_LEN as u64 {
            return Err(short_header());
        }
        // SAFETY: forwarded to this function's caller, see above.
        let map = unsafe { memmap2::MmapOptions::new().map(&file)? };
        Self::new(MemSource::new(map))
    }
}

fn short_header() -> DecodeError {
    DecodeError::new(
        DecodeErrorKind::Malformed,
        "header",
        "archive shorter than PMTiles header",
    )
}

fn unsupported_internal(compression: Compression) -> DecodeError {
    DecodeError::new(
        DecodeErrorKind::Unsupported,
        "internal compression",
        format!("unsupported PMTiles internal compression: {compression}"),
    )
}

fn invalid(message: impl Into<String>) -> DecodeError {
    DecodeError::new(DecodeErrorKind::Malformed, "archive", message.into())
}

/// Every archive read goes through here, so a source answering with the
/// wrong byte count is caught before the bytes are trusted.
fn exact_read<'a, S: Source>(
    source: &'a S,
    offset: u64,
    length: u64,
    label: &str,
) -> Result<Cow<'a, [u8]>, DecodeError> {
    let bytes = source.bytes(offset, length, label)?;
    if bytes.len() as u64 != length {
        return Err(DecodeError::new(
            DecodeErrorKind::Failed,
            label,
            format!(
                "{label} source returned {} bytes for a {length} byte read",
                bytes.len()
            ),
        ));
    }
    Ok(bytes)
}

/// `section.offset + offset + length`, or `None` on overflow.
fn absolute_end(section: Section, offset: u64, length: u64) -> Option<u64> {
    section.offset.checked_add(offset)?.checked_add(length)
}

impl<S: Source> Archive<S> {
    /// An archive over a source the caller built. Decodes the header only.
    /// The source must stay a stable view of one archive (see [`Source`]).
    pub fn new(source: S) -> Result<Self, DecodeError> {
        if source.len() < HEADER_LEN as u64 {
            return Err(short_header());
        }
        let mut header = [0_u8; HEADER_LEN];
        header.copy_from_slice(&exact_read(&source, 0, HEADER_LEN as u64, "header")?);
        let header = Header::decode(&header)?;
        Ok(Self {
            source,
            header,
            root: OnceLock::new(),
        })
    }

    fn read(&self, offset: u64, length: u64, label: &str) -> Result<Cow<'_, [u8]>, DecodeError> {
        exact_read(&self.source, offset, length, label)
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// Archive length in bytes, as captured at open.
    pub fn file_len(&self) -> u64 {
        self.source.len()
    }

    /// Whether MVT-parsing workflows can read this archive's tiles.
    pub fn tile_decoder(&self) -> Result<TileDecoder, DecodeError> {
        TileDecoder::for_contract(self.header.tile_type, self.header.tile_compression)
    }

    /// Refuse any section the header declares outside the archive.
    pub fn check_layout(&self) -> Result<(), DecodeError> {
        let len = self.file_len();
        for (name, section) in self.header.sections() {
            let Some(end) = section.end() else {
                return Err(invalid(format!(
                    "{name} section offset+length overflows u64"
                )));
            };
            if end > len {
                return Err(invalid(format!(
                    "{name} section exceeds file bounds: offset {} + length {} > file size {len}",
                    section.offset, section.length
                )));
            }
        }
        Ok(())
    }

    /// Whether `[offset, offset + length)` relative to `section` lies inside
    /// the section and inside the source.
    fn fits(&self, section: Section, offset: u64, length: u64) -> bool {
        offset
            .checked_add(length)
            .is_some_and(|end| end <= section.length)
            && absolute_end(section, offset, length).is_some_and(|end| end <= self.source.len())
    }

    /// Bytes `[offset, offset + length)` relative to `section`, refused when
    /// they leave the section, not merely the file.
    fn in_section(
        &self,
        section: Section,
        offset: u64,
        length: u64,
        label: &str,
    ) -> Result<Cow<'_, [u8]>, DecodeError> {
        let inside = offset
            .checked_add(length)
            .is_some_and(|end| end <= section.length);
        if !inside {
            return Err(invalid(format!(
                "{label} at {offset}+{length} lies outside its {} byte section",
                section.length
            )));
        }
        let absolute = section
            .offset
            .checked_add(offset)
            .ok_or_else(|| invalid(format!("{label} offset overflow")))?;
        self.read(absolute, length, label)
    }

    /// Refuse an internal compression this reader cannot undo, before any
    /// section is read: an operation known to fail must not allocate first.
    fn require_internal_supported(&self) -> Result<(), DecodeError> {
        match self.header.internal_compression {
            Compression::None | Compression::Gzip => Ok(()),
            other => Err(unsupported_internal(other)),
        }
    }

    fn internal_decompress<'a>(
        &self,
        raw: Cow<'a, [u8]>,
        label: &str,
    ) -> Result<Cow<'a, [u8]>, DecodeError> {
        match self.header.internal_compression {
            Compression::None => Ok(raw),
            Compression::Gzip => gzip_decompress_members(&raw, label).map(Cow::Owned),
            other => Err(unsupported_internal(other)),
        }
    }

    /// The metadata document as UTF-8.
    pub fn metadata(&self) -> Result<String, DecodeError> {
        self.require_internal_supported()?;
        let section = self.header.metadata;
        let raw = self.in_section(section, 0, section.length, "metadata")?;
        let raw = self.internal_decompress(raw, "metadata")?.into_owned();
        String::from_utf8(raw).map_err(|e| DecodeError::caused("metadata UTF-8", e))
    }

    /// The root directory, decoded and validated on first use and cached
    /// only on success.
    fn root(&self) -> Result<&[DirEntry], DecodeError> {
        if let Some(root) = self.root.get() {
            return Ok(root);
        }
        self.require_internal_supported()?;
        let section = self.header.root_dir;
        let raw = self.read(section.offset, section.length, "root directory")?;
        let entries = decode_directory(&self.internal_decompress(raw, "root directory")?)?;
        self.check_entries(&entries, 0, ARCHIVE_ID_END, 1)?;
        // A concurrent first use may have won the race with equal entries.
        if self.root.set(entries).is_err() {
            // Another thread published an equal root first; use it.
        }
        Ok(self.root.get().map_or(&[], Vec::as_slice))
    }

    /// Every tile run, sorted, from a validated directory tree.
    ///
    /// Each directory owns the routing interval its parent gives it: an
    /// entry's interval runs from its id to the next entry's id in the same
    /// directory (run or pointer), the last entry inheriting the parent's
    /// end. A leaf's first id must equal its pointer's id, and every run must
    /// end inside its interval - the predecessor lookup a PMTiles client
    /// performs relies on both. Leaf pointers must lie inside the leaf
    /// section and blobs inside the tile data section, both inside the
    /// source. This is the whole-tree check: it reads every leaf.
    pub fn read_all_runs(&self) -> Result<TileRuns, DecodeError> {
        self.read_runs_where(|_, _| true)
    }

    /// The run addressing `tile_id`, or `None` when no run does.
    ///
    /// Reads the cached root and then only the leaves on `tile_id`'s path.
    /// Every directory it visits, hit or miss, gets the checks
    /// [`read_all_runs`](Self::read_all_runs) gives every directory:
    /// encoding, routing intervals, and that each leaf pointer and payload
    /// lies inside its section and the source. A defect in a leaf off the
    /// path goes unreported. The returned run's blob is relative to the tile
    /// data section; its absolute range is `header().tile_data.offset +
    /// blob.offset` for `blob.length` bytes, already checked to lie in the
    /// source. As everywhere in this reader, an empty directory and a
    /// zero-length payload are accepted although the spec forbids them (this
    /// crate's writer emits both).
    pub fn locate(&self, tile_id: TileId) -> Result<Option<TileRun>, DecodeError> {
        let id = tile_id.raw();
        let mut owned: Vec<DirEntry>;
        let mut entries = self.root()?;
        let mut hi = ARCHIVE_ID_END;
        let mut level = 1;
        loop {
            let index = entries.partition_point(|entry| entry.tile_id <= id);
            let Some(index) = index.checked_sub(1) else {
                return Ok(None);
            };
            let entry = entries[index];
            let upper = entries.get(index + 1).map_or(hi, |next| next.tile_id);
            if let Some(run) = self.run_of(&entry)? {
                return Ok(run.contains(id).then_some(run));
            }
            owned = self.leaf(&entry, upper, level)?;
            entries = &owned;
            hi = upper;
            level += 1;
        }
    }

    /// The runs of a directory walk pruned by `keep(start, end)`, a
    /// predicate over half-open id intervals.
    ///
    /// Every directory the walk decodes is validated in full, as in
    /// [`read_all_runs`](Self::read_all_runs), and every leaf pointer in it
    /// is checked against the leaf section; a leaf is read only when `keep`
    /// accepts its routing interval, and a run is retained only when `keep`
    /// accepts the run's own ids. Under PMTiles routing a leaf holds no run
    /// outside its interval, so a predicate that accepts every interval
    /// meeting some id set retains every run meeting that set, whole. Leaves
    /// that are never read are never validated: a defect inside one goes
    /// unreported, which is sound only for a caller that will never address
    /// an id there.
    pub(crate) fn read_runs_where(
        &self,
        keep: impl Fn(u64, u64) -> bool,
    ) -> Result<TileRuns, DecodeError> {
        let root = self.root()?;
        let mut runs = Vec::new();
        self.collect_runs(root, ARCHIVE_ID_END, 1, &keep, &mut runs)?;
        TileRuns::from_unsorted(runs)
    }

    /// The run an entry encodes, or `None` for a leaf pointer. Only for
    /// entries `check_entries` passed.
    fn run_of(&self, entry: &DirEntry) -> Result<Option<TileRun>, DecodeError> {
        let Some(run_length) = NonZeroU64::new(entry.run_length) else {
            return Ok(None);
        };
        let start = TileId::new(entry.tile_id)
            .ok_or_else(|| invalid("directory id beyond the last addressable tile"))?;
        let blob = BlobRef {
            offset: entry.offset,
            length: entry.length,
        };
        TileRun::new(start, run_length, blob)
            .map(Some)
            .ok_or_else(|| invalid("tile run reaches past the last addressable PMTiles tile"))
    }

    /// Validate every entry of one decoded directory whose routing interval
    /// is `[lo, hi)`, without reading any leaf.
    fn check_entries(
        &self,
        entries: &[DirEntry],
        lo: u64,
        hi: u64,
        level: u8,
    ) -> Result<(), DecodeError> {
        for (index, entry) in entries.iter().enumerate() {
            let upper = entries.get(index + 1).map_or(hi, |next| next.tile_id);
            if entry.tile_id < lo || entry.tile_id >= upper {
                return Err(invalid(format!(
                    "directory entry {} lies outside its routing interval [{lo}, {upper})",
                    entry.tile_id
                )));
            }
            match self.run_of(entry)? {
                None => self.check_pointer(entry, level)?,
                Some(run) => {
                    if run.end() > upper {
                        return Err(invalid(format!(
                            "tile run {}..{} crosses its routing interval end {upper}",
                            entry.tile_id,
                            run.end()
                        )));
                    }
                    self.check_blob(run.blob())?;
                }
            }
        }
        Ok(())
    }

    /// Walk already-validated `entries` (interval end `hi`), reading the
    /// leaves `keep` accepts.
    fn collect_runs(
        &self,
        entries: &[DirEntry],
        hi: u64,
        level: u8,
        keep: &impl Fn(u64, u64) -> bool,
        runs: &mut Vec<TileRun>,
    ) -> Result<(), DecodeError> {
        for (index, entry) in entries.iter().enumerate() {
            let upper = entries.get(index + 1).map_or(hi, |next| next.tile_id);
            match self.run_of(entry)? {
                None => {
                    if keep(entry.tile_id, upper) {
                        let leaf = self.leaf(entry, upper, level)?;
                        self.collect_runs(&leaf, upper, level + 1, keep, runs)?;
                    }
                }
                Some(run) => {
                    if keep(entry.tile_id, run.end()) {
                        runs.push(run);
                    }
                }
            }
        }
        Ok(())
    }

    /// The checks a leaf pointer owes whether or not its leaf is read.
    fn check_pointer(&self, pointer: &DirEntry, level: u8) -> Result<(), DecodeError> {
        if level >= MAX_DIRECTORY_LEVELS {
            return Err(DecodeError::new(
                DecodeErrorKind::Unsupported,
                "archive",
                format!("unsupported layout: more than {MAX_DIRECTORY_LEVELS} directory levels"),
            ));
        }
        if pointer.length == 0 {
            return Err(invalid("zero-length leaf directory pointer"));
        }
        let section = self.header.leaf_dirs;
        if !self.fits(section, pointer.offset, pointer.length) {
            return Err(invalid(format!(
                "leaf directory at {}+{} lies outside its {} byte section or the archive",
                pointer.offset, pointer.length, section.length
            )));
        }
        Ok(())
    }

    /// Read, decode and validate the leaf a checked `pointer` names, whose
    /// routing interval ends at `hi`.
    fn leaf(&self, pointer: &DirEntry, hi: u64, level: u8) -> Result<Vec<DirEntry>, DecodeError> {
        let raw = self.in_section(
            self.header.leaf_dirs,
            pointer.offset,
            pointer.length,
            "leaf directory",
        )?;
        let entries = decode_directory(&self.internal_decompress(raw, "leaf directory")?)?;
        match entries.first() {
            Some(first) if first.tile_id == pointer.tile_id => {}
            Some(first) => {
                return Err(invalid(format!(
                    "leaf directory starts at {} but its pointer names {}",
                    first.tile_id, pointer.tile_id
                )));
            }
            None => return Err(invalid("empty leaf directory")),
        }
        self.check_entries(&entries, pointer.tile_id, hi, level + 1)?;
        Ok(entries)
    }

    fn check_blob(&self, blob: BlobRef) -> Result<(), DecodeError> {
        let section = self.header.tile_data;
        if self.fits(section, blob.offset, blob.length) {
            Ok(())
        } else {
            Err(invalid(format!(
                "tile payload at {}+{} lies outside the {} byte tile data section or the archive",
                blob.offset, blob.length, section.length
            )))
        }
    }

    /// The stored payload bytes, still compressed.
    pub fn raw_blob(&self, blob: BlobRef) -> Result<Cow<'_, [u8]>, DecodeError> {
        self.in_section(
            self.header.tile_data,
            blob.offset,
            blob.length,
            "tile payload",
        )
    }

    /// One tile payload, decompressed by the header's tile compression (none
    /// or gzip, first member only; anything else is an error).
    pub fn read_tile(&self, blob: BlobRef) -> Result<Vec<u8>, DecodeError> {
        let compression = self.header.tile_compression;
        if !matches!(compression, Compression::None | Compression::Gzip) {
            return Err(DecodeError::new(
                DecodeErrorKind::Unsupported,
                "archive",
                format!("unsupported tile compression: {compression}"),
            ));
        }
        let raw = self.raw_blob(blob)?;
        if compression == Compression::Gzip {
            gzip_decompress_labeled(&raw, "tile payload")
        } else {
            Ok(raw.into_owned())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
mod tests {
    use super::super::directory::{WireEntry, encode_directory};
    use super::super::header::{Clustering, E7Bbox, E7Center, TileType};
    use super::*;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[test]
    fn gzip_decompression_enforces_the_deflate_bound() {
        let payload = b"bounded gzip payload";
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(payload).expect("test value");
        let compressed = encoder.finish().expect("test value");
        assert_eq!(
            gzip_decompress(&compressed).expect("test value").as_slice(),
            payload
        );
    }

    /// Lay out a hand-built archive: header, root, leaves, data, all with
    /// internal compression none, so directory shapes a conforming writer
    /// never produces can be tested.
    fn archive_with(root: &[WireEntry], leaves: &[u8], data_len: u64) -> Vec<u8> {
        let root_bytes = encode_directory(root).expect("test value");
        let root_offset = HEADER_LEN as u64;
        let leaf_offset = root_offset + root_bytes.len() as u64;
        let data_offset = leaf_offset + leaves.len() as u64;
        let header = Header {
            root_dir: Section {
                offset: root_offset,
                length: root_bytes.len() as u64,
            },
            metadata: Section {
                offset: data_offset + data_len,
                length: 0,
            },
            leaf_dirs: Section {
                offset: leaf_offset,
                length: leaves.len() as u64,
            },
            tile_data: Section {
                offset: data_offset,
                length: data_len,
            },
            addressed_tiles: 0,
            tile_entries: 0,
            tile_contents: 0,
            clustering: Clustering::Clustered,
            internal_compression: Compression::None,
            tile_compression: Compression::None,
            tile_type: TileType::Mvt,
            min_zoom: 0,
            max_zoom: 14,
            bounds: E7Bbox::default(),
            center: E7Center::default(),
        };
        let mut bytes = header.encode().to_vec();
        bytes.extend_from_slice(&root_bytes);
        bytes.extend_from_slice(leaves);
        bytes.resize(bytes.len() + data_len as usize, 0);
        bytes
    }

    fn entry(tile_id: u64, offset: u64, length: u32, run_length: u32) -> WireEntry {
        WireEntry {
            tile_id,
            offset,
            length,
            run_length,
        }
    }

    /// Write `bytes` to `path` (a fresh file name chosen by the caller) and
    /// read every run back.
    fn runs_of(path: &std::path::Path, bytes: &[u8]) -> Result<TileRuns, DecodeError> {
        std::fs::write(path, bytes)?;
        Archive::open(path)?.read_all_runs()
    }

    #[test]
    fn leaf_routing_is_validated_before_flattening() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "leaf_routing_is_validated_before_flattening",
        );
        let leaf = encode_directory(&[entry(10, 0, 4, 2), entry(14, 4, 4, 1)]).expect("test value");
        let len = leaf.len() as u32;
        // Valid: the leaf interval [10, 20) holds runs 10..12 and 14..15.
        let ok = archive_with(&[entry(10, 0, len, 0), entry(20, 8, 4, 1)], &leaf, 12);
        assert_eq!(
            runs_of(&dir.join("ok.pmtiles"), &ok)
                .expect("test value")
                .len(),
            3
        );
        // The next root entry starts inside the leaf's last run.
        let crossing = archive_with(&[entry(10, 0, len, 0), entry(14, 8, 4, 1)], &leaf, 12);
        assert!(runs_of(&dir.join("crossing.pmtiles"), &crossing).is_err());
        // Pointer id differs from the leaf's first id.
        let misnamed = archive_with(&[entry(9, 0, len, 0)], &leaf, 12);
        assert!(runs_of(&dir.join("misnamed.pmtiles"), &misnamed).is_err());
        // Pointer reaches past the leaf section.
        let outside = archive_with(&[entry(10, 1, len, 0)], &leaf, 12);
        assert!(runs_of(&dir.join("outside.pmtiles"), &outside).is_err());
        // Zero-length pointer.
        let empty = archive_with(&[entry(10, 0, 0, 0)], &leaf, 12);
        assert!(runs_of(&dir.join("empty.pmtiles"), &empty).is_err());
    }

    #[test]
    fn a_pruned_walk_skips_unwanted_leaves_but_checks_their_pointers() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "a_pruned_walk_skips_unwanted_leaves_but_checks_their_pointers",
        );
        let pruned = |name: &str, bytes: &[u8], keep: &dyn Fn(u64, u64) -> bool| {
            let path = dir.join(name);
            std::fs::write(&path, bytes)?;
            Archive::open(&path)?.read_runs_where(keep)
        };
        let leaf = encode_directory(&[entry(10, 0, 4, 2), entry(14, 4, 4, 1)]).expect("test value");
        let len = leaf.len() as u32;
        let ok = archive_with(&[entry(10, 0, len, 0), entry(20, 8, 4, 1)], &leaf, 12);
        // Only the root run is wanted, and runs come back whole.
        let only_root = pruned("only_root.pmtiles", &ok, &|start, end| {
            start < 21 && 20 < end
        })
        .expect("test value");
        assert_eq!(only_root.as_slice().len(), 1);
        assert_eq!(only_root.as_slice()[0].start().raw(), 20);
        // A wanted id inside the leaf's first run keeps that run, whole.
        let in_leaf = pruned("in_leaf.pmtiles", &ok, &|start, end| start < 12 && 11 < end)
            .expect("test value");
        assert_eq!(in_leaf.as_slice().len(), 1);
        assert_eq!(in_leaf.as_slice()[0].end(), 12);
        // A misnamed leaf that is never read is not refused...
        let misnamed = archive_with(&[entry(9, 0, len, 0), entry(20, 8, 4, 1)], &leaf, 12);
        assert!(
            pruned("misnamed_skipped.pmtiles", &misnamed, &|start, _| start
                >= 20)
            .is_ok()
        );
        assert!(pruned("misnamed_read.pmtiles", &misnamed, &|_, _| true).is_err());
        // ...but its pointer is checked against the leaf section regardless.
        let outside = archive_with(&[entry(10, 1, len, 0), entry(20, 8, 4, 1)], &leaf, 12);
        assert!(pruned("outside.pmtiles", &outside, &|start, _| start >= 20).is_err());
    }

    #[test]
    fn blobs_must_lie_inside_the_tile_data_section() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "blobs_must_lie_inside_the_tile_data_section",
        );
        let ok = archive_with(&[entry(0, 0, 4, 1)], &[], 4);
        assert_eq!(
            runs_of(&dir.join("ok.pmtiles"), &ok)
                .expect("test value")
                .len(),
            1
        );
        let outside = archive_with(&[entry(0, 1, 4, 1)], &[], 4);
        assert!(runs_of(&dir.join("outside.pmtiles"), &outside).is_err());
    }

    #[test]
    fn nesting_is_followed_up_to_the_level_cap() {
        // A chain of leaves, each pointing at the next, ending in one run.
        let build = |levels: usize| {
            let mut leaves = Vec::new();
            let mut pointer = entry(5, 0, 0, 0);
            let mut chain = vec![encode_directory(&[entry(5, 0, 4, 1)]).expect("test value")];
            for _ in 1..levels - 1 {
                let below = chain.last().expect("test value");
                let offset: usize = chain.iter().map(Vec::len).sum::<usize>() - below.len();
                chain.push(
                    encode_directory(&[entry(5, offset as u64, below.len() as u32, 0)])
                        .expect("test value"),
                );
            }
            for dir in &chain {
                leaves.extend_from_slice(dir);
            }
            let top = chain.last().expect("test value");
            pointer.offset = (leaves.len() - top.len()) as u64;
            pointer.length = top.len() as u32;
            archive_with(&[pointer], &leaves, 4)
        };
        let dir = crate::SCRATCH.dir(module_path!(), "nesting_is_followed_up_to_the_level_cap");
        assert_eq!(
            runs_of(
                &dir.join("at_cap.pmtiles"),
                &build(MAX_DIRECTORY_LEVELS as usize)
            )
            .expect("test value")
            .len(),
            1
        );
        let err = runs_of(
            &dir.join("over_cap.pmtiles"),
            &build(MAX_DIRECTORY_LEVELS as usize + 1),
        )
        .unwrap_err();
        assert_eq!(err.kind(), DecodeErrorKind::Unsupported);
    }

    fn mem(bytes: Vec<u8>) -> Archive<MemSource<Vec<u8>>> {
        Archive::new(MemSource::new(bytes)).expect("test value")
    }

    fn tid(id: u64) -> TileId {
        TileId::new(id).expect("test value")
    }

    #[test]
    fn locate_answers_from_the_path_and_agrees_with_the_full_walk() {
        let leaf = encode_directory(&[entry(10, 0, 4, 2), entry(14, 4, 4, 1)]).expect("test value");
        let len = leaf.len() as u32;
        let archive = mem(archive_with(
            &[entry(10, 0, len, 0), entry(20, 8, 4, 1)],
            &leaf,
            12,
        ));
        let runs = archive.read_all_runs().expect("test value");
        for id in 0..30 {
            assert_eq!(
                archive.locate(tid(id)).expect("test value"),
                runs.covering(tid(id)).copied(),
                "id {id}"
            );
        }
        // A broken leaf off the path does not fail a lookup on the root run.
        let misnamed = mem(archive_with(
            &[entry(9, 0, len, 0), entry(20, 8, 4, 1)],
            &leaf,
            12,
        ));
        assert!(misnamed.locate(tid(20)).expect("test value").is_some());
        assert!(misnamed.locate(tid(11)).is_err());
    }

    #[test]
    fn a_blob_past_the_source_end_is_refused_even_inside_its_section() {
        let mut bytes = archive_with(&[entry(0, 0, 4, 1)], &[], 4);
        bytes.truncate(bytes.len() - 2);
        let archive = mem(bytes);
        assert!(archive.locate(tid(0)).is_err());
        assert!(archive.read_all_runs().is_err());
    }

    #[test]
    fn runs_wider_than_u32_are_read_at_full_width() {
        let wide = u64::from(u32::MAX) + 5;
        // One entry: id delta 0, the wide run length, length 4, offset 0 + 1.
        let mut root = Vec::new();
        for value in [1, 0, wide, 4, 1] {
            protohoggr::encode_varint(&mut root, value);
        }
        let mut bytes = archive_with(&[], &[], 4);
        // Swap in the wide root: rebuild the header around it.
        let mut header = Header::decode(bytes[..HEADER_LEN].try_into().expect("test value"))
            .expect("test value");
        bytes.truncate(HEADER_LEN);
        header.root_dir.length = root.len() as u64;
        header.leaf_dirs.offset = HEADER_LEN as u64 + root.len() as u64;
        header.tile_data.offset = header.leaf_dirs.offset;
        header.metadata.offset = header.tile_data.offset + 4;
        bytes[..HEADER_LEN].copy_from_slice(&header.encode());
        bytes.extend_from_slice(&root);
        bytes.extend_from_slice(&[0; 4]);
        let archive = mem(bytes);
        let run = archive
            .locate(tid(wide - 1))
            .expect("test value")
            .expect("hit");
        assert_eq!(run.run_length().get(), wide);
        assert_eq!(archive.read_all_runs().expect("test value").len(), 1);
    }

    #[test]
    fn a_multi_member_gzip_directory_decodes_whole() {
        let gz = |bytes: &[u8]| {
            let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(bytes).expect("test value");
            encoder.finish().expect("test value")
        };
        let plain = encode_directory(&[entry(0, 0, 4, 1), entry(1, 4, 4, 1)]).expect("test value");
        let (first, second) = plain.split_at(3);
        let mut members = gz(first);
        members.extend_from_slice(&gz(second));
        let decoded = gzip_decompress_members(&members, "test").expect("test value");
        assert_eq!(decoded, plain);
        assert_ne!(gzip_decompress(&members).expect("test value"), plain);
    }

    #[test]
    fn open_reads_the_header_of_an_archive_it_cannot_otherwise_read() {
        let mut bytes = archive_with(&[entry(0, 0, 4, 1)], &[], 4);
        bytes[97] = 9; // internal compression outside the spec
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "open_reads_the_header_of_an_archive_it_cannot_otherwise_read",
        );
        let path = dir.join("a.pmtiles");
        std::fs::write(&path, &bytes).expect("test value");
        let archive = Archive::open(&path).expect("test value");
        assert_eq!(archive.header().internal_compression, Compression::Other(9));
        assert_eq!(
            archive.read_all_runs().unwrap_err().kind(),
            DecodeErrorKind::Unsupported
        );
        std::fs::write(&path, b"PMTiles").expect("test value");
        assert!(Archive::open(&path).is_err());
        std::fs::write(&path, b"").expect("test value");
        assert!(Archive::open(&path).is_err());
    }
}

#[cfg(test)]
mod typed_error_tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn header_and_gzip_failures_establish_rejected_bytes() {
        let error = short_header();
        assert_eq!(error.kind(), DecodeErrorKind::Malformed);
        let error = gzip_decompress(b"not gzip").expect_err("invalid gzip");
        assert_eq!(error.kind(), DecodeErrorKind::Malformed);
        assert_eq!(error.locus(), "gzip payload");
        assert!(
            error
                .source()
                .expect("gzip decoder cause")
                .is::<io::Error>()
        );
    }

    struct BrokenSource;
    impl Source for BrokenSource {
        fn len(&self) -> u64 {
            HEADER_LEN as u64
        }
        fn bytes(&self, _: u64, _: u64, _: &str) -> Result<Cow<'_, [u8]>, DecodeError> {
            Err(io::Error::from_raw_os_error(5).into())
        }
    }
    #[test]
    fn operational_failure_is_not_header_rejection() {
        let error = Archive::new(BrokenSource).err().expect("source failed");
        assert_eq!(error.kind(), DecodeErrorKind::Io);
        assert_eq!(
            crate::PipelineError::from(error).kind(),
            crate::ErrorKind::Io
        );
    }
}
