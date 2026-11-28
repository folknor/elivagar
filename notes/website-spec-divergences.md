# Shortbread spec divergences

Known cases where elivagar diverges from the Shortbread 1.0 spec text.

## Railway zoom levels

The spec says for `rail` and `narrow_gauge` in the streets layer:

> "ways with `service=*` on zoom level 10+, other ways on zoom level 8+"

This means mainline rail (no `service` tag) should appear at z8, and service
tracks (sidings, yards) at z10. Both elivagar and Planetiler invert this:

| Feature | Spec | elivagar | Planetiler |
|---|---|---|---|
| `railway=rail` (mainline) | z8 | z10 | z10 |
| `railway=rail` + `service=*` | z10 | z8 | z8 |
| `narrow_gauge` (mainline) | z8 | z10 | z10 |
| `narrow_gauge` + `service=*` | z10 | z10 | z8 |

Two independent implementations arriving at the same inversion suggests the spec
wording is ambiguous. The phrase "ways with `service=*` on zoom level 10+" can be
read as either "service ways appear starting at z10" (spec intent) or "at z10+,
the service-tagged ones are included" (the reading both implementations used).

**Decision: match Planetiler.** The Shortbread schema exists for interoperability
between tile producers. Being the only implementation that differs at these zooms
would be a compatibility regression, not a fix. If the spec is updated to clarify,
elivagar will follow the clarification.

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
