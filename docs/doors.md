# Zero-Secret Doors (`of-access` + `of-supervisor`)

In OF v2, external credentials never enter agent sandboxes or harness config files (`~/.codex/`, `~/.claude/`). Every organization declares its external integrations once in `config/access.lua` (compiled by the pure-Lua `of-access` Bench package), and `of-supervisor` exposes zero-secret local **Doors** with per-position tokens and SQLite audit logging (`~/.local/state/of/stores/<org>.db`).

## Door Primitives

### 1. `kube` / `http_proxy` (REST, Watch, SPDY `port-forward`, WebSocket `exec`)
- **Use for:** Kubernetes APIs and internal TLS REST endpoints needing per-position Bearer tokens.
- **Transport:** `bind = "unix:~/.local/state/of/doors/k8s.sock"` (`0600`, zero host TCP ports). Emits zero-secret per-position client configs with path-prefix tokens (`/d/<door_token>`). Clients inside isolated network namespaces bridge to the Unix socket via `of-rs door bridge`.
- **Audit event:** `of.door_request` (`actor`, `door`, `profile`, `method`, `path`).

### 2. `github_app` / `jwt_exchange_rs256` (Short-Lived Token Broker)
- **Use for:** Non-admin GitHub Apps or any RS256 JWT → Bearer exchange.
- **Transport:** `doors.sock` (`0600`). Mints and caches short-lived tokens strictly in supervisor RAM (zero token files or refresh timers on disk).
- **Client usage:**
  - `git` credential helper: `of-rs door credential <name>`
  - CLI wrapper: `of-rs door env <name> GH_TOKEN --deny-subcmd "auth token" -- /usr/bin/gh "$@"`
- **Audit event:** `of.door_token_mint`.

**Who is let in:** a door, or its default profile, that declares no `positions` serves everybody. A declared list that is empty lets nobody in, also when it became empty because the grants of its positions ran out. A `require_grant` without a list lets nobody in: name the positions.

