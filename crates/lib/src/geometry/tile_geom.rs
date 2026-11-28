//! Typed tile-local geometry and its consumer limits.

/// The most rings one classified polygon may carry. MapLibre's
/// `classifyRings` clamps `EARCUT_MAX_RINGS = 500` for each outer ring and
/// its following opposite-wound holes. It silently drops all but the 500
/// largest rings of any polygon over the cap. The earcut oracle only sees
/// the retained rings.
///
/// Each outer ring in a multi-geometry feature starts a polygon with its
/// own budget. The geometry pyramid enforces the cap at emission by
/// bisecting the clip rectangle of a normalized shape over the limit.
///
/// `scripts/validate/ring-cap-census.mjs` uses the same `classifyRings`
/// grouping and gates at zero polygons over this limit.
pub(crate) const MAX_FEATURE_RINGS: usize = 500;

use super::poly::polygon::RingRole;
use super::polygon::{self, signed_area_2x};

pub(crate) type TilePoint = (i32, i32);

const COORD_MAX: i32 = (1 << 30) - 1;
const COORD_MIN: i32 = -COORD_MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub(crate) enum GeomKind {
    Point = 1,
    Line = 2,
    Polygon = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GeomError {
    PartFlags,
    PartLength,
    Coordinate,
    PointCount,
    PartCount,
    ConsecutiveDuplicate,
    ClosedRing,
    HoleWithoutOuter,
    RingCap,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LineEnds {
    pub start_on_bound: bool,
    pub end_on_bound: bool,
}

/// The low two bits hold kind-specific flags. The upper bits hold vertex count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Part(u32);

impl Part {
    pub(crate) const MAX_VERTICES: u32 = (1 << 30) - 1;

    fn new(len: usize, flags: u32) -> Self {
        let len = u32::try_from(len).expect("part vertex count fits u32");
        assert!(len <= Self::MAX_VERTICES);
        Self((len << 2) | flags)
    }

    pub(crate) fn ring(role: RingRole, len: usize) -> Self {
        Self::new(len, u32::from(role == RingRole::Hole))
    }

    pub(crate) fn line(len: usize, ends: LineEnds) -> Self {
        Self::new(
            len,
            u32::from(ends.start_on_bound) | (u32::from(ends.end_on_bound) << 1),
        )
    }

    pub(crate) const fn point() -> Self {
        Self(4)
    }

    pub(crate) fn len(self) -> usize {
        (self.0 >> 2) as usize
    }

    pub(crate) fn role(self) -> RingRole {
        if self.0 & 1 == 0 {
            RingRole::Outer
        } else {
            RingRole::Hole
        }
    }

    pub(crate) fn ends(self) -> LineEnds {
        LineEnds {
            start_on_bound: self.0 & 1 != 0,
            end_on_bound: self.0 & 2 != 0,
        }
    }

    pub(crate) fn raw(self) -> u32 {
        self.0
    }

    pub(crate) fn from_raw(kind: GeomKind, raw: u32) -> Result<Self, GeomError> {
        let part = Self(raw);
        let flags = match kind {
            GeomKind::Point => 0,
            GeomKind::Line => 3,
            GeomKind::Polygon => 1,
        };
        if raw & 3 & !flags != 0 {
            return Err(GeomError::PartFlags);
        }
        let valid = match kind {
            GeomKind::Point => part.len() == 1,
            GeomKind::Line => part.len() >= 2,
            GeomKind::Polygon => part.len() >= 3,
        };
        if !valid {
            return Err(GeomError::PartLength);
        }
        Ok(part)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PointsView<'a>(&'a [[u8; 8]]);

impl PointsView<'_> {
    fn decode(bytes: [u8; 8]) -> TilePoint {
        let (x, y) = bytes.split_at(4);
        (
            i32::from_le_bytes(x.try_into().expect("four x bytes")),
            i32::from_le_bytes(y.try_into().expect("four y bytes")),
        )
    }

    pub(crate) fn get(self, i: usize) -> TilePoint {
        Self::decode(self.0[i])
    }

    pub(crate) fn iter(self) -> impl ExactSizeIterator<Item = TilePoint> + DoubleEndedIterator {
        self.0.iter().copied().map(Self::decode)
    }

    pub(crate) fn len(self) -> usize {
        self.0.len()
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GeomView<'a> {
    kind: GeomKind,
    parts: &'a [[u8; 4]],
    points: &'a [[u8; 8]],
}

impl<'a> GeomView<'a> {
    pub(crate) fn parse(
        kind: GeomKind,
        parts: &'a [[u8; 4]],
        points: &'a [[u8; 8]],
    ) -> Result<Self, GeomError> {
        Self::parse_inner(kind, parts, points, false)
    }

    /// `parse` for storage whose points already passed `parse`: part
    /// structure is rechecked, the per-point coordinate and duplicate scan
    /// is skipped.
    pub(crate) fn parse_admitted(
        kind: GeomKind,
        parts: &'a [[u8; 4]],
        points: &'a [[u8; 8]],
    ) -> Result<Self, GeomError> {
        Self::parse_inner(kind, parts, points, true)
    }

    fn parse_inner(
        kind: GeomKind,
        parts: &'a [[u8; 4]],
        points: &'a [[u8; 8]],
        admitted: bool,
    ) -> Result<Self, GeomError> {
        if parts.is_empty()
            || u32::try_from(parts.len()).is_err()
            || (kind == GeomKind::Point && parts.len() != 1)
        {
            return Err(GeomError::PartCount);
        }
        if u32::try_from(points.len()).is_err() {
            return Err(GeomError::PointCount);
        }

        let mut remaining = points;
        let mut rings = 0;
        for &raw in parts {
            let part = Part::from_raw(kind, u32::from_le_bytes(raw))?;
            if kind == GeomKind::Polygon {
                if part.role() == RingRole::Outer {
                    rings = 1;
                } else if rings == 0 {
                    return Err(GeomError::HoleWithoutOuter);
                } else {
                    rings += 1;
                    if rings > MAX_FEATURE_RINGS {
                        return Err(GeomError::RingCap);
                    }
                }
            }
            let (vertices, tail) = remaining
                .split_at_checked(part.len())
                .ok_or(GeomError::PointCount)?;
            remaining = tail;
            if !admitted {
                let mut previous = None;
                for point in PointsView(vertices).iter() {
                    if !coordinate_in_range(point) {
                        return Err(GeomError::Coordinate);
                    }
                    if previous == Some(point) {
                        return Err(GeomError::ConsecutiveDuplicate);
                    }
                    previous = Some(point);
                }
            }
            if kind == GeomKind::Polygon && vertices.first() == vertices.last() {
                return Err(GeomError::ClosedRing);
            }
        }
        if !remaining.is_empty() {
            return Err(GeomError::PointCount);
        }
        Ok(Self {
            kind,
            parts,
            points,
        })
    }

    pub(crate) fn kind(self) -> GeomKind {
        self.kind
    }

    pub(crate) fn raw_parts(self) -> &'a [[u8; 4]] {
        self.parts
    }

    pub(crate) fn raw_points(self) -> &'a [[u8; 8]] {
        self.points
    }

    pub(crate) fn parts(self) -> impl Iterator<Item = (Part, PointsView<'a>)> {
        let mut points = self.points;
        self.parts.iter().map(move |&word| {
            let part = Part(u32::from_le_bytes(word));
            let (vertices, remaining) = points.split_at(part.len());
            points = remaining;
            (part, PointsView(vertices))
        })
    }

    #[cfg(feature = "mlt")]
    pub(crate) fn components(self) -> impl Iterator<Item = PolygonComponent<'a>> {
        assert_eq!(self.kind, GeomKind::Polygon);
        let mut parts = self.parts;
        let mut points = self.points;
        std::iter::from_fn(move || {
            let &outer = parts.first()?;
            let outer_len = Part(u32::from_le_bytes(outer)).len();
            let mut len = outer_len;
            let mut count = 1;
            for &word in &parts[1..] {
                let part = Part(u32::from_le_bytes(word));
                if part.role() == RingRole::Outer {
                    break;
                }
                count += 1;
                len += part.len();
            }
            let (component_parts, rest_parts) = parts.split_at(count);
            let (component_points, rest_points) = points.split_at(len);
            parts = rest_parts;
            points = rest_points;
            let (outer, holes) = component_points.split_at(outer_len);
            Some(PolygonComponent {
                outer: PointsView(outer),
                holes: GeomView {
                    kind: GeomKind::Polygon,
                    parts: &component_parts[1..],
                    points: holes,
                },
            })
        })
    }

    #[cfg(any(test, feature = "mlt"))]
    pub(crate) fn first_point(self) -> TilePoint {
        PointsView(self.points).get(0)
    }

    pub(crate) fn last_point(self) -> TilePoint {
        PointsView(self.points).get(self.points.len() - 1)
    }
}

