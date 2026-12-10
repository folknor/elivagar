use std::path::Path;

use pbfhogg::block_builder::{BlockBuilder, HeaderBuilder, MemberData};
use pbfhogg::writer::{Compression as PbfCompression, PbfWriter};

use crate::{TilegenConfig, mvt, resources::Resources};

pub(crate) use crate::mvt::decode::polygon_rings;
pub(crate) use crate::mvt::{encode_linestring, encode_polygon, view_words};

pub(crate) fn test_resources(config: &TilegenConfig) -> Resources {
    Resources::resolve(config).expect("test config resolves")
}

/// Decode one sort record with the same reader used by the layer builder.
pub(crate) fn decode_to_layer(data: &[u8]) -> mvt::FixtureLayer {
    let mut layer = mvt::FixtureLayer::new("test");
    crate::wire_format::add_feature_to_layer(&mut layer, data).expect("record decodes");
    layer
}

/// Write a synthetic PBF, with one data frame per block builder.
pub(crate) fn write_synthetic_pbf(
    path: &Path,
    compression: PbfCompression,
    header: HeaderBuilder<'_>,
    blocks: impl IntoIterator<Item = BlockBuilder>,
) {
    std::fs::write(path, synthetic_pbf(compression, header, blocks)).expect("write synthetic PBF");
}

/// As `write_synthetic_pbf`, but no data blob carries pbfhogg's index or
/// tag metadata, as in a PBF from a third-party writer.
pub(crate) fn write_unindexed_synthetic_pbf(
    path: &Path,
    header: HeaderBuilder<'_>,
    blocks: impl IntoIterator<Item = BlockBuilder>,
) {
    std::fs::write(
        path,
        synthetic_pbf_with(PbfCompression::None, header, blocks, false),
    )
    .expect("write synthetic PBF");
}

fn synthetic_pbf(
    compression: PbfCompression,
    header: HeaderBuilder<'_>,
    blocks: impl IntoIterator<Item = BlockBuilder>,
) -> Vec<u8> {
    synthetic_pbf_with(compression, header, blocks, true)
}

fn synthetic_pbf_with(
    compression: PbfCompression,
    header: HeaderBuilder<'_>,
    blocks: impl IntoIterator<Item = BlockBuilder>,
    indexed: bool,
) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut writer = PbfWriter::new(&mut bytes, compression);
    writer
        .write_header(&header.build().expect("build PBF header"))
        .expect("write PBF header");
    for mut block in blocks {
        let block = block
            .take()
            .expect("build PBF block")
            .expect("nonempty block");
        if indexed {
            writer.write_primitive_block(block)
        } else {
            writer.write_primitive_block_no_indexdata(block)
        }
        .expect("write PBF block");
    }
    writer.flush().expect("flush PBF");
    drop(writer);
    bytes
}

/// Deterministic xorshift64 stream for seeded property suites. Use a nonzero seed.
pub(crate) fn next_random(state: &mut u64) -> u64 {
    let mut value = *state;
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    *state = value;
    value
}

/// Write a way-only PBF to `path` (caller-owned, one distinct path per call)
/// and decode its single block.
pub(crate) fn way_block_for_members(path: &Path, ids: &[i64]) -> pbfhogg::PrimitiveBlock {
    let header = HeaderBuilder::new().optional_feature("LocationsOnWays");
    let mut builder = BlockBuilder::new();
    for &id in ids {
        builder.add_way_with_locations(
            id,
            [],
            &[id * 10, id * 10 + 1],
            &[(590_000_000, 100_000_000), (590_000_100, 100_000_100)],
            None,
        );
    }
    write_synthetic_pbf(path, PbfCompression::None, header, [builder]);
    pbfhogg::ElementReader::from_path(path)
        .expect("open pbf")
        .into_blocks_pipelined()
        .expect("start pipeline")
        .next()
        .expect("way block result")
        .expect("decode way block")
}

