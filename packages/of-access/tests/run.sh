#!/usr/bin/env bash
# Neutral unit & integration tests for `of-access` door compilation and per-profile
# permission downscoping for `github_app` and `jwt_exchange_rs256` Doors.
# Requires `of-rs` and `python3` in PATH (or OF_RS_BIN / PACKAGES_DIR env vars).
set -euo pipefail

OF_RS="${OF_RS_BIN:-of-rs}"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PKG_DIR="${PACKAGES_DIR:-$(cd "$SCRIPT_DIR/../.." && pwd)}"

TMP="$(mktemp -d /tmp/of-access-test.XXXXXX)"
trap 'rm -rf "$TMP"' EXIT

ORG_DIR="$TMP/acme-org"
"$OF_RS" init --project "$ORG_DIR" --org acme --packages-dir "$PKG_DIR" --apply >/dev/null

cat > "$ORG_DIR/config/access.lua" <<'LUA'
return {
  doors = {
    github = {
      kind = "github_app",
      app_id = "123456",
      installation_id = "789012",
      private_key_path = "/srv/secrets/github-app.pem",
      default_profile = "standard",
      profiles = {
        ["standard"] = {
          positions = { "*" },
          permissions = {
            actions = "read",
            contents = "write",
            pull_requests = "write",
            issues = "write",
            checks = "read",
            metadata = "read",
          },
        },
        ["actions-write"] = {
          positions = { "ci_keeper", "bot_operator" },
          permissions = {
            actions = "write",
            contents = "write",
            pull_requests = "write",
            issues = "write",
            checks = "read",
            metadata = "read",
          },
          repositories = { "acme-web", "acme-api" },
        },
      },
    },
    ["github-restricted"] = {
      kind = "github_app",
      app_id = "123456",
      installation_id = "789013",
      pem_path = "/srv/secrets/github-restricted.pem",
      profiles = {
        ["release-only"] = {
          positions = { "release_bot" },
          permissions = { contents = "write", metadata = "read" },
          repository_ids = { 101, 202 },
        },
      },
    },
    ["github-legacy"] = {
      kind = "github_app",
      app_id = "654321",
      installation_id = "999999",
      pem_path = "/srv/secrets/github-legacy.pem",
    },
    ["github-granted"] = {
      kind = "github_app",
      app_id = "654321",
      installation_id = "999998",
      pem_path = "/srv/secrets/github-granted.pem",
      positions = { "acme_dev" },
      require_grant = "release-window",
    },
    ["github-granted-profile"] = {
      kind = "github_app",
      app_id = "654321",
      installation_id = "999997",
      pem_path = "/srv/secrets/github-granted.pem",
      default_profile = "rw",
      profiles = {
        ["rw"] = { positions = { "acme_dev" }, require_grant = "release-window" },
      },
    },
    ["github-grant-only"] = {
      kind = "github_app",
      app_id = "654321",
      installation_id = "999996",
      pem_path = "/srv/secrets/github-granted.pem",
      require_grant = "release-window",
    },
    ["custom-broker"] = {
      kind = "jwt_exchange_rs256",
      issuer = "broker-app",
      pem_path = "/srv/secrets/broker.pem",
      exchange_host = "auth.example.test",
      exchange_path = "/v1/tokens",
      credential_host = "git.example.test",
      exchange_body = { audience = "default-aud" },
      profiles = {
        ["reader"] = {
          positions = { "*" },
          exchange_body = '{"scope":"read"}',
          scope_summary = "scope:read",
        },
        ["publisher"] = {
          positions = { "pkg_publisher" },
          exchange_body = { scope = "publish", dry_run = false },
          scope_summary = "scope:publish",
        },
      },
    },
  },
}
LUA

"$OF_RS" bench install --project "$ORG_DIR" >/dev/null
test "$("$OF_RS" bench check --project "$ORG_DIR")" = "ok"

python3 - "$OF_RS" "$ORG_DIR" <<'PY'
import json
import subprocess
import sys

