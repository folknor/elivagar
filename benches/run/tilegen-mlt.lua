-- tilegen-mlt: the tilegen bench's workload (benches/run/tilegen.lua is
-- its manual) on a binary built with the `mlt` feature, so a tilegen block
-- with tile_format = "mlt" can run. The plain tilegen bench builds without
-- the feature, and elivagar refuses MLT output there. MLT refuses the ocean
-- artifact, so the block must name shapefiles only.
--
--   brokkr bench tilegen-mlt --dataset denmark --variant locations --tilegen mlt
--   brokkr bench tilegen-mlt --tilegen mlt --skip-to assemble

local run = require("tilegen_run")

validate = run.validate
bench = run.bench
