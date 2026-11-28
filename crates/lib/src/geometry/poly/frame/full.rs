//! Direct tile-local synthesis for a fully covered buffered cell.

use crate::geometry::poly::space::{TILE_BUFFER_I32, TILE_EXTENT_I32};
use crate::geometry::poly::{IntEmitScratch, polygon::RingRole};
use crate::geometry::tile_geom::GeomView;

#[hotpath::measure]
pub(in crate::geometry::poly) fn emit_full_tile(
    tx: u32,
    ty: u32,
    scratch: &mut IntEmitScratch,
    sink: &mut dyn FnMut(u32, u32, GeomView<'_>),
) {
    let lo = -TILE_BUFFER_I32;
    let hi = TILE_EXTENT_I32 + TILE_BUFFER_I32;
    scratch.tile_geom.clear();
    scratch.tile_geom.push_ring(
        RingRole::Outer,
        &[(lo, lo), (hi, lo), (hi, hi), (lo, hi), (lo, lo)],
    );
    sink(tx, ty, scratch.tile_geom.view());
}