of_rs, org_dir = sys.argv[1], sys.argv[2]

def run_cmd(verb, ctx):
    out = subprocess.check_output(
        [of_rs, "bench", "run", "--project", org_dir, verb, json.dumps(ctx)],
        text=True,
    )
    return json.loads(out)

# 1. Verify door_plan compiles profiles, canonical JSON exchange_body, scope_summary, and backward compat
plan = run_cmd("doors", {"state_dir": "/tmp/of-state"})
by_name = {d["name"]: d for d in plan["token_doors"]}
granted_doors = {"github-granted", "github-granted-profile", "github-grant-only"}
assert set(by_name.keys()) == {"github", "github-restricted", "github-legacy", "custom-broker"} | granted_doors, by_name.keys()

gh = by_name["github"]
assert gh["kind"] == "jwt_exchange_rs256"
assert gh["pem_path"] == "/srv/secrets/github-app.pem"
assert gh["default_profile"] == "standard"
assert gh["extra_headers"]["Accept"] == "application/vnd.github+json"
assert gh["extra_headers"]["X-GitHub-Api-Version"] == "2022-11-28"

std_p = gh["profiles"]["standard"]
assert std_p["positions"] == ["*"]
assert std_p["default"] is True
assert std_p["scope_summary"] == "actions:read, checks:read, contents:write, issues:write, metadata:read, pull_requests:write"
std_body = json.loads(std_p["exchange_body"])
assert std_body == {
    "permissions": {
        "actions": "read",
        "checks": "read",
        "contents": "write",
        "issues": "write",
        "metadata": "read",
        "pull_requests": "write",
    }
}
# Canonical key ordering check
assert std_p["exchange_body"] == (
    '{"permissions":{"actions":"read","checks":"read","contents":"write",'
    '"issues":"write","metadata":"read","pull_requests":"write"}}'
)

aw_p = gh["profiles"]["actions-write"]
assert aw_p["positions"] == ["ci_keeper", "bot_operator"]
assert aw_p["scope_summary"] == (
    "actions:write, checks:read, contents:write, issues:write, metadata:read, pull_requests:write "
    "(repos: acme-web, acme-api)"
)
aw_body = json.loads(aw_p["exchange_body"])
assert aw_body["permissions"]["actions"] == "write"
assert aw_body["repositories"] == ["acme-web", "acme-api"]

# Restricted profile with repository_ids
gr = by_name["github-restricted"]
rel_p = gr["profiles"]["release-only"]
assert rel_p["positions"] == ["release_bot"]
rel_body = json.loads(rel_p["exchange_body"])
assert rel_body == {"permissions": {"contents": "write", "metadata": "read"}, "repository_ids": [101, 202]}

# Legacy single-profile door without profiles stays 100% backward compatible
leg = by_name["github-legacy"]
assert leg["pem_path"] == "/srv/secrets/github-legacy.pem"
assert "profiles" not in leg or leg["profiles"] is None
assert "exchange_body" not in leg or leg["exchange_body"] is None

# Without a list the door is open to everybody; a list whose grants ran out is empty, not missing
assert "identities" not in leg or leg["identities"] is None
assert by_name["github-granted"]["identities"] == []
assert by_name["github-granted-profile"]["profiles"]["rw"]["positions"] == []
assert by_name["github-grant-only"]["identities"] == []
held = {"grants": [{"id": "release-window", "subject": "acme_dev"}]}
with_grant = {d["name"]: d for d in run_cmd("doors", {"state_dir": "/tmp/of-state", **held})["token_doors"]}
assert with_grant["github-granted"]["identities"] == ["acme_dev"]
assert with_grant["github-granted-profile"]["profiles"]["rw"]["positions"] == ["acme_dev"]
assert with_grant["github-grant-only"]["identities"] == []
for position, ctx, expected in [
    ("acme_dev", {}, set()),
    ("acme_dev", held, {"github-granted", "github-granted-profile"}),
    ("ci_keeper", held, set()),
]:
    got = set(run_cmd("access", {"position": position, **ctx})["profiles"]) & granted_doors
    assert got == expected, (position, ctx, got)

