# of-evidence

Optional pure Lua 5.4 evidence validation, assessment, and topology projection for the Organic Framework v2 host. It is not a Core dependency and must be registered or imported explicitly.

The package lives at `packages/optional/of-evidence`. `of-rs init` scans immediate children of `packages/` for `Benchfile.spec`; `packages/optional` has no manifest, so initialization skips this nested package. Register it explicitly with `of-rs bench add --project <org> of-evidence --path <checkout>/packages/optional/of-evidence`.

Package version **0.1.0** is independent of host version **2.0**. Verified against host **v2.0.0-rc.2** and the v2 branch at commit `cf366e51dbdeea014295282a8027fadecd43abea`. The latter host was built offline and exercised in a disposable container. The package declares no dependencies. The envelope namespace `of-evidence/1` identifies the data format, not the v1 runtime; v1 runtime support is not provided.

## API

| Bench command | Pure function |
| --- | --- |
| `evidence validate` | `lib.schema.validate(envelope)` |
| `evidence assess` | `lib.evidence.assess(envelope)` |
| `evidence topology` | `lib.topology.project(envelope)` |

Use dot calls in Lua. The colon in a Bench `run` target separates a module path from a function name; it does not pass `self`.

```lua
local envelope = require('examples.synthetic')
local result = require('lib.evidence').assess(envelope)
assert(result.ok)
assert(result.findings[1].status == 'supported')
assert(result.episodes[1].right_censored)
```

This example runs in the isolated test container. [examples/synthetic.lua](examples/synthetic.lua) contains artificial IDs, timestamps, counts, and evidence. It is not a production evaluation.

Read the [API contract](docs/contract.md) for required fields, bounds, output semantics, and conservative choices.

## Meaning and limits

The normalizer must supply Unix UTC integer timestamps and an explicit `as_of`. The window is half-open `[start_ts,end_ts)`. The package reads no clock and performs no timestamp parsing.

A contradiction makes a finding `contested`. Otherwise, fewer than two declared source families gives `insufficient_data`. Population support also requires every contributing support contract to be a complete, nonempty census and every supporting observation to be measured action or outcome evidence. A declared empty population cannot support a positive finding. Imported, inferred, and declared observations retain their original basis and caution codes; there is no confidence score or automatic FACT upgrade.

Family IDs and coverage counts are collector attestations. They do not prove independence or extraction completeness. `observed_n` is never reconstructed from the number of source records. Unknown population, known zero population, and missing evidence remain distinct. Open episodes expose a duration lower bound and right censoring. There is no completed-only average, overdue label, or burnout label.

Topology includes only `blocks`, `handoff`, and `cochange` relations whose entire evidence set is measured action/outcome evidence. A mixed relation is excluded if any support is unmeasured, rule-declared, or from a declared empty population. `communicates` is always excluded. The static `mixed_support_excluded` limitation reports this conservative choice.

`edges` is a **lossy undirected** DSM projection. Its weight counts distinct `(kind, origin_family_id)` contributions per entity pair across all included relations. Repeated messages, sources, observations, and relations do not multiply one family/kind contribution. Two kinds from one family count twice. `edge_evidence` preserves original direction, relation ID, kind, window, basis counts, and provenance. Weights are heuristics, not causality, time saved, or demonstrated improvement. Empty output does not establish independence. No optimizer is included.

## Explicit adapters

Installing this package does not integrate it with `of-diagnose` or `of-org-topology` automatically. It registers three Bench commands and no extension hooks.

For a diagnose bridge, assign stable opaque finding IDs in the collector, put the same IDs in the evidence envelope, then call:

```lua
local result = require('lib.evidence').attach(envelope, trusted_upstream_findings)
-- result.findings contains copied upstream records with an .evidence assessment.
```

The adapter preserves `severity`, `fix`, `message`, and other upstream fields. It replaces only `.evidence`. Unknown IDs receive `insufficient_data`. Invalid envelopes return errors without any copied upstream records. Trusted upstream records can contain text; the adapter bounds and copies them without applying the envelope's semantic field allowlist. This trust boundary does not sanitize the upstream text.

For a topology bridge, pass only `projection.edges` to the existing DSM edge input. Keep `edge_evidence`, `excluded`, and `limitations` in a separate report. Do not insert evidence metadata into the existing topology edge schema. The bridge owner must supply any other required DSM fields and check both packages' validation results.

## Data trust and privacy

Envelope fields are recursively allowlisted. Strings are enums or opaque IDs; free text, paths, raw URLs, credentials, and personal names have no supported field. IDs must match `^[A-Za-z0-9][A-Za-z0-9:_.-]*$` and be at most 96 bytes. A name or secret that happens to match this syntax cannot be detected: the normalizer must exclude sensitive data. Metadata is not guaranteed anonymous. IDs confer no identity, authorization, or permission.

Validation rejects unknown fields, malformed arrays, duplicates, dangling references, cycles, metatables, nonfinite values, unsafe integers, and excess input. Invalid input yields `{ok=false,errors={{code,path},...}}` without payload values. Analytics validate first and return no partial result on invalid input. Outputs are sorted and detached from inputs. Plain empty Lua tables follow the host's JSON convention; consumers must tolerate its empty table representation.