/// Write three ways and a multipolygon that refers to the third way.
/// The optional payload is inserted verbatim so the caller can exercise bad
/// membership fields as well as valid fields.
pub(crate) fn write_injected_members_pbf(path: &Path, payload: Option<&[u8]>) {
    let header = HeaderBuilder::new()
        .optional_feature("LocationsOnWays")
        .optional_feature("pbfhogg.WayMembers-v1");
    // Three tagless ways (positions 0..=2). Ways 0 and 1 are short open ways;
    // way 2 is a small closed square (single-tile at the test zoom) so it can
    // stand as the outer ring of the multipolygon below. Its id (3) sits at
    // bitmap position 2 - the positional check the end-to-end test relies on.
    let mut builder = BlockBuilder::new();
    builder.add_way_with_locations(
        1,
        [],
        &[10, 11],
        &[(590_000_000, 100_000_000), (590_000_100, 100_000_100)],
        None,
    );
    builder.add_way_with_locations(
        2,
        [],
        &[20, 21],
        &[(590_000_000, 100_000_000), (590_000_100, 100_000_100)],
        None,
    );
    builder.add_way_with_locations(
        3,
        [],
        &[30, 31, 32, 33, 30],
        &[
            (590_000_000, 100_000_000),
            (590_000_000, 100_001_000),
            (590_001_000, 100_001_000),
            (590_001_000, 100_000_000),
            (590_000_000, 100_000_000),
        ],
        None,
    );
    // One shortbread-matching multipolygon (landuse=forest) whose only member
    // is way position 2 (id 3). Resolving it back through the way_index proves
    // the injected bit was consumed at the right position: an off-by-one marks
    // a different way, way 3 misses the index, and missing_relation_way_refs
    // fires.
    let mut rel_builder = BlockBuilder::new();
    rel_builder.add_relation(
        100,
        [("type", "multipolygon"), ("landuse", "forest")],
        &[MemberData {
            id: pbfhogg::MemberId::Way(3),
            role: "outer",
        }],
        None,
    );
    let mut pbf = synthetic_pbf(PbfCompression::None, header, [builder, rel_builder]);
    if let Some(payload) = payload {
        splice_way_members(&mut pbf, payload);
    }
    std::fs::write(path, pbf).expect("write injected PBF");
}

/// Write a motorway with three collinear vertices and optional shared-node pins.
/// Membership is injected with a zero bit, as the way has no relation.
pub(crate) fn write_injected_way_pins_pbf(path: &Path, pin_bitmap: Option<&[u8]>) {
    let header = HeaderBuilder::new()
        .optional_feature("LocationsOnWays")
        .optional_feature("pbfhogg.WayMembers-v1")
        .optional_feature("pbfhogg.SharedNodePins-v1");
    // The middle vertex lies on the endpoint chord. Simplification drops it
    // unless ref position 1 is pinned. The 0.01 degree longitude span stays
    // inside a single tile across the mid zooms this test reads.
    let mut builder = BlockBuilder::new();
    builder.add_way_with_locations(
        1,
        [("highway", "motorway")],
        &[10, 11, 12],
        &[
            (590_000_000, 100_000_000),
            (590_000_000, 100_050_000),
            (590_000_000, 100_100_000),
        ],
        None,
    );

    let mut pbf = synthetic_pbf(PbfCompression::None, header, [builder]);
    splice_way_members(&mut pbf, &way_members_payload(1, &[0x00]));
    if let Some(bitmap) = pin_bitmap {
        splice_way_pins(&mut pbf, 0, bitmap);
    }
    std::fs::write(path, pbf).expect("write PBF with optional pins");
}

