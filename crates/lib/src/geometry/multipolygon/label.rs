use crate::geometry::{self, OSM_GRID, projection::Point};
use crate::shortbread::PolygonPointStrategy;

use super::{Component, SCALE};

/// One polygon of a label source, on the base grid. Relation components are
/// dequantized from it; way rings are snapped onto it
/// (`LabelPolygon::snapped`). Placing labels on the base grid rather than on
/// the f64 source makes the label a function of the grid geometry: the
/// surface scan keeps the first of several equally long scanline intervals,
/// so on the f64 source a last-bit change in projection could hand the win
/// to another scanline and move a label by a sixth of the polygon's height
/// while every emitted vertex stayed put.
pub(crate) struct LabelPolygon {
    pub(crate) outer: Vec<Point>,
    pub(crate) holes: Vec<Vec<Point>>,
}

impl LabelPolygon {
    /// Snap a lifted source polygon to the base grid in f64, with the grid's
    /// own rounding. Unlike quantizing, snapping never refuses a coordinate
    /// outside the overlay interval, so a wide lifted ring whose wrapped label
    /// fits keeps its label.
    pub(crate) fn snapped(outer: &[Point], holes: &[Vec<Point>]) -> Self {
        let snap = |ring: &[Point]| ring.iter().map(|&p| OSM_GRID.snap_point(p)).collect();
        Self {
            outer: snap(outer),
            holes: holes.iter().map(|hole| snap(hole)).collect(),
        }
    }
}

impl From<&Component> for LabelPolygon {
    fn from(component: &Component) -> Self {
        let dequantize = |ring: &crate::geometry::poly::Contour| {
            ring.iter()
                .map(|p| Point::new(f64::from(p.x) / SCALE, f64::from(p.y) / SCALE))
                .collect()
        };
        Self {
            outer: dequantize(component.polygon.outer()),
            holes: component.polygon.holes().iter().map(dequantize).collect(),
        }
    }
}

/// Place one label for a closed way or an assembled relation, treating all
/// polygon components as one source geometry.
pub(crate) fn label_point(
    polygons: &[LabelPolygon],
    strategy: PolygonPointStrategy,
) -> Option<Point> {
    match strategy {
        PolygonPointStrategy::Centroid => aggregate_centroid(polygons),
        PolygonPointStrategy::CentroidIfConvex => {
            // A single-shell relation is a Polygon in Planetiler too. Preserve
            // the convex shortcut for that case; multiple shells use a surface point.
            if let [LabelPolygon { outer, holes }] = polygons
                && holes.is_empty()
                && geometry::surface::is_convex(outer)
            {
                geometry::surface::polygon_centroid(outer, holes)
            } else {
                aggregate_point_on_surface(polygons)
            }
        }
        PolygonPointStrategy::PointOnSurface => aggregate_point_on_surface(polygons),
    }
}

fn aggregate_centroid(polygons: &[LabelPolygon]) -> Option<Point> {
    if let [polygon] = polygons {
        return geometry::surface::polygon_centroid(&polygon.outer, &polygon.holes);
    }
    let reference_x = polygons
        .iter()
        .filter_map(|LabelPolygon { outer, holes }| {
            let (area, centroid) = geometry::surface::polygon_area_centroid(outer, holes)?;
            Some((area, centroid.x))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, x)| x)?;
    let mut total_area = 0.0;
    let mut weighted_x = 0.0;
    let mut weighted_y = 0.0;

    for LabelPolygon { outer, holes } in polygons {
        let Some((area, centroid)) = geometry::surface::polygon_area_centroid(outer, holes) else {
            continue;
        };
        // Components crossing the antimeridian can occupy adjacent world
        // copies. Align each one to the largest component before averaging.
        let x = centroid.x + (reference_x - centroid.x).round();
        total_area += area;
        weighted_x += x * area;
        weighted_y += centroid.y * area;
    }

    if !total_area.is_finite()
        || total_area <= 0.0
        || !weighted_x.is_finite()
        || !weighted_y.is_finite()
    {
        return None;
    }
    let point = Point::new(weighted_x / total_area, weighted_y / total_area);
    (point.x.is_finite() && point.y.is_finite()).then_some(point)
}

/// The surface point of the largest component that has one, the earliest in
/// component order among equal areas. Areas are finite and positive
/// (`polygon_area_centroid` refuses anything else), so a stable descending
/// sort visits components in exactly that preference order and the first
/// surface point found is the answer; smaller components are never scanned.
///
/// A single polygon is scanned directly: ranking has nothing to choose, and a
/// self-crossing way ring with zero net area (a symmetric bow tie) still has
/// scanline intervals to label.
fn aggregate_point_on_surface(polygons: &[LabelPolygon]) -> Option<Point> {
    if let [polygon] = polygons {
        return geometry::surface::point_on_surface_with_holes(&polygon.outer, &polygon.holes);
    }
    let mut by_area: Vec<(f64, &LabelPolygon)> = polygons
        .iter()
        .filter_map(|polygon| Some((planar_area(&polygon.outer, &polygon.holes)?, polygon)))
        .collect();
    by_area.sort_by(|a, b| b.0.total_cmp(&a.0));
    by_area.into_iter().find_map(|(_, polygon)| {
        geometry::surface::point_on_surface_with_holes(&polygon.outer, &polygon.holes)
    })
}

fn planar_area(outer: &[Point], inners: &[Vec<Point>]) -> Option<f64> {
    geometry::surface::polygon_area_centroid(outer, inners).map(|(area, _)| area)
}
