//! Borrowed generation model and the shared archive command decoder.

pub(crate) mod commands;
mod model;
#[cfg(test)]
pub(crate) use model::ModelFeature;
pub(crate) use model::{LayerModel, ModelValue, compile_layer};

#[cfg(test)]
mod fixture;
#[cfg(test)]
pub(crate) use fixture::{FixtureFeature, FixtureLayer, Value};

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum GeomType {
    Point = 1,
    LineString = 2,
    Polygon = 3,
}
