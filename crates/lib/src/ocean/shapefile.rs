//! ESRI Polygon shapefile reader.
//!
//! Opens a `.shp`/`.shx` pair, validates the index and maps the shape file.
//! Projects coordinates to normalized Web Mercator and groups rings by the
//! split-water convention. The first ring is an outer, later nonnegative
//! rings start new outers, and negative rings are holes of the current outer.
//! The caller selects records by bounds and handles quantization, band
//! ownership, pyramid descent and sorting.
//!
//! Validation is staged. [`Shapefile::index`] validates the index.
//! [`Shapefile::read_polygons`] validates a record's framing, type and bounds
//! before asking the caller to accept it, and validates the part and point
//! arrays only after acceptance. A skipped record can therefore carry
//! malformed geometry, while invalid framing, type or bounds still fails.
//!
//! Every byte the reader uses comes from one scan. [`ShapefileSource::capture`]
//! reads the `.shx` into memory and streams the `.shp` once through its held
//! descriptor, producing the whole-file XXH3-128 the ocean key records and a
//! digest per [`BLOCK_BYTES`] block. Later reads copy the covering blocks into
//! an owned buffer, check each against its digest and parse that buffer, so
//! the geometry is a function of the keyed bytes whatever happens to the file
//! afterwards. An edit outside the blocks any pass reads, or an append past the
//! captured length, goes unnoticed; it cannot reach the output. The scan of a
//! file being written can mix versions; the guarantee is consistency with the
//! scan, not that the pair existed in that state at one instant.
//!
//! Holding the descriptor and comparing its size and timestamps before a pass
//! is not a substitute for the block digests: a same-size write landing during
//! the scan, before the baseline stat, passes it; `MAP_SHARED` writers update
//! timestamps lazily; and coarse timestamps can repeat. Whole-file rehashing at
//! each pass, the old shape, read the 1.25 GB full file two or three times
//! per run and still left the parse itself racing the file.

use super::key::{OceanShapefileHashes, ShapefilePair, Xxh128};
use crate::geometry::{self, projection::Point};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Bytes per verified `.shp` block. Small, so a record header costs one or two
/// blocks; the world full file needs about 305k digests (under 5 MB).
const BLOCK_BYTES: usize = 4096;
/// Bytes of points read per window of one ring.
const RING_WINDOW_BYTES: usize = 64 * 1024;
/// Capture scan buffer; a multiple of [`BLOCK_BYTES`].
const SCAN_BUFFER_BYTES: usize = 8 << 20;

/// Why a shapefile read failed. `Malformed` means captured bytes were read
/// and refused here, so the pipeline classes it as refused input. `Read`
/// means the bytes could not be obtained, and keeps the original `io::Error`
/// so the ordinary errno evidence rule decides its class. `Changed` means a
/// block inside the captured length came back short or with another digest:
/// the file changed after the scan that produced the key, which says nothing
/// about whether either version is bad, so it stays unclassified.
#[derive(Debug)]
pub(crate) enum ShapefileError {
    Malformed(String),
    Read(std::io::Error),
    Changed(String),
}

impl std::fmt::Display for ShapefileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(message) | Self::Changed(message) => f.write_str(message),
            Self::Read(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ShapefileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Malformed(_) | Self::Changed(_) => None,
            Self::Read(error) => Some(error),
        }
    }
}

impl From<std::io::Error> for ShapefileError {
    fn from(error: std::io::Error) -> Self {
        Self::Read(error)
    }
}

type Result<T> = std::result::Result<T, ShapefileError>;

/// One `.shx` index entry, with byte offsets already converted from words.
#[derive(Clone, Copy)]
pub(super) struct ShxRecord {
    index: usize,
    offset: usize,
    content_len: usize,
}

/// Both files of one shapefile pair, open and not yet read. Roles are told
/// apart by the identity of these descriptors, never by path, and both stay
/// open until every role has been compared, so a reused inode cannot pose as
/// an alias.
pub(crate) struct OpenedPair {
    files: ShapefilePair,
    shx: std::fs::File,
    shp: std::fs::File,
}

impl OpenedPair {
    pub(crate) fn open(files: &ShapefilePair) -> std::io::Result<Self> {
        Ok(Self {
            files: files.clone(),
            shx: std::fs::File::open(files.shx())?,
            shp: std::fs::File::open(files.shp())?,
        })
    }

    /// Whether both descriptors name the same files as `other`'s.
    pub(crate) fn same_files(&self, other: &Self) -> std::io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let id = |file: &std::fs::File| file.metadata().map(|m| (m.dev(), m.ino()));
        Ok(id(&self.shx)? == id(&other.shx)? && id(&self.shp)? == id(&other.shp)?)
    }

    /// Read the `.shx` and scan the `.shp` once. The `.shx` descriptor closes
    /// here; the `.shp` one is kept for verified reads.
    pub(crate) fn capture(mut self) -> std::io::Result<ShapefileSource> {
        let mut shx = Vec::new();
        self.shx.read_to_end(&mut shx)?;
        let (shp_xxh128, len, blocks) = scan(&self.shp)?;
        let hashes = OceanShapefileHashes {
            shp_xxh128,
            shx_xxh128: Xxh128::from_bytes(&shx),
        };
        Ok(ShapefileSource {
            files: self.files,
            shx,
            shp: self.shp,
            len,
            blocks,
            hashes,
        })
    }
}

/// Stream a `.shp` through its descriptor: the whole-file digest, the byte
/// length read up to EOF, and one digest per block (the last may be short).
/// The scan uses positional reads with the kernel's default readahead.
fn scan(file: &std::fs::File) -> std::io::Result<(Xxh128, usize, Vec<u128>)> {
    let mut whole = xxhash_rust::xxh3::Xxh3::new();
    let mut blocks = Vec::new();
    let mut buf = vec![0_u8; SCAN_BUFFER_BYTES];
    // Bytes at the front of `buf` that do not yet fill a block. Always under
    // one block, so `buf[filled..]` is never empty.
    let mut filled = 0_usize;
    let mut len = 0_usize;
    loop {
        let read = match file.read_at(&mut buf[filled..], u64_from_usize(len)) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if read == 0 {
            break;
        }
        len = len
            .checked_add(read)
            .ok_or_else(|| std::io::Error::other("shapefile length overflows usize"))?;
        whole.update(&buf[filled..filled + read]);
        filled += read;
        let whole_blocks = filled / BLOCK_BYTES * BLOCK_BYTES;
        // Serial by measurement: hashing the blocks on Rayon beside the
        // whole-file digest made the denmark entry scan slower, not faster.
        let (full, _) = buf[..whole_blocks].as_chunks::<BLOCK_BYTES>();
        blocks.extend(full.iter().map(|block| xxhash_rust::xxh3::xxh3_128(block)));
        buf.copy_within(whole_blocks..filled, 0);
        filled -= whole_blocks;
    }
    if filled > 0 {
        blocks.push(xxhash_rust::xxh3::xxh3_128(&buf[..filled]));
    }
    Ok((Xxh128::from_u128(whole.digest128()), len, blocks))
}

