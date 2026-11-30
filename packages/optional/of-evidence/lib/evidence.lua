local schema = require('lib.schema')
local M = {}
local function index(rows)
  local out = {}
  for _, row in ipairs(rows) do out[row.id] = row end
  return out
end
local function sorted_ids(values)
  local out = {}
  for _, value in ipairs(values) do out[#out + 1] = value end
  table.sort(out)
  return out
end
local function keys(values)
  local out = {}
  for key in pairs(values) do out[#out + 1] = key end
  table.sort(out)
  return out
end
local function sort_rows(rows)
  table.sort(rows, function(a, b) return a.id < b.id end)
  return rows
end
local function population_applicable(c)
  return c.mode == 'census' and c.complete and c.missing_reason == 'ok'
    and c.population_n ~= nil and c.population_n > 0 and c.observed_n == c.population_n
end
local function counts()
  return {declared = 0, imported = 0, measured = 0, inferred = 0},
    {rule_declared = 0, action_observed = 0, outcome_verified = 0}
end
function M.assess(envelope)
  local valid = schema.validate(envelope)
  if not valid.ok then return valid end
  local observations, sources, contracts = index(envelope.observations), index(envelope.sources), index(envelope.contracts)
  local findings = {}
  for _, f in ipairs(envelope.findings) do
    local support_families, contradict_families, reasons = {}, {}, {}
    local basis, layer = counts()
    local eligible, empty_population = true, false
    for _, ref in ipairs(f.support_ids) do
      local o = observations[ref]
      local s = sources[o.source_id]
      local c = contracts[s.contract_id]
      support_families[s.origin_family_id] = true
      basis[o.basis], layer[o.layer] = basis[o.basis] + 1, layer[o.layer] + 1
      if o.basis ~= 'measured' then reasons[o.basis .. '_claim'] = true end
      if o.layer == 'rule_declared' then reasons.rule_declared_support = true end
      if c.population_n == 0 then empty_population = true end
      if not population_applicable(c) or o.basis ~= 'measured' or o.layer == 'rule_declared' then eligible = false end
    end
    for _, ref in ipairs(f.contradict_ids) do
      contradict_families[sources[observations[ref].source_id].origin_family_id] = true
    end
    local support_n, contradict_n = #keys(support_families), #keys(contradict_families)
    local status = 'supported'
    if #f.contradict_ids > 0 then
      status, reasons.contradicted = 'contested', true
    elseif support_n < 2 then
      status, reasons.fewer_than_two_families = 'insufficient_data', true
    elseif empty_population then
      status, reasons.empty_population = 'insufficient_data', true
    elseif f.claim_scope == 'population' and not eligible then
      status, reasons.population_requirements_not_met = 'insufficient_data', true
    end
    findings[#findings + 1] = {id = f.id, status = status,
      support_family_count = support_n, contradict_family_count = contradict_n,
      support_ids = sorted_ids(f.support_ids), contradict_ids = sorted_ids(f.contradict_ids),
      basis_counts = basis, layer_counts = layer, reason_codes = keys(reasons)}
  end
  local episodes, coverage = {}, {}
  for _, e in ipairs(envelope.episodes) do
    local summary = {id = e.id, right_censored = e.end_ts == nil}
    if e.end_ts == nil then summary.duration_lower_bound_seconds = envelope.window.as_of - e.start_ts
    else summary.duration_seconds = e.end_ts - e.start_ts end
    episodes[#episodes + 1] = summary
  end
  for _, c in ipairs(envelope.contracts) do
    local reasons = {}
    if c.population_n == nil then reasons.population_unknown = true end
    if c.population_n == 0 then reasons.empty_population = true end
    if c.mode ~= 'census' then reasons.not_census = true end
    if not c.complete then reasons.incomplete = true end
    if c.missing_reason ~= 'ok' then reasons[c.missing_reason] = true end
    coverage[#coverage + 1] = {id = c.id, mode = c.mode, population_n = c.population_n,
      observed_n = c.observed_n, complete = c.complete, missing_reason = c.missing_reason,
      population_applicable = population_applicable(c), reason_codes = keys(reasons)}
  end
  return {ok = true, errors = {}, findings = sort_rows(findings), episodes = sort_rows(episodes), coverage = sort_rows(coverage),
    limitations = {'claims_not_measurements', 'coverage_collector_attested', 'families_collector_attested',
      'metadata_may_identify', 'no_causal_claims'}}
end
-- Trusted adapter records may contain text. Bound the copy, without treating
-- those records as an evidence envelope or placing their text in errors.
local function copy_upstream(value)
  local active, entries, bytes, failed = {}, 0, 0, false
  local function clone(v, depth)
    local t = type(v)
    if t == 'string' then
      bytes = bytes + #v
      if #v > 16384 or bytes > 1048576 then failed = true end
      return v
    end
    if t == 'number' then
      if v ~= v or v == math.huge or v == -math.huge then failed = true end
      return v
    end
    if t == 'boolean' then return v end
    if t ~= 'table' or depth > 8 or getmetatable(v) ~= nil or active[v] then failed = true; return nil end
    local out = {}
    active[v] = true
    for k, child in next, v do
      entries = entries + 1
      if entries > 100000 then failed = true; break end
      if type(k) ~= 'string' and (type(k) ~= 'number' or k < 1 or k % 1 ~= 0 or k > 2000) then
        failed = true; break
      end
      local key = clone(k, depth + 1)
      out[key] = clone(child, depth + 1)
      if failed then break end
    end
    active[v] = nil
    return out
  end
  local out = clone(value, 0)
  if failed then return nil end
  return out
end
function M.attach(envelope, upstream_findings)
  local assessment = M.assess(envelope)
  if not assessment.ok then return assessment end
  local function invalid()
    return {ok = false, errors = {{code = 'invalid_upstream', path = '$.upstream_findings'}}}
  end
  local rows = copy_upstream(upstream_findings)
  if type(rows) ~= 'table' then return invalid() end
  local n, max = 0, 0
  for k in pairs(rows) do
    if type(k) ~= 'number' or k % 1 ~= 0 or k < 1 then return invalid() end
    n, max = n + 1, math.max(max, k)
  end
  if n ~= max or n > 2000 then return invalid() end
  local by_id, seen = index(assessment.findings), {}
  for _, row in ipairs(rows) do
    if type(row) ~= 'table' or type(row.id) ~= 'string' or #row.id > 96
      or not row.id:match('^[A-Za-z0-9][A-Za-z0-9:_.-]*$') or seen[row.id] then return invalid() end
    seen[row.id] = true
    local evidence = by_id[row.id]
    if not evidence then
      local basis, layer = counts()
      evidence = {id = row.id, status = 'insufficient_data', support_family_count = 0,
        contradict_family_count = 0, support_ids = {}, contradict_ids = {}, basis_counts = basis,
        layer_counts = layer, reason_codes = {'unknown_finding_id'}}
    end
    row.evidence = evidence
  end
  return {ok = true, errors = {}, findings = sort_rows(rows)}
end
return M
