local function read(name)
  local f = assert(io.open('/tmp/of-evidence-' .. name .. '.json', 'r'))
  local text = f:read('*a'); f:close(); return text
end
require('tests.bench_assertions').outputs({validate = read('validate'), assess = read('assess'),
  topology = read('topology'), invalid = read('invalid')})
local lock = assert(io.open('/tmp/of-evidence-smoke/Benchfile.lock', 'r'))
local text = lock:read('*a'); lock:close()
require('tests.bench_assertions').lock(text)
print('PASS Bench smoke: init, local add, check, three exact command registrations, four direct calls, decoded synthetic outputs')
