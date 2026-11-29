-- tilegen: one `elivagar run` of a dataset's PBF variant under the host's
-- tilegen block, the workload the former typed `brokkr tilegen --bench`
-- measured before brokkr dropped its elivagar commands.
-- The block is bound as the `tilegen` param (host.tilegen.NAME), so the
-- whole contract is stored with the run, and expanded by lib/tilegen.lua
-- into exactly the flags the in-tree producer (crates/devkit, `brokkr run`)
-- passes, in its order. The bench's own paths differ, and only those: the
-- archive goes to an iteration output and --tmp-dir to an iteration
-- scratch directory, always given explicitly, so no run shares
-- data/tilegen_tmp with another elivagar process and nothing outlives the
-- iteration. The archive is never read: checking output is the corpus
-- gate's, `brokkr run elivagar-corpus -- check`.
--
-- The result is the elivagar child's wall (measured = true), launch to
-- reap, which is what typed --bench reported.
--
-- skip-to resumes from a checkpoint, as typed --skip-to did. A script bench
-- owns no state between iterations, so each iteration first makes that
-- checkpoint itself: an untimed setup run of the same argv without
-- --skip-to, stopped at the first marker after the checkpoint is on disk,
-- then the measured resumed run in the same tmp dir. That is worth its cost
-- because the resumed phases are otherwise unmeasurable in isolation:
-- typed --skip-to reused chunks whatever run last left them, from whichever
-- commit and block, with nothing in the recorded invocation saying which;
-- here the checkpoint is the same commit, block and input every time. The
-- setup costs wall-clock time per iteration (up to the end of the ocean
-- phase), never measurement. The stop points follow the pipeline's save
-- order: the PBF checkpoint is written after PHASE12_END and before
-- OCEAN_START, the chunk completion record after SORT_START.
--
-- stop ends the measured child at a phase marker. Under skip-to, markers of
-- skipped phases never fire and are refused at validate. Profiling marks
-- the measured child only; the setup child is not profiled. elivagar takes
-- the stop's SIGTERM on a signal thread that writes the hotpath report and
-- exits 143, so a stop under --hotpath or --alloc captures a report covering
-- the run up to the marker (crates/cli/src/signals.rs).
--
--   brokkr bench tilegen --dataset denmark --variant locations
--   brokkr bench tilegen --dataset denmark --skip-to assemble
--   brokkr bench --hotpath tilegen --dataset denmark
--   brokkr bench tilegen --dataset germany --stop PHASE12
--
-- The workload lives in benches/lib/tilegen_run.lua, shared with
-- tilegen-mlt, which differs only in building with the mlt feature.

local run = require("tilegen_run")

validate = run.validate
bench = run.bench
