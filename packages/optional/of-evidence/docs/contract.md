# Implementation reference

This file describes the implemented API, validation bounds, and trust boundaries of package 0.1.0.

## Envelope

Every collection is required, including empty collections. Every record rejects unknown keys. Optional fields must be absent, not an explicit sentinel. `schema_version` must equal `of-evidence/1`. This namespace identifies the data format, not the OF v1 runtime.

| Record | Required fields | Optional fields |
| --- | --- | --- |
| envelope | `schema_version`, `window`, `contracts`, `sources`, `episodes`, `observations`, `findings`, `relationships` | none |
| window | `start_ts`, `end_ts`, `as_of` | none |
| contract | `id`, `mode`, `observed_n`, `complete`, `missing_reason` | `population_n` |
| source | `id`, `contract_id`, `origin_family_id` | `parent_id` |
| episode | `id`, `start_ts` | `end_ts` |
| observation | `id`, `source_id`, `episode_id`, `event_ts`, `layer`, `basis` | none |
| finding | `id`, `support_ids`, `contradict_ids`, `claim_scope` | none |
| relationship | `id`, `from_id`, `to_id`, `kind`, `observation_ids` | none |

All IDs and references match `^[A-Za-z0-9][A-Za-z0-9:_.-]*$`, length 1–96 bytes. IDs are unique within each collection; namespaces across collections are separate. Relationship entities are opaque IDs, not references to source or episode records. Self edges are invalid.

| Field | Allowed values |
| --- | --- |
| mode | `census`, `sample`, `targeted` |
| missing_reason | `ok`, `no_access`, `not_searched`, `not_observed`, `extraction_error`, `budget_truncated` |
| layer | `rule_declared`, `action_observed`, `outcome_verified` |
| basis | `declared`, `imported`, `measured`, `inferred` |
| claim_scope | `episode`, `population` |
| kind | `blocks`, `handoff`, `cochange`, `communicates` |

Timestamps and coverage counts are nonnegative safe integers, at most `9007199254740991`. `start_ts < end_ts <= as_of` for windows. An observation must be inside both the half-open window and its episode, including the completed episode's end boundary. Episodes can begin before the window. Completed episodes satisfy `start_ts <= end_ts <= as_of`; open episodes satisfy `start_ts <= as_of`.

A known population bounds observed coverage. A complete census requires a known population and equal counts. Any missing reason other than `ok` requires `complete=false`. Incomplete coverage can have reason `ok`; it remains inapplicable to population inference.

Parent links must exist, be acyclic, retain one declared family throughout the chain, and have at most 64 nodes including the child. Observation refs in findings and relationships must exist and be unique within each list. A finding cannot both support and contradict the same observation. Relationships require nonempty evidence. Findings can have empty support.

## Bounds and errors

Hard caps are 2000 rows per collection, 2000 refs per list, 64 source-chain nodes, 100000 recursively visited key/value pairs in the whole envelope, and table nesting depth at most 8. These are also the defaults. Strings are at most 96 bytes. The combined entry budget can reject an envelope even when each collection is below its row limit. Processing is bounded by these limits; it does not truncate input.

`schema.validate(envelope, limits?)` permits a plain limits table with `rows`, `refs`, `source_depth`, and `entries`. Every override must be a positive integer no greater than its default. It can only tighten validation. Analytics use the fixed defaults. `topology.project(envelope, opts?)` accepts only absent options or a plain empty table. No option can widen evidence admission.

Entry-budget exhaustion fails structural preflight with `limit_exceeded` at `$`, without payload values. Row and ref limits also return `limit_exceeded` at their collection/list paths before duplicate or reference checks. Inputs with metatables, cycles, unsupported values, excess nesting, oversized strings, or nonfinite numbers fail structural preflight with `unsafe_input`. Structural errors stop before reference validation. Errors contain only stable codes and schema paths, sorted by path then code. Unknown field names use `.$unknown`, so a raw key is not echoed. Diagnostics can contain more than one error at the same path.

Invalid assessment or projection returns only `ok=false` and `errors`; there are no partial findings or edges. Nil input returns `invalid_envelope`. Invalid limit settings return `invalid_limits`; unsupported projection options return `invalid_options`.

## Assessment

Findings, episodes, and coverage rows sort by ID. Finding reference lists and reason lists sort lexically. Each finding reports:

- `id`, `status`, `support_family_count`, `contradict_family_count`.
- Copied `support_ids`, `contradict_ids`.
- `basis_counts` with all four basis keys and `layer_counts` with all three layer keys. These count supporting observations, not independent families or contradiction observations.
- `reason_codes`, including claim cautions when applicable.