/// How `write_reshaped_way_block_pbf` reshapes the way block.
#[derive(Clone, Copy)]
#[allow(clippy::enum_variant_names)]
pub(crate) enum WayBlockShape {
    /// Append a second group holding only an empty changeset, so pbfhogg
    /// labels the block `Mixed` though it holds ways alone.
    ChangesetGroup,
    /// Append the relation block's group, so the block is labelled `Mixed`
    /// and holds ways and a relation.
    RelationGroup,
    /// Append the relation into the way group itself, so the block is still
    /// labelled `Ways` and hides a relation.
    RelationInWayGroup,
    /// Put an empty dense-node message at the front of the way group, so the
    /// group's first field labels the block as nodes though it holds ways
    /// alone.
    EmptyDenseBeforeWays,
}

/// A raw sorted PBF - node block, way block, relation block - whose way
/// block is reshaped by `shape`. The relation is untagged with an empty
/// role, so it reads only stringtable index 0 and stays valid when moved
/// into the way block's stringtable.
pub(crate) fn write_reshaped_way_block_pbf(path: &Path, shape: WayBlockShape) {
    let mut nodes = BlockBuilder::new();
    nodes.add_node(1, 550_000_000, 100_000_000, [], None);
    nodes.add_node(2, 550_000_100, 100_000_100, [], None);
    let mut ways = BlockBuilder::new();
    ways.add_way(10, [("highway", "residential")], &[1, 2], None);
    let mut rels = BlockBuilder::new();
    rels.add_relation(
        100,
        [],
        &[MemberData {
            id: pbfhogg::MemberId::Way(10),
            role: "",
        }],
        None,
    );
    let mut pbf = synthetic_pbf(
        PbfCompression::None,
        HeaderBuilder::new(),
        [nodes, ways, rels],
    );
    let way_pb = primitive_block_bytes(&pbf, 2);
    let rel_pb = primitive_block_bytes(&pbf, 3);
    let (_, rel_grp_start, rel_grp_end) = find_ld_field(&rel_pb, 2, 0);
    let rel_group = &rel_pb[rel_grp_start..rel_grp_end];
    let new_pb = match shape {
        WayBlockShape::ChangesetGroup => {
            let mut pb = way_pb.clone();
            pb.extend_from_slice(&ld_entry(0x12, &ld_entry(0x2A, &[])));
            pb
        }
        WayBlockShape::RelationGroup => {
            let mut pb = way_pb.clone();
            pb.extend_from_slice(&ld_entry(0x12, rel_group));
            pb
        }
        WayBlockShape::RelationInWayGroup => {
            let (grp_entry, grp_start, grp_end) = find_ld_field(&way_pb, 2, 0);
            let mut group = way_pb[grp_start..grp_end].to_vec();
            group.extend_from_slice(rel_group);
            let mut pb = way_pb[..grp_entry].to_vec();
            pb.extend_from_slice(&ld_entry(0x12, &group));
            pb.extend_from_slice(&way_pb[grp_end..]);
            pb
        }
        WayBlockShape::EmptyDenseBeforeWays => {
            let (grp_entry, grp_start, grp_end) = find_ld_field(&way_pb, 2, 0);
            // PrimitiveGroup field 2 is `dense`; an empty message has no ids.
            let mut group = ld_entry(0x12, &[]);
            group.extend_from_slice(&way_pb[grp_start..grp_end]);
            let mut pb = way_pb[..grp_entry].to_vec();
            pb.extend_from_slice(&ld_entry(0x12, &group));
            pb.extend_from_slice(&way_pb[grp_end..]);
            pb
        }
    };
    replace_primitive_block(&mut pbf, 2, &new_pb);
    std::fs::write(path, pbf).expect("write reshaped PBF");
}

