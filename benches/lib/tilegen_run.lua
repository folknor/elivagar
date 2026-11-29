-- The `elivagar run` workload shared by the tilegen and tilegen-mlt
-- benches: validate and bench for one run of a dataset's PBF variant under
-- a host tilegen block. benches/run/tilegen.lua is its manual.

local stops = require("stop")
local tilegen = require("tilegen")

local M = {}

-- Where each resume's setup run is stopped: the first marker emitted after
-- everything that resume reads is saved.
local SETUP_STOP = { ocean = "OCEAN_START", sort = "SORT_END", assemble = "SORT_END" }

-- Markers a resumed run never emits: elivagar marks only the phase it
-- resumes at and the phases after it, both START and END of each.
local SKIPPED = {
    ocean = { PHASE12_START = true, PHASE12_END = true },
    sort = {
        PHASE12_START = true, PHASE12_END = true,
        OCEAN_START = true, OCEAN_END = true,
    },
    assemble = {
        PHASE12_START = true, PHASE12_END = true,
        OCEAN_START = true, OCEAN_END = true,
        SORT_START = true, SORT_END = true,
    },
}

local function flags(params, keys)
    return tilegen.flags(keys.tilegen, params.tilegen, params.variant, config().host.data)
end

function M.validate(params, keys)
    local marker = stops.resolve(params.stop)
    local skip = params["skip-to"]
    if marker and skip and SKIPPED[skip][marker] then
        fail("--stop " .. params.stop .. " resolves to " .. marker
            .. ", which a --skip-to " .. skip .. " run never emits")
    end
    flags(params, keys)
end

function M.bench(params, keys)
    local configured = flags(params, keys)
    local input = params.variant.file
    local out = output("tiles.pmtiles")
    local tmp = scratch("tilegen_tmp")
    local skip = params["skip-to"]

    local function argv(resume, archive)
        local a = { "run", input, "-o", archive, "--tmp-dir", tmp }
        if resume then
            a[#a + 1] = "--skip-to"
            a[#a + 1] = resume
        end
        for _, f in ipairs(configured) do a[#a + 1] = f end
        return a
    end

    if skip then
        binary_with({ stop_at = SETUP_STOP[skip] }, table.unpack(argv(nil, output("setup.pmtiles")))):ok()
    end

    local r = binary_with({
        measured = true,
        hotpath = "tilegen",
        stop_at = stops.resolve(params.stop),
    }, table.unpack(argv(skip, out))):ok()

    if params.verbose == "yes" then
        print(r.stdout)
        print(r.stderr)
    end
    if r.stopped_at then
        record.stopped_at = r.stopped_at
        return "stopped"
    end
end

return M
