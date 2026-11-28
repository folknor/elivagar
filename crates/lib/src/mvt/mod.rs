//! Mapbox Vector Tile protobuf encoding from the shared tile model, with
//! extent 4096. [`message`] owns protobuf message reading.
//!
//! Polygon encoding preserves the delta cursor across `ClosePath` as
//! required by MVT spec section 4.3.3.3. See [`decode`] for the matching
//! command decoder and the need for a consumer-path check.
//!
//! The world-ocean artifact caches these encoded tiles. Changes to durable
//! ocean tile bytes require bumping `OCEAN_POLICY_VERSION` in `ocean/policy.rs`
//! so artifact interiors and computed boundary tiles use the same encoding.

pub(crate) mod message;
mod typed;
pub(crate) use crate::tile_model::commands as decode;
#[cfg(test)]
pub(crate) use crate::tile_model::{
    GeomType,
    commands::{command, zigzag},
};
pub(crate) use typed::{EncodeScratch, encode_tile_into};

#[cfg(test)]
pub(crate) use crate::tile_model::{FixtureFeature, FixtureLayer, Value};
#[cfg(test)]
pub(crate) use typed::{model_words, view_words};
#[cfg(test)]
mod legacy_fixture;
#[cfg(test)]
pub(crate) use legacy_fixture::{encode_linestring, encode_point, encode_polygon, encode_tile};
#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod tests;
