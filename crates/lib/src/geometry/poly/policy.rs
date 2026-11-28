use crate::geometry::polygon::{Area, Area2x, ExtentUnits};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Simplify {
    None,
    Dp { tol: ExtentUnits },
    Vw { area_2x: Area2x },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ZoomPolicy {
    pub simplify: Simplify,
    pub min_area: Area,
    /// Second DP pass at WINDOW_DP_TOL over pinned window runs.
    pub thin_window: bool,
    /// Hole-free convex rings above min area skip normalization.
    pub convex_fast_path: bool,
}

pub(crate) trait PolygonPolicy: Sync {
    fn at(&self, z: u8) -> ZoomPolicy;
}

#[cfg(test)]
impl PolygonPolicy for ZoomPolicy {
    fn at(&self, _z: u8) -> ZoomPolicy {
        *self
    }
}
