#!/usr/bin/env bash
# Neutral unit & integration tests for `of-guard` deterministic PreToolUse rules:
# OF-SECRET-DIFF, OF-SECRET-DUMP, and core path/command/door rules.
# Requires `of-rs` and `python3` in PATH (or OF_RS_BIN / PACKAGES_DIR env vars).
set -euo pipefail

OF_RS="${OF_RS_BIN:-of-rs}"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PKG_DIR="${PACKAGES_DIR:-$(cd "$SCRIPT_DIR/../.." && pwd)}"

TMP="$(mktemp -d /tmp/of-guard-test.XXXXXX)"
trap 'rm -rf "$TMP"' EXIT

ORG_DIR="$TMP/acme-org"
"$OF_RS" init --project "$ORG_DIR" --org acme --packages-dir "$PKG_DIR" --apply >/dev/null
"$OF_RS" bench check --project "$ORG_DIR" >/dev/null

python3 - "$OF_RS" "$ORG_DIR" <<'PY'
import json
import subprocess
import sys

of_rs, org_dir = sys.argv[1], sys.argv[2]

def evaluate(event, rules=None, grants=None, ctx=None):
    args = [
        event,
        rules if rules is not None else {},
        grants if grants is not None else [],
        ctx if ctx is not None else {"home": "/home/agent", "cwd": "/work/repo", "position": "acme_dev"},
    ]
    out = subprocess.check_output(
        [of_rs, "bench", "call", "--project", org_dir, "of-guard", "lib.guard", "evaluate", json.dumps(args)],
        text=True,
    )
    return json.loads(out)

def check_bash(cmd, rules=None, ctx=None):
    return evaluate({"tool": "Bash", "input": {"command": cmd}}, rules=rules, ctx=ctx)

passed = 0

def assert_deny(cmd, expected_rule, hint_substr=None, rules=None, ctx=None):
    global passed
    res = check_bash(cmd, rules=rules, ctx=ctx)
    assert res.get("decision") == "deny", f"expected DENY ({expected_rule}) for `{cmd}`, got {res}"
    assert res.get("rule") == expected_rule, f"expected rule {expected_rule} for `{cmd}`, got {res}"
    if hint_substr:
        assert hint_substr in res.get("reason", ""), f"expected hint {hint_substr!r} in reason for `{cmd}`, got {res}"
    passed += 1

def assert_allow(cmd, rules=None, ctx=None):
    global passed
    res = check_bash(cmd, rules=rules, ctx=ctx)
    assert res.get("decision") == "allow", f"expected ALLOW for `{cmd}`, got {res}"
    passed += 1

# =============================================================================
# 1. OF-SECRET-DIFF: secret-bearing filenames (DENY)
# =============================================================================
for cmd in [
    "git diff .env",
    "git diff HEAD~1 -- config/.env.production",
    "git show HEAD:.env",
    "git show HEAD~1:deploy/secrets.yaml",
    "git show HEAD -- certs/server.pem",
    "git diff -- tls/private.key",
    "git log -p -- deploy/secrets.yaml",
    "git log --patch -- infra/terraform.tfstate",
    "git diff -- infra/prod.tfvars",
    "git diff -- keys/id_ed25519",
    "git diff -- keys/id_rsa",
    "git diff -- config/credentials.json",
    "git diff -- auth/service.token",
    "git -C /work/repo diff -- .env.local",
    "bash -c 'git diff -- .env'",
]:
    assert_deny(cmd, "OF-SECRET-DIFF", "--stat")

# =============================================================================
# 2. OF-SECRET-DIFF: metadata-only & non-secret code files (ALLOW)
# =============================================================================
for cmd in [
    "git diff",
    "git diff --stat .env",
    "git diff --name-only config/.env.production",
    "git diff --name-status deploy/secrets.yaml",
    "git diff --numstat credentials.json",
    "git diff --shortstat keys/id_ed25519",
    "git diff --summary certs/server.pem",
    "git show --stat HEAD -- .env",
    "git log -n 5 --oneline",
    "gh pr diff 42 --name-only",
    # Code files must NOT false-positive
    "git diff packages/of-guard/tests/secret_guard_test.lua",
    "git diff src/token_cache.rs",
    "git show HEAD -- src/credentials.rs",
    "git diff -- keys/id_ed25519.pub",
]:
    assert_allow(cmd)

# =============================================================================
# 3. OF-SECRET-DIFF: piped removed-line secret greps (DENY vs ALLOW)
# =============================================================================
for cmd in [
    "git diff | grep -E '^-.*token'",
    "git diff HEAD~1 | grep -E '^[-+].*api_key'",
    "git show HEAD | rg '^-.*secret'",
    "git log -p -n 3 | awk '/^-.*password/'",
    "gh pr diff 42 | egrep '^-.*bearer'",
    "of-rs door env github GH_TOKEN -- gh pr diff 42 | grep -E '^-.*token'",
    "bash -c \"git diff HEAD~1 | grep -E '^-.*private_key'\"",
    "git diff 2>&1 | grep -E '^-.*passwd'",
    "git diff | grep '^-' | grep -i token",
    "git diff | head -n 100 | grep -E '^[+-].*key'",
]:
    assert_deny(cmd, "OF-SECRET-DIFF", "grep -c")

