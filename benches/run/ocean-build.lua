-- Build the world ocean artifact from the host tilegen block's split
-- shapefiles. The archive and temp directory live under the iteration.
-- As in devkit's ocean_build_args, compression and threads use CLI defaults.
-- Brokkr measures and samples the child from launch to reap. A world build
-- takes about five minutes, so the default is one iteration.

local tilegen = require("tilegen")

local function ocean_flags(params, keys)
    local data = config().host.data
    local args, seen = {}, {}
    local required = "[<host>.tilegen." .. keys.tilegen .. "].ocean needs one z0-z7 and one z8-z14 shapefile"
    for _, raw in ipairs(params.tilegen.ocean or {}) do
        local spec = tilegen.ocean_spec(keys.tilegen, raw, data)
        local band, path = spec:match("^(z[^:]+):(.+)$")
        if band then
            if (band ~= "z0-z7" and band ~= "z8-z14") or seen[band] or path:sub(-4) ~= ".shp" then
                fail(required)
            end
            seen[band] = true
            args[#args + 1] = "--ocean"
            args[#args + 1] = spec
        end
    end
    if not seen["z0-z7"] or not seen["z8-z14"] then fail(required) end
    return args
end

function validate(params, keys)
    ocean_flags(params, keys)
end

function bench(params, keys)
    binary_with({ measured = true, hotpath = "ocean-build" }, "ocean-build",
        "-o", output("ocean-tiles.pmtiles"), "--tmp-dir", scratch("ocean-build_tmp"),
        table.unpack(ocean_flags(params, keys))):ok()
end