#[cfg(feature = "mlt")]
pub(crate) struct PolygonComponent<'a> {
    pub outer: PointsView<'a>,
    holes: GeomView<'a>,
}

#[cfg(feature = "mlt")]
impl<'a> PolygonComponent<'a> {
    pub(crate) fn holes(&self) -> impl Iterator<Item = PointsView<'a>> {
        self.holes.parts().map(|(_, points)| points)
    }
}

fn coordinate_in_range((x, y): TilePoint) -> bool {
    (COORD_MIN..=COORD_MAX).contains(&x) && (COORD_MIN..=COORD_MAX).contains(&y)
}

#[derive(Default)]
pub(crate) struct TileGeomBuf {
    kind: Option<GeomKind>,
    parts: Vec<[u8; 4]>,
    points: Vec<[u8; 8]>,
    component_rings: usize,
}

impl TileGeomBuf {
    pub(crate) fn clear(&mut self) {
        self.kind = None;
        self.parts.clear();
        self.points.clear();
        self.component_rings = 0;
    }

    pub(crate) fn point(&mut self, point: TilePoint) {
        self.clear();
        self.push_point(point);
        self.push_part(GeomKind::Point, Part::point());
    }

    /// Consecutive-duplicate removal as the legacy line encoder did it.
    /// Returns false and leaves the buffer unchanged when fewer than 2
    /// distinct points remain.
    pub(crate) fn push_line(
        &mut self,
        pts: impl IntoIterator<Item = TilePoint>,
        ends: LineEnds,
    ) -> bool {
        let start = self.points.len();
        self.append_distinct(pts);
        let len = self.points.len() - start;
        if len < 2 {
            self.points.truncate(start);
            return false;
        }
        self.push_part(GeomKind::Line, Part::line(len, ends));
        true
    }

