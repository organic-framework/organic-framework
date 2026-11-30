local schema = require('lib.schema')
local M = {}
local function index(rows)
  local out = {}
  for _, row in ipairs(rows) do out[row.id] = row end
  return out
end
local function keys(set)
  local out = {}
  for key in pairs(set) do out[#out + 1] = key end
  table.sort(out)
  return out
end
local function edge_less(a, b)
  if a.a ~= b.a then return a.a < b.a end
  if a.b ~= b.b then return a.b < b.b end
  if a.kind ~= b.kind then return a.kind < b.kind end
  return (a.id or '') < (b.id or '')
end
function M.project(envelope, opts)
  local valid = schema.validate(envelope)
  if not valid.ok then return valid end
  if opts ~= nil and (type(opts) ~= 'table' or getmetatable(opts) ~= nil or next(opts) ~= nil) then
    return {ok = false, errors = {{code = 'invalid_options', path = '$.opts'}}}
  end
  local observations, sources, contracts = index(envelope.observations), index(envelope.sources), index(envelope.contracts)
  local edges, edge_evidence, excluded, pairs_by_a = {}, {}, {}, {}
  for _, r in ipairs(envelope.relationships) do
    local reason
    if r.kind == 'communicates' then reason = 'communicates' end
    local families, source_ids, observation_ids = {}, {}, {}
    local basis = {measured = 0, declared = 0, imported = 0, inferred = 0}
    local non_measured, rule, empty = false, false, false
    for _, ref in ipairs(r.observation_ids) do
      local o = observations[ref]
      local s = sources[o.source_id]
      if o.basis ~= 'measured' then non_measured = true end
      if o.layer == 'rule_declared' then rule = true end
      if contracts[s.contract_id].population_n == 0 then empty = true end
      families[s.origin_family_id], source_ids[s.id], observation_ids[ref] = true, true, true
      basis[o.basis] = basis[o.basis] + 1
    end
    -- Fixed precedence keeps the exclusion stable under observation permutation.
    if not reason then
      if non_measured then reason = 'non_measured_support'
      elseif rule then reason = 'rule_declared_support'
      elseif empty then reason = 'empty_population' end
    end
    if reason then
      excluded[#excluded + 1] = {id = r.id, reason = reason}
    else
      local a, b = r.from_id, r.to_id
      if b < a then a, b = b, a end
      pairs_by_a[a] = pairs_by_a[a] or {}
      local pair = pairs_by_a[a][b]
      if not pair then
        pair = {a = a, b = b, contributions = {}}
        pairs_by_a[a][b] = pair
      end
      for family in pairs(families) do pair.contributions[r.kind .. '\0' .. family] = true end
      edge_evidence[#edge_evidence + 1] = {id = r.id, a = r.from_id, b = r.to_id, kind = r.kind,
        window = {start_ts = envelope.window.start_ts, end_ts = envelope.window.end_ts, as_of = envelope.window.as_of},
        basis_counts = basis, source_ids = keys(source_ids), observation_ids = keys(observation_ids),
        origin_family_ids = keys(families), support_n = #keys(families)}
    end
  end
  for _, by_b in pairs(pairs_by_a) do
    for _, pair in pairs(by_b) do edges[#edges + 1] = {a = pair.a, b = pair.b, weight = #keys(pair.contributions)} end
  end
  table.sort(edges, edge_less)
  table.sort(edge_evidence, edge_less)
  table.sort(excluded, function(a, b) return a.id < b.id end)
  return {ok = true, errors = {}, edges = edges, edge_evidence = edge_evidence, excluded = excluded,
    limitations = {'empty_does_not_establish_independence', 'families_collector_attested', 'lossy_undirected_projection',
      'metadata_may_identify', 'mixed_support_excluded', 'no_causal_claims', 'weights_are_heuristic'}}
end
return M
