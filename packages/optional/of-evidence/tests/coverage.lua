-- Test-only instrumentation. Execute only in the isolated test container.
local files = {'lib/schema.lua', 'lib/evidence.lua', 'lib/topology.lua'}
local inventory, hits = {}, {}
for _, file in ipairs(files) do
  local pipe = assert(io.popen('luac5.4 -l -p ' .. file .. ' 2>&1', 'r'))
  local listing = pipe:read('*a')
  local ok = pipe:close()
  assert(ok, listing)
  local lines = {}
  for instruction in listing:gmatch('[^\r\n]+') do
    local line = instruction:match('^%s*%d+%s+%[(%d+)%]%s+[%u%d_]+')
    if line then lines[tonumber(line)] = true end
  end
  assert(next(lines), 'empty executable line inventory for ' .. file)
  inventory[file], hits[file] = lines, {}
end
local function hook(_, line)
  local info = debug.getinfo(2, 'S')
  local file = info.source:gsub('^@', ''):gsub('^%./', '')
  if hits[file] then hits[file][line] = true end
end
debug.sethook(hook, 'l')
local ok, err = pcall(function() require('tests.test').run() end)
debug.sethook()
assert(ok, err)
local total, covered, failed = 0, 0, false
for _, file in ipairs(files) do
  local n, hit, missing = 0, 0, {}
  for line in pairs(inventory[file]) do
    n = n + 1
    if hits[file][line] then hit = hit + 1 else missing[#missing + 1] = line end
  end
  table.sort(missing)
  total, covered = total + n, covered + hit
  local percent = 100 * hit / n
  print(string.format('COVERAGE %s %d/%d %.2f%%', file, hit, n, percent))
  if #missing > 0 then print('UNCOVERED ' .. file .. ' ' .. table.concat(missing, ',')) end
  if percent < 80 then failed = true end
end
print(string.format('COVERAGE overall %d/%d %.2f%%', covered, total, 100 * covered / total))
assert(not failed and covered / total >= 0.8, 'coverage below 80%')