    /// `pts` is closed (first == last). Applies the legacy ring encoder's
    /// cleanup: ignore under 4 points, orient by role, drop the closing
    /// slot, drop each point equal to its predecessor, discard when fewer
    /// than 3 points remain. Discarding an outer discards the holes that
    /// follow it until the next outer, so a hole cannot migrate.
    ///
    /// One deliberate departure besides the dead outer: a trailing point
    /// equal to the first (a doubled closure such as `a b c a a`) is
    /// dropped, because the stored grammar forbids a closed ring. The
    /// legacy encoder emitted it as a zero-length final LineTo. Producer
    /// rings carry no consecutive duplicates, so no producer reaches it.
    pub(crate) fn push_ring(&mut self, role: RingRole, pts: &[TilePoint]) -> bool {
        if role == RingRole::Outer {
            self.component_rings = 0;
        } else if self.component_rings == 0 {
            return false;
        }
        if pts.len() < 4 {
            return false;
        }
        debug_assert_eq!(pts.first(), pts.last());
        let reverse =
            polygon::should_reverse(signed_area_2x(pts.iter().copied()), role.orientation());
        let start = self.points.len();
        if reverse {
            self.append_distinct(pts[1..].iter().rev().copied());
        } else {
            self.append_distinct(pts[..pts.len() - 1].iter().copied());
        }
        if self.points.len() > start + 1 && self.points[start] == self.points[self.points.len() - 1]
        {
            self.points.pop();
        }
        let len = self.points.len() - start;
        if len < 3 {
            self.points.truncate(start);
            return false;
        }
        debug_assert!(!polygon::should_reverse(
            signed_area_2x(PointsView(&self.points[start..]).iter()),
            role.orientation(),
        ));
        self.component_rings += 1;
        assert!(self.component_rings <= MAX_FEATURE_RINGS);
        self.push_part(GeomKind::Polygon, Part::ring(role, len));
        true
    }

