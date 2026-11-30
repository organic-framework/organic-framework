local M = {}
function M.envelope()
  return {
    schema_version = 'of-evidence/1',
    window = {start_ts = 100, end_ts = 200, as_of = 250},
    contracts = {{id = 'c1', mode = 'census', population_n = 10, observed_n = 10,
      complete = true, missing_reason = 'ok'}},
    sources = {
      {id = 's1', contract_id = 'c1', origin_family_id = 'f1'},
      {id = 's2', contract_id = 'c1', origin_family_id = 'f2'},
    },
    episodes = {{id = 'e1', start_ts = 90, end_ts = 210}},
    observations = {
      {id = 'o1', source_id = 's1', episode_id = 'e1', event_ts = 110,
        layer = 'action_observed', basis = 'measured'},
      {id = 'o2', source_id = 's2', episode_id = 'e1', event_ts = 120,
        layer = 'outcome_verified', basis = 'measured'},
    },
    findings = {{id = 'fnd1', support_ids = {'o1', 'o2'}, contradict_ids = {}, claim_scope = 'episode'}},
    relationships = {{id = 'r1', from_id = 'node-b', to_id = 'node-a', kind = 'blocks',
      observation_ids = {'o1', 'o2'}}},
  }
end
return M