for cmd in [
    "git diff | grep -c '^-.*token'",
    "git diff | grep -Ec '^-.*secret'",
    "git diff | grep --count -E '^[-+].*api_key'",
    "git diff | rg --count '^-.*password'",
    "git diff | grep -E '^\\+[^+].*token'",
    "git diff | grep -E '^\\+.*secret'",
    "git diff | grep -E '^-.*TODO'",
    "git diff && grep -E '^-.*token' notes.txt",
    "git diff --stat | grep -E '^-.*token'",
    "git diff | grep '^-' | grep -c token",
]:
    assert_allow(cmd)

# =============================================================================
# 4. OF-SECRET-DUMP: kubectl secret dumps (DENY vs ALLOW)
# =============================================================================
for cmd in [
    "kubectl get secret db-creds -o yaml",
    "kubectl -n prod get secrets -o=json",
    "kubectl get secret/db-creds --output=yaml",
    "kubectl get secret db-creds --output json",
    "kubectl get secret db-creds -oyaml",
    "kubectl get secret db-creds -o go-template='{{.data}}'",
    "kubectl get secret db-creds -o=go-template='{{.data.pass}}'",
    "kubectl get secret db-creds --template='{{.data}}'",
    "kubectl get secret db-creds -o jsonpath='{.data.password}'",
    "kubectl get secret db-creds -o jsonpath='{.}'",
    "kubectl get pods,secrets -o yaml",
    "sh -c 'kubectl get secret db-creds -o json'",
]:
    assert_deny(cmd, "OF-SECRET-DUMP", "describe secret")

for cmd in [
    "kubectl get secrets",
    "kubectl -n prod get secret db-creds --no-headers",
    "kubectl get secret db-creds -o name",
    "kubectl get secret db-creds --output=name",
    "kubectl get secret db-creds -o jsonpath='{.metadata.name}'",
    "kubectl get secrets -o=jsonpath='{.items[*].metadata.name}'",
    "kubectl describe secret db-creds",
    "kubectl get pods -o yaml",
]:
    assert_allow(cmd)

# =============================================================================
# 5. OF-SECRET-DUMP: docker / podman inspect (DENY vs ALLOW)
# =============================================================================
for cmd in [
    "docker inspect my-app",
    "podman inspect my-app",
    "docker container inspect my-app",
    "podman container inspect my-app",
    "docker inspect --format '{{.Config.Env}}' my-app",
    "docker inspect -f '{{.Config.Env}}' my-app",
    "podman inspect --format='{{range .Config.Env}}{{println .}}{{end}}' my-app",
    "docker inspect --format '{{json .}}' my-app",
    "bash -c 'docker inspect my-app'",
]:
    assert_deny(cmd, "OF-SECRET-DUMP", "{{.State.Status}}")

for cmd in [
    "docker inspect --format '{{.State.Status}}' my-app",
    "docker inspect -f '{{.Image}}' my-app",
    "podman inspect --format='{{.Id}}' my-app",
    "docker container inspect --format '{{.Config.Image}}' my-app",
    "docker network inspect bridge",
    "docker volume inspect data-vol",
    "docker inspect --help",
]:
    assert_allow(cmd)

# =============================================================================
# 6. Existing of-guard rules regression (deny_read, deny_write, allow_from_door)
# =============================================================================
custom_rules = {
    "deny_read": ["~/.ssh/**", "/srv/secrets/**"],
    "deny_write": ["/etc/managed/**"],
    "command_rules": [
        {
            "id": "ACME-CLI-GH",
            "cmd": "gh",
            "allow_from_door": "github",
            "reason": "position not authorized for gh",
        },
        {
            "id": "G8",
            "cmd": ["echo", "printenv"],
            "secret_var": True,
            "reason": "printing secret var denied",
        },
    ],
}
access_cfg = {
    "doors": {
        "github": {
            "kind": "github_app",
            "profiles": {
                "standard": {"positions": ["acme_dev"]},
                "ci": {"positions": ["acme_ci"]},
            },
        }
    }
}
ctx_dev = {"home": "/home/agent", "cwd": "/work/repo", "position": "acme_dev", "configs": {"config/access.lua": access_cfg}}
ctx_unauth = {"home": "/home/agent", "cwd": "/work/repo", "position": "acme_guest", "configs": {"config/access.lua": access_cfg}}

r_read = evaluate({"tool": "Read", "input": {"file_path": "~/.ssh/id_ed25519"}}, rules=custom_rules, ctx=ctx_dev)
assert r_read["decision"] == "deny" and r_read["rule"] == "G2", r_read
passed += 1

r_write = evaluate({"tool": "Write", "input": {"file_path": "/etc/managed/app.toml"}}, rules=custom_rules, ctx=ctx_dev)
assert r_write["decision"] == "deny" and r_write["rule"] == "G21", r_write
passed += 1

assert_deny("cat /srv/secrets/app.pem", "G5", rules=custom_rules, ctx=ctx_dev)
assert_deny("sed -i 's/a/b/' /etc/managed/app.toml", "G21", rules=custom_rules, ctx=ctx_dev)
assert_deny("echo $API_SECRET", "G8", rules=custom_rules, ctx=ctx_dev)
assert_deny("gh pr list", "ACME-CLI-GH", rules=custom_rules, ctx=ctx_unauth)
assert_allow("gh pr list", rules=custom_rules, ctx=ctx_dev)

print(f"ALL OF-GUARD TESTS PASSED ({passed} assertions)")
PY