#[allow(clippy::cast_possible_truncation)]
fn append_varint(bytes: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        bytes.push((value as u8) | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}

fn read_varint(bytes: &[u8], cursor: &mut usize) -> usize {
    let mut value = 0usize;
    let mut shift = 0usize;
    loop {
        let byte = *bytes.get(*cursor).expect("truncated protobuf varint");
        *cursor += 1;
        value |= usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

fn blob_data_size(header: &[u8]) -> usize {
    let mut cursor = 0usize;
    while cursor < header.len() {
        let tag = read_varint(header, &mut cursor);
        let field = tag >> 3;
        match tag & 7 {
            0 => {
                let value = read_varint(header, &mut cursor);
                if field == 3 {
                    return value;
                }
            }
            2 => {
                let len = read_varint(header, &mut cursor);
                cursor += len;
            }
            5 => cursor += 4,
            1 => cursor += 8,
            wire => panic!("unexpected BlobHeader wire type {wire}"),
        }
    }
    panic!("BlobHeader missing datasize field")
}

/// Append BlobHeader field 5 to the first OSMData frame. PBF frame headers are
/// length-prefixed, and the injected payload is version, varint way count, bitmap.
fn splice_way_members(pbf: &mut Vec<u8>, payload: &[u8]) {
    let (len_pos, header_start, header_end, _) = frame_bounds(pbf, 1);
    let field = ld_entry(0x2a, payload);
    let new_len =
        u32::try_from(header_end - header_start + field.len()).expect("BlobHeader length fits u32");
    pbf.splice(header_end..header_end, field);
    pbf[len_pos..header_start].copy_from_slice(&new_len.to_be_bytes());
}

/// Locate the `occurrence`-th (0-based) length-delimited field `field` in a raw
/// protobuf message. Returns byte offsets relative to `msg`: entry start (the
/// tag), value start, value end. Panics if not found.
fn find_ld_field(msg: &[u8], field: usize, occurrence: usize) -> (usize, usize, usize) {
    let mut cursor = 0usize;
    let mut seen = 0usize;
    while cursor < msg.len() {
        let entry_start = cursor;
        let tag = read_varint(msg, &mut cursor);
        let f = tag >> 3;
        match tag & 7 {
            0 => {
                let _ = read_varint(msg, &mut cursor);
            }
            1 => cursor += 8,
            5 => cursor += 4,
            2 => {
                let len = read_varint(msg, &mut cursor);
                let value_start = cursor;
                let value_end = value_start + len;
                if f == field {
                    if seen == occurrence {
                        return (entry_start, value_start, value_end);
                    }
                    seen += 1;
                }
                cursor = value_end;
            }
            wire => panic!("unexpected protobuf wire type {wire}"),
        }
    }
    panic!("length-delimited field {field} occurrence {occurrence} not found");
}

/// Re-emit a BlobHeader with its datasize (field 3) set to `new_datasize`,
/// preserving every other field verbatim.
fn rebuild_blobheader_datasize(header: &[u8], new_datasize: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while cursor < header.len() {
        let entry_start = cursor;
        let tag = read_varint(header, &mut cursor);
        let field = tag >> 3;
        match tag & 7 {
            0 => {
                let _ = read_varint(header, &mut cursor);
                if field == 3 {
                    append_varint(&mut out, tag);
                    append_varint(&mut out, new_datasize);
                } else {
                    out.extend_from_slice(&header[entry_start..cursor]);
                }
            }
            2 => {
                let len = read_varint(header, &mut cursor);
                cursor += len;
                out.extend_from_slice(&header[entry_start..cursor]);
            }
            1 => {
                cursor += 8;
                out.extend_from_slice(&header[entry_start..cursor]);
            }
            5 => {
                cursor += 4;
                out.extend_from_slice(&header[entry_start..cursor]);
            }
            wire => panic!("unexpected BlobHeader wire type {wire}"),
        }
    }
    out
}

/// Append a Way field-20 shared-node pin bitmap to the `way_ordinal`-th way of
/// the first OSMData frame, rebuilding every enclosing length prefix. Mirrors
/// `splice_way_members` but reaches into the blob body: the fixture is written
/// with `PbfCompression::None`, so the frame's blob is a bare `Blob.raw`
/// (field 1) wrapping the `PrimitiveBlock`. Walks
/// Blob.raw -> PrimitiveBlock.primitivegroup (field 2) ->
/// PrimitiveGroup.ways (field 3, by ordinal), appends field 20 (tag 0xA2 0x01),
/// and re-encodes the group, primitive block, blob, BlobHeader datasize, and the
/// 4-byte frame header-length prefix. Bottom-up rebuild so varint growth in any
/// length prefix cannot corrupt downstream offsets.
fn splice_way_pins(pbf: &mut Vec<u8>, way_ordinal: usize, pin_bitmap: &[u8]) {
    let pb = primitive_block_bytes(pbf, 1);
    let (grp_entry, grp_start, grp_end) = find_ld_field(&pb, 2, 0);
    let grp = &pb[grp_start..grp_end];
    let (way_entry, way_start, way_end) = find_ld_field(grp, 3, way_ordinal);

    // Field 20 (shared_node_pins), wire type 2.
    let mut new_way = grp[way_start..way_end].to_vec();
    append_varint(&mut new_way, (20 << 3) | 2);
    append_varint(&mut new_way, pin_bitmap.len());
    new_way.extend_from_slice(pin_bitmap);

    let mut new_grp = grp[..way_entry].to_vec();
    new_grp.extend_from_slice(&ld_entry(0x1A, &new_way));
    new_grp.extend_from_slice(&grp[way_end..]);

    let mut new_pb = pb[..grp_entry].to_vec();
    new_pb.extend_from_slice(&ld_entry(0x12, &new_grp));
    new_pb.extend_from_slice(&pb[grp_end..]);
    replace_primitive_block(pbf, 1, &new_pb);
}

pub(crate) fn way_members_payload(count: u32, bitmap: &[u8]) -> Vec<u8> {
    let mut payload = vec![1];
    append_varint(
        &mut payload,
        usize::try_from(count).expect("way count fits usize"),
    );
    payload.extend_from_slice(bitmap);
    payload
}

/// Byte range of the `index`-th frame (0 is the header frame): the start of
/// its 4-byte header-length prefix, the BlobHeader range, and the blob end.
fn frame_bounds(pbf: &[u8], index: usize) -> (usize, usize, usize, usize) {
    let mut pos = 0usize;
    for frame in 0.. {
        let hdr_len = u32::from_be_bytes(pbf[pos..pos + 4].try_into().expect("header length"));
        let hdr_start = pos + 4;
        let hdr_end = hdr_start + usize::try_from(hdr_len).expect("header length fits usize");
        let blob_end = hdr_end + blob_data_size(&pbf[hdr_start..hdr_end]);
        if frame == index {
            return (pos, hdr_start, hdr_end, blob_end);
        }
        pos = blob_end;
    }
    unreachable!("frame loop is unbounded")
}

/// The `PrimitiveBlock` bytes of an uncompressed data frame.
fn primitive_block_bytes(pbf: &[u8], index: usize) -> Vec<u8> {
    let (_, _, hdr_end, blob_end) = frame_bounds(pbf, index);
    let blob = &pbf[hdr_end..blob_end];
    let (_, start, end) = find_ld_field(blob, 1, 0);
    blob[start..end].to_vec()
}

/// Replace the `PrimitiveBlock` of an uncompressed data frame, rebuilding
/// the blob, the BlobHeader datasize and the frame's header-length prefix.
fn replace_primitive_block(pbf: &mut Vec<u8>, index: usize, new_pb: &[u8]) {
    let (hdr_len_pos, hdr_start, hdr_end, blob_end) = frame_bounds(pbf, index);
    let header = pbf[hdr_start..hdr_end].to_vec();
    let blob = pbf[hdr_end..blob_end].to_vec();
    let (raw_entry, _, raw_val_end) = find_ld_field(&blob, 1, 0);
    let mut new_blob = blob[..raw_entry].to_vec();
    new_blob.push(0x0A);
    append_varint(&mut new_blob, new_pb.len());
    new_blob.extend_from_slice(new_pb);
    new_blob.extend_from_slice(&blob[raw_val_end..]);
    let new_header = rebuild_blobheader_datasize(&header, new_blob.len());
    let mut frame = u32::try_from(new_header.len())
        .expect("header length fits u32")
        .to_be_bytes()
        .to_vec();
    frame.extend_from_slice(&new_header);
    frame.extend_from_slice(&new_blob);
    pbf.splice(hdr_len_pos..blob_end, frame);
}

fn ld_entry(field_tag: u8, value: &[u8]) -> Vec<u8> {
    let mut entry = vec![field_tag];
    append_varint(&mut entry, value.len());
    entry.extend_from_slice(value);
    entry
}

#[test]
fn growing_a_primitive_block_preserves_the_next_frame() {
    let mut first = BlockBuilder::new();
    first.add_node(1, 0, 0, [], None);
    let mut second = BlockBuilder::new();
    second.add_node(2, 0, 0, [], None);
    let mut pbf = synthetic_pbf(PbfCompression::None, HeaderBuilder::new(), [first, second]);
    let (_, _, _, first_end) = frame_bounds(&pbf, 1);
    let next_frame = pbf[first_end..].to_vec();
    let replacement = [0; 256];

    replace_primitive_block(&mut pbf, 1, &replacement);

    assert_eq!(primitive_block_bytes(&pbf, 1).as_slice(), &replacement);
    let (_, _, _, updated_end) = frame_bounds(&pbf, 1);
    assert!(updated_end > first_end);
    assert_eq!(&pbf[updated_end..], next_frame.as_slice());
}

#[allow(clippy::cast_possible_truncation)]
pub(crate) fn merc_as_e7(p: &crate::geometry::projection::Point) -> crate::node_index::LatLonE7 {
    let (lon, lat) = crate::geometry::projection::unproject(p);
    crate::node_index::LatLonE7::new((lat * 1e7).round() as i32, (lon * 1e7).round() as i32)
}

/// Adapt existing archive command fixtures to the typed producer interface.
pub(crate) fn typed_geometry(
    kind: mvt::GeomType,
    words: &[u32],
) -> crate::geometry::tile_geom::TileGeomBuf {
    use crate::geometry::poly::polygon::RingRole;
    use crate::geometry::tile_geom::{LineEnds, TileGeomBuf};
    use crate::tile_model::commands::GeometryError;
    use crate::tile_model::commands::{self, Command, CommandKind, CommandSink, Point, Words};

    #[derive(Default)]
    struct Paths(Vec<Vec<(i32, i32)>>);

    impl CommandSink for Paths {
        fn command(&mut self, command: Command) -> Result<(), GeometryError> {
            if command.kind == CommandKind::MoveTo {
                self.0.push(Vec::new());
            }
            Ok(())
        }

        fn point(&mut self, point: Point) -> Result<(), GeometryError> {
            self.0
                .last_mut()
                .expect("fixture path")
                .push(point.xy_i32()?);
            Ok(())
        }
    }

    let mut paths = Paths::default();
    commands::decode(Words::slice(words), None, &mut paths).expect("valid fixture commands");
    let mut geom = TileGeomBuf::default();
    for mut points in paths.0 {
        match kind {
            mvt::GeomType::Point => geom.point(points[0]),
            mvt::GeomType::LineString => {
                let on_bound = |(x, y)| matches!(x, -128 | 4224) || matches!(y, -128 | 4224);
                geom.push_line(
                    points.iter().copied(),
                    LineEnds {
                        start_on_bound: on_bound(points[0]),
                        end_on_bound: on_bound(points[points.len() - 1]),
                    },
                );
            }
            mvt::GeomType::Polygon => {
                let role =
                    if crate::geometry::polygon::signed_area_2x(points.iter().copied()).get() < 0 {
                        RingRole::Hole
                    } else {
                        RingRole::Outer
                    };
                points.push(points[0]);
                geom.push_ring(role, &points);
            }
        }
    }
    geom
}
