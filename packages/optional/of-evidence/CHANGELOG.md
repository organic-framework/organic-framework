# Changelog

## 0.1.0 — OF v2-only synthetic MVP

- Strict bounded allowlisted evidence-envelope validation.
- Source-family deduplication, parent-chain consistency and cycle checks.
- Coverage and sampling-contract distinctions; missing evidence is not zero.
- Supported/contested/insufficient assessment with explicit evidence basis and layers.
- Right-censored open episode summaries.
- Conservative measured dependency projection for the existing topology DSM with separate provenance and original relation direction.
- Explicit trusted diagnose attachment helper; no automatic bridges.
- Container unit tests, executable-line coverage, and a Bench smoke.
- Optional package placement under `packages/optional/of-evidence`; full-directory initialization must skip it before explicit registration.

Verified hosts: OF v2.0.0-rc.2 and v2 branch commit `cf366e51dbdeea014295282a8027fadecd43abea`, through isolated offline-container Bench calls. The existing 65 tests passed with 388/389 executable lines covered (99.74%). The relocation and full-directory optionality regression await a container run. GitHub CI execution is not claimed. Package version is independent of host version. The `of-evidence/1` namespace identifies the data format. No v1 runtime support.