Status precedence is contradiction, fewer than two support families, declared empty supporting population, unmet population requirements, then supported. Contradiction is contested even with no supports. Multiple sources in one declared family count once. Support is conditional on collector attestations and never claims mathematical independence.

Non-measured basis contributes `declared_claim`, `imported_claim`, or `inferred_claim`. Rule-declared evidence contributes `rule_declared_support`. Status failures use `contradicted`, `fewer_than_two_families`, `empty_population`, or `population_requirements_not_met`. The first applicable status failure is reported; caution codes are retained. Episode-scope support may include claims, but population scope cannot.

Each episode returns `right_censored` and exactly one duration field: completed `duration_seconds`, or open `duration_lower_bound_seconds` at the explicit `as_of`. Zero durations are retained. There is no aggregate duration average.

Each coverage row preserves `id`, `mode`, optional `population_n`, `observed_n`, `complete`, and `missing_reason`. `population_applicable` requires a complete, nonempty census with matching observed count and `missing_reason='ok'`. `reason_codes` distinguish unknown population, empty population, non-census mode, incompleteness, and explicit missing reasons. Applicability describes the collection contract only; observation basis/layer and family requirements still apply to findings.

`limitations` contains static caution codes covering collector-attested families/coverage, claims, privacy, and lack of causal inference.

## Trusted attachment boundary

`evidence.attach(envelope, upstream_findings)` returns `{ok,errors,findings}`. It first validates and assesses the envelope. For valid input it copies the upstream array, sorts records by ID, and writes only each record's `.evidence` assessment. Original records and nested tables are untouched. Known IDs match envelope findings. Unknown IDs receive a full empty assessment with `insufficient_data` and `unknown_finding_id`.

The upstream array is a trusted adapter boundary, not an envelope. Each row needs a unique opaque `id`. Arbitrary text and fields, including severity/fix/message, are preserved. Existing `.evidence` is replaced. Do not pass untrusted source text through this boundary as a sanitization method.

For safe copying, the adapter rejects cycles, metatables, unsupported types, nonfinite numbers, malformed root arrays, more than 2000 records, depth above 8, more than 100000 copied pairs, strings above 16384 bytes, and more than 1048576 copied string bytes including keys. Nested keys must be strings or integer indices 1–2000. Failure returns `invalid_upstream` without copying records to the output. Invalid envelopes never echo upstream or envelope text.

## Topology projection

Every relationship must have only measured action/outcome support and no support contract declaring an empty population. `communicates` is excluded. Mixed evidence excludes the entire relationship; it is never silently reduced to a qualifying subset. The static `mixed_support_excluded` limitation reports this conservative policy on every valid projection, including empty output. Exclusion precedence is `communicates`, `non_measured_support`, `rule_declared_support`, `empty_population`. Exclusions sort by relation ID.

`edges` contains only `{a,b,weight}` with `a < b`, sorted by `(a,b)`. Weight counts distinct `(kind,origin_family_id)` across every included relationship for that unordered pair. Pair keys are stored separately, so ID delimiters cannot merge pairs. Weights do not represent proven independence, causality, or savings.

`edge_evidence` has one row per included relation: `id`, original directed `a` and `b`, `kind`, copied `window` including `as_of`, `basis_counts`, sorted distinct `source_ids`, `observation_ids`, `origin_family_ids`, and `support_n` equal to the number of unique families. These rows sort by `(a,b,kind,id)`. Repeated observations still affect the metadata's observation counts only once per validated reference list; repeated relations do not increase edge weight for an existing kind/family.

Keep this metadata separate when adapting `edges` to of-org-topology. The package registers no automatic adapter or optimizer. Empty edges remain valid and do not assert all entities are independent.

## Isolation and evidence

The production library consists only of [schema.lua](../lib/schema.lua), [evidence.lua](../lib/evidence.lua), and [topology.lua](../lib/topology.lua). It does not access clocks, files, processes, network, credentials, or telemetry. Test-only instrumentation and fixture encoders can use IO/debug inside the unprivileged isolated container.

Use the container wrapper as described in [README.md](../README.md). Unit and coverage tests need Lua 5.4 and the test-only `lua-cjson` dependency, but no OF binary. The Bench smoke requires a separately prepared OF image and full package snapshot. It initializes from the full package directory and parses the initial lock with test-only `cjson` to assert that `of-evidence` is absent before explicit registration.

Host v2.0.0-rc.2 and v2 branch commit `cf366e51dbdeea014295282a8027fadecd43abea` have been verified through isolated offline-container Bench calls. The existing 65 tests passed with 388/389 executable lines covered (99.74%). The relocation and full-directory optionality regression await a container run. GitHub CI execution is not claimed.
