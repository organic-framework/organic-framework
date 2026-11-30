local M = {}
local count = 0
function M.test(name, fn)
  local ok, err = pcall(fn)
  if not ok then error('FAIL ' .. name .. ': ' .. tostring(err), 0) end
  count = count + 1
  print('ok ' .. count .. ' - ' .. name)
end
function M.run()
  count = 0
  local schema = require('lib.schema')
  local fresh = require('tests.fixture').envelope
  local function invalid(e, code)
    local v = schema.validate(e)
    assert(v.ok == false and #v.errors > 0)
    for _, err in ipairs(v.errors) do
      assert(type(err.code) == 'string' and type(err.path) == 'string')
      if err.code == code or code == nil then return end
    end
    error('expected error ' .. code)
  end
  M.test('nil envelope fails without payload echo', function() invalid(nil) end)
  M.test('valid measured envelope', function() assert(schema.validate(fresh()).ok) end)
  M.test('empty arrays are valid', function()
    local e = fresh()
    e.contracts, e.sources, e.episodes, e.observations, e.findings, e.relationships = {}, {}, {}, {}, {}, {}
    assert(schema.validate(e).ok)
  end)
  M.test('missing required collections fail', function() local e = fresh(); e.findings = nil; invalid(e) end)
  M.test('schema version is exact', function() local e = fresh(); e.schema_version = 'v2'; invalid(e) end)
  M.test('unknown raw text is never echoed', function()
    local e = fresh(); e.sources[1].message = 'SECRET_TEXT'
    local v = schema.validate(e); assert(not v.ok)
    for _, x in ipairs(v.errors) do assert(not (x.code .. x.path):find('SECRET_TEXT')); assert(not x.path:find('message')) end
  end)
  M.test('recursive allowlists reject relationship weight', function() local e = fresh(); e.relationships[1].weight = 4; invalid(e) end)
  M.test('opaque ids reject URL path and oversized values', function()
    for _, id in ipairs({'https://example.test', '/tmp/x', 'a b', string.rep('x', 97), ''}) do
      local e = fresh(); e.sources[1].id = id; invalid(e)
    end
  end)
  M.test('window timestamps are finite safe integers', function()
    for _, n in ipairs({-1, 1.5, math.huge, 0/0, 9007199254740992}) do
      local e = fresh(); e.window.start_ts = n; invalid(e)
    end
  end)
  M.test('window ordering and as_of bounds', function()
    local e = fresh(); e.window.end_ts = 100; invalid(e)
    e = fresh(); e.window.as_of = 199; invalid(e)
  end)
  M.test('sparse and keyed arrays fail', function()
    local e = fresh(); e.sources[4] = e.sources[1]; invalid(e)
    e = fresh(); e.findings.extra = true; invalid(e)
  end)
  M.test('cycles metatables and unsupported values fail safely', function()
    local e = fresh(); e.extra = e; invalid(e)
    e = fresh(); setmetatable(e.sources, {__pairs = function() error('must not run') end}); invalid(e)
    e = fresh(); e.window.as_of = function() end; invalid(e)
  end)
  M.test('unknown enums and nonboolean completeness fail', function()
    local e = fresh(); e.contracts[1].mode = 'all'; invalid(e)
    e = fresh(); e.contracts[1].complete = 1; invalid(e)
    e = fresh(); e.observations[1].basis = 'fact'; invalid(e)
    e = fresh(); e.observations[1].layer = 'fact'; invalid(e)
    e = fresh(); e.relationships[1].kind = 'dependency'; invalid(e)
    e = fresh(); e.findings[1].claim_scope = 'global'; invalid(e)
  end)
  M.test('census known population and count constraints', function()
    local e = fresh(); e.contracts[1].population_n = nil; invalid(e)
    e = fresh(); e.contracts[1].observed_n = 11; invalid(e)
    e = fresh(); e.contracts[1].observed_n = 9; invalid(e)
    e = fresh(); e.contracts[1].observed_n = -1; invalid(e)
  end)
  M.test('missing reason requires incomplete declaration', function()
    local e = fresh(); e.contracts[1].missing_reason = 'no_access'; invalid(e)
    e.contracts[1].complete = false; assert(schema.validate(e).ok)
    e.contracts[1].missing_reason = 'unknown'; invalid(e)
  end)
  M.test('row limits reject oversized arrays', function()
    local e = fresh()
    for i = 3, 2000 do e.sources[i] = {id = 's' .. i, contract_id = 'c1', origin_family_id = 'f1'} end
    assert(schema.validate(e).ok)
    e.sources[2001] = {id = 's2001', contract_id = 'c1', origin_family_id = 'f1'}
    local out = schema.validate(e)
    assert(not out.ok and #out.errors == 1)
    assert(out.errors[1].code == 'limit_exceeded' and out.errors[1].path == '$.sources')
  end)
  M.test('duplicate IDs fail in each collection', function()
    for _, name in ipairs({'contracts', 'sources', 'episodes', 'observations', 'findings', 'relationships'}) do
      local e = fresh(); e[name][#e[name] + 1] = e[name][1]; invalid(e, 'duplicate_id')
    end
  end)
  M.test('dangling contract parent source episode and observation refs fail', function()
    local cases = {
      function(e) e.sources[1].contract_id = 'absent' end,
      function(e) e.sources[1].parent_id = 'absent' end,
      function(e) e.observations[1].source_id = 'absent' end,
      function(e) e.observations[1].episode_id = 'absent' end,
      function(e) e.findings[1].support_ids = {'absent'} end,
      function(e) e.findings[1].contradict_ids = {'absent'} end,
      function(e) e.relationships[1].observation_ids = {'absent'} end,
    }
    for _, change in ipairs(cases) do local e = fresh(); change(e); invalid(e, 'dangling_ref') end
  end)
  M.test('parent cycles and transitive family mismatch fail', function()
    local e = fresh(); e.sources[1].parent_id = 's1'; invalid(e, 'source_cycle')
    e = fresh(); e.sources[1].parent_id = 's2'; e.sources[2].parent_id = 's1'; invalid(e, 'source_cycle')
    e = fresh(); e.sources[3] = {id = 's3', contract_id = 'c1', origin_family_id = 'f1', parent_id = 's1'}
    e.sources[4] = {id = 's4', contract_id = 'c1', origin_family_id = 'f2', parent_id = 's3'}
    invalid(e, 'family_mismatch')
    e.sources[4].origin_family_id = 'f1'; assert(schema.validate(e).ok)
  end)
  M.test('source depth is bounded at 64 nodes', function()
    local e = fresh()
    for i = 3, 65 do e.sources[i] = {id = 's' .. i, contract_id = 'c1', origin_family_id = 'f2', parent_id = 's' .. (i-1)} end
    assert(schema.validate(e).ok)
    e.sources[66] = {id = 's66', contract_id = 'c1', origin_family_id = 'f2', parent_id = 's65'}
    invalid(e, 'source_depth')
  end)
  M.test('episode and observation bounds are enforced', function()
    local cases = {
      function(e) e.episodes[1].start_ts = 251 end,
      function(e) e.episodes[1].end_ts = 80 end,
      function(e) e.episodes[1].end_ts = 251 end,
      function(e) e.observations[1].event_ts = 99 end,
      function(e) e.observations[1].event_ts = 200 end,
      function(e) e.episodes[1].start_ts = 111 end,
      function(e) e.episodes[1].end_ts = 119 end,
    }
    for _, change in ipairs(cases) do local e = fresh(); change(e); invalid(e) end
    local e = fresh(); e.episodes[1].end_ts = nil; assert(schema.validate(e).ok)
  end)
  M.test('duplicate and overlapping finding refs fail', function()
    local e = fresh(); e.findings[1].support_ids = {'o1', 'o1'}; invalid(e, 'duplicate_ref')
    e = fresh(); e.findings[1].contradict_ids = {'o1', 'o1'}; invalid(e, 'duplicate_ref')
    e = fresh(); e.findings[1].contradict_ids = {'o1'}; invalid(e, 'overlapping_ref')
  end)
  M.test('relations reject self edges empty and duplicate evidence', function()
    local e = fresh(); e.relationships[1].to_id = 'node-b'; invalid(e, 'self_edge')
    e = fresh(); e.relationships[1].observation_ids = {}; invalid(e, 'empty_evidence')
    e = fresh(); e.relationships[1].observation_ids = {'o1', 'o1'}; invalid(e, 'duplicate_ref')
  end)
  M.test('limits can only tighten fixed bounds', function()
    assert(not schema.validate(fresh(), {rows = 1}).ok)
    assert(not schema.validate(fresh(), {entries = 2}).ok)
    assert(not schema.validate(fresh(), {source_depth = 65}).ok)
    assert(not schema.validate(fresh(), {unknown = 1}).ok)
    assert(not schema.validate(fresh(), {refs = 0}).ok)
    assert(not schema.validate(fresh(), 'invalid').ok)
    assert(schema.validate(fresh(), {rows = 10, refs = 10, source_depth = 64}).ok)
  end)
  local function assessment(e) return require('lib.evidence').assess(e) end
  local function finding(e)
    local out = assessment(e); assert(out.ok); return out.findings[1]
  end
  local function has(list, code)
    for _, v in ipairs(list) do if v == code then return true end end
    return false
  end
  M.test('assessment validates first without partial output', function()
    local out = assessment(nil)
    assert(not out.ok and #out.errors > 0 and out.findings == nil and out.episodes == nil)
  end)
  M.test('two declared support families support an episode', function()
    local f = finding(fresh())
    assert(f.status == 'supported' and f.support_family_count == 2 and f.contradict_family_count == 0)
    assert(f.basis_counts.measured == 2 and f.layer_counts.action_observed == 1)
  end)
  M.test('copies and transitive sources count as one family', function()
    local e = fresh(); e.sources[2].origin_family_id = 'f1'; e.sources[2].parent_id = 's1'
    local f = finding(e); assert(f.status == 'insufficient_data' and f.support_family_count == 1)
  end)
  M.test('empty support is insufficient', function()
    local e = fresh(); e.findings[1].support_ids = {}
    assert(finding(e).status == 'insufficient_data')
  end)
  M.test('contradiction prevails even without support', function()
    local e = fresh(); e.findings[1].support_ids = {}; e.findings[1].contradict_ids = {'o1', 'o2'}
    local f = finding(e); assert(f.status == 'contested' and f.contradict_family_count == 2)
    assert(has(f.reason_codes, 'contradicted'))
  end)
  M.test('contradiction family copies are deduplicated', function()
    local e = fresh(); e.sources[2].origin_family_id = 'f1'
    e.findings[1].support_ids = {}; e.findings[1].contradict_ids = {'o2', 'o1'}
    assert(finding(e).contradict_family_count == 1)
  end)
  M.test('complete measured nonempty census supports population', function()
    local e = fresh(); e.findings[1].claim_scope = 'population'
    assert(finding(e).status == 'supported')
  end)
  M.test('targeted sample and incomplete contracts cannot support population', function()
    for _, mode in ipairs({'targeted', 'sample'}) do
      local e = fresh(); e.contracts[1].mode = mode; e.findings[1].claim_scope = 'population'
      assert(finding(e).status == 'insufficient_data')
    end
    local e = fresh(); e.contracts[1].complete = false; e.findings[1].claim_scope = 'population'
    assert(finding(e).status == 'insufficient_data')
  end)
  M.test('every contributing contract must qualify for population', function()
    local e = fresh(); e.findings[1].claim_scope = 'population'
    e.contracts[2] = {id = 'c2', mode = 'targeted', observed_n = 1, complete = false, missing_reason = 'budget_truncated'}
    e.sources[2].contract_id = 'c2'; assert(finding(e).status == 'insufficient_data')
  end)
  M.test('imported inferred and declared remain claims', function()
    for _, basis in ipairs({'imported', 'inferred', 'declared'}) do
      local e = fresh(); e.observations[1].basis = basis
      local f = finding(e); assert(f.status == 'supported' and f.basis_counts[basis] == 1 and f.basis_counts.measured == 1)
      assert(has(f.reason_codes, basis .. '_claim'))
      e.findings[1].claim_scope = 'population'; assert(finding(e).status == 'insufficient_data')
    end
  end)
  M.test('rule declaration cannot support population', function()
    local e = fresh(); e.observations[1].layer = 'rule_declared'; e.findings[1].claim_scope = 'population'
    assert(finding(e).status == 'insufficient_data')
  end)
  M.test('known empty population cannot support any positive finding', function()
    local e = fresh(); e.contracts[1].population_n = 0; e.contracts[1].observed_n = 0
    assert(finding(e).status == 'insufficient_data')
    e.findings[1].claim_scope = 'population'; assert(finding(e).status == 'insufficient_data')
  end)
  M.test('completed episode exposes exact duration without censor lower bound', function()
    local out = assessment(fresh()); local e = out.episodes[1]
    assert(e.id == 'e1' and e.right_censored == false and e.duration_seconds == 120)
    assert(e.duration_lower_bound_seconds == nil)
  end)
  M.test('open episode exposes right censor and lower bound only', function()
    local e = fresh(); e.episodes[1].end_ts = nil
    local out = assessment(e).episodes[1]
    assert(out.right_censored == true and out.duration_lower_bound_seconds == 160 and out.duration_seconds == nil)
  end)
  M.test('zero duration and zero censor lower bound are retained', function()
    local e = fresh(); e.episodes[2] = {id = 'e2', start_ts = 250, end_ts = 250}
    e.episodes[3] = {id = 'e3', start_ts = 250}
    local out = assessment(e).episodes
    assert(out[2].duration_seconds == 0 and out[3].duration_lower_bound_seconds == 0)
  end)
  M.test('coverage preserves collector counts and applicability', function()
    local e = fresh(); e.contracts[1].observed_n = 100; e.contracts[1].population_n = 100
    local c = assessment(e).coverage[1]
    assert(c.id == 'c1' and c.observed_n == 100 and c.population_n == 100 and c.population_applicable == true)
  end)
  M.test('unknown population and known zero remain distinct', function()
    local e = fresh(); e.contracts[1].population_n = nil; e.contracts[1].complete = false
    e.contracts[1].observed_n = 0; e.contracts[1].missing_reason = 'not_searched'
    local unknown = assessment(e).coverage[1]
    assert(unknown.population_n == nil and not unknown.population_applicable)
    assert(has(unknown.reason_codes, 'population_unknown') and unknown.missing_reason == 'not_searched')
    e.contracts[1].population_n = 0; e.contracts[1].complete = true; e.contracts[1].missing_reason = 'ok'
    local zero = assessment(e).coverage[1]
    assert(zero.population_n == 0 and not zero.population_applicable and has(zero.reason_codes, 'empty_population'))
  end)
  M.test('coverage summaries expose targeted and incomplete cautions', function()
    local e = fresh(); e.contracts[1].mode = 'targeted'; e.contracts[1].complete = false
    local c = assessment(e).coverage[1]
    assert(not c.population_applicable and has(c.reason_codes, 'not_census') and has(c.reason_codes, 'incomplete'))
    assert(#assessment(e).limitations >= 4)
  end)
  local function attach(e, upstream) return require('lib.evidence').attach(e, upstream) end
  M.test('attach preserves trusted severity fix message and nested fields', function()
    local upstream = {{id = 'fnd1', severity = 'critical', fix = 'review', message = 'Trusted adapter text', metadata = {flags = {true, false}}}}
    local out = attach(fresh(), upstream)
    assert(out.ok and out.findings[1].evidence.status == 'supported')
    local f = out.findings[1]
    assert(f.severity == 'critical' and f.fix == 'review' and f.message == 'Trusted adapter text')
    assert(f.metadata.flags[1] == true and f.metadata.flags[2] == false)
    f.metadata.flags[1] = false; f.evidence.support_ids[1] = 'changed'
    assert(upstream[1].metadata.flags[1] == true and upstream[1].evidence == nil)
  end)
  M.test('attach unknown ids are insufficient and output is sorted', function()
    local out = attach(fresh(), {{id = 'z'}, {id = 'fnd1'}, {id = 'a'}})
    assert(out.ok and out.findings[1].id == 'a' and out.findings[3].id == 'z')
    local f = out.findings[1].evidence
    assert(f.status == 'insufficient_data' and f.support_family_count == 0 and has(f.reason_codes, 'unknown_finding_id'))
  end)
  M.test('attach invalid envelope returns errors without copying payloads', function()
    local e = fresh(); e.message = 'UNTRUSTED_TEXT'
    local out = attach(e, {{id = 'fnd1', message = 'TRUSTED_TEXT'}})
    assert(not out.ok and #out.errors > 0 and out.findings == nil)
  end)
  M.test('attach rejects malformed unbounded or cyclic trusted records', function()
    for _, upstream in ipairs({false, {{id = 'bad id'}}, {{id = 'x'}, {id = 'x'}}, {[2] = {id = 'x'}}, {false}}) do
      local out = attach(fresh(), upstream); assert(not out.ok and out.findings == nil)
    end
    local upstream = {{id = 'x'}}; upstream[1].loop = upstream
    assert(not attach(fresh(), upstream).ok)
    assert(attach(fresh(), {}).ok)
    assert(not attach(fresh(), nil).ok)
  end)
  local function project(e, opts) return require('lib.topology').project(e, opts) end
  M.test('topology validates before projection', function()
    local out = project(nil); assert(not out.ok and out.edges == nil and #out.errors > 0)
  end)
  M.test('topology aggregates undirected weight and retains blocks direction', function()
    local out = project(fresh()); assert(out.ok and #out.edges == 1)
    assert(out.edges[1].a == 'node-a' and out.edges[1].b == 'node-b' and out.edges[1].weight == 2)
    local ev = out.edge_evidence[1]
    assert(ev.a == 'node-b' and ev.b == 'node-a' and ev.kind == 'blocks' and ev.support_n == 2)
    assert(ev.window.start_ts == 100 and ev.window.end_ts == 200 and ev.window.as_of == 250)
    assert(#ev.source_ids == 2 and #ev.observation_ids == 2 and #ev.origin_family_ids == 2 and ev.basis_counts.measured == 2)
  end)
  M.test('communicates never becomes dependency', function()
    local e = fresh(); e.relationships[1].kind = 'communicates'
    local out = project(e); assert(out.ok and #out.edges == 0 and out.excluded[1].reason == 'communicates')
  end)
  M.test('unmeasured and rule evidence excludes whole mixed relation', function()
    for _, basis in ipairs({'imported', 'inferred', 'declared'}) do
      local e = fresh(); e.observations[1].basis = basis
      local out = project(e); assert(#out.edges == 0 and out.excluded[1].reason == 'non_measured_support')
    end
    local e = fresh(); e.observations[1].layer = 'rule_declared'
    local out = project(e); assert(#out.edges == 0 and out.excluded[1].reason == 'rule_declared_support')
  end)
  M.test('topology always declares mixed support exclusion', function()
    assert(has(project(fresh()).limitations, 'mixed_support_excluded'))
    local e = fresh(); e.relationships = {}
    assert(has(project(e).limitations, 'mixed_support_excluded'))
    e = fresh(); e.observations[1].basis = 'imported'
    local out = project(e)
    assert(has(out.limitations, 'mixed_support_excluded') and #out.edges == 0)
    assert(out.excluded[1].reason == 'non_measured_support')
  end)
  M.test('repeated relations observations and family copies deduplicate weight', function()
    local e = fresh(); e.sources[2].origin_family_id = 'f1'; e.sources[2].parent_id = 's1'
    e.relationships[2] = {id = 'r2', from_id = 'node-a', to_id = 'node-b', kind = 'blocks', observation_ids = {'o2'}}
    local out = project(e)
    assert(out.edges[1].weight == 1 and #out.edge_evidence == 2 and out.edge_evidence[1].support_n == 1)
  end)
  M.test('distinct relationship kinds from same family have separate weight', function()
    local e = fresh(); e.sources[2].origin_family_id = 'f1'
    e.relationships[2] = {id = 'r2', from_id = 'node-a', to_id = 'node-b', kind = 'handoff', observation_ids = {'o1'}}
    e.relationships[3] = {id = 'r3', from_id = 'node-a', to_id = 'node-b', kind = 'cochange', observation_ids = {'o2'}}
    assert(project(e).edges[1].weight == 3)
  end)
  M.test('empty topology remains valid without independence assertion', function()
    local e = fresh(); e.relationships = {}
    local out = project(e); assert(out.ok and #out.edges == 0 and #out.edge_evidence == 0 and #out.excluded == 0)
    assert(has(out.limitations, 'empty_does_not_establish_independence'))
  end)
  M.test('topology excludes evidence from declared empty population', function()
    local e = fresh(); e.contracts[1].population_n = 0; e.contracts[1].observed_n = 0
    local out = project(e); assert(#out.edges == 0 and out.excluded[1].reason == 'empty_population')
  end)
  M.test('topology opts cannot widen filtering', function()
    assert(project(fresh(), {}).ok)
    assert(not project(fresh(), {include_imported = true}).ok)
    assert(not project(fresh(), false).ok)
    assert(not project(fresh(), setmetatable({}, {})).ok)
  end)
  local function canonical(value)
    if type(value) ~= 'table' then return type(value) .. ':' .. tostring(value) end
    local parts = {}
    for k, v in pairs(value) do parts[#parts + 1] = canonical(k) .. '=' .. canonical(v) end
    table.sort(parts); return '{' .. table.concat(parts, ',') .. '}'
  end
  M.test('all pure functions leave inputs unchanged and outputs detached', function()
    local e = fresh(); local before = canonical(e)
    local a, p = assessment(e), project(e)
    assert(schema.validate(e).ok and canonical(e) == before)
    a.findings[1].support_ids[1] = 'changed'; a.coverage[1].population_n = 0
    p.edge_evidence[1].observation_ids[1] = 'changed'; p.edge_evidence[1].window.as_of = 0
    assert(canonical(e) == before)
  end)
  M.test('row and ref permutations produce deterministic sorted results', function()
    local e = fresh()
    e.findings[2] = {id = 'a', support_ids = {}, contradict_ids = {}, claim_scope = 'episode'}
    e.episodes[2] = {id = 'a', start_ts = 0}
    e.contracts[2] = {id = 'a', mode = 'sample', observed_n = 0, complete = false, missing_reason = 'no_access'}
    e.relationships[2] = {id = 'a', from_id = 'aaa', to_id = 'zzz', kind = 'handoff', observation_ids = {'o2', 'o1'}}
    e.relationships[3] = {id = 'b', from_id = 'node-a', to_id = 'node-b', kind = 'communicates', observation_ids = {'o1'}}
    local a, p = canonical(assessment(e)), canonical(project(e))
    local function reverse(t)
      for i = 1, math.floor(#t / 2) do t[i], t[#t-i+1] = t[#t-i+1], t[i] end
    end
    for _, name in ipairs({'contracts', 'sources', 'episodes', 'observations', 'findings', 'relationships'}) do reverse(e[name]) end
    for _, f in ipairs(e.findings) do reverse(f.support_ids); reverse(f.contradict_ids) end
    for _, r in ipairs(e.relationships) do reverse(r.observation_ids) end
    assert(canonical(assessment(e)) == a and canonical(project(e)) == p)
  end)
  M.test('many topology pairs sort safely without key collisions', function()
    local e = fresh(); e.relationships = {}
    for i = 1, 32 do
      e.relationships[i] = {id = 'r' .. i, from_id = 'a', to_id = 'b' .. (33-i), kind = 'blocks', observation_ids = {'o1'}}
    end
    e.relationships[33] = {id = 'r33', from_id = 'a:b', to_id = 'c', kind = 'handoff', observation_ids = {'o1'}}
    e.relationships[34] = {id = 'r34', from_id = 'a', to_id = 'b:c', kind = 'handoff', observation_ids = {'o1'}}
    local out = project(e); assert(out.ok and #out.edges == 34)
    for i = 2, #out.edges do
      local a, b = out.edges[i-1], out.edges[i]
      assert(a.a < b.a or (a.a == b.a and a.b < b.b))
    end
  end)
  M.test('trusted adapter bounds reject nonfinite executable and metatable data', function()
    for _, v in ipairs({math.huge, 0/0, function() end, setmetatable({}, {}), string.rep('x', 16385)}) do
      assert(not attach(fresh(), {{id = 'x', extra = v}}).ok)
    end
    local deep = {}; local current = deep
    for _ = 1, 10 do current.child = {}; current = current.child end
    assert(not attach(fresh(), {{id = 'x', extra = deep}}).ok)
    assert(not attach(fresh(), {{id = 'x', extra = {[{}] = true}}}).ok)
  end)
  M.test('schema enforces ref limits record types and nested graph depth', function()
    assert(not schema.validate(fresh(), {refs = 1}).ok)
    local e = fresh(); e.sources[1] = false; invalid(e)
    e = fresh(); e.window = nil; invalid(e)
    e = fresh(); e.findings[1].support_ids = {false}; invalid(e)
    e = fresh(); e.sources[0] = e.sources[1]; invalid(e)
    e = fresh(); e.extra = {}; local current = e.extra
    for _ = 1, 10 do current.child = {}; current = current.child end
    invalid(e)
  end)
  M.test('Bench smoke rejects numeric prefixes and wrong nested values', function()
    local json = require('cjson')
    local checks = require('tests.bench_assertions')
    local function outputs(change)
      local e = require('examples.synthetic')
      local values = {validate = schema.validate(e), assess = assessment(e), topology = project(e), invalid = assessment(nil)}
      if change then change(values) end
      local texts = {}
      for key, value in pairs(values) do texts[key] = json.encode(value) end
      return texts
    end
    checks.outputs(outputs())
    for _, change in ipairs({
      function(v) v.assess.episodes[1].duration_lower_bound_seconds = 1600 end,
      function(v) v.topology.edges[1].weight = 20 end,
      function(v) v.topology.edges[1].weight = 2.5 end,
      function(v) v.topology.edge_evidence[1].support_n = 20 end,
      function(v) v.topology.edge_evidence[1].support_n = 2.5 end,
      function(v) v.assess.findings[1].status = 'insufficient_data'; v.assess.status = 'supported' end,
      function(v) v.assess.episodes[1].duration_lower_bound_seconds = nil; v.assess.duration_lower_bound_seconds = 160 end,
      function(v) v.topology.edges[1].weight = nil; v.topology.weight = 2 end,
      function(v) v.topology.edge_evidence[1].support_n = nil; v.topology.support_n = 2 end,
    }) do
      assert(not pcall(checks.outputs, outputs(change)), 'mutated Bench output accepted')
    end
    local texts = outputs(); texts.assess = '{invalid'
    assert(not pcall(checks.outputs, texts))
  end)
  M.test('Bench lock rejects swapped targets wrong names and wrong owners', function()
    local json = require('cjson')
    local checks = require('tests.bench_assertions')
    local function locked(change)
      -- Lock shape observed in the host v2.0.0-rc.2 Bench smoke.
      local value = {lockfile = 1, packages = {['of-evidence'] = {commands = {
        ['evidence validate'] = {module = 'validate', target = 'lib.schema:validate'},
        ['evidence assess'] = {module = 'assess', target = 'lib.evidence:assess'},
        ['evidence topology'] = {module = 'topology', target = 'lib.topology:project'},
      }}}}
      if change then change(value, value.packages['of-evidence'].commands) end
      return json.encode(value)
    end
    checks.lock(locked())
    for _, change in ipairs({
      function(_, c) c['evidence validate'].target, c['evidence assess'].target = c['evidence assess'].target, c['evidence validate'].target end,
      function(_, c) c['evidence wrong'] = c['evidence assess']; c['evidence assess'] = nil end,
      function(v) v.packages.other = v.packages['of-evidence']; v.packages['of-evidence'] = nil end,
      function(v, c) v.packages.other = {commands = {['evidence assess'] = c['evidence assess']}}; c['evidence assess'] = nil end,
      function(v, c) v.packages.other = {commands = {['evidence assess'] = c['evidence assess']}} end,
      function(_, c) c['evidence topology'].module = 'validate' end,
      function(_, c) c['evidence topology'].target = 'lib.topology:project_extra' end,
    }) do
      assert(not pcall(checks.lock, locked(change)), 'mutated Bench lock accepted')
    end
  end)
  M.test('default ref bound rejects 2001 before duplicate validation', function()
    for _, field in ipairs({'support_ids', 'contradict_ids', 'observation_ids'}) do
      local e, refs = fresh(), {}
      e.findings[1].support_ids = {}
      for i = 1, 2000 do
        e.observations[i] = {id = 'o' .. i, source_id = 's1', episode_id = 'e1', event_ts = 110,
          layer = 'action_observed', basis = 'measured'}
        refs[i] = 'o' .. i
      end
      local row = field == 'observation_ids' and e.relationships[1] or e.findings[1]
      row[field] = refs
      assert(schema.validate(e).ok)
      refs[2001] = 'o1'
      local out = schema.validate(e)
      local path = field == 'observation_ids' and '$.relationships[1].observation_ids' or '$.findings[1].' .. field
      assert(not out.ok and #out.errors == 1)
      assert(out.errors[1].code == 'limit_exceeded' and out.errors[1].path == path)
    end
  end)
  M.test('entry exhaustion is limit_exceeded without payload echo', function()
    local function exhausted(e, opts)
      local out = schema.validate(e, opts)
      assert(not out.ok and #out.errors == 1)
      assert(out.errors[1].code == 'limit_exceeded' and out.errors[1].path == '$')
      assert(out.findings == nil and out.edges == nil)
    end
    exhausted(fresh(), {entries = 2})
    local e = fresh()
    for i = 1, 60 do
      local refs = {}; for j = 1, 2000 do refs[j] = 'o1' end
      e.findings[i] = {id = 'f' .. i, support_ids = refs, contradict_ids = {}, claim_scope = 'episode'}
    end
    exhausted(e)
    assert(schema.validate(fresh(), {entries = 100001}).errors[1].code == 'invalid_limits')
  end)
  print('PASS ' .. count .. ' tests')
end
if ... ~= 'tests.test' then M.run() end
return M
