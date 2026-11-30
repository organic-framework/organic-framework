-- Strict, bounded validation. Error paths contain schema names and indices only.
local M = {}
local MAX_INTEGER = 9007199254740991
local DEFAULTS = {rows = 2000, refs = 2000, source_depth = 64, entries = 100000}
local function integer(v)
  return type(v) == 'number' and v == v and v >= 0 and v <= MAX_INTEGER and v % 1 == 0
end
local function id(v)
  return type(v) == 'string' and #v <= 96 and v:match('^[A-Za-z0-9][A-Za-z0-9:_.-]*$') ~= nil
end
local function enum(words)
  local values = {}
  for word in words:gmatch('%S+') do values[word] = true end
  return function(v) return type(v) == 'string' and values[v] == true end
end
local function boolean(v) return type(v) == 'boolean' end
local fields = {
  window = {start_ts = integer, end_ts = integer, as_of = integer},
  contracts = {id = id, mode = enum('census sample targeted'), population_n = integer,
    observed_n = integer, complete = boolean,
    missing_reason = enum('ok no_access not_searched not_observed extraction_error budget_truncated')},
  sources = {id = id, contract_id = id, origin_family_id = id, parent_id = id},
  episodes = {id = id, start_ts = integer, end_ts = integer},
  observations = {id = id, source_id = id, episode_id = id, event_ts = integer,
    layer = enum('rule_declared action_observed outcome_verified'), basis = enum('declared imported measured inferred')},
  findings = {id = id, support_ids = 'refs', contradict_ids = 'refs', claim_scope = enum('episode population')},
  relationships = {id = id, from_id = id, to_id = id,
    kind = enum('blocks handoff cochange communicates'), observation_ids = 'refs'},
}
local optional = {population_n = true, parent_id = true, end_ts = true}
local collections = {'contracts', 'sources', 'episodes', 'observations', 'findings', 'relationships'}
local root_fields = {schema_version = true, window = true}
for _, name in ipairs(collections) do root_fields[name] = true end

-- Inspect untrusted graphs before any ordinary indexing or length operation.
local function safe_tree(root, budget)
  local active, entries = {}, 0
  local function visit(v, depth)
    local t = type(v)
    if t == 'number' then return v == v and v ~= math.huge and v ~= -math.huge end
    if t == 'string' then return #v <= 96 end
    if t == 'nil' or t == 'boolean' then return true end
    if t ~= 'table' or depth > 8 or getmetatable(v) ~= nil or active[v] then return false end
    active[v] = true
    for k, child in next, v do
      entries = entries + 1
      if entries > budget then return false, 'limit_exceeded' end
      local key_ok, key_code = visit(k, depth + 1)
      if not key_ok then return false, key_code end
      local child_ok, child_code = visit(child, depth + 1)
      if not child_ok then return false, child_code end
    end
    active[v] = nil
    return true
  end
  return visit(root, 0)
end
local function limits_for(opts)
  local limits = {}
  for k, v in pairs(DEFAULTS) do limits[k] = v end
  if opts == nil then return limits end
  if type(opts) ~= 'table' or not safe_tree(opts, 8) then return nil end
  for k, v in pairs(opts) do
    if not DEFAULTS[k] or not integer(v) or v < 1 or v > DEFAULTS[k] then return nil end
    limits[k] = v
  end
  return limits
