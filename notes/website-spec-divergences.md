# Shortbread spec divergences

Known cases where elivagar diverges from the Shortbread 1.0 spec text.

## way_area measure

The spec calls water and boundary `way_area` "square meters (Mercator
Projection)". elivagar emits the true (spherical) area for both, the kind of
measure Planetiler's sample schema computes with `feature.area('m2')`.
Boundary labels give it in hectares, as the sample schema does.

## Where the vendored sample schema differs from the spec, the spec wins

- `water_polygons`: `waterway=riverbank`, and `natural=water` with
  `water=river`, are kind `river`; the sample emits the matched value
  (`riverbank`, `water`).
- `sites` includes `amenity=school`, and the sports centre kind is
  `sports_centre`; the sample omits school and keys on the misspelling
  `sports_center`.
- `buildings` carry `dummy=1`; the sample defines no attribute.
- `boundaries` `disputed` also comes from a `boundary=disputed` parent
  relation with `admin_level` unset or 2 to 4; the sample reads only the
  way's `disputed=yes`.
- `water_lines` and `water_lines_labels` `tunnel`/`bridge` are ungated; the
  sample schema's z11 comes from an attribute anchor shared with `streets`.
- The sample examples list no line outputs for closed ways because
  Planetiler's validator feeds them as polygons; on OSM data a closed way
  without `area=yes` is a line too, in Planetiler and in elivagar.
- `rail` and `narrow_gauge` in `streets`: the spec puts ways with
  `service=*` at z10 and other ways at z8, as the Shortbread authors'
  Tilemaker profile does; the sample schema inverts the two. elivagar
  follows the spec, an empty `service` counting as none.

## Where the spec is silent, both reference generators decide

Planetiler's Shortbread profile and shortbread-tilemaker agree on these, and
elivagar follows them.

- `boundaries` lines come only from member ways of `type=boundary`
  relations, on both the administrative and the disputed side; a way's own
  `boundary=administrative` and `admin_level` draw no line (the sample
  matches them, with a TODO to read relations). The way still contributes
  `maritime` and its own `disputed=yes`. Shortbread 1.1 states this rule.
- `water_polygons`: `landuse=reservoir` and `basin` win over every other
  row, `natural=water` included.

## Where the spec is silent and the references disagree, the text's rows stand

- `water_polygons` keeps tunnelled water areas (`tunnel=yes`,
  `building_passage`, `covered=yes`): the layer has no tunnel exclusion.
  Planetiler's Java Shortbread profile drops them; shortbread-tilemaker
  keeps them.
- A closed `waterway=canal` way without an `area` tag is both a
  `water_polygons` canal and a `water_lines` canal, by the general
  closed-way rule. Planetiler's Java profile makes it a line only,
  shortbread-tilemaker a polygon only. OSM tagging guidance favours the
  line reading; adopting it would be an owner decision to make tagging
  semantics the tie-breaker.
