#!/usr/bin/env bash
# Neutral unit tests for `of-views` pure-Lua ask projector (`lib/asks.lua`).
# Requires `of-rs` and `python3` in PATH (or OF_RS_BIN / PACKAGES_DIR env vars).
set -euo pipefail

OF_RS="${OF_RS_BIN:-of-rs}"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PKG_DIR="${PACKAGES_DIR:-$(cd "$SCRIPT_DIR/../.." && pwd)}"

TMP="$(mktemp -d /tmp/of-views-test.XXXXXX)"
trap 'rm -rf "$TMP"' EXIT

ORG_DIR="$TMP/acme-org"
"$OF_RS" init --project "$ORG_DIR" --org acme --packages-dir "$PKG_DIR" --apply >/dev/null
if ! grep -Fq 'package "of-views"' "$ORG_DIR/Benchfile"; then
  printf 'package "of-views" { path = "%s/of-views" }\n' "$PKG_DIR" >> "$ORG_DIR/Benchfile"
  "$OF_RS" bench install --project "$ORG_DIR" >/dev/null
fi
"$OF_RS" bench check --project "$ORG_DIR" >/dev/null

python3 - "$OF_RS" "$ORG_DIR" <<'PY'
import json
import subprocess
import sys

of_rs, org_dir = sys.argv[1], sys.argv[2]

def project(events):
    out = subprocess.check_output(
        [of_rs, "bench", "call", "--project", org_dir, "of-views", "lib.asks", "project_and_group", json.dumps([events])],
        text=True,
    )
    return json.loads(out)

# 1. Reassigning a session-bound ask without an explicit target session MUST update position,
#    clear stale session_id/session, and detach open_by_session so ending the old session
#    (or human prompt in the old session) does NOT expire or close the transferred card.
res1 = project([
    {
        "event_id": "ask-1",
        "ts": "2026-12-01T10:00:00Z",
        "org": "acme",
        "name": "of.agent_question",
        "position": "pos_old",
        "session_id": "ses-old-1",
        "payload": {
            "source": "pane",
            "text": "Proceed with deployment?",
            "ref": "AC-1",
        },
    },
    {
        "event_id": "reas-1",
        "ts": "2026-12-01T10:01:00Z",
        "org": "acme",
        "name": "of.ask_reassigned",
        "position": "acme_org",
        "payload": {
            "ask_id": "ask-1",
            "from_position": "pos_old",
            "to_position": "pos_new",
            "reason": "handover",
        },
    },
    {
        "event_id": "hp-old-1",
        "ts": "2026-12-01T10:02:00Z",
        "org": "acme",
        "name": "of.human_prompt",
        "position": "pos_old",
        "session_id": "ses-old-1",
        "payload": {"origin": "human"},
    },
    {
        "event_id": "end-old-1",
        "ts": "2026-12-01T10:03:00Z",
        "org": "acme",
        "name": "of.session_end",
        "position": "pos_old",
        "session_id": "ses-old-1",
        "payload": {},
    },
])
asks1 = {a["event_id"]: a for a in res1["asks"]}
a1 = asks1["ask-1"]
assert a1["position"] == "pos_new", f"expected pos_new, got {a1}"
assert a1["reassigned_from"] == "pos_old", f"expected reassigned_from=pos_old, got {a1}"
assert a1.get("session_id") is None, f"stale session_id must be cleared on transfer: {a1}"
assert a1.get("session") is None, f"stale session must be cleared on transfer: {a1}"
assert a1["state"] == "open", f"transferred card must remain open after old session ends: {a1}"
assert a1["reassigned_reason"] == "handover"

# 2. Reassigning WITH an explicit target session detaches from the old session and binds to the new one.
res2 = project([
    {
        "event_id": "ask-2",
        "ts": "2026-12-01T11:00:00Z",
        "org": "acme",
        "name": "of.agent_question",
        "position": "pos_old",
        "session_id": "ses-old-2",
        "payload": {
            "source": "pane",
            "text": "Approve rollback?",
            "ref": "AC-2",
        },
    },
    {
        "event_id": "reas-2",
        "ts": "2026-12-01T11:01:00Z",
        "org": "acme",
        "name": "of.ask_reassigned",
        "position": "acme_org",
        "payload": {
            "ask_id": "ask-2",
            "from_position": "pos_old",
            "to_position": "pos_new",
            "session": "ses-new-2",
        },
    },
    {
        "event_id": "end-old-2",
        "ts": "2026-12-01T11:02:00Z",
        "org": "acme",
        "name": "of.session_end",
        "position": "pos_old",
        "session_id": "ses-old-2",
        "payload": {},
    },
])
a2 = res2["asks"][0]
assert a2["position"] == "pos_new"
assert a2.get("session_id") == "ses-new-2", f"expected session_id=ses-new-2, got {a2}"
assert a2["state"] == "open", f"old session end must not expire card moved to new session: {a2}"

# Ending the NEW session DOES expire the non-declared pane ask now attached to ses-new-2.
res2b = project([
    {
        "event_id": "ask-2",
        "ts": "2026-12-01T11:00:00Z",
        "org": "acme",
        "name": "of.agent_question",
        "position": "pos_old",
        "session_id": "ses-old-2",
        "payload": {"source": "pane", "text": "Approve rollback?", "ref": "AC-2"},
    },
    {
        "event_id": "reas-2",
        "ts": "2026-12-01T11:01:00Z",
        "org": "acme",
        "name": "of.ask_reassigned",
        "position": "acme_org",
        "payload": {"ask_id": "ask-2", "to_position": "pos_new", "session": "ses-new-2"},
    },
    {
        "event_id": "end-new-2",
        "ts": "2026-12-01T11:03:00Z",
        "org": "acme",
        "name": "of.session_end",
        "position": "pos_new",
        "session_id": "ses-new-2",
        "payload": {},
    },
])
a2b = res2b["asks"][0]
assert a2b["state"] == "expired", f"new session end should expire transferred pane ask: {a2b}"

# 3. Declared ask transferred to pos_new also clears stale session_id and stays open for owner grouping.
res3 = project([
    {
        "event_id": "ask-3",
        "ts": "2026-12-01T12:00:00Z",
        "org": "acme",
        "name": "of.agent_question",
        "position": "pos_old",
        "session_id": "ses-old-3",
        "payload": {"detected_by": "declared", "text": "Ship release?", "ref": "AC-3"},
    },
    {
        "event_id": "reas-3",
        "ts": "2026-12-01T12:01:00Z",
        "org": "acme",
        "name": "of.ask_reassigned",
        "position": "acme_org",
        "payload": {"ask_id": "ask-3", "to_position": "pos_new"},
    },
])
a3 = res3["asks"][0]
assert a3["position"] == "pos_new"
assert a3.get("session_id") is None
assert a3["state"] == "open"
assert res3["groups"][0]["who"] == ["pos_new"]

print("ALL OF-VIEWS TESTS PASSED")
PY