/// One shapefile pair as a run captured it: the `.shx` bytes, the held `.shp`
/// descriptor, and the digests of the scan that produced the key. Passes
/// parse only bytes verified against those digests; see the module doc.
pub(crate) struct ShapefileSource {
    files: ShapefilePair,
    shx: Vec<u8>,
    shp: std::fs::File,
    len: usize,
    blocks: Vec<u128>,
    hashes: OceanShapefileHashes,
}

impl ShapefileSource {
    /// One pair on its own; runs capture through `OceanPlan::capture`, which
    /// compares roles first.
    #[cfg(test)]
    pub(crate) fn capture(files: &ShapefilePair) -> std::io::Result<Self> {
        OpenedPair::open(files)?.capture()
    }

    pub(crate) fn files(&self) -> &ShapefilePair {
        &self.files
    }

    /// The hashes of the captured `.shx` buffer and the `.shp` scan.
    pub(crate) fn hashes(&self) -> OceanShapefileHashes {
        self.hashes
    }

    /// The `.shp` length the scan read.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Copy `offset..offset + len` of the `.shp` into `scratch` by whole
    /// covering blocks, check every block against the scan, and return the
    /// requested range. A range past the captured length is malformed input;
    /// a short read or another digest inside it means the file changed.
    fn read_verified<'s>(
        &self,
        offset: usize,
        len: usize,
        scratch: &'s mut Vec<u8>,
    ) -> Result<&'s [u8]> {
        let end = offset
            .checked_add(len)
            .filter(|&end| end <= self.len)
            .ok_or_else(|| {
                ShapefileError::Malformed(format!(
                    "read of {len} bytes at offset {offset} extends past the .shp file {}",
                    self.files.shp().display()
                ))
            })?;
        if len == 0 {
            return Ok(&[]);
        }
        let first = offset / BLOCK_BYTES;
        let start = first * BLOCK_BYTES;
        let stop = ((end - 1) / BLOCK_BYTES + 1)
            .saturating_mul(BLOCK_BYTES)
            .min(self.len);
        scratch.clear();
        scratch.resize(stop - start, 0);
        match self.shp.read_exact_at(scratch, u64_from_usize(start)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(self.changed("is shorter than when it was hashed"));
            }
            Err(error) => return Err(error.into()),
        }
        let unchanged = scratch
            .chunks(BLOCK_BYTES)
            .zip(&self.blocks[first..])
            .all(|(block, &digest)| xxhash_rust::xxh3::xxh3_128(block) == digest);
        if !unchanged {
            return Err(self.changed("has bytes that differ from when it was hashed"));
        }
        Ok(&scratch[offset - start..end - start])
    }

    fn changed(&self, what: &str) -> ShapefileError {
        ShapefileError::Changed(format!(
            "ocean shapefile {} {what}; it changed after the source key was taken",
            self.files.shp().display()
        ))
    }
}

/// One pass's view of a captured source: the index parsed from its `.shx`
/// buffer. Parsing waits for the pass, so a pass that reads no geometry
/// never validates the index.
pub(super) struct Shapefile<'a> {
    source: &'a ShapefileSource,
    records: Vec<ShxRecord>,
}

impl<'a> Shapefile<'a> {
    /// Parse and validate the captured `.shx` index.
    pub(super) fn index(source: &'a ShapefileSource) -> Result<Self> {
        let records = parse_shx(&source.shx, source.files.shx())?;
        eprintln!("  Index: {} shapes", records.len());
        Ok(Self { source, records })
    }

    pub(super) fn records(&self) -> &[ShxRecord] {
        &self.records
    }