    pub(crate) fn view(&self) -> GeomView<'_> {
        GeomView {
            kind: self.kind.expect("geometry has at least one part"),
            parts: &self.parts,
            points: &self.points,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    fn push_part(&mut self, kind: GeomKind, part: Part) {
        assert_eq!(*self.kind.get_or_insert(kind), kind);
        assert!(u32::try_from(self.parts.len() + 1).is_ok());
        assert!(u32::try_from(self.points.len()).is_ok());
        self.parts.push(part.raw().to_le_bytes());
    }

    fn append_distinct(&mut self, pts: impl IntoIterator<Item = TilePoint>) {
        let mut previous = None;
        for point in pts {
            if previous != Some(point) {
                self.push_point(point);
                previous = Some(point);
            }
        }
    }

    fn push_point(&mut self, point: TilePoint) {
        debug_assert!(coordinate_in_range(point));
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&point.0.to_le_bytes());
        bytes[4..].copy_from_slice(&point.1.to_le_bytes());
        self.points.push(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_outer_discards_its_holes() {
        let mut buf = TileGeomBuf::default();
        let outer = [(0, 0), (8, 0), (8, 8), (0, 0)];
        let hole = [(4, 1), (4, 2), (6, 1), (4, 1)];
        assert!(buf.push_ring(RingRole::Outer, &outer));
        assert!(!buf.push_ring(RingRole::Outer, &[(0, 0); 4]));
        assert!(!buf.push_ring(RingRole::Hole, &hole));
        assert!(buf.push_ring(RingRole::Outer, &outer));
        assert!(buf.push_ring(RingRole::Hole, &hole));
        let roles: Vec<_> = buf.view().parts().map(|(part, _)| part.role()).collect();
        assert_eq!(roles, [RingRole::Outer, RingRole::Outer, RingRole::Hole]);
    }

    #[test]
    fn doubled_closure_is_stored_unclosed() {
        // The one departure from the legacy encoder besides the dead outer,
        // which emitted `a b c a` with a zero-length final LineTo.
        let mut buf = TileGeomBuf::default();
        assert!(buf.push_ring(RingRole::Outer, &[(0, 0), (8, 0), (8, 8), (0, 0), (0, 0)]));
        let view = buf.view();
        assert_eq!(
            view.parts().map(|(part, _)| part.len()).collect::<Vec<_>>(),
            [3]
        );
        assert!(GeomView::parse(GeomKind::Polygon, view.raw_parts(), view.raw_points()).is_ok());
    }

    #[test]
    fn zero_area_ring_is_kept() {
        let mut buf = TileGeomBuf::default();
        assert!(buf.push_ring(RingRole::Outer, &[(0, 0), (1, 0), (2, 0), (0, 0)]));
        assert_eq!(
            crate::test_support::view_words(buf.view()),
            [9, 0, 0, 18, 2, 0, 2, 0, 15]
        );
    }

    #[test]
    fn coordinate_bound_is_enforced() {
        let part = [Part::point().raw().to_le_bytes()];
        for (x, expected) in [
            (COORD_MAX, Ok(())),
            (COORD_MAX + 1, Err(GeomError::Coordinate)),
            (COORD_MIN, Ok(())),
            (COORD_MIN - 1, Err(GeomError::Coordinate)),
        ] {
            let mut bytes = [0; 8];
            bytes[..4].copy_from_slice(&x.to_le_bytes());
            assert_eq!(
                GeomView::parse(GeomKind::Point, &part, &[bytes]).map(|_| ()),
                expected
            );
        }
    }

    #[test]
    fn reserved_part_bits_rejected() {
        let points = [[0; 8]; 3];
        assert_eq!(
            GeomView::parse(GeomKind::Polygon, &[14_u32.to_le_bytes()], &points)
                .expect_err("invalid descriptor"),
            GeomError::PartFlags
        );
        assert_eq!(
            GeomView::parse(GeomKind::Point, &[5_u32.to_le_bytes()], &points[..1])
                .expect_err("invalid descriptor"),
            GeomError::PartFlags
        );
    }

    #[test]
    fn structural_grammar_rejects_each_violation() {
        let point = |(x, y): TilePoint| {
            let mut bytes = [0; 8];
            bytes[..4].copy_from_slice(&x.to_le_bytes());
            bytes[4..].copy_from_slice(&y.to_le_bytes());
            bytes
        };
        let points = |pts: &[TilePoint]| pts.iter().copied().map(point).collect::<Vec<_>>();
        let word = |part: Part| part.raw().to_le_bytes();
        let triangle = points(&[(0, 0), (8, 0), (0, 8)]);
        assert!(
            GeomView::parse(
                GeomKind::Polygon,
                &[word(Part::ring(RingRole::Outer, 3))],
                &triangle
            )
            .is_ok()
        );
        let cases = [
            (GeomKind::Line, vec![], points(&[]), GeomError::PartCount),
            (
                GeomKind::Point,
                vec![word(Part::point()), word(Part::point())],
                points(&[(0, 0), (1, 1)]),
                GeomError::PartCount,
            ),
            (
                GeomKind::Line,
                vec![word(Part::line(1, LineEnds::default()))],
                points(&[(0, 0)]),
                GeomError::PartLength,
            ),
            (
                GeomKind::Line,
                vec![word(Part::line(2, LineEnds::default()))],
                points(&[(0, 0), (0, 0)]),
                GeomError::ConsecutiveDuplicate,
            ),
            (
                GeomKind::Line,
                vec![word(Part::line(2, LineEnds::default()))],
                points(&[(0, 0), (1, 0), (2, 0)]),
                GeomError::PointCount,
            ),
            (
                GeomKind::Polygon,
                vec![word(Part::ring(RingRole::Hole, 3))],
                triangle.clone(),
                GeomError::HoleWithoutOuter,
            ),
            (
                GeomKind::Polygon,
                vec![word(Part::ring(RingRole::Outer, 3))],
                points(&[(0, 0), (8, 0), (0, 0)]),
                GeomError::ClosedRing,
            ),
        ];
        for (kind, parts, pts, expected) in cases {
            assert_eq!(
                GeomView::parse(kind, &parts, &pts).map(|_| ()),
                Err(expected)
            );
        }

        let mut parts = vec![word(Part::ring(RingRole::Outer, 3))];
        parts.extend(std::iter::repeat_n(
            word(Part::ring(RingRole::Hole, 3)),
            MAX_FEATURE_RINGS,
        ));
        let pts: Vec<_> = triangle
            .iter()
            .copied()
            .cycle()
            .take(3 * parts.len())
            .collect();
        assert_eq!(
            GeomView::parse(
                GeomKind::Polygon,
                &parts[..MAX_FEATURE_RINGS],
                &pts[..3 * MAX_FEATURE_RINGS]
            )
            .map(|_| ()),
            Ok(())
        );
        assert_eq!(
            GeomView::parse(GeomKind::Polygon, &parts, &pts).map(|_| ()),
            Err(GeomError::RingCap)
        );
    }

    #[test]
    fn line_normalization_matches_encoder() {
        for line in [
            &[(1, 9), (1, 9), (5, 3), (5, 3), (1, 9)][..],
            &[(1, 9), (1, 9)],
            &[],
        ] {
            let mut buf = TileGeomBuf::default();
            let actual = if buf.push_line(line.iter().copied(), LineEnds::default()) {
                crate::test_support::view_words(buf.view())
            } else {
                Vec::new()
            };
            let mut expected = Vec::new();
            crate::test_support::encode_linestring(&mut expected, line);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn full_tile_square_words_are_unchanged() {
        let mut buf = TileGeomBuf::default();
        assert!(buf.push_ring(
            RingRole::Outer,
            &[
                (-128, -128),
                (4224, -128),
                (4224, 4224),
                (-128, 4224),
                (-128, -128)
            ]
        ));
        assert_eq!(
            crate::test_support::view_words(buf.view()),
            [9, 255, 255, 26, 8704, 0, 0, 8704, 8703, 0, 15]
        );
    }

    #[test]
    fn ring_normalization_matches_encoder() {
        let mut seed = 91;
        let mut buf = TileGeomBuf::default();
        for _ in 0..512 {
            let mut rings = Vec::new();
            for (index, role) in [RingRole::Outer, RingRole::Hole, RingRole::Outer]
                .into_iter()
                .enumerate()
            {
                let z = i32::try_from(crate::test_support::next_random(&mut seed) % 100)
                    .expect("small coordinate");
                let triangle = if index == 2 && z % 2 == 0 {
                    [(z, 0), (z + 1, 0), (z + 2, 0)]
                } else if role == RingRole::Hole {
                    [(z + 1, 1), (z + 1, 2), (z + 2, 1)]
                } else {
                    [(z, 0), (z + 40, 0), (z, 40)]
                };
                let mut ring = Vec::new();
                for point in triangle {
                    let count = 1 + crate::test_support::next_random(&mut seed) % 4;
                    ring.extend(std::iter::repeat_n(
                        point,
                        usize::try_from(count).expect("small duplicate count"),
                    ));
                }
                ring.push(triangle[0]);
                assert!(buf.push_ring(role, &ring));
                rings.push(ring);
            }
            let mut expected = Vec::new();
            crate::test_support::encode_polygon(
                &mut expected,
                &rings.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            );
            assert_eq!(crate::test_support::view_words(buf.view()), expected);
            buf.clear();
        }
    }
}
