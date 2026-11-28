//! Payload order and admission rules for a sort store.

use std::cmp::Ordering;

use crate::wire_format::{FeatureRecord, compare_features};

/// An invalid payload encountered during admission to the merge.
#[derive(Debug)]
pub struct RecordInvalid(pub String);

/// The payload order shared by spills, readers and the merge heap.
pub trait RecordOrder: Copy + Send + Sync + 'static {
    /// Distinct order tag stored as an offset from the ASCII byte `1`.
    const TAG: u8;
    /// An order-preserving prefix. Collisions are resolved by `cmp`.
    fn prefix(data: &[u8]) -> u64;
    /// Compares valid payloads in the store's total order.
    fn cmp(a: &[u8], b: &[u8]) -> Ordering;
    /// Checks payload structure before a persisted record reaches the merge.
    fn validate(data: &[u8]) -> Result<(), RecordInvalid>;
}

/// Lexicographic payload order for opaque records.
#[derive(Clone, Copy)]
pub struct ByteOrder;

impl RecordOrder for ByteOrder {
    const TAG: u8 = 0;

    fn prefix(data: &[u8]) -> u64 {
        let mut bytes = [0; 8];
        let len = data.len().min(bytes.len());
        bytes[..len].copy_from_slice(&data[..len]);
        u64::from_be_bytes(bytes)
    }

    fn cmp(a: &[u8], b: &[u8]) -> Ordering {
        a.cmp(b)
    }

    fn validate(_: &[u8]) -> Result<(), RecordInvalid> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FeatureOrder;

impl RecordOrder for FeatureOrder {
    const TAG: u8 = 1;

    fn prefix(data: &[u8]) -> u64 {
        u64::from_be_bytes(*data.first_chunk().expect("feature id"))
    }

    fn cmp(a: &[u8], b: &[u8]) -> Ordering {
        compare_features(a, b)
    }

    fn validate(data: &[u8]) -> Result<(), RecordInvalid> {
        FeatureRecord::read(data)
            .map(|_| ())
            .map_err(|err| RecordInvalid(err.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::tile_geom::{LineEnds, TileGeomBuf};
    use crate::wire_format::encode_feature;

    fn lines(id: u64, x: i32, parts: i32) -> Box<[u8]> {
        let mut geometry = TileGeomBuf::default();
        for y in 0..parts {
            geometry.push_line([(x, y), (x + 1, y)], LineEnds::default());
        }
        encode_feature(id, geometry.view(), &[0])
    }

    #[test]
    fn feature_order_preserves_le_id_order() {
        let a = lines(2562, 384, 1);
        let b = lines(12, 127, 1);
        assert!(FeatureOrder::prefix(&a) < FeatureOrder::prefix(&b));
        assert_eq!(FeatureOrder::cmp(&a, &b), Ordering::Less);
    }

    #[test]
    fn feature_order_ties_by_geometry() {
        assert_eq!(
            FeatureOrder::cmp(&lines(7, 127, 1), &lines(7, 384, 1)),
            Ordering::Less
        );
        assert_eq!(
            FeatureOrder::cmp(&lines(7, -1, 1), &lines(7, 0, 1)),
            Ordering::Less
        );
    }

    #[test]
    fn feature_order_part_count_is_numeric() {
        assert_eq!(
            FeatureOrder::cmp(&lines(7, 384, 1), &lines(7, 127, 256)),
            Ordering::Less
        );
    }

    #[test]
    fn malformed_record_fails_before_compare() {
        use super::super::*;
        use crate::shortbread::Layer;
        use crate::tiling::TileId;

        let good = lines(7, 127, 1);
        let corrupt = |edit: fn(&mut [u8])| {
            let mut bad = good.clone();
            edit(&mut bad);
            bad
        };
        let mut point = TileGeomBuf::default();
        point.point((0, 0));
        let mut bad_flags = encode_feature(7, point.view(), &[0]);
        bad_flags[17] |= 1;
        let dir = tempfile::Builder::new()
            .tempdir_in(".")
            .expect("fixture directory");
        for bad in [
            bad_flags,
            corrupt(|bytes| bytes[13] = 1),
            corrupt(|bytes| bytes[21..25].copy_from_slice(&i32::MAX.to_le_bytes())),
            corrupt(|bytes| *bytes.last_mut().expect("attribute count") = 1),
        ] {
            let path = chunk_path(dir.path(), 0, 0);
            let key = SortKey::new(TileId::at(0, 0, 0), Layer::Streets, 0);
            // Write without sorting so the corrupt record reaches admission.
            write_chunk_records_presorted(
                &[SortRecord { key, data: bad }],
                &path,
                ChunkCompression::None,
                FeatureOrder::TAG,
            )
            .expect("write corrupt fixture");
            let mut chunk = ChunkReader::open(&path, ChunkCompression::None, FeatureOrder::TAG)
                .expect("open valid header");
            let err = chunk
                .read_record_into::<FeatureOrder>(&mut Vec::new())
                .expect_err("reject malformed first record before any key tie");
            assert_eq!(err.kind(), ChunkStoreErrorKind::Corrupt);
        }

        let key = SortKey::new(TileId::at(0, 0, 0), Layer::Streets, 0);
        let chunk_file = chunk_path(dir.path(), 0, 0);
        let tied = [
            SortRecord { key, data: good },
            SortRecord {
                key,
                data: Box::from([7]),
            },
        ];
        write_chunk_records_presorted(
            &tied,
            &chunk_file,
            ChunkCompression::None,
            FeatureOrder::TAG,
        )
        .expect("write tied malformed fixture");
        let mut chunk = ChunkReader::open(&chunk_file, ChunkCompression::None, FeatureOrder::TAG)
            .expect("open tagged chunk");
        let mut payload = Vec::new();
        assert!(
            chunk
                .read_record_into::<FeatureOrder>(&mut payload)
                .expect("first record valid")
                .is_some()
        );
        let err = chunk
            .read_record_into::<FeatureOrder>(&mut payload)
            .expect_err("admission rejects the short equal-key record before comparing it");
        assert_eq!(err.kind(), ChunkStoreErrorKind::Corrupt);
    }
}