    /// Read one record. Null shapes return `Ok(false)`. Otherwise the record's
    /// framing, shape type and bounds are validated, and `accept` is asked
    /// with the record's projected bounds (minimum corner, maximum corner).
    /// A rejected record returns `Ok(false)` without its geometry being read.
    /// An accepted one returns `Ok(true)` - even if its polygons later turn
    /// out to contribute nothing - after `polygon` was called once per
    /// polygon, outer ring first, in record order.
    ///
    /// Ring roles follow the split-water input convention: the first ring is
    /// an outer, later rings with nonnegative signed area start a new outer,
    /// and negative rings are holes of the latest outer. The checked-in full
    /// OSMCD input has four zero-area contours, one after the first; zero
    /// stays an outer to preserve that grouping and the ocean bytes built on
    /// it. Each polygon's hole bounds and first vertices are checked against
    /// its outer before delivery. If that check fails on a zero-area outer,
    /// `outer_collapses` can confirm the whole polygon contributes nothing.
    /// An error can follow earlier `polygon` calls for the same record, so
    /// its output is provisional until `Ok`.
    /// `scratch` holds verified bytes between reads; one per worker.
    pub(super) fn read_polygons(
        &self,
        record: ShxRecord,
        scratch: &mut Vec<u8>,
        accept: impl FnOnce(Point, Point) -> bool,
        outer_collapses: impl Fn(&[Point]) -> bool,
        mut polygon: impl FnMut(&[Point], &[Vec<Point>]),
    ) -> Result<bool> {
        let header_end = record
            .offset
            .checked_add(8)
            .ok_or_else(|| self.invalid(record, "record header offset overflow"))?;
        let content_end = header_end
            .checked_add(record.content_len)
            .ok_or_else(|| self.invalid(record, "content range overflow"))?;
        if record.offset < 100 || content_end > self.source.len {
            return Err(self.invalid(record, "record content extends past the .shp file"));
        }

        // Staged reads: each decision verifies only the blocks holding the
        // bytes it reads, so a null record, or one refused at or before the
        // type check, never touches a block beyond its type field.
        let framing = self.source.read_verified(record.offset, 8, scratch)?;
        let declared_content_words = be_u32_at(framing, 4);
        let declared_content_len = usize::try_from(declared_content_words)
            .ok()
            .and_then(|words| words.checked_mul(2))
            .ok_or_else(|| self.invalid(record, "record content length overflow"))?;
        if declared_content_len != record.content_len {
            return Err(self.invalid(record, "record length differs from the .shx index"));
        }
        if record.content_len < 4 {
            return Err(self.invalid(record, "record is shorter than its shape type"));
        }

        let rec = header_end;
        let shape_type = le_i32_at(self.source.read_verified(rec, 4, scratch)?, 0);
        if shape_type == 0 {
            return Ok(false);
        }
        if !matches!(shape_type, 5 | 15 | 25) {
            return Err(self.invalid(record, "shape type is not Polygon, PolygonZ or PolygonM"));
        }
        if record.content_len < 44 {
            return Err(self.invalid(record, "polygon record is shorter than its fixed header"));
        }

        let mut header = [0_u8; 44];
        header.copy_from_slice(self.source.read_verified(rec, 44, scratch)?);

        let xmin = le_f64_at(&header, 4);
        let ymin = le_f64_at(&header, 12);
        let xmax = le_f64_at(&header, 20);
        let ymax = le_f64_at(&header, 28);
        if ![xmin, ymin, xmax, ymax]
            .iter()
            .all(|value| value.is_finite())
            || xmin > xmax
            || ymin > ymax
        {
            return Err(self.invalid(record, "polygon bounds are non-finite or inverted"));
        }

        let merc_min = geometry::projection::from_epsg3857(xmin, ymax);
        let merc_max = geometry::projection::from_epsg3857(xmax, ymin);
        if !in_world_domain(merc_min) || !in_world_domain(merc_max) {
            return Err(self.invalid(record, "polygon bounds lie outside the projected world"));
        }
        if !accept(merc_min, merc_max) {
            return Ok(false);
        }

        let source = RecordSource {
            shapefile: self,
            record,
            rec,
            header: &header,
        };
        source.read_polygons(scratch, &mut |outer, inners| {
            if let Err(error) = source.validate_holes(outer, inners) {
                // The full water shapefile has a tiny ring classified as
                // a zero-area outer by the legacy shoelace sum. Its assigned
                // holes lie outside it, but the whole group already drops
                // when the outer collapses on the caller's grid.
                #[allow(clippy::float_cmp)]
                let zero_area = geometry::polygon::signed_area(outer) == 0.0;
                if !zero_area || !outer_collapses(outer) {
                    return Err(error);
                }
            }
            polygon(outer, inners);
            Ok(())
        })?;
        Ok(true)
    }

    fn invalid(&self, record: ShxRecord, reason: &str) -> ShapefileError {
        invalid_shapefile_record(self.source.files.shp(), record, reason)
    }
}

fn parse_shx(shx_data: &[u8], shx_path: &Path) -> Result<Vec<ShxRecord>> {
    if shx_data.len() < 100 {
        return Err(ShapefileError::Malformed(format!(
            "invalid .shx file {}: expected at least 100-byte header, got {} bytes",
            shx_path.display(),
            shx_data.len()
        )));
    }

    let index_bytes = shx_data.len() - 100;
    if index_bytes % 8 != 0 {
        return Err(ShapefileError::Malformed(format!(
            "invalid .shx file {}: {} trailing bytes after complete index records",
            shx_path.display(),
            index_bytes % 8
        )));
    }

    let shape_count = index_bytes / 8;
    let mut records: Vec<ShxRecord> = Vec::with_capacity(shape_count);
    for i in 0..shape_count {
        let base = 100 + i * 8;
        let offset_words = i32::from_be_bytes(field_bytes(shx_data, base));
        let content_words = i32::from_be_bytes(field_bytes(shx_data, base + 4));
        if offset_words < 0 || content_words < 0 {
            return Err(ShapefileError::Malformed(format!(
                "invalid .shx record {} in {}: negative offset or content length",
                i + 1,
                shx_path.display()
            )));
        }
        let words_to_bytes = |words: i32, what: &str| {
            usize::try_from(words)
                .ok()
                .and_then(|words| words.checked_mul(2))
                .ok_or_else(|| {
                    ShapefileError::Malformed(format!(
                        "invalid .shx record {} in {}: {what} overflow",
                        i + 1,
                        shx_path.display()
                    ))
                })
        };
        let offset = words_to_bytes(offset_words, "offset")?;
        let content_len = words_to_bytes(content_words, "content length")?;
        records.push(ShxRecord {
            index: i + 1,
            offset,
            content_len,
        });
    }
    Ok(records)
}

/// The world, with one world width of headroom on every side: normalized
/// Mercator `[-1, 2]` on both axes. Water polygons lie inside `[0, 1]` and
/// are never antimeridian-unwrapped, so this is generous; what it buys is
/// that the integer polygon engine downstream can trust the points it gets.
/// On ocean's z7 and z14 grids the interval quantizes to at most `2^27` in
/// magnitude, inside the overlay engine's `2^30` coordinate interval. Finite
/// points outside it are corrupt input and fail the source, rather than
/// silently dropping water or overflowing the engine.
fn in_world_domain(p: geometry::projection::Point) -> bool {
    (-1.0..=2.0).contains(&p.x) && (-1.0..=2.0).contains(&p.y)
}

// Fixed-width field readers. Callers have already bounds-checked the slice;
// these are plain functions so the expect does not sit in a Result function.
fn field_bytes<const N: usize>(buf: &[u8], off: usize) -> [u8; N] {
    buf[off..off + N].try_into().expect("slice length equals N")
}

fn be_u32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(field_bytes(buf, off))
}

fn le_i32_at(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes(field_bytes(buf, off))
}

fn le_f64_at(buf: &[u8], off: usize) -> f64 {
    f64::from_le_bytes(field_bytes(buf, off))
}

fn u64_from_usize(v: usize) -> u64 {
    u64::try_from(v).expect("shapefile offset fits u64")
}