### 3. `ssh_door` / `exec_door` (Scoped Remote Execution & Streaming SSH Transport)
- **Use for:** Allowlisted remote commands, piped binary streams (`tar | ssh`, `gzip`), `rsync`, `scp -O`, and Ansible playbooks over SSH with pinned `known_hosts`, `SSH_AUTH_SOCK=""`, and `OF_AUTOMATION=1`.
- **Privilege separation:** Declare separate doors for separate privilege levels — for example `ssh` (read-only fleet diagnostics) vs `ssh-gw` (gateway write) vs `ssh-ops` (service host write). Supports per-host `user@ip` entries in `hosts`.
- **Client usage:**
  - Single-command RPC: `of-rs door exec <door> <target> -- <command>` (auto-resolves `~/.local/state/of/doors/<door>/<OF_POSITION>.token`).
  - Streaming SSH-compatible transport (8-bit clean stdin/stdout/stderr, drop-in for `RSYNC_RSH`, `ANSIBLE_SSH_EXECUTABLE`, `scp -O -S`, and binary pipes): `of-rs door ssh <door> [ssh-opts...] <target> <command...>` (client-supplied `-i`/`-l`/`-o`/`user@` are safely ignored because the supervisor enforces the profile's own key, user, pinned `known_hosts`, and host allowlist).
- **Audit event:** `of.door_exec` (`actor`, `door`, `profile`, `target`, `host`, `cmd`, `exit_code`, plus `stream`, `bytes_in`, `bytes_out` for streaming sessions).

### 4. `mcp_door` (Audited Remote/Local MCP Proxy with OAuth Auto-Refresh & Tool Policy)
- **Use for:** Any HTTP/SSE MCP server (accounting, observability, chat, issue trackers, workflow engines).
- **Capabilities:**
  - Holds `oauth_file` (`0600`, automatically refreshes `refresh_token` and atomically persists rotated tokens; supplies `server_url` or use `upstream_url`) or `bearer_token_file` (requires explicit `upstream_url = "https://..."`) strictly outside agent sandboxes.
  - Exposes restart-stable per-position local URLs (`http://127.0.0.1:<port>/d/<door_token>`) so harnesses hold zero upstream URLs or tokens.
  - Enforces `allow_tools` and `deny_tools` globs on both `tools/list` (hiding disallowed tools) and `tools/call` (returning JSON-RPC `-32001`).
- **Audit event:** `of.door_mcp_call` (`actor`, `door`, `profile`, `method`, `tool`, `status`, `decision`).

## Adding or Removing an Identity Without a Restart

A restart of `of-rs up` closes every open door connection, for everybody. To change only who may use a door, change its lists in `config/access.lua`, run `of-rs bench install`, and send the process `SIGHUP`:

```bash
systemctl --user reload of-supervisor.service
# A unit without ExecReload:
systemctl --user kill -s HUP --kill-whom=main of-supervisor.service
```

The process reads `Benchfile.lock` and the active grants again, evaluates the same verified package as at start, and gives each open door its new lists. The log has one line per door: its name, how many identities it serves, and how many were added, removed or given another profile.

**What a reload changes:** which identities each open door has, and which of the door's profiles each of them gets. A new identity gets its token and client files; the token of an identity that has one stays the same. An identity that is on no list any more loses its files (`.token`, `.url`, `.kubeconfig`), so if it comes back it gets a new token. HTTP proxies read their profiles' credentials again.

**What needs a restart:**
- anything else about a door: its bind address or socket, upstream, CA, headers, method and path policy, a profile's tools, hosts or scope, a new or removed profile. Such a door stays exactly as it is, its old lists included, and the log names it. Remove an identity in a change of its own, not together with such an edit;
- a new door, and closing a door that is no longer declared;
- a new token for an identity that has one, and a changed credential of an MCP door.

**When something is wrong, the old lists stay:**
- the lock cannot be read, a package does not match it, a grant fails its check or the manifest is invalid: nothing changes, and one line says so;
- a profile's credential cannot be loaded: that profile keeps the identities it had, except those the manifest no longer names, and takes no new ones;
- a door or a profile was left as it is: the files of everybody it still serves stay;
- a token door's list runs empty: nobody is let in, now and at the next start. If the list is taken out of the door altogether, the reload lets nobody in either, but the next start opens the door to everybody.

**A removed identity** is refused on every new connection and every new request. What it already has goes on until it ends: an open HTTP proxy connection, a running event stream or remote command, and a short-lived token that a token door handed out, until that token expires. Restart the process, and revoke the token at its issuer, when access must end at once.

**Files of removed identities** go at every start and every reload that could read the lock and the active grants. A door removes only what it wrote itself: a file of these three kinds with a door token in it, in the folder it hands its files out in. The folder of a door that is no longer declared is not looked at; remove it by hand.

**Two organizations on one machine, under one user,** share `~/.local/state/of` and with it the folder of every door that has the same name in both, and the files there count as old for the organization that does not name them. Start each `of-rs up` with a state folder of its own (`--state-dir`), or give such doors folders of their own (`emit_tokens_dir`, `emit_client_configs_dir`).

`SIGHUP` used to end the process, and no longer does, also when the terminal it runs in is closed. Stop it with Ctrl-C or `SIGTERM`.

## Declarative Harness Profile Compilation (`of-sync-profiles`)

Once `of-supervisor` is running and has emitted per-position door configs/URLs, run `of-sync-profiles --project <org-dir>` to deterministically generate `0600` Codex profiles (`~/.codex/of-pos-<name>.config.toml`) from `Benchfile.lock` (`config/organization.lua` + `of-access:resolve_all_positions`):

```bash
of-sync-profiles --project /path/to/org --dry-run --diff
of-sync-profiles --project /path/to/org
```

## Example `config/access.lua`

```lua
return {
  doors = {
    github = {
      kind = "github_app",
      app_id = 123456,
      installation_id = 789012,
      pem_path = "~/.config/acme/github-app/private-key.pem",
      ttl_seconds = 3300,
    },

    k8s = {
      kind = "kube",
      cluster = "acme-k8s",
      context_name = "acme-k8s",
      bind = "unix:~/.local/state/of/doors/k8s.sock",
      upstream_host = "192.0.2.10",
      upstream_port = 6443,
      default_profile = "ro",
      default_symlink_path = "~/.kube/config",
      profiles = {
        ro = {
          kubeconfig = "~/.config/acme/kube/ro.kubeconfig",
          default = true,
          positions = { "acme_org", "k8s_keeper" },
        },
      },
    },

    books_mcp = {
      kind = "mcp_door",
      bind = "127.0.0.1:18321",
      oauth_file = "~/.config/acme/books/oauth.json",
      profiles = {
        ["books-ro"] = {
          positions = { "books_keeper" },
          deny_tools = { "*create*", "*update*", "*delete*", "*post*", "*void*" },
        },
      },
    },

    ssh = {
      kind = "ssh_door",
      known_hosts_file = "~/.config/acme/ssh/known_hosts",
      profiles = {
        ["hosts-ro"] = {
          identity_file = "~/.config/acme/ssh/hosts-ro.ed25519",
          default_user = "hosts-ro",
          positions = { "hosts_keeper", "net_keeper" },
          hosts = { ["node-1"] = "192.0.2.20" },
        },
      },
    },
  },
}
```
