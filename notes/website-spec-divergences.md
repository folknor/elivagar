# Shortbread spec divergences

Known cases where elivagar diverges from the Shortbread 1.0 spec text.

## way_area measure

The spec calls water and boundary `way_area` "square meters (Mercator
Projection)". elivagar emits the true (spherical) area for both, the kind of
measure Planetiler's sample schema computes with `feature.area('m2')`.
Boundary labels give it in hectares, as the sample schema does.

## Where the vendored sample schema differs from the spec, the spec wins

- `addresses` and `pois` `housenumber` is a string; the sample spec's
  integer `123` is an unquoted YAML scalar.
- `water_lines` and `water_lines_labels` `tunnel`/`bridge` are ungated; the
  sample schema's z11 comes from an attribute anchor shared with `streets`.
- The sample examples list no line outputs for closed ways because
  Planetiler's validator feeds them as polygons; on OSM data a closed way
  without `area=yes` is a line too, in Planetiler and in elivagar.
- `rail` and `narrow_gauge` in `streets`: the spec puts ways with
  `service=*` at z10 and other ways at z8, as the Shortbread authors'
  Tilemaker profile does; the sample schema inverts the two. elivagar
  follows the spec, an empty `service` counting as none.
