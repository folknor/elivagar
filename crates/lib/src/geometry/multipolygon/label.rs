use crate::geometry::{self, projection::Point};
use crate::shortbread::PolygonPointStrategy;

use super::{Component, SCALE};

pub(crate) struct RelationPolygon {
    pub(crate) outer: Vec<Point>,
    pub(crate) holes: Vec<Vec<Point>>,
}

impl From<&Component> for RelationPolygon {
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

/// Place one label for an assembled relation, treating all polygon components
/// as one source geometry.
pub(crate) fn relation_label_point(
    polygons: &[RelationPolygon],
    strategy: PolygonPointStrategy,
) -> Option<Point> {
    match strategy {
        PolygonPointStrategy::Centroid => aggregate_centroid(polygons),
        PolygonPointStrategy::CentroidIfConvex => {
            // A single-shell relation is a Polygon in Planetiler too. Preserve
            // the convex shortcut for that case; multiple shells use a surface point.
            if let [RelationPolygon { outer, holes }] = polygons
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

fn aggregate_centroid(polygons: &[RelationPolygon]) -> Option<Point> {
    if let [polygon] = polygons {
        return geometry::surface::polygon_centroid(&polygon.outer, &polygon.holes);
    }
    let reference_x = polygons
        .iter()
        .filter_map(|RelationPolygon { outer, holes }| {
            let (area, centroid) = geometry::surface::polygon_area_centroid(outer, holes)?;
            Some((area, centroid.x))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, x)| x)?;
    let mut total_area = 0.0;
    let mut weighted_x = 0.0;
    let mut weighted_y = 0.0;

    for RelationPolygon { outer, holes } in polygons {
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
fn aggregate_point_on_surface(polygons: &[RelationPolygon]) -> Option<Point> {
    let mut by_area: Vec<(f64, &RelationPolygon)> = polygons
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
