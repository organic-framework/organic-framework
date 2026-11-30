-- Test-only smoke assertions. Execute only in the isolated test container.
local M = {}
function M.outputs(texts)
  local json = require('cjson')
  local valid, assessed = json.decode(texts.validate), json.decode(texts.assess)
  local topology, invalid = json.decode(texts.topology), json.decode(texts.invalid)
  assert(valid.ok == true)
  assert(assessed.ok == true and #assessed.findings == 1 and assessed.findings[1].status == 'supported')
  assert(#assessed.episodes == 1)
  local episode = assessed.episodes[1]
  assert(episode.right_censored == true and episode.duration_lower_bound_seconds == 160)
  assert(episode.duration_seconds == nil)
  assert(topology.ok == true and #topology.edges == 1 and topology.edges[1].weight == 2)
  assert(#topology.edge_evidence == 1)
  local evidence = topology.edge_evidence[1]
  assert(evidence.support_n == 2 and evidence.kind == 'blocks')
  assert(invalid.ok == false and invalid.findings == nil)
end
function M.lock(text)
  local packages = require('cjson').decode(text).packages
  local expected = {
    ['evidence validate'] = {module = 'validate', target = 'lib.schema:validate'},
    ['evidence assess'] = {module = 'assess', target = 'lib.evidence:assess'},
    ['evidence topology'] = {module = 'topology', target = 'lib.topology:project'},
  }
  local commands = assert(packages['of-evidence']).commands
  for name, command in pairs(expected) do
    local actual = assert(commands[name], 'missing locked command ' .. name)
    assert(actual.target == command.target and actual.module == command.module, 'wrong locked target ' .. name)
  end
  for name in pairs(commands) do assert(expected[name], 'unexpected package command ' .. name) end
  for owner, package in pairs(packages) do
    if owner ~= 'of-evidence' then
      for name in pairs(package.commands or {}) do
        assert(not expected[name], 'wrong command owner ' .. name)
      end
    end
  end
end
return M
