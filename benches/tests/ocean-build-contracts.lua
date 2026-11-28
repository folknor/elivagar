-- Synthetic host and child. Check the invocation and measurement contract.
local DATA = project_root .. "/data"
local LOW = "z0-z7:simplified.shp"
local HIGH = "z8-z14:/absolute/full.shp"

local function invoke(ocean, args, calls)
    return run {
        bench = "ocean-build", program = "elivagar", params = args or {},
        host = { tilegen = {
            default = { ocean = ocean },
            other = { ocean = { "z0-z7:other.shp", HIGH } },
        } },
        calls = calls or { {} },
    }
end

local function check_call(r, low_path)
    assert(r.outcome == "completed", r.reason)
    assert(#r.calls == 1)
    local c = r.calls[1]
    local words = table.concat(c.argv, " ")
    assert(c.argv[1] == "ocean-build", words)
    assert(c.argv[2] == "-o" and c.origins[3] == "output", words)
    assert(c.argv[4] == "--tmp-dir" and c.origins[5] == "scratch", words)
    assert(#c.argv == 9, words)
    assert(c.argv[6] == "--ocean" and c.argv[7] == "z0-z7:" .. low_path, words)
    assert(c.argv[8] == "--ocean" and c.argv[9] == HIGH, words)
    assert(c.measured == true and c.hotpath == "ocean-build" and c.stop_at == nil, words)
    assert(r.verdict == nil, tostring(r.verdict))
end

test("ocean-build measures one child with split shapefiles and private paths", function()
    check_call(invoke({ LOW, "ocean-tiles.pmtiles", HIGH }), DATA .. "/simplified.shp")
end)

test("ocean-build selects a named block without an artifact entry", function()
    check_call(invoke({ LOW, HIGH }, { "--tilegen", "other" }), DATA .. "/other.shp")
end)

test("ocean-build refuses a missing split band before the build", function()
    local r = invoke({ HIGH, "ocean-tiles.pmtiles" }, nil, {})
    assert(r.stage == "validate" and r.outcome == "refused", r.outcome)
end)

test("ocean-build fails when the measured child fails", function()
    local r = invoke({ LOW, HIGH }, nil, { { exit = 1 } })
    assert(r.outcome == "failed", r.outcome)
end)
