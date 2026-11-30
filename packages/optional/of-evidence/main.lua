-- OF v2 Bench declarations. Package version does not track host major version.
module 'validate' { on = command 'evidence validate', run = 'lib.schema:validate' }
module 'assess' { on = command 'evidence assess', run = 'lib.evidence:assess' }
module 'topology' { on = command 'evidence topology', run = 'lib.topology:project' }