fn invalid_shapefile_record(path: &Path, record: ShxRecord, reason: &str) -> ShapefileError {
    ShapefileError::Malformed(format!(
        "invalid shapefile record {} at offset {} in {}: {reason}",
        record.index,
        record.offset,
        path.display()
    ))
}

/// One accepted polygon record: its index entry, absolute content offset and
/// the fixed 44-byte header already copied out of the mapping.
struct RecordSource<'a> {
    shapefile: &'a Shapefile<'a>,
    record: ShxRecord,
    rec: usize,
    header: &'a [u8; 44],
}

impl RecordSource<'_> {
    fn invalid(&self, reason: &str) -> ShapefileError {
        self.shapefile.invalid(self.record, reason)
    }

    fn read_polygons(
        &self,
        scratch: &mut Vec<u8>,
        polygon: &mut impl FnMut(&[Point], &[Vec<Point>]) -> Result<()>,
    ) -> Result<()> {
        let num_parts_i32 = le_i32_at(self.header, 36);
        let num_points_i32 = le_i32_at(self.header, 40);
        if num_parts_i32 < 0 || num_points_i32 < 0 {
            return Err(self.invalid("negative part or point count"));
        }
        let num_parts =
            usize::try_from(num_parts_i32).map_err(|_| self.invalid("part count overflow"))?;
        let num_points =
            usize::try_from(num_points_i32).map_err(|_| self.invalid("point count overflow"))?;

        let parts_start = 44usize;
        let parts_bytes = num_parts
            .checked_mul(4)
            .ok_or_else(|| self.invalid("part index range overflow"))?;
        let points_start = parts_start
            .checked_add(parts_bytes)
            .ok_or_else(|| self.invalid("point range offset overflow"))?;
        let points_bytes = num_points
            .checked_mul(16)
            .ok_or_else(|| self.invalid("point range overflow"))?;
        let record_end = points_start
            .checked_add(points_bytes)
            .ok_or_else(|| self.invalid("record content range overflow"))?;
        let absolute_end = self
            .rec
            .checked_add(record_end)
            .ok_or_else(|| self.invalid("record file range overflow"))?;
        if record_end > self.record.content_len || absolute_end > self.shapefile.source.len {
            return Err(self.invalid("part and point arrays extend past the record"));
        }
        if num_parts == 0 || num_points == 0 {
            return Err(self.invalid("polygon record has no parts or points"));
        }

        let mut ring_starts = self.read_ring_starts(num_parts, scratch)?;
        if ring_starts.first() != Some(&0)
            || ring_starts.last().is_some_and(|&last| last >= num_points)
            || ring_starts.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(self.invalid(
                "part indices are not strictly increasing from zero within the point array",
            ));
        }
        ring_starts.push(num_points);

        let mut current_outer: Option<Vec<Point>> = None;
        let mut current_inners: Vec<Vec<Point>> = Vec::new();

        for (w, window) in ring_starts.windows(2).enumerate() {
            let ring = self.read_ring_points(points_start, window[0], window[1], scratch)?;
            // Ring roles: see `Shapefile::read_polygons`.
            let is_outer = if w == 0 {
                true
            } else {
                let signed_area = geometry::polygon::signed_area(&ring);
                match geometry::polygon::ring_orientation(signed_area) {
                    Some(geometry::polygon::RingOrientation::Positive) => true,
                    Some(geometry::polygon::RingOrientation::Negative) => false,
                    None => signed_area == 0.0,
                }
            };

            if is_outer {
                if let Some(outer) = current_outer.take() {
                    polygon(&outer, &std::mem::take(&mut current_inners))?;
                }
                current_outer = Some(ring);
            } else if current_outer.is_some() {
                current_inners.push(ring);
            }
        }

        if let Some(outer) = current_outer {
            polygon(&outer, &current_inners)?;
        }
        Ok(())
    }

    fn validate_holes(&self, outer: &[Point], inners: &[Vec<Point>]) -> Result<()> {
        if inners.is_empty() {
            return Ok(());
        }
        let bounds = geometry::tiles::merc_bbox(outer);
        let mut probes = Vec::with_capacity(inners.len());
        for hole in inners {
            let hole_bounds = geometry::tiles::merc_bbox(hole);
            if hole_bounds.min_x < bounds.min_x
                || hole_bounds.min_y < bounds.min_y
                || hole_bounds.max_x > bounds.max_x
                || hole_bounds.max_y > bounds.max_y
            {
                return Err(self.invalid("hole bounds extend outside its assigned outer ring"));
            }
            probes.push((hole[0], false));
        }

        // Batch the ray casts by y so each edge only visits probes in its
        // half-open y range. Some full-resolution outers have thousands of
        // holes. One probe per hole can still miss a crossing of the outer.
        probes.sort_unstable_by(|(a, _), (b, _)| a.y.total_cmp(&b.y));
        for edge in outer.windows(2) {
            let (a, b) = (edge[1], edge[0]);
            let (low_y, high_y) = (a.y.min(b.y), a.y.max(b.y));
            if low_y >= high_y {
                continue;
            }
            let start = probes.partition_point(|(point, _)| point.y < low_y);
            for (point, inside) in &mut probes[start..] {
                if point.y >= high_y {
                    break;
                }
                let x = a.x + (point.y - a.y) / (b.y - a.y) * (b.x - a.x);
                *inside ^= point.x < x;
            }
        }
        if probes.iter().any(|&(_, inside)| !inside) {
            return Err(self.invalid("polygon hole starts outside its assigned outer ring"));
        }
        Ok(())
    }

    fn read_ring_starts(&self, num_parts: usize, scratch: &mut Vec<u8>) -> Result<Vec<usize>> {
        let parts = self
            .shapefile
            .source
            .read_verified(self.rec + 44, num_parts * 4, scratch)?;
        (0..num_parts)
            .map(|j| {
                let v = le_i32_at(parts, j * 4);
                usize::try_from(v).map_err(|_| self.invalid("negative part index"))
            })
            .collect()
    }

    fn read_ring_points(
        &self,
        points_start: usize,
        start: usize,
        end: usize,
        scratch: &mut Vec<u8>,
    ) -> Result<Vec<Point>> {
        let point_count = end - start;
        if point_count < 4 {
            return Err(self.invalid("polygon ring has fewer than four points including closure"));
        }
        // The record's declared bounds already decided admission; a point
        // outside them means the header lied. Exact in file units: the full
        // and simplified OSMCD inputs (78M and 1.8M points) have no point
        // outside its record's bounds. Only admitted records are read, so a
        // header that understates its points can still have its record
        // skipped unseen - the prefilter trusts the header by design, and
        // this check catches the lie whenever the record is admitted.
        let (xmin, ymin) = (le_f64_at(self.header, 4), le_f64_at(self.header, 12));
        let (xmax, ymax) = (le_f64_at(self.header, 20), le_f64_at(self.header, 28));
        let mut ring = Vec::with_capacity(point_count);
        let mut points_read = 0usize;

        while points_read < point_count {
            let points_this_read = (point_count - points_read).min(RING_WINDOW_BYTES / 16);
            let buf = self.shapefile.source.read_verified(
                self.rec + points_start + (start + points_read) * 16,
                points_this_read * 16,
                scratch,
            )?;
            for idx in 0..points_this_read {
                let b = idx * 16;
                let x = le_f64_at(buf, b);
                let y = le_f64_at(buf, b + 8);
                if !x.is_finite() || !y.is_finite() {
                    return Err(self.invalid("polygon point coordinate is non-finite"));
                }
                if !(xmin..=xmax).contains(&x) || !(ymin..=ymax).contains(&y) {
                    return Err(self.invalid("polygon point lies outside the record bounds"));
                }
                let point = geometry::projection::from_epsg3857(x, y);
                // Implied by the bounds check above: the record bounds were
                // world-checked, and the projection is monotone in each axis
                // under IEEE rounding, so a point inside them projects inside
                // the world. Kept as the explicit premise that the integer
                // quantizer's `expect` in `poly::frame::grid::Grid::quantize_ocean`
                // names, so that premise does not ride on that argument.
                if !in_world_domain(point) {
                    return Err(self.invalid("polygon point lies outside the projected world"));
                }
                ring.push(point);
            }
            points_read += points_this_read;
        }
        // Shapefile closure repeats the endpoint exactly; it is not a proximity
        // check like the later geometry simplification tolerances.
        #[allow(clippy::float_cmp)]
        let closed = ring
            .first()
            .zip(ring.last())
            .is_some_and(|(first, last)| first.x == last.x && first.y == last.y);
        if !closed {
            return Err(self.invalid("polygon ring is not closed"));
        }
        Ok(ring)
    }
}