Production modules use no `io`, `os`, `debug`, network, storage, telemetry, routing, execution, or credential access. Callers remain responsible for data provenance, trust, privacy, and access control.

## Registration and direct calls

This is a complete minimal valid envelope. Empty collections make no positive evidence claim.

```json
{
  "schema_version": "of-evidence/1",
  "window": {"start_ts": 100, "end_ts": 200, "as_of": 250},
  "contracts": [],
  "sources": [],
  "episodes": [],
  "observations": [],
  "findings": [],
  "relationships": []
}
```

Inside a separately prepared Bench container, use `/src` as the Lua working directory. Mount this package there read-only. For an already initialized disposable organization at `/tmp/evidence-org`, register the package and call its functions explicitly:

```sh
of-rs bench add --project /tmp/evidence-org of-evidence --path /src
of-rs bench check --project /tmp/evidence-org
envelope='{"schema_version":"of-evidence/1","window":{"start_ts":100,"end_ts":200,"as_of":250},"contracts":[],"sources":[],"episodes":[],"observations":[],"findings":[],"relationships":[]}'
of-rs bench call --project /tmp/evidence-org of-evidence lib.schema validate "[$envelope]"
of-rs bench call --project /tmp/evidence-org of-evidence lib.evidence assess "[$envelope]"
of-rs bench call --project /tmp/evidence-org of-evidence lib.topology project "[$envelope]"
```

The final argument is a JSON array of function arguments. These are direct Bench calls; registration alone does not connect diagnosis or topology consumers.

## Container tests

Run all project Lua and OF code in containers. The host wrapper only orchestrates Docker for the fixed `unit`, `coverage`, and `bench` suites. It never falls back to native Lua or OF.

From the package root, provision the unit/coverage image explicitly:

```sh
cd packages/optional/of-evidence
# Provisioning needs registry and Debian package network access.
# Stdin supplies only the Dockerfile, with no source build context.
docker build --tag of-evidence-test:local - < tests/Dockerfile
```

The pinned Debian base installs `lua5.4` and `lua-cjson`. The latter is a test-only JSON decoder used by the 65-test suite. Production remains pure Lua with no extra dependency. The Dockerfile copies no source, runs no project code, and installs no OF binary or installer. Debian package versions are resolved during provisioning; only the base image digest is pinned.

After provisioning, execute offline from the same package root:

```sh
sh scripts/test.sh unit
sh scripts/test.sh coverage
```

These run `lua5.4 tests/test.lua` and `lua5.4 tests/coverage.lua` with working directory `/src`. Neither suite needs an OF binary. The wrapper defaults `OF_EVIDENCE_TEST_IMAGE` to `of-evidence-test:local`. It mounts only the package read-only at `/src`, uses `--pull never`, disables networking, uses UID/GID 65534, makes the root filesystem read-only, drops all capabilities, enables no-new-privileges, and limits processes to 64, memory to 512 MiB, and CPUs to 1. Its only writable filesystem mount is a 128 MiB `/tmp` tmpfs with `nosuid,nodev,noexec`. Docker failure stops execution.

For Bench, separately prepare a local image containing the reviewed OF host binary `of-rs`, Lua 5.4, `luac5.4`, `lua-cjson`, and standard shell utilities. The unit/coverage image is insufficient. Also prepare a matching upstream Core package snapshot. No wrapper command downloads or installs OF, fetches packages, or builds an image.

```sh
OF_EVIDENCE_TEST_IMAGE=of-evidence-bench:local sh scripts/test.sh bench
```

`OF_EVIDENCE_PACKAGES_DIR` defaults to the resolved directory two parents above this package: the checkout's `packages/` directory containing Core and `optional/of-evidence`. Override it with a matching full package snapshot if needed. Only Bench mounts it read-only at `/opt/of-packages`. The smoke passes this full directory to initialization without selecting or symlinking a Core subset. A test-only `cjson` decoder reads the initial `Benchfile.lock` and asserts that `packages['of-evidence']` is absent before the explicit add from `/src`.

The coverage harness uses `debug.sethook` line events against a `luac5.4 -l -p` executable-line inventory. It requires at least 80% coverage for each library module and overall. Instrumentation exists only in tests.

The Bench smoke creates a disposable organization under `/tmp`, initializes it from the full package snapshot, checks that this package was skipped, adds it locally, and checks the lock. It verifies all three exact command-name/module/target mappings and package ownership. It calls validate, assess, and topology plus an invalid-input case through direct `bench call` and checks decoded JSON values. Command-name dispatch (`evidence validate`, `evidence assess`, `evidence topology`) is checked at registration only; end-to-end dispatch by name is untested. The smoke does not enroll a machine or start services.

Verification after upstream packaging passed all 65 tests with 388/389 executable lines covered (99.74%) using the supplied unit image. A separate no-network container built the host at v2 commit `cf366e51dbdeea014295282a8027fadecd43abea` offline from checksum-verified dependencies, then passed the previous Bench smoke and the same coverage suite. Host v2.0.0-rc.2 was also verified before packaging. The full-directory optionality regression described above still requires a container run after relocation. These are local isolated checks, not a claim that GitHub Actions has run. The separate GitHub Actions workflow provisions the unit/coverage image and runs those two suites only. Bench compatibility must be checked separately with a prepared OF image; CI does not claim live integration coverage.

License: [Apache-2.0](LICENSE).