# Generic jwt_exchange_rs256 with string and table exchange_body
cb = by_name["custom-broker"]
assert json.loads(cb["exchange_body"]) == {"audience": "default-aud"}
assert cb["profiles"]["reader"]["exchange_body"] == '{"scope":"read"}'
assert cb["profiles"]["reader"]["scope_summary"] == "scope:read"
assert json.loads(cb["profiles"]["publisher"]["exchange_body"]) == {"dry_run": False, "scope": "publish"}
assert cb["profiles"]["publisher"]["scope_summary"] == "scope:publish"

# 2. Verify resolve_position: exact match wins over "*", unauthorized denied, legacy still works
res_ci = run_cmd("access", {"position": "ci_keeper"})
assert res_ci["profiles"]["github"]["profile"] == "actions-write"
assert res_ci["profiles"]["github"]["identity"] == "ci_keeper"
assert "actions:write" in res_ci["profiles"]["github"]["scope_summary"]
assert "github-restricted" not in res_ci["profiles"], "unauthorized position must be denied"
assert res_ci["profiles"]["github-legacy"]["profile"] == "default"
assert res_ci["profiles"]["custom-broker"]["profile"] == "reader"

res_dev = run_cmd("access", {"position": "acme_dev"})
assert res_dev["profiles"]["github"]["profile"] == "standard"
assert res_dev["profiles"]["github"]["identity"] == "default"
assert "actions:read" in res_dev["profiles"]["github"]["scope_summary"]
assert "github-restricted" not in res_dev["profiles"]
assert res_dev["profiles"]["github-legacy"]["profile"] == "default"

res_rel = run_cmd("access", {"position": "release_bot"})
assert res_rel["profiles"]["github"]["profile"] == "standard"
assert res_rel["profiles"]["github-restricted"]["profile"] == "release-only"
assert res_rel["profiles"]["github-restricted"]["identity"] == "release_bot"

res_pub = run_cmd("access", {"position": "pkg_publisher"})
assert res_pub["profiles"]["custom-broker"]["profile"] == "publisher"
assert res_pub["profiles"]["custom-broker"]["identity"] == "pkg_publisher"

# 3. Verify render_host protects both pem_path and private_key_path
host_art = run_cmd("access-render", {})
prot = set(host_art["protected_paths"])
for p in [
    "/srv/secrets/github-app.pem",
    "/srv/secrets/github-restricted.pem",
    "/srv/secrets/github-legacy.pem",
    "/srv/secrets/broker.pem",
]:
    assert p in prot, f"expected protected path {p} in {prot}"

# 4. Verify `of-rs door list` renders resolved profile + scope_summary and hides restricted doors & secrets
def door_list_json(pos):
    out = subprocess.check_output(
        [of_rs, "door", "list", "--project", org_dir, "--position", pos, "--json"],
        text=True,
    )
    return json.loads(out)

dl_ci = {d["door"]: d for d in door_list_json("ci_keeper")["doors"]}
assert dl_ci["github"]["profiles"][0]["name"] == "actions-write"
assert "actions:write" in dl_ci["github"]["profiles"][0]["scope_summary"]
assert "github-restricted" not in dl_ci

dl_dev = {d["door"]: d for d in door_list_json("acme_dev")["doors"]}
assert dl_dev["github"]["profiles"][0]["name"] == "standard"
assert "actions:read" in dl_dev["github"]["profiles"][0]["scope_summary"]
assert "github-restricted" not in dl_dev

dl_table = subprocess.check_output(
    [of_rs, "door", "list", "--project", org_dir, "--position", "ci_keeper"],
    text=True,
)
assert "actions-write" in dl_table
assert "actions:write" in dl_table
assert "/srv/secrets/" not in dl_table

print("ALL OF-ACCESS TESTS PASSED")
PY