#[cfg(test)]
pub(super) mod test_files {
    //! Shapefile writers shared by the reader and emission tests.
    #![allow(clippy::unwrap_used)]
    use std::fs;
    use std::path::Path;

    pub(crate) fn write_u32_be(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_be_bytes());
    }

    pub(crate) fn write_u32_le(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn write_f64_le(buf: &mut [u8], off: usize, v: f64) {
        buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    pub(crate) fn write_single_record_polygon_shapefile(path: &Path, parts: &[Vec<(f64, f64)>]) {
        let num_parts = parts.len();
        let num_points: usize = parts.iter().map(std::vec::Vec::len).sum();
        assert!(num_parts > 0);
        assert!(num_points > 0);

        let mut xmin = f64::INFINITY;
        let mut ymin = f64::INFINITY;
        let mut xmax = f64::NEG_INFINITY;
        let mut ymax = f64::NEG_INFINITY;
        for ring in parts {
            for &(x, y) in ring {
                xmin = xmin.min(x);
                ymin = ymin.min(y);
                xmax = xmax.max(x);
                ymax = ymax.max(y);
            }
        }

        // Record content length (bytes):
        // shape_type(4) + bbox(32) + num_parts(4) + num_points(4) + parts(num_parts*4) + points(num_points*16)
        let record_content_bytes = 4 + 32 + 4 + 4 + num_parts * 4 + num_points * 16;
        let record_content_words =
            u32::try_from(record_content_bytes / 2).expect("record content length fits u32");
        let shp_file_len_words =
            u32::try_from((100 + 8 + record_content_bytes) / 2).expect("shp length fits u32");
        let shx_file_len_words = ((100 + 8) / 2) as u32;

        let mut shp = vec![0u8; 100 + 8 + record_content_bytes];
        let mut shx = vec![0u8; 108];

        // Common 100-byte file header (shp + shx)
        // Big-endian section
        write_u32_be(&mut shp, 0, 9994);
        write_u32_be(&mut shp, 24, shp_file_len_words);
        write_u32_be(&mut shx, 0, 9994);
        write_u32_be(&mut shx, 24, shx_file_len_words);
        // Little-endian section
        write_u32_le(&mut shp, 28, 1000); // version
        write_u32_le(&mut shp, 32, 5); // Polygon
        write_u32_le(&mut shx, 28, 1000);
        write_u32_le(&mut shx, 32, 5);
        // Header bbox
        write_f64_le(&mut shp, 36, xmin);
        write_f64_le(&mut shp, 44, ymin);
        write_f64_le(&mut shp, 52, xmax);
        write_f64_le(&mut shp, 60, ymax);
        write_f64_le(&mut shx, 36, xmin);
        write_f64_le(&mut shx, 44, ymin);
        write_f64_le(&mut shx, 52, xmax);
        write_f64_le(&mut shx, 60, ymax);

        // shx index record
        write_u32_be(&mut shx, 100, 50); // .shp record offset in 16-bit words (100 bytes)
        write_u32_be(&mut shx, 104, record_content_words);

        // shp record header
        let rec_header = 100;
        write_u32_be(&mut shp, rec_header, 1); // record number
        write_u32_be(&mut shp, rec_header + 4, record_content_words);

        // shp record content
        let rec = rec_header + 8;
        write_u32_le(&mut shp, rec, 5); // Polygon
        write_f64_le(&mut shp, rec + 4, xmin); // xmin
        write_f64_le(&mut shp, rec + 12, ymin); // ymin
        write_f64_le(&mut shp, rec + 20, xmax); // xmax
        write_f64_le(&mut shp, rec + 28, ymax); // ymax
        write_u32_le(
            &mut shp,
            rec + 36,
            u32::try_from(num_parts).expect("part count fits u32"),
        ); // num_parts
        write_u32_le(
            &mut shp,
            rec + 40,
            u32::try_from(num_points).expect("point count fits u32"),
        ); // num_points
        let mut part_start = 0usize;
        for (i, ring) in parts.iter().enumerate() {
            write_u32_le(
                &mut shp,
                rec + 44 + i * 4,
                u32::try_from(part_start).expect("part start fits u32"),
            );
            part_start += ring.len();
        }

        let mut p = rec + 44 + num_parts * 4;
        for ring in parts {
            for &(x, y) in ring {
                write_f64_le(&mut shp, p, x);
                write_f64_le(&mut shp, p + 8, y);
                p += 16;
            }
        }

        fs::write(path, shp).unwrap();
        fs::write(path.with_extension("shx"), shx).unwrap();
    }

    pub(crate) fn write_test_polygon_shapefile(path: &Path) {
        // One world-sized square in EPSG:3857 meters.
        let half_c = 20_037_508.343;
        let outer = vec![
            (-half_c, -half_c),
            (half_c, -half_c),
            (half_c, half_c),
            (-half_c, half_c),
            (-half_c, -half_c),
        ];
        write_single_record_polygon_shapefile(path, &[outer]);
    }

    pub(crate) fn write_test_polygon_with_hole_shapefile(path: &Path) {
        let half_c = 20_037_508.343;
        // ESRI winding in EPSG:3857 (y up): the outer is clockwise and the
        // hole counterclockwise. Projection flips y, so the hole's signed
        // area is negative in Mercator [0,1] and the reader makes it a hole.
        let outer = vec![
            (-half_c, -half_c),
            (-half_c, half_c),
            (half_c, half_c),
            (half_c, -half_c),
            (-half_c, -half_c),
        ];
        let hole = vec![
            (-half_c * 0.5, -half_c * 0.5),
            (half_c * 0.5, -half_c * 0.5),
            (half_c * 0.5, half_c * 0.5),
            (-half_c * 0.5, half_c * 0.5),
            (-half_c * 0.5, -half_c * 0.5),
        ];
        write_single_record_polygon_shapefile(path, &[outer, hole]);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::test_files::*;
    use super::*;
    use std::fs;

    type Polygons = Vec<(Vec<Point>, Vec<Vec<Point>>)>;

    fn capture(path: &Path) -> ShapefileSource {
        ShapefileSource::capture(&ShapefilePair::from_shp(path)).unwrap()
    }

    /// Read every record, accepting all of them, and collect the polygons.
    fn read_all(path: &Path) -> Result<(usize, Polygons)> {
        read_source(&capture(path))
    }

    fn read_source(source: &ShapefileSource) -> Result<(usize, Polygons)> {
        let shapefile = Shapefile::index(source)?;
        let mut scratch = Vec::new();
        let mut hits = 0;
        let mut polygons = Vec::new();
        for &record in shapefile.records() {
            let hit = shapefile.read_polygons(
                record,
                &mut scratch,
                |_, _| true,
                |_| false,
                |outer, inners| polygons.push((outer.to_vec(), inners.to_vec())),
            )?;
            hits += usize::from(hit);
        }
        Ok((hits, polygons))
    }

    #[test]
    fn reads_projected_rings_grouped_into_outer_and_holes() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "reads_projected_rings_grouped_into_outer_and_holes",
        );
        let path = dir.join("hole.shp");
        write_test_polygon_with_hole_shapefile(&path);
        let (hits, polygons) = read_all(&path).unwrap();
        assert_eq!(hits, 1);
        assert_eq!(polygons.len(), 1, "the counterclockwise ring is a hole");
        let (outer, inners) = &polygons[0];
        assert_eq!(outer.len(), 5);
        assert_eq!(inners.len(), 1);
        let half_c = 20_037_508.343;
        let expected = geometry::projection::from_epsg3857(-half_c, -half_c);
        assert_eq!((outer[0].x, outer[0].y), (expected.x, expected.y));
    }

    #[test]
    fn rejects_holes_outside_the_assigned_outer() {
        let dir = crate::SCRATCH.dir(module_path!(), "rejects_holes_outside_the_assigned_outer");
        let path = dir.join("misplaced_hole.shp");
        let outer = vec![
            (0.0, 0.0),
            (0.0, 4000.0),
            (1000.0, 4000.0),
            (1000.0, 1000.0),
            (4000.0, 1000.0),
            (4000.0, 0.0),
            (0.0, 0.0),
        ];
        let starts_inside = vec![
            (500.0, 500.0),
            (-500.0, 500.0),
            (-500.0, 250.0),
            (500.0, 250.0),
            (500.0, 500.0),
        ];
        let in_notch = vec![
            (2000.0, 2000.0),
            (2500.0, 2000.0),
            (2500.0, 2500.0),
            (2000.0, 2500.0),
            (2000.0, 2000.0),
        ];
        for (hole, reason) in [
            (starts_inside, "hole bounds extend outside"),
            (in_notch, "hole starts outside"),
        ] {
            write_single_record_polygon_shapefile(&path, &[outer.clone(), hole]);
            let error = read_all(&path).expect_err("misplaced hole must fail the read");
            assert!(matches!(error, ShapefileError::Malformed(_)), "{error}");
            assert!(error.to_string().contains(reason), "{error}");
        }
    }

    #[test]
    fn keeps_legacy_grouping_for_a_zero_area_outer_that_collapses() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "keeps_legacy_grouping_for_a_zero_area_outer_that_collapses",
        );
        let path = dir.join("collapsed_outer.shp");
        let outer = vec![(0.0, 0.0); 4];
        let hole = vec![
            (1000.0, 1000.0),
            (2000.0, 1000.0),
            (2000.0, 2000.0),
            (1000.0, 2000.0),
            (1000.0, 1000.0),
        ];
        write_single_record_polygon_shapefile(&path, &[outer, hole]);
        let error = read_all(&path).expect_err("containment fails without confirming collapse");
        assert!(error.to_string().contains("hole bounds extend outside"));

        let source = capture(&path);
        let shapefile = Shapefile::index(&source).expect("index test shapefile");
        let mut hole_counts = Vec::new();
        shapefile
            .read_polygons(
                shapefile.records()[0],
                &mut Vec::new(),
                |_, _| true,
                |outer| geometry::poly::frame::grid::Grid::<14>::new().ocean_outer_collapses(outer),
                |_, holes| hole_counts.push(holes.len()),
            )
            .expect("accept a polygon whose outer collapses");
        assert_eq!(hole_counts, [1]);
    }

    #[test]
    fn a_later_ring_wound_like_an_outer_starts_a_second_polygon() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "a_later_ring_wound_like_an_outer_starts_a_second_polygon",
        );
        let path = dir.join("two.shp");
        // Clockwise in EPSG:3857, the ESRI outer winding.
        let square = |x0: f64, y0: f64, x1: f64, y1: f64| {
            vec![(x0, y0), (x0, y1), (x1, y1), (x1, y0), (x0, y0)]
        };
        write_single_record_polygon_shapefile(
            &path,
            &[
                square(0.0, 0.0, 1000.0, 1000.0),
                square(2000.0, 0.0, 3000.0, 1000.0),
            ],
        );
        let (_, polygons) = read_all(&path).unwrap();
        assert_eq!(polygons.len(), 2);
        assert!(polygons.iter().all(|(_, inners)| inners.is_empty()));
    }

    #[test]
    fn a_rejected_record_is_not_read_past_its_bounds() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "a_rejected_record_is_not_read_past_its_bounds",
        );
        let path = dir.join("rejected.shp");
        write_test_polygon_shapefile(&path);
        let mut shp = fs::read(&path).unwrap();
        // Corrupt the part index: an accepted record fails on it.
        write_u32_le(&mut shp, 100 + 8 + 44, 6);
        fs::write(&path, shp).unwrap();
        let source = capture(&path);
        let shapefile = Shapefile::index(&source).unwrap();
        let record = shapefile.records()[0];
        let scratch = &mut Vec::new();
        let hit = shapefile
            .read_polygons(
                record,
                scratch,
                |_, _| false,
                |_| false,
                |_, _| panic!("rejected"),
            )
            .unwrap();
        assert!(!hit);
        let err = shapefile
            .read_polygons(record, scratch, |_, _| true, |_| false, |_, _| {})
            .expect_err("accepted record reads the bad part index");
        assert!(err.to_string().contains("part indices"));
    }

    #[test]
    fn a_bad_shape_type_fails_even_when_the_record_would_be_rejected() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "a_bad_shape_type_fails_even_when_the_record_would_be_rejected",
        );
        let path = dir.join("type.shp");
        write_test_polygon_shapefile(&path);
        let mut shp = fs::read(&path).unwrap();
        write_u32_le(&mut shp, 108, 3);
        fs::write(&path, shp).unwrap();
        let source = capture(&path);
        let shapefile = Shapefile::index(&source).unwrap();
        let record = shapefile.records()[0];
        assert!(
            shapefile
                .read_polygons(record, &mut Vec::new(), |_, _| false, |_| false, |_, _| {})
                .is_err()
        );
    }

    #[test]
    fn rejects_short_shx_header() {
        let dir = crate::SCRATCH.dir(module_path!(), "rejects_short_shx_header");
        let path = dir.join("ocean_bad_shx.shp");
        write_test_polygon_shapefile(&path);
        fs::write(path.with_extension("shx"), [0u8; 64]).unwrap();
        let source = capture(&path);
        let err = Shapefile::index(&source)
            .err()
            .expect("short .shx header should fail");
        assert!(matches!(err, ShapefileError::Malformed(_)), "{err}");
        assert!(err.to_string().contains("invalid .shx file"));
    }

    #[test]
    fn a_bad_index_is_reported_before_any_record_is_read() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "a_bad_index_is_reported_before_any_record_is_read",
        );
        let path = dir.join("index_first.shp");
        write_test_polygon_shapefile(&path);
        fs::write(path.with_extension("shx"), [0u8; 64]).unwrap();
        fs::write(&path, []).unwrap();
        let source = capture(&path);
        let err = Shapefile::index(&source).err().expect("bad index");
        assert!(matches!(err, ShapefileError::Malformed(_)), "{err}");
    }

    #[test]
    fn errors_when_shx_missing() {
        let dir = crate::SCRATCH.dir(module_path!(), "errors_when_shx_missing");
        let path = dir.join("ocean_missing_shx.shp");
        write_test_polygon_shapefile(&path);
        fs::remove_file(path.with_extension("shx")).unwrap();
        let err = ShapefileSource::capture(&ShapefilePair::from_shp(&path))
            .err()
            .expect("missing .shx should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
    }

    #[test]
    fn rejects_truncated_shp_record() {
        let dir = crate::SCRATCH.dir(module_path!(), "rejects_truncated_shp_record");
        let path = dir.join("ocean_truncated_shp.shp");
        write_test_polygon_shapefile(&path);
        let mut shp_data = fs::read(&path).unwrap();
        shp_data.truncate(120);
        fs::write(&path, shp_data).unwrap();
        let err = read_all(&path).expect_err("truncated record should fail");
        assert!(matches!(err, ShapefileError::Malformed(_)), "{err}");
        assert!(err.to_string().contains("extends past the .shp file"));
    }

    #[test]
    fn rejects_negative_shx_offset() {
        let dir = crate::SCRATCH.dir(module_path!(), "rejects_negative_shx_offset");
        let path = dir.join("ocean_negative_offset.shp");
        write_test_polygon_shapefile(&path);
        let mut shx = fs::read(path.with_extension("shx")).unwrap();
        write_u32_be(&mut shx, 100, u32::MAX);
        fs::write(path.with_extension("shx"), shx).unwrap();
        let source = capture(&path);
        let err = Shapefile::index(&source)
            .err()
            .expect("negative .shx offset should fail");
        assert!(matches!(err, ShapefileError::Malformed(_)), "{err}");
        assert!(err.to_string().contains("negative offset"));
    }

    #[test]
    fn rejects_malformed_polygon_geometry() {
        let root = crate::SCRATCH.dir(module_path!(), "rejects_malformed_polygon_geometry");
        for defect in [
            "type",
            "bounds",
            "world_bounds",
            "coordinate",
            "world_point",
            "short_ring",
            "closure",
            "outside_bounds",
        ] {
            let dir = root.join(defect);
            fs::create_dir(&dir).unwrap();
            let path = dir.join("malformed.shp");
            write_test_polygon_shapefile(&path);
            let mut shp = fs::read(&path).unwrap();
            let rec = 108;
            let points = rec + 48;
            match defect {
                "type" => write_u32_le(&mut shp, rec, 3),
                "bounds" => write_f64_le(&mut shp, rec + 4, f64::NAN),
                // Finite but far outside the world: once aborted the run at
                // quantization, or slipped past it and overflowed the engine.
                "world_bounds" => write_f64_le(&mut shp, rec + 4, -1.0e12),
                "coordinate" => write_f64_le(&mut shp, points + 16, f64::INFINITY),
                "world_point" => write_f64_le(&mut shp, points + 16, 1.0e12),
                "short_ring" => write_u32_le(&mut shp, rec + 40, 3),
                "closure" => write_f64_le(&mut shp, points + 4 * 16, 0.0),
                // A header understating its points: xmax shrunk to xmin.
                "outside_bounds" => {
                    let xmin = f64::from_le_bytes(shp[rec + 4..rec + 12].try_into().unwrap());
                    write_f64_le(&mut shp, rec + 20, xmin);
                }
                _ => unreachable!(),
            }
            fs::write(&path, shp).unwrap();
            let err = read_all(&path).expect_err(defect);
            assert!(
                matches!(err, ShapefileError::Malformed(_)),
                "{defect}: {err}"
            );
            if defect == "outside_bounds" {
                assert!(
                    err.to_string().contains("outside the record bounds"),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn hashes_the_buffers_it_holds() {
        let dir = crate::SCRATCH.dir(module_path!(), "hashes_the_buffers_it_holds");
        let path = dir.join("hash.shp");
        write_test_polygon_shapefile(&path);
        let hashes = capture(&path).hashes();
        assert_eq!(hashes.shp_xxh128, Xxh128::hash_file(&path).unwrap().0);
        assert_eq!(
            hashes.shx_xxh128,
            Xxh128::hash_file(&path.with_extension("shx")).unwrap().0
        );
    }

    #[test]
    fn the_scan_digests_every_block_across_buffer_boundaries() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "the_scan_digests_every_block_across_buffer_boundaries",
        );
        let path = dir.join("blocks.shp");
        let len = SCAN_BUFFER_BYTES + 2 * BLOCK_BYTES + 7;
        #[allow(clippy::cast_possible_truncation)]
        let bytes: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(&path, &bytes).unwrap();
        fs::write(path.with_extension("shx"), [1_u8; 3]).unwrap();
        let source = capture(&path);
        assert_eq!(source.len(), len);
        assert_eq!(source.blocks.len(), len.div_ceil(BLOCK_BYTES));
        assert_eq!(source.hashes().shp_xxh128, Xxh128::from_bytes(&bytes));
        assert_eq!(source.hashes().shx_xxh128, Xxh128::from_bytes(&[1_u8; 3]));
        let scratch = &mut Vec::new();
        let start = SCAN_BUFFER_BYTES - 3;
        let read = source
            .read_verified(start, 2 * BLOCK_BYTES + 10, scratch)
            .unwrap();
        assert_eq!(read, &bytes[start..start + 2 * BLOCK_BYTES + 10]);
        let tail = source.read_verified(len - 5, 5, scratch).unwrap();
        assert_eq!(tail, &bytes[len - 5..]);
        assert!(matches!(
            source.read_verified(len - 5, 6, scratch),
            Err(ShapefileError::Malformed(_))
        ));
    }

    #[test]
    fn an_in_place_edit_after_capture_is_refused() {
        let dir = crate::SCRATCH.dir(module_path!(), "an_in_place_edit_after_capture_is_refused");
        let path = dir.join("edited.shp");
        write_test_polygon_shapefile(&path);
        let source = capture(&path);
        let mut shp = fs::read(&path).unwrap();
        // A valid polygon still: move the first point and its closing copy
        // inward. Same inode, same length, so only the digest can tell.
        let first_x = 108 + 48;
        let x = f64::from_le_bytes(shp[first_x..first_x + 8].try_into().unwrap());
        write_f64_le(&mut shp, first_x, x + 1.0);
        write_f64_le(&mut shp, first_x + 4 * 16, x + 1.0);
        fs::write(&path, &shp).unwrap();
        read_all(&path).expect("the edit is itself a valid polygon");
        fs::write(&path, &shp).unwrap();
        let err = read_source(&source).expect_err("edited bytes must not be parsed");
        assert!(matches!(err, ShapefileError::Changed(_)), "{err}");

        shp.truncate(120);
        fs::write(&path, &shp).unwrap();
        let err = read_source(&source).expect_err("truncated bytes must not be parsed");
        assert!(matches!(err, ShapefileError::Changed(_)), "{err}");
    }

    #[test]
    fn a_replaced_path_does_not_reach_the_captured_source() {
        let dir = crate::SCRATCH.dir(
            module_path!(),
            "a_replaced_path_does_not_reach_the_captured_source",
        );
        let path = dir.join("replaced.shp");
        write_test_polygon_shapefile(&path);
        let source = capture(&path);
        let expected = format!("{:?}", read_source(&source).unwrap());
        let other = dir.join("other.shp");
        write_test_polygon_with_hole_shapefile(&other);
        fs::rename(&other, &path).unwrap();
        assert_eq!(format!("{:?}", read_source(&source).unwrap()), expected);
    }

    #[test]
    fn aliases_are_told_by_both_files_not_by_path() {
        let dir = crate::SCRATCH.dir(module_path!(), "aliases_are_told_by_both_files_not_by_path");
        let path = dir.join("alias.shp");
        write_test_polygon_shapefile(&path);
        let link = dir.join("link.shp");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        std::os::unix::fs::symlink(path.with_extension("shx"), link.with_extension("shx")).unwrap();
        let open = |p: &Path| OpenedPair::open(&ShapefilePair::from_shp(p)).unwrap();
        assert!(open(&path).same_files(&open(&link)).unwrap());

        // Same .shp, different .shx: not an alias.
        fs::remove_file(link.with_extension("shx")).unwrap();
        fs::copy(path.with_extension("shx"), link.with_extension("shx")).unwrap();
        assert!(!open(&path).same_files(&open(&link)).unwrap());
    }
}