end
function M.validate(envelope, opts)
  local errors = {}
  local function err(code, path) errors[#errors + 1] = {code = code, path = path} end
  local function result()
    table.sort(errors, function(a, b)
      if a.path == b.path then return a.code < b.code end
      return a.path < b.path
    end)
    return {ok = #errors == 0, errors = errors}
  end
  local limits = limits_for(opts)
  if not limits then err('invalid_limits', '$'); return result() end
  if type(envelope) ~= 'table' then err('invalid_envelope', '$'); return result() end
  local safe, code = safe_tree(envelope, limits.entries)
  if not safe then err(code or 'unsafe_input', '$'); return result() end
  local function array(v, path, limit)
    if type(v) ~= 'table' then err('invalid_array', path); return false end
    local n, max = 0, 0
    for k in pairs(v) do
      if not integer(k) or k < 1 then err('invalid_array', path); return false end
      n, max = n + 1, math.max(max, k)
    end
    if n ~= max then err('sparse_array', path); return false end
    if n > limit then err('limit_exceeded', path); return false end
    return true
  end
  local function refs(v, path)
    if not array(v, path, limits.refs) then return end
    for i, ref in ipairs(v) do
      if not id(ref) then err('invalid_id', path .. '[' .. i .. ']') end
    end
  end
  local function record(v, spec, path, is_window)
    if type(v) ~= 'table' then err('invalid_record', path); return end
    for k in pairs(v) do if not spec[k] then err('unknown_field', path .. '.$unknown') end end
    for k, check in pairs(spec) do
      local p = path .. '.' .. k
      if v[k] == nil and optional[k] and not is_window then
        -- Optional fields are absent, never replaced with an inferred value.
      elseif check == 'refs' then refs(v[k], p)
      elseif not check(v[k]) then err('invalid_field', p) end
    end
  end
  for k in pairs(envelope) do if not root_fields[k] then err('unknown_field', '$.$unknown') end end
  if envelope.schema_version ~= 'of-evidence/1' then err('schema_version', '$.schema_version') end
  record(envelope.window, fields.window, '$.window', true)
  for _, name in ipairs(collections) do
    if array(envelope[name], '$.' .. name, limits.rows) then
      for i, row in ipairs(envelope[name]) do record(row, fields[name], '$.' .. name .. '[' .. i .. ']') end
    end
  end
  if #errors > 0 then return result() end
  local w = envelope.window
  if w.start_ts >= w.end_ts or w.end_ts > w.as_of then err('window_order', '$.window') end
  for i, c in ipairs(envelope.contracts) do
    local p = '$.contracts[' .. i .. ']'
    if c.population_n ~= nil and c.observed_n > c.population_n then err('coverage_count', p) end
    if c.complete and c.missing_reason ~= 'ok' then err('missing_incomplete', p) end
    if c.mode == 'census' and c.complete and (c.population_n == nil or c.observed_n ~= c.population_n) then
      err('incomplete_census', p)
    end
  end
  local indexes = {}
  for _, name in ipairs(collections) do
    local index = {}
    indexes[name] = index
    for i, row in ipairs(envelope[name]) do
      if index[row.id] then err('duplicate_id', '$.' .. name .. '[' .. i .. '].id') end
      index[row.id] = row
    end
  end
  local function reference(index, value, path)
    if not index[value] then err('dangling_ref', path); return nil end
    return index[value]
  end
  for i, s in ipairs(envelope.sources) do
    local p = '$.sources[' .. i .. ']'
    reference(indexes.contracts, s.contract_id, p .. '.contract_id')
    if s.parent_id then reference(indexes.sources, s.parent_id, p .. '.parent_id') end
    local seen, current, depth, mismatch = {}, s, 0, false
    while current do
      if seen[current.id] then err('source_cycle', p); break end
      seen[current.id], depth = true, depth + 1
      if depth > limits.source_depth then err('source_depth', p); break end
      if current.origin_family_id ~= s.origin_family_id and not mismatch then
        err('family_mismatch', p)
        mismatch = true
      end
      current = current.parent_id and indexes.sources[current.parent_id] or nil
    end
  end
  for i, e in ipairs(envelope.episodes) do
    if e.start_ts > w.as_of or (e.end_ts and (e.end_ts < e.start_ts or e.end_ts > w.as_of)) then
      err('episode_bounds', '$.episodes[' .. i .. ']')
    end
  end
  for i, o in ipairs(envelope.observations) do
    local p = '$.observations[' .. i .. ']'
    reference(indexes.sources, o.source_id, p .. '.source_id')
    local e = reference(indexes.episodes, o.episode_id, p .. '.episode_id')
    if o.event_ts < w.start_ts or o.event_ts >= w.end_ts then err('outside_window', p .. '.event_ts') end
    if e and (o.event_ts < e.start_ts or o.event_ts > (e.end_ts or w.as_of)) then
      err('outside_episode', p .. '.event_ts')
    end
  end
  local function observation_refs(refs_value, path)
    local seen = {}
    for i, ref in ipairs(refs_value) do
      local p = path .. '[' .. i .. ']'
      reference(indexes.observations, ref, p)
      if seen[ref] then err('duplicate_ref', p) end
      seen[ref] = true
    end
    return seen
  end
  for i, f in ipairs(envelope.findings) do
    local p = '$.findings[' .. i .. ']'
    local support = observation_refs(f.support_ids, p .. '.support_ids')
    observation_refs(f.contradict_ids, p .. '.contradict_ids')
    for j, ref in ipairs(f.contradict_ids) do
      if support[ref] then err('overlapping_ref', p .. '.contradict_ids[' .. j .. ']') end
    end
  end
  for i, r in ipairs(envelope.relationships) do
    local p = '$.relationships[' .. i .. ']'
    if r.from_id == r.to_id then err('self_edge', p) end
    if #r.observation_ids == 0 then err('empty_evidence', p .. '.observation_ids') end
    observation_refs(r.observation_ids, p .. '.observation_ids')
  end
  return result()
end
return M
