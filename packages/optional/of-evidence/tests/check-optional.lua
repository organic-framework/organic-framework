-- Test-only assertion. Execute after init and before explicit package registration.
local lock = assert(io.open('/tmp/of-evidence-smoke/Benchfile.lock', 'r'))
local text = lock:read('*a'); lock:close()
local packages = assert(require('cjson').decode(text).packages, 'missing locked packages')
assert(packages['of-evidence'] == nil, 'init must not install optional of-evidence')
