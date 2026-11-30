-- Container-only test helper. Encode this synthetic fixture, never user data.
local function json(v)
  if type(v) == 'string' then return '"' .. v .. '"' end -- fixture strings need no escapes
  if type(v) ~= 'table' then return tostring(v) end
  local out = {}
  if #v > 0 then
    for _, x in ipairs(v) do out[#out + 1] = json(x) end
    return '[' .. table.concat(out, ',') .. ']'
  end
  local names = {}
  for k in pairs(v) do names[#names + 1] = k end
  table.sort(names)
  for _, k in ipairs(names) do out[#out + 1] = json(k) .. ':' .. json(v[k]) end
  return '{' .. table.concat(out, ',') .. '}'
end
local fixture = dofile('/src/examples/synthetic.lua')
local file = assert(io.open('/tmp/of-evidence-args.json', 'w'))
file:write('[' .. json(fixture) .. ']')
file:close()
