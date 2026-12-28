//! Zero-opinion native Rust fast-path agent CLI verbs (`of-rs cli ...`, `statusline`, `hook-fast`).
//!
//! Designed to run inside read-only `$HOME` sandboxes with <10ms latency and zero Python:
//! - Writes go to the coordination server over its Unix socket (`POST /v1/batches`, `/v1/card-refs`,
//!   `/v1/messages`, `/v1/messages/take`) and never require writable `$HOME`.
//! - Reads open `of.db` strictly read-only (`SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only=1`) and
//!   load organization positions directly from verified `Benchfile.lock`.

use crate::relay::{neutralize_mentions, CoordHttpClient};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize)]
struct OrgsYaml {
    #[serde(default)]
    orgs: Vec<OrgConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct OrgConfig {
    name: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    short: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if p == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(p)
}

fn default_config_dir() -> PathBuf {
    if let Ok(v) = std::env::var("OF_CONFIG") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    let base = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| {
        format!(
            "{}/.config",
            std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())
        )
    });
    PathBuf::from(base).join("of")
}

fn default_state_dir() -> PathBuf {
    if let Ok(v) = std::env::var("OF_STATE") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    let base = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| {
        format!(
            "{}/.local/state",
            std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())
        )
    });
    PathBuf::from(base).join("of")
}

fn load_machine_id(state_dir: &Path) -> String {
    fs::read_to_string(state_dir.join("machine_id"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn load_hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "localhost".into())
}

fn load_orgs(config_dir: &Path) -> Vec<OrgConfig> {
    let path = std::env::var("OF_ORGS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| config_dir.join("orgs.yaml"));
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_yaml::from_str::<OrgsYaml>(&raw)
        .map(|d| d.orgs)
        .unwrap_or_default()
}

fn resolve_org(config_dir: &Path, explicit_org: Option<&str>) -> Result<OrgConfig> {
    let orgs = load_orgs(config_dir);
    let explicit = explicit_org
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let env_org = std::env::var("OF_ORG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(target) = explicit.or(env_org) {
        if let Some(found) = orgs.iter().find(|o| o.name == target) {
            return Ok(found.clone());
        }
        bail!("organization {target:?} not found in orgs.yaml");
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cwd_canon = fs::canonicalize(&cwd).unwrap_or(cwd);
        for o in &orgs {
            let mut roots = Vec::new();
            if let Some(ref p) = o.path {
                roots.push(expand_home(p));
            }
            for p in &o.paths {
                roots.push(expand_home(p));
            }
            for r in roots {
                let rc = fs::canonicalize(&r).unwrap_or(r);
                if cwd_canon.starts_with(&rc) {
                    return Ok(o.clone());
                }
            }
        }
    }
    if orgs.len() == 1 {
        return Ok(orgs[0].clone());
    }
    orgs.into_iter()
        .next()
        .ok_or_else(|| anyhow!("no organization configured in orgs.yaml"))
}

fn resolve_position(explicit_from: Option<&str>) -> Result<String> {
    if let Some(p) = explicit_from.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return Ok(p.to_string());
    }
    if let Ok(p) = std::env::var("OF_POSITION") {
        let t = p.trim();
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    bail!("cannot tell which position you are; pass --from <position>")
}

fn outln(s: &str) {
    let mut out = io::stdout().lock();
    if let Err(e) = writeln!(out, "{s}") {
        if e.kind() == io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ShipYaml {
    server_url: Option<String>,
}

fn resolve_server_url(org: &OrgConfig, config_dir: &Path) -> Result<String> {
    if let Some(ref s) = org.server {
        let t = s.trim();
        if !t.is_empty() {
            return Ok(t.to_string());
        }
    }
    let ship_path = config_dir.join("ship.yaml");
    if let Ok(raw) = fs::read_to_string(&ship_path) {
        if let Ok(doc) = serde_yaml::from_str::<ShipYaml>(&raw) {
            if let Some(s) = doc.server_url {
                let t = s.trim();
                if !t.is_empty() {
                    return Ok(t.to_string());
                }
            }
        }
    }
    // Fallback for single-machine local setups where orgs.yaml omits `server:` and server.yaml defines host/port.
    let srv_path = config_dir.join("server.yaml");
    if let Ok(raw) = fs::read_to_string(&srv_path) {
        if let Ok(cfg) = serde_yaml::from_str::<crate::coord_server::CoordConfig>(&raw) {
            return Ok(server_url_from_coord_cfg(&cfg));
        }
    }
    bail!("no coordination server configured for org {}", org.name)
}

fn server_url_from_coord_cfg(cfg: &crate::coord_server::CoordConfig) -> String {
    let (scheme, raw_host, port) = if let Some(ref tls) = cfg.tls {
        if tls.cert.is_some() || tls.port.is_some() {
            (
                "https",
                tls.host
                    .clone()
                    .or_else(|| cfg.host.clone())
                    .unwrap_or_else(|| "127.0.0.1".into()),
                tls.port.or(cfg.port).unwrap_or(18200),
            )
        } else {
            (
                "http",
                cfg.host.clone().unwrap_or_else(|| "127.0.0.1".into()),
                cfg.port.unwrap_or(18200),
            )
        }
    } else {
        (
            "http",
            cfg.host.clone().unwrap_or_else(|| "127.0.0.1".into()),
            cfg.port.unwrap_or(18200),
        )
    };
    let host = match raw_host.trim() {
        "" | "0.0.0.0" => "127.0.0.1".to_string(),
        "::" | "[::]" => "[::1]".to_string(),
        h if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
        h => h.to_string(),
    };
    format!("{scheme}://{host}:{port}")
}

fn is_inactive_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "parked" | "closed" | "finished" | "archived" | "retired"
    )
}

fn check_recipient_active(
    positions: &[crate::relay::PositionSpec],
    target_pos: &str,
    allow_inactive: bool,
) -> Result<()> {
    let want = target_pos.trim();
    if want.is_empty() {
        return Ok(());
    }
    let Some(spec) = positions
        .iter()
        .find(|p| p.name == want)
        .or_else(|| positions.iter().find(|p| p.aliases.iter().any(|a| a == want)))
    else {
        return Ok(());
    };
    if !spec.boundary.is_empty() {
        let msg = if !spec.ops_counterpart.is_empty() {
            format!(
                "recipient '{}' is an external seat (boundary: '{}', counterpart: '{}'); contact it via '{}' or route through '{}' instead (or pass --allow-inactive)",
                spec.name, spec.boundary, spec.ops_counterpart, spec.boundary, spec.ops_counterpart
            )
        } else {
            format!(
                "recipient '{}' is an external seat (boundary: '{}'); contact it via '{}' instead (or pass --allow-inactive)",
                spec.name, spec.boundary, spec.boundary
            )
        };
        if allow_inactive {
            eprintln!("warning: {msg}");
            return Ok(());
        }
        bail!("{msg}");
    }
    if !is_inactive_status(&spec.status) {
        return Ok(());
    }
    let msg = if !spec.redirect_to.is_empty() {
        format!(
            "recipient '{}' is {} (routed to '{}'); send to '{}' instead (or pass --allow-inactive)",
            spec.name, spec.status, spec.redirect_to, spec.redirect_to
        )
    } else {
        format!(
            "recipient '{}' is {} and has no live holder; run `of who` to pick an active position (or pass --allow-inactive)",
            spec.name, spec.status
        )
    };
    if allow_inactive {
        eprintln!("warning: {msg}");
        return Ok(());
    }
    bail!("{msg}")
}

fn check_org_recipient_active(
    config_dir: &Path,
    default_org: &OrgConfig,
    target_org: &str,
    target_pos: &str,
    allow_inactive: bool,
) -> Result<()> {
    let resolved_org = if target_org == default_org.name {
        Some(default_org.clone())
    } else {
        resolve_org(config_dir, Some(target_org)).ok()
    };
    let Some(org_cfg) = resolved_org else {
        return Ok(());
    };
    let Some(ref p) = org_cfg.path else {
        return Ok(());
    };
    let positions = crate::relay::load_positions_from_lock(&org_cfg.name, &expand_home(p));
    check_recipient_active(&positions, target_pos, allow_inactive)
}

fn session_for_position(org: &OrgConfig, pos: &str) -> String {
    if let Ok(sid) = std::env::var("OF_SESSION_ID") {
        let trimmed = sid.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let Some(ref p) = org.path else {
        return String::new();
    };
    let root = expand_home(p);
    for spec in crate::relay::load_positions_from_lock(&org.name, &root) {
        if spec.name == pos {
            return spec.session_id;
        }
    }
    String::new()
}

fn open_ro_store(state_dir: &Path) -> Option<Connection> {
    let db = std::env::var("OF_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| state_dir.join("of.db"));
    if let Ok(conn) = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        let _ = conn.busy_timeout(Duration::from_secs(2));
        if conn.execute_batch("PRAGMA query_only = 1;").is_ok()
            && conn.query_row("SELECT 1 FROM sqlite_master LIMIT 1", [], |_| Ok(())).is_ok()
        {
            return Some(conn);
        }
    }
    // Inside read-only $HOME sandboxes, WAL -shm creation can fail unless immutable=1 is set.
    let uri = format!("file:{}?mode=ro&immutable=1", db.display());
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    let _ = conn.execute_batch("PRAGMA query_only = 1;");
    Some(conn)
}

fn org_card_prefix(org: &OrgConfig) -> String {
    if let Some(ref s) = org.short {
        let up = s.trim().to_uppercase();
        if !up.is_empty() {
            return up;
        }
    }
    let letters: String = org
        .name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter_map(|part| part.chars().next())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if letters.len() >= 2 {
        letters
    } else {
        org.name
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .take(2)
            .collect::<String>()
            .to_uppercase()
    }
}

fn make_event(
    name: &str,
    org: &str,
    position: &str,
    machine_id: &str,
    payload: Value,
) -> Value {
    let eid = Uuid::now_v7().to_string();
    let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    json!({
        "of.schema": 1,
        "of.event.id": eid,
        "timestamp": ts,
        "event.name": name,
        "of.org": org,
        "gen_ai.agent.name": position,
        "of.source": "of",
        "host.id": machine_id,
        "host.name": load_hostname(),
        "of.cwd": cwd,
        "of.payload": payload,
    })
}

fn waiting_inbox_count(state_dir: &Path, org: &str, pos: &str) -> usize {
    let path = state_dir.join("relay-queues.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return 0;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
        return 0;
    };
    let key = format!("{org}:{pos}");
    doc.pointer(&format!("/queues/{key}"))
        .and_then(|v| {
            v.get("n")
                .and_then(|x| x.as_u64())
                .or_else(|| v.as_u64())
                .or_else(|| v.as_array().map(|a| a.len() as u64))
        })
        .unwrap_or(0) as usize
}

fn resolve_ask_id(conn: &Connection, org: &str, ref_or_id: &str) -> Option<String> {
    let q = ref_or_id.trim();
    if q.is_empty() {
        return None;
    }
    let upper = q.to_uppercase();
    // 1. Direct match by card ref in view_asks scoped strictly to org
    if let Ok(id) = conn.query_row(
        "SELECT event_id FROM view_asks WHERE COALESCE(org,'') = ?1 \
         AND (upper(json_extract(ask, '$.ref')) = ?2 \
              OR upper(json_extract(ask, '$.ref_plain')) = ?2) \
         ORDER BY ts DESC LIMIT 1",
        params![org, upper],
        |r| r.get::<_, String>(0),
    ) {
        return Some(id);
    }
    // 2. Match by exact event_id, prefix, or >=8-char suffix scoped strictly to org
    if let Ok(id) = conn.query_row(
        "SELECT event_id FROM event WHERE name IN ('of.agent_question', 'of.permission_request') \
         AND COALESCE(org,'') = ?1 \
         AND (event_id = ?2 OR event_id LIKE ?3 OR upper(json_extract(payload, '$.ref')) = ?4) \
         ORDER BY rowid DESC LIMIT 1",
        params![org, q, format!("{q}%"), upper],
        |r| r.get::<_, String>(0),
    ) {
        return Some(id);
    }
    if q.len() >= 8 {
        if let Ok(id) = conn.query_row(
            "SELECT event_id FROM event WHERE name IN ('of.agent_question', 'of.permission_request') \
             AND COALESCE(org,'') = ?1 AND event_id LIKE ?2 \
             ORDER BY rowid DESC LIMIT 1",
            params![org, format!("%{q}")],
            |r| r.get::<_, String>(0),
        ) {
            return Some(id);
        }
    }
    None
}

fn format_age_short(ts_iso: &str) -> String {
    let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_iso) else {
        return "?m".into();
    };
    let secs = (Utc::now().timestamp() - dt.timestamp()).max(0);
    if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

fn url_encode_q(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn find_org_position(
    config_dir: &Path,
    default_org: &OrgConfig,
    target_org: &str,
    target_pos: &str,
) -> Option<crate::relay::PositionSpec> {
    let want = target_pos.trim();
    if want.is_empty() {
        return None;
    }
    let resolved_org = if target_org == default_org.name {
        Some(default_org.clone())
    } else {
        resolve_org(config_dir, Some(target_org)).ok()
    };
    let org_cfg = resolved_org?;
    let p = org_cfg.path.as_ref()?;
    let positions = crate::relay::load_positions_from_lock(&org_cfg.name, &expand_home(p));
    positions
        .iter()
        .find(|s| s.name == want)
        .or_else(|| positions.iter().find(|s| s.aliases.iter().any(|a| a == want)))
        .cloned()
}

fn has_open_ask_to(conn: &Connection, org: &str, from_pos: &str, to_pos: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM view_asks WHERE org = ?1 AND position = ?2 AND to_ = ?3 AND state IN ('open', 'escalated', 'claimed') LIMIT 1",
        params![org, from_pos, to_pos],
        |_| Ok(()),
    )
    .is_ok()
}

fn eval_waiting_contact(
    pos: &str,
    target: &str,
    last_out: Option<f64>,
    last_in: Option<f64>,
    has_open_ask: bool,
) -> Result<()> {
    if has_open_ask {
        return Ok(());
    }
    match (last_out, last_in) {
        (None, None) => bail!(
            "cannot declare waiting on '{target}': no prior message exchange between '{pos}' and '{target}' (or open ask); run `of send {target} \"…\"` first so '{target}' is notified (or pass --force)"
        ),
        _ => Ok(()),
    }
}

pub struct StatusArgs {
    pub state: String,
    pub on: Option<String>,
    pub from: Option<String>,
    pub note: Option<String>,
    pub answered: Vec<String>,
    pub done_task: Option<String>,
    pub reopen_task: Option<String>,
    pub org: Option<String>,
    pub force: bool,
}

fn build_status_event_payload(
    pos: &str,
    state: &str,
    on: Option<&str>,
    note: Option<&str>,
    done_task: Option<&str>,
    reopen_task: Option<&str>,
) -> Value {
    let mut state_pl = json!({
        "position": pos,
        "state": state,
        "waiting_on": on,
        "reason": "",
        "note": "",
    });
    if let Some(on_s) = on {
        state_pl["on"] = Value::String(on_s.to_string());
    }
    if let Some(note_s) = note {
        let (clean, _) = neutralize_mentions(note_s);
        state_pl["note"] = Value::String(clean.clone());
        state_pl["reason"] = Value::String(clean);
    }
    if let Some(tid) = done_task.filter(|s| !s.trim().is_empty()) {
        state_pl["done_task"] = Value::String(tid.to_string());
    }
    if let Some(tid) = reopen_task.filter(|s| !s.trim().is_empty()) {
        state_pl["reopen_task"] = Value::String(tid.to_string());
    }
    state_pl
}

pub async fn cmd_status(args: StatusArgs) -> Result<()> {
    let valid = ["working", "waiting", "idle", "done"];
    if !valid.contains(&args.state.as_str()) {
        bail!("invalid state {:?} (expected working|waiting|idle|done)", args.state);
    }
    if args.done_task.is_some() && args.reopen_task.is_some() {
        bail!("--done-task and --reopen-task cannot be used together");
    }
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    let pos = resolve_position(args.from.as_deref())?;
    let machine_id = load_machine_id(&state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir.clone(), state_dir.clone(), machine_id.clone());

    let need_ro = !args.answered.is_empty()
        || args.done_task.is_some()
        || args.reopen_task.is_some()
        || (args.state == "waiting" && args.on.is_some());
    let conn = if need_ro {
        open_ro_store(&state_dir)
    } else {
        None
    };

    if args.state == "waiting" {
        if let Some(raw_on) = args.on.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let (to_org, to_pos) = match raw_on.split_once(':') {
                Some((o, p)) => (o, p),
                None => (org.name.as_str(), raw_on),
            };
            check_org_recipient_active(&config_dir, &org, to_org, to_pos, args.force)?;
            if !args.force && to_pos != pos {
                if let Some(spec) = find_org_position(&config_dir, &org, to_org, to_pos) {
                    if spec.runtime != "human" && !is_inactive_status(&spec.status) {
                        let open_ask = conn
                            .as_ref()
                            .map(|c| has_open_ask_to(c, &org.name, &pos, &spec.name))
                            .unwrap_or(false);
                        if !open_ask {
                            let from_addr = format!("{}:{}", org.name, pos);
                            let to_addr = format!("{}:{}", to_org, spec.name);
                            let path = format!(
                                "/v1/messages/contact?from={}&to={}",
                                url_encode_q(&from_addr),
                                url_encode_q(&to_addr)
                            );
                            if let Ok((200, resp)) = client.authed("GET", &path, None, 10).await {
                                let last_out = resp.get("last_out").and_then(|v| v.as_f64());
                                let last_in = resp.get("last_in").and_then(|v| v.as_f64());
                                eval_waiting_contact(&pos, &spec.name, last_out, last_in, false)?;
                            }
                        }
                    }
                }
            }
        }
    }

    let mut events = Vec::new();
    let mut closed_n = 0usize;
    if !args.answered.is_empty() {
        for item in &args.answered {
            let ask_id = conn
                .as_ref()
                .and_then(|c| resolve_ask_id(c, &org.name, item))
                .unwrap_or_else(|| item.clone());
            let mut pl = json!({
                "ask_id": ask_id,
                "ask_ids": [ask_id],
                "via": "status",
                "by": pos,
                "answer": args.note.clone().unwrap_or_else(|| "answered".into()),
            });
            if let Some(ref note) = args.note {
                pl["note"] = Value::String(note.clone());
            }
            events.push(make_event(
                "of.agent_question_answered",
                &org.name,
                &pos,
                &machine_id,
                pl,
            ));
            closed_n += 1;
        }
    }

    let resolved_done = args.done_task.as_deref().map(|item| {
        conn.as_ref()
            .and_then(|c| resolve_ask_id(c, &org.name, item))
            .unwrap_or_else(|| item.trim().to_string())
    });
    let resolved_reopen = args.reopen_task.as_deref().map(|item| {
        conn.as_ref()
            .and_then(|c| resolve_ask_id(c, &org.name, item))
            .unwrap_or_else(|| item.trim().to_string())
    });

    let state_pl = build_status_event_payload(
        &pos,
        &args.state,
        args.on.as_deref(),
        args.note.as_deref(),
        resolved_done.as_deref(),
        resolved_reopen.as_deref(),
    );
    events.push(make_event(
        "of.state_declared",
        &org.name,
        &pos,
        &machine_id,
        state_pl,
    ));

    let (st, resp) = client.post_batch_events(&org.name, &events).await?;
    let rejected_n = resp
        .get("rejected")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if (st != 200 && st != 202) || rejected_n > 0 {
        bail!("failed to publish status (HTTP {st}): {resp}");
    }

    if closed_n > 0 {
        println!("{pos}: {closed_n} ask(s) closed as answered");
    }
    if let Some(ref raw_tid) = args.done_task {
        println!("{pos}: task {raw_tid} done (checked)");
    }
    if let Some(ref raw_tid) = args.reopen_task {
        println!("{pos}: task {raw_tid} reopened");
    }
    if args.state == "waiting" {
        if let Some(ref on) = args.on {
            println!("{pos}: waiting on {on}");
        } else {
            println!("{pos}: waiting");
        }
    } else {
        println!("{pos}: {}", args.state);
    }
    let waiting = waiting_inbox_count(&state_dir, &org.name, &pos);
    if waiting > 0 {
        println!(
            "{waiting} message(s) waiting for you (run `of inbox --mine` to read and `--take all` to take)"
        );
    }
    Ok(())
}

pub struct AskArgs {
    pub text: String,
    pub options: Option<String>,
    pub to: Option<String>,
    pub from: Option<String>,
    pub blocking: bool,
    pub tags: Option<String>,
    pub due: Option<String>,
    pub org: Option<String>,
    pub amend: Option<String>,
    pub reason: Option<String>,
    pub allow_inactive: bool,
}

fn build_ask_amended_payload(
    ask_id: &str,
    by: &str,
    text: &str,
    options: Option<&str>,
    blocking: bool,
    tags: Option<&str>,
    due: Option<&str>,
    reason: Option<&str>,
) -> Value {
    let (clean_text, _) = neutralize_mentions(text);
    let mut changed: Vec<&str> = Vec::new();
    let mut payload = json!({
        "ask_id": ask_id,
        "by": by,
    });
    if !clean_text.trim().is_empty() {
        payload["text"] = Value::String(clean_text);
        changed.push("text");
    }
    if let Some(raw_opts) = options {
        let opts: Vec<String> = raw_opts
            .split('|')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
        payload["options"] = json!(opts);
        changed.push("options");
    }
    if blocking {
        payload["blocking"] = Value::Bool(true);
        changed.push("blocking");
    }
    if let Some(raw_tags) = tags {
        let tlist: Vec<String> = raw_tags
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
        if !tlist.is_empty() {
            payload["tags"] = json!(tlist);
            changed.push("tags");
        }
    }
    if let Some(raw_due) = due {
        let d = raw_due.trim();
        if !d.is_empty() {
            if d.eq_ignore_ascii_case("none") {
                payload["due"] = Value::Null;
            } else {
                payload["due"] = Value::String(d.to_string());
            }
            changed.push("due");
        }
    }
    if let Some(raw_reason) = reason {
        let r = raw_reason.trim();
        if !r.is_empty() {
            let (clean_reason, _) = neutralize_mentions(r);
            payload["reason"] = Value::String(clean_reason);
        }
    }
    payload["changed"] = json!(changed);
    payload
}

pub async fn cmd_ask(args: AskArgs) -> Result<()> {
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    let pos = resolve_position(args.from.as_deref())?;
    let machine_id = load_machine_id(&state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(
        server_url,
        config_dir.clone(),
        state_dir.clone(),
        machine_id.clone(),
    );

    if let Some(ref raw_amend) = args.amend {
        let raw_ref = raw_amend.trim();
        if raw_ref.is_empty() {
            bail!("--amend requires a card ref or ask event id");
        }
        let conn = open_ro_store(&state_dir);
        let ask_id = conn
            .as_ref()
            .and_then(|c| resolve_ask_id(c, &org.name, raw_ref))
            .unwrap_or_else(|| raw_ref.to_string());
        let payload = build_ask_amended_payload(
            &ask_id,
            &pos,
            &args.text,
            args.options.as_deref(),
            args.blocking,
            args.tags.as_deref(),
            args.due.as_deref(),
            args.reason.as_deref(),
        );
        let ev = make_event("of.ask_amended", &org.name, &pos, &machine_id, payload);
        let (st, resp) = client.post_batch_events(&org.name, &[ev]).await?;
        let rejected_n = resp
            .get("rejected")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        if (st != 200 && st != 202) || rejected_n > 0 {
            bail!("failed to publish ask amendment (HTTP {st}): {resp}");
        }
        outln(&format!("amended {raw_ref} ({ask_id})"));
        return Ok(());
    }

    let to = args
        .to
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("founder")
        .to_string();
    let (to_org, to_pos) = match to.split_once(':') {
        Some((o, p)) => (o, p),
        None => (org.name.as_str(), to.as_str()),
    };
    check_org_recipient_active(&config_dir, &org, to_org, to_pos, args.allow_inactive)?;
    let (clean_text, _) = neutralize_mentions(&args.text);
    let opts: Vec<String> = args
        .options
        .as_deref()
        .map(|s| {
            s.split('|')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let prefix = org_card_prefix(&org);
    let ev = make_event("of.agent_question", &org.name, &pos, &machine_id, json!({}));
    let ask_id = ev["of.event.id"].as_str().unwrap_or("").to_string();

    let mut payload = json!({
        "detected_by": "declared",
        "source": "declared",
        "from_position": pos,
        "to": to,
        "blocking": args.blocking,
        "text": clean_text,
        "questions": [{
            "question": clean_text,
            "options": opts,
        }],
    });
    if let Some(ref tags) = args.tags {
        let tlist: Vec<String> = tags
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect();
        if !tlist.is_empty() {
            payload["tags"] = json!(tlist);
        }
    }
    if let Some(ref due) = args.due {
        payload["due"] = Value::String(due.clone());
    }

    let mut full_ev = ev;
    full_ev["of.payload"] = payload;

    // Run locked `before "file"` extensions BEFORE burning a monotonic card ref on coord server.
    if let Some(ref op) = org.path {
        if let Err(reason) = of_lua_core::hooks::run_before_extensions(&expand_home(op), "file", &full_ev) {
            bail!("ask rejected by filing extension: {reason}");
        }
    }

    let (st_ref, ref_resp) = client
        .authed(
            "POST",
            "/v1/card-refs",
            Some(&json!({
                "org": org.name,
                "prefix": prefix,
                "event_id": ask_id,
            })),
            15,
        )
        .await?;
    let card_ref = if st_ref == 200 {
        ref_resp
            .get("ref")
            .and_then(|v| v.as_str())
            .map(String::from)
    } else {
        None
    };
    let display_ref = card_ref
        .clone()
        .unwrap_or_else(|| ask_id.chars().rev().take(8).collect::<String>().chars().rev().collect());
    if let Some(ref r) = card_ref {
        full_ev["of.payload"]["ref"] = Value::String(r.clone());
    }

    let (st, resp) = client.post_batch_events(&org.name, &[full_ev]).await?;
    let rejected_n = resp
        .get("rejected")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if (st != 200 && st != 202) || rejected_n > 0 {
        bail!("failed to publish ask (HTTP {st}): {resp}");
    }
    println!(
        "asked {to} ({display_ref}); it shows in `of asks` and stays open until answered. Meanwhile carry on with other work. When the answer reaches you elsewhere, run `of status working --answered {display_ref}`."
    );
    Ok(())
}

pub struct AsksArgs {
    pub chat: bool,
    pub all: bool,
    pub json: bool,
    pub org: Option<String>,
}

pub fn cmd_asks(args: AsksArgs) -> Result<()> {
    let state_dir = default_state_dir();
    let conn = open_ro_store(&state_dir)
        .ok_or_else(|| anyhow!("cannot open read-only event store in {}", state_dir.display()))?;

    if args.chat {
        let mut stmt = conn.prepare(
            "SELECT since, kind, text, who, ask_ids, first FROM view_ask_groups ORDER BY n",
        )?;
        let rows: Vec<(String, String, String, String, String, Option<String>)> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?
            .filter_map(|r| r.ok())
            .collect();

        if rows.is_empty() {
            println!("No open cards.");
            return Ok(());
        }
        let mut cards = Vec::new();
        let mut waits = Vec::new();
        for (since, kind, text, who_s, ids_s, first_s) in rows {
            let who: Vec<String> = serde_json::from_str(&who_s).unwrap_or_default();
            let ids: Vec<String> = serde_json::from_str(&ids_s).unwrap_or_default();
            let first: Value = first_s
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let card_ref = first
                .get("ref")
                .and_then(|v| v.as_str())
                .map(String::from)
                .or_else(|| {
                    ids.first().and_then(|eid| {
                        conn.query_row(
                            "SELECT json_extract(ask, '$.ref') FROM view_asks WHERE event_id = ?",
                            params![eid],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .ok()
                        .flatten()
                    })
                })
                .unwrap_or_else(|| {
                    ids.first()
                        .map(|s| s.chars().rev().take(8).collect::<String>().chars().rev().collect())
                        .unwrap_or_else(|| "?".into())
                });
            let age = format_age_short(&since);
            let opts: Vec<String> = first
                .get("options")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|o| {
                            o.as_str().map(String::from).or_else(|| {
                                o.get("label")
                                    .and_then(|l| l.as_str())
                                    .map(String::from)
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if kind.starts_with("blocked:") {
                waits.push((card_ref, who.join(", "), age, text));
            } else {
                cards.push((card_ref, who.join(", "), age, text, opts));
            }
        }
        if !cards.is_empty() {
            outln("Cards to answer here:");
            for (r, who, age, text, opts) in cards {
                outln(&format!("  [{r}] {who}, waiting {age}: {text}"));
                for (i, o) in opts.iter().enumerate() {
                    outln(&format!("      {}) {o}", i + 1));
                }
            }
        }
        if !waits.is_empty() {
            outln("Waits until the person is at the machine:");
            for (r, who, age, text) in waits {
                outln(&format!("  [{r}] {who}, waiting {age} (blocked in a pane): {text}"));
            }
        }
        return Ok(());
    }

    if args.json {
        let (sql, bind_org): (&str, Option<&str>) = match (args.all, args.org.as_deref()) {
            (true, Some(o)) => (
                "SELECT event_id, COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
                 COALESCE(state, ''), COALESCE(to_, ''), ts, COALESCE(text, ''), COALESCE(org, ''), COALESCE(kind, ''), ask \
                 FROM view_asks WHERE org = ?1 ORDER BY ts DESC LIMIT 200",
                Some(o),
            ),
            (true, None) => (
                "SELECT event_id, COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
                 COALESCE(state, ''), COALESCE(to_, ''), ts, COALESCE(text, ''), COALESCE(org, ''), COALESCE(kind, ''), ask \
                 FROM view_asks ORDER BY ts DESC LIMIT 200",
                None,
            ),
            (false, Some(o)) => (
                "SELECT event_id, COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
                 COALESCE(state, ''), COALESCE(to_, ''), ts, COALESCE(text, ''), COALESCE(org, ''), COALESCE(kind, ''), ask \
                 FROM view_asks WHERE state IN ('open', 'escalated', 'claimed') AND org = ?1 ORDER BY ts ASC",
                Some(o),
            ),
            (false, None) => (
                "SELECT event_id, COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
                 COALESCE(state, ''), COALESCE(to_, ''), ts, COALESCE(text, ''), COALESCE(org, ''), COALESCE(kind, ''), ask \
                 FROM view_asks WHERE state IN ('open', 'escalated', 'claimed') ORDER BY ts ASC",
                None,
            ),
        };
        let mut stmt = conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<String>>(9)?,
            ))
        };
        let collected: Vec<_> = if let Some(o) = bind_org {
            stmt.query_map(params![o], map_row)?.flatten().collect()
        } else {
            stmt.query_map([], map_row)?.flatten().collect()
        };
        let mut out = Vec::new();
        for (eid, card_ref, pos, st, to, ts, text, row_org, kind, ask_s) in collected {
            let mut item: Value = ask_s
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .filter(|v: &Value| v.is_object())
                .unwrap_or_else(|| json!({}));
            if let Some(obj) = item.as_object_mut() {
                obj.entry("event_id").or_insert_with(|| Value::String(eid));
                obj.entry("ref").or_insert_with(|| Value::String(card_ref));
                obj.entry("position").or_insert_with(|| Value::String(pos));
                obj.entry("state").or_insert_with(|| Value::String(st));
                obj.entry("to").or_insert_with(|| Value::String(to));
                obj.entry("ts").or_insert_with(|| Value::String(ts));
                obj.entry("text").or_insert_with(|| Value::String(text));
                obj.entry("org").or_insert_with(|| Value::String(row_org));
                obj.entry("kind").or_insert_with(|| Value::String(kind));
            }
            out.push(item);
        }
        outln(&serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    let sql = if args.all {
        "SELECT COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
         COALESCE(state, ''), COALESCE(to_, ''), ts, substr(COALESCE(text, ''), 1, 100), COALESCE(org, '') \
         FROM view_asks ORDER BY ts DESC LIMIT 50"
    } else {
        "SELECT COALESCE(json_extract(ask, '$.ref'), substr(event_id, -8)), COALESCE(position, ''), \
         COALESCE(state, ''), COALESCE(to_, ''), ts, substr(COALESCE(text, ''), 1, 100), COALESCE(org, '') \
         FROM view_asks WHERE state IN ('open', 'escalated', 'claimed') ORDER BY ts ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
        ))
    })?;
    let mut count = 0;
    for row in rows.flatten() {
        let (card_ref, pos, st, to, ts, text, row_org) = row;
        if let Some(ref want_org) = args.org {
            if row_org != *want_org {
                continue;
            }
        }
        let age = format_age_short(&ts);
        let one_line = text.replace('\n', " ");
        outln(&format!("[{card_ref}] {pos} -> {to} ({st}, {age}): {one_line}"));
        count += 1;
    }
    if count == 0 {
        outln("No open asks.");
    }
    Ok(())
}

pub struct SendArgs {
    pub target: String,
    pub text: String,
    pub from: Option<String>,
    pub reply_to: Option<String>,
    pub fyi: bool,
    pub urgent: bool,
    pub alarm: bool,
    pub org: Option<String>,
    pub allow_inactive: bool,
}

fn check_from_is_own(
    automation: bool,
    held_pos: Option<&str>,
    held_org: Option<&str>,
    default_org: &str,
    explicit_from: Option<&str>,
) -> Result<()> {
    if automation {
        return Ok(());
    }
    let Some(held_raw) = held_pos else {
        return Ok(());
    };
    let held = held_raw.trim();
    if held.is_empty() {
        return Ok(());
    }
    let Some(explicit) = explicit_from else {
        return Ok(());
    };
    let want = explicit.trim();
    if want.is_empty() {
        return Ok(());
    }
    let (want_org, want_bare) = match want.split_once(':') {
        Some((o, p)) => (Some(o.trim()), p.trim()),
        None => (None, want),
    };
    let (held_pref_org, held_bare) = match held.split_once(':') {
        Some((o, p)) => (Some(o.trim()), p.trim()),
        None => (None, held),
    };
    let eff_held_org = held_pref_org
        .filter(|s| !s.is_empty())
        .or_else(|| held_org.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or(default_org);
    let org_mismatch = want_org.is_some_and(|wo| !wo.is_empty() && wo != eff_held_org);
    if (!want_bare.is_empty() && want_bare != held_bare) || org_mismatch {
        bail!("refusing --from {explicit:?}: calling session holds position {held:?}");
    }
    Ok(())
}

pub async fn cmd_send(args: SendArgs) -> Result<()> {
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    // Refuse `--from` spoofing when called interactively inside an agent session holding a position.
    let automation = std::env::var("OF_AUTOMATION").ok().as_deref() == Some("1");
    let held_pos = std::env::var("OF_POSITION").ok();
    let held_org = std::env::var("OF_ORG").ok();
    check_from_is_own(
        automation,
        held_pos.as_deref(),
        held_org.as_deref(),
        &org.name,
        args.from.as_deref(),
    )?;
    let from_pos = resolve_position(args.from.as_deref())?;
    let priority = send_priority(args.fyi, args.alarm, automation)?;
    if args.urgent {
        eprintln!("note: --urgent changes nothing: the message waits for a pause of the receiver, at most 5 minutes");
    }
    let machine_id = load_machine_id(&state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir.clone(), state_dir, machine_id);

    let (to_org, to_pos) = match args.target.split_once(':') {
        Some((o, p)) => (o.to_string(), p.to_string()),
        None => (org.name.clone(), args.target.clone()),
    };
    check_org_recipient_active(&config_dir, &org, &to_org, &to_pos, args.allow_inactive)?;
    let (clean_text, _) = neutralize_mentions(&args.text);
    let msg_id = Uuid::now_v7().to_string();
    let mut body = json!({
        "msg_id": msg_id,
        "from": format!("{}:{}", org.name, from_pos),
        "to": format!("{}:{}", to_org, to_pos),
        "text": clean_text,
        "priority": priority,
    });
    if let Some(ref rt) = args.reply_to {
        body["reply_to"] = Value::String(rt.clone());
    }
    let (st, resp) = client.authed("POST", "/v1/messages", Some(&body), 15).await?;
    if st != 200 && st != 202 {
        bail!("send failed (HTTP {st}): {resp}");
    }
    let out_id = resp
        .get("msg_id")
        .or_else(|| resp.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or(&msg_id);
    let auth = resp
        .get("authority")
        .and_then(|v| v.as_str())
        .unwrap_or("none: no grant");
    outln(&format!("queued: {out_id} to {to_org}:{to_pos} (authority: {auth})"));
    Ok(())
}

/// `--alarm` goes into a working session at once, so only a service may use it (`OF_AUTOMATION=1`).
fn send_priority(fyi: bool, alarm: bool, automation: bool) -> Result<&'static str> {
    match (fyi, alarm) {
        (true, true) => bail!("--fyi and --alarm exclude each other"),
        (_, true) if !automation => {
            bail!("--alarm is for the alerts of a service (OF_AUTOMATION=1): it interrupts a session that is working")
        }
        (_, true) => Ok("urgent"),
        (true, _) => Ok("fyi"),
        _ => Ok("normal"),
    }
}

/// The first line of `of inbox`: a listing is cut at the server's limit, and it says so.
fn inbox_headline(listed: usize, total: usize, pos: &str) -> String {
    if total > listed {
        format!("{listed} of {total} message(s) queued for {pos}; {} NOT LISTED (alarms come first, fyi last)", total - listed)
    } else {
        format!("{listed} message(s) queued for {pos}")
    }
}

pub struct InboxArgs {
    pub from: Option<String>,
    pub take: Option<String>,
    pub org: Option<String>,
}

pub async fn cmd_inbox(args: InboxArgs) -> Result<()> {
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    // The session of the asked position is looked up below and sent along, so the server cannot tell who asks.
    check_from_is_own(
        std::env::var("OF_AUTOMATION").ok().as_deref() == Some("1"),
        std::env::var("OF_POSITION").ok().as_deref(),
        std::env::var("OF_ORG").ok().as_deref(),
        &org.name,
        args.from.as_deref(),
    )?;
    let pos = resolve_position(args.from.as_deref())?;
    let machine_id = load_machine_id(&state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir, state_dir, machine_id);

    let who = format!("{}:{}", org.name, pos);
    let sid = session_for_position(&org, &pos);
    let q = if sid.is_empty() {
        format!("/v1/messages/queued?to={}", url_encode_q(&who))
    } else {
        format!(
            "/v1/messages/queued?to={}&session={}",
            url_encode_q(&who),
            url_encode_q(&sid)
        )
    };
    let (st, resp) = client.authed("GET", &q, None, 15).await?;
    if st != 200 {
        bail!("inbox fetch failed (HTTP {st}): {resp}");
    }
    let msgs = resp
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    if msgs.is_empty() {
        outln(&format!("0 message(s) queued for {pos}"));
        return Ok(());
    }

    let take_ids: Vec<String> = match args.take.as_deref() {
        Some("all") => msgs
            .iter()
            .filter_map(|m| {
                m.get("msg_id")
                    .or_else(|| m.get("id"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .collect(),
        Some(id) => msgs
            .iter()
            .filter_map(|m| {
                m.get("msg_id")
                    .or_else(|| m.get("id"))
                    .and_then(|v| v.as_str())
            })
            .filter(|mid| *mid == id || mid.starts_with(id))
            .map(String::from)
            .collect(),
        None => Vec::new(),
    };

    let mut actually_taken = Vec::new();
    for tid in &take_ids {
        let take_path = format!("/v1/messages/{}/take", url_encode_q(tid));
        let (st_t, resp_t) = client
            .authed(
                "POST",
                &take_path,
                Some(&json!({ "to": who, "session": sid })),
                15,
            )
            .await?;
        if st_t == 200 {
            actually_taken.push(tid.clone());
        } else {
            eprintln!("inbox take {tid} failed (HTTP {st_t}): {resp_t}");
        }
    }

    let total = resp.get("total").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    outln(&inbox_headline(msgs.len(), total, &pos));
    for m in &msgs {
        let id = m
            .get("msg_id")
            .or_else(|| m.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let f_str = m
            .get("from")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| {
                format!(
                    "{}:{}",
                    m.get("from_org").and_then(|v| v.as_str()).unwrap_or(""),
                    m.get("from_position").and_then(|v| v.as_str()).unwrap_or("?")
                )
            });
        let text = m.get("text").and_then(|v| v.as_str()).unwrap_or("");
        let tag = if actually_taken.iter().any(|x| x == id) {
            "taken"
        } else {
            "queued"
        };
        outln(&format!("\n[{tag}] from {f_str} (msg {id})\n{text}"));
        outln(&format!("[reply: of send {f_str} --reply-to {id} \"…\"]"));
    }
    Ok(())
}

pub struct WhoArgs {
    pub org: Option<String>,
    pub json: bool,
}

#[derive(Debug, Clone, Default)]
struct PresenceRow {
    pane: String,
    state: String,
    machine_id: Option<String>,
    person: Option<String>,
    session_id: Option<String>,
}

fn build_who_rows(
    org_name: &str,
    positions_val: Option<&Value>,
    panes: &HashMap<String, PresenceRow>,
    declared: &HashMap<String, (String, String)>,
) -> Vec<Value> {
    let mut items: Vec<(String, &Value)> = Vec::new();
    if let Some(Value::Array(arr)) = positions_val {
        for v in arr {
            if let Some(name) = v.get("name").and_then(|x| x.as_str()) {
                items.push((name.to_string(), v));
            }
        }
    } else if let Some(Value::Object(map)) = positions_val {
        for (k, v) in map {
            let name = v
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or(k)
                .to_string();
            items.push((name, v));
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = Vec::new();
    for (name, v) in items {
        let status = v
            .get("status")
            .and_then(|x| x.as_str())
            .unwrap_or("active");
        if status == "finished" {
            continue;
        }
        let unit = v.get("unit").and_then(|x| x.as_str()).unwrap_or("");
        let sys = v.get("system").and_then(|x| x.as_str()).unwrap_or("");
        let summary = v.get("summary").and_then(|x| x.as_str()).unwrap_or("");
        let mandate = v.get("mandate").and_then(|x| x.as_str()).unwrap_or("");
        let holder = v.get("holder").cloned().unwrap_or(Value::Null);
        let pres = panes.get(&name).cloned().unwrap_or_default();
        let (dstate, won) = declared
            .get(&name)
            .cloned()
            .unwrap_or_else(|| (pres.state.clone(), String::new()));
        let state = if dstate.is_empty() {
            if pres.state.is_empty() {
                "offline".to_string()
            } else {
                pres.state.clone()
            }
        } else {
            dstate
        };
        let session_id = pres
            .session_id
            .or_else(|| {
                holder
                    .get("session")
                    .and_then(|x| x.as_str())
                    .map(String::from)
            });
        out.push(json!({
            "name": name,
            "position": name,
            "org": org_name,
            "unit": unit,
            "system": sys,
            "state": state,
            "waiting_on": won,
            "status": status,
            "summary": summary,
            "mandate": mandate,
            "pane": pres.pane,
            "holder": holder,
            "session_id": session_id,
            "machine": pres.machine_id,
            "person": pres.person,
            "stale_session": false,
        }));
    }
    out
}

pub async fn cmd_who(args: WhoArgs) -> Result<()> {
    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    let org_root = org
        .path
        .as_deref()
        .map(expand_home)
        .ok_or_else(|| anyhow!("no path for org {}", org.name))?;

    // Read full position metadata from Benchfile.lock
    let lock_raw = fs::read_to_string(org_root.join("Benchfile.lock"))
        .with_context(|| format!("reading {}/Benchfile.lock", org_root.display()))?;
    let lock_doc: Value = serde_json::from_str(&lock_raw)?;
    let pkgs = lock_doc
        .get("packages")
        .and_then(|v| v.as_object())
        .or_else(|| lock_doc.as_object());
    let mut positions_val: Option<&Value> = None;
    if let Some(p) = pkgs {
        for entry in p.values() {
            if let Some(item) = entry
                .get("configs")
                .and_then(|c| c.get("config/organization.lua"))
                .and_then(|c| c.get("values"))
                .and_then(|v| v.get("positions"))
            {
                positions_val = Some(item);
                break;
            }
        }
    }

    // Query live presence from coordination server
    let mut panes: HashMap<String, PresenceRow> = HashMap::new();
    if let Ok(server_url) = resolve_server_url(&org, &config_dir) {
        let machine_id = load_machine_id(&state_dir);
        let client = CoordHttpClient::new(server_url, config_dir, state_dir.clone(), machine_id);
        let q = format!("/v1/presence?org={}", url_encode_q(&org.name));
        if let Ok((200, resp)) = client.authed("GET", &q, None, 10).await {
            if let Some(arr) = resp.get("holders").and_then(|v| v.as_array()) {
                for h in arr {
                    if let Some(pos) = h.get("position").and_then(|v| v.as_str()) {
                        let pane = h.get("pane").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let st = h.get("state").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let machine_id = h.get("machine_id").and_then(|v| v.as_str()).map(String::from);
                        let person = h.get("person").and_then(|v| v.as_str()).map(String::from);
                        let session_id = h.get("session_id").and_then(|v| v.as_str()).map(String::from);
                        panes.insert(
                            pos.to_string(),
                            PresenceRow {
                                pane,
                                state: st,
                                machine_id,
                                person,
                                session_id,
                            },
                        );
                    }
                }
            }
        }
    }

    // Query latest declared states from read-only of.db scoped to org
    let mut declared: HashMap<String, (String, String)> = HashMap::new();
    if let Some(conn) = open_ro_store(&state_dir) {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT position, json_extract(payload, '$.state'), COALESCE(json_extract(payload, '$.waiting_on'), json_extract(payload, '$.on'), '') \
             FROM event WHERE name = 'of.state_declared' AND position IS NOT NULL AND COALESCE(org,'') = ?1 ORDER BY rowid ASC",
        ) {
            if let Ok(iter) = stmt.query_map(params![org.name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, String>(2)?,
                ))
            }) {
                for item in iter.flatten() {
                    declared.insert(item.0, (item.1, item.2));
                }
            }
        }
    }

    let rows = build_who_rows(&org.name, positions_val, &panes, &declared);
    if args.json {
        outln(&serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    outln(&format!(
        "{:<26} {:<14} {:<16} {:<9} {:<12} {:<9} {:<40} {}",
        "NAME", "UNIT", "SYSTEM", "STATE", "WAITING_ON", "STATUS", "SUMMARY", "PANE"
    ));

    for r in rows {
        let name = r["name"].as_str().unwrap_or("");
        let unit = r["unit"].as_str().unwrap_or("");
        let sys = r["system"].as_str().unwrap_or("");
        let dstate = r["state"].as_str().unwrap_or("");
        let disp_state = if dstate == "offline" && !declared.contains_key(name) && !panes.contains_key(name) {
            ""
        } else {
            dstate
        };
        let won = r["waiting_on"].as_str().unwrap_or("");
        let status = r["status"].as_str().unwrap_or("");
        let summary: String = r["summary"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(40)
            .collect();
        let pane = r["pane"].as_str().unwrap_or("");
        outln(&format!(
            "{:<26} {:<14} {:<16} {:<9} {:<12} {:<9} {:<40} {}",
            name, unit, sys, disp_state, won, status, summary, pane
        ));
    }
    Ok(())
}

pub struct WakeArgs {
    pub in_dur: Option<String>,
    pub at: Option<String>,
    pub note: Option<String>,
    pub list: bool,
    pub all: bool,
    pub cancel: Option<String>,
    pub json: bool,
    pub org: Option<String>,
    pub position: Option<String>,
}

const MIN_WAKE_DELAY_S: i64 = 5;
const MAX_WAKE_DELAY_S: i64 = 24 * 3600;

/// Parse simple relative durations (`30s`, `5m`, `2h`, `1h30m`, plain seconds) into `[5s, 24h]`.
pub fn parse_wake_duration(raw: &str) -> Result<i64> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("duration must not be empty (expected e.g. 30s, 5m, 1h30m)");
    }
    let secs: i64 = if s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<i64>()
            .map_err(|_| anyhow!("invalid duration {raw:?}: integer overflow"))?
    } else {
        let bytes = s.as_bytes();
        let mut idx = 0usize;
        let mut total: i64 = 0;
        let mut prev_rank = 4u8;
        while idx < bytes.len() {
            let start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx == start || idx >= bytes.len() {
                bail!("invalid duration {raw:?} (expected e.g. 30s, 5m, 1h30m)");
            }
            let num: i64 = s[start..idx]
                .parse()
                .map_err(|_| anyhow!("invalid duration {raw:?}: value overflow"))?;
            let (mult, rank) = match bytes[idx] {
                b'h' => (3600i64, 3u8),
                b'm' => (60i64, 2u8),
                b's' => (1i64, 1u8),
                other => bail!(
                    "invalid duration unit {:?} in {raw:?} (supported: h, m, s)",
                    other as char
                ),
            };
            if rank >= prev_rank {
                bail!("invalid duration {raw:?}: units must appear once in h/m/s order");
            }
            prev_rank = rank;
            idx += 1;
            let part = num
                .checked_mul(mult)
                .ok_or_else(|| anyhow!("duration overflow in {raw:?}"))?;
            total = total
                .checked_add(part)
                .ok_or_else(|| anyhow!("duration overflow in {raw:?}"))?;
        }
        total
    };
    if secs < MIN_WAKE_DELAY_S {
        bail!("wake delay must be at least {MIN_WAKE_DELAY_S}s (got {secs}s)");
    }
    if secs > MAX_WAKE_DELAY_S {
        bail!("wake delay must be at most 24h / {MAX_WAKE_DELAY_S}s (got {secs}s)");
    }
    Ok(secs)
}

/// Parse an RFC3339 wakeup timestamp relative to `now_epoch` into `(epoch_secs, utc_rfc3339)`.
pub fn parse_wake_at(raw: &str, now_epoch: i64) -> Result<(i64, String)> {
    let dt = chrono::DateTime::parse_from_rfc3339(raw.trim())
        .map_err(|e| anyhow!("invalid RFC3339 timestamp {raw:?}: {e}"))?;
    let utc = dt.with_timezone(&Utc);
    let ts = utc.timestamp();
    let delay = ts - now_epoch;
    if delay < MIN_WAKE_DELAY_S {
        bail!("wake --at must be at least {MIN_WAKE_DELAY_S}s in the future (got {raw:?})");
    }
    if delay > MAX_WAKE_DELAY_S {
        bail!("wake --at must be at most 24h in the future (got {raw:?})");
    }
    Ok((ts, utc.to_rfc3339_opts(SecondsFormat::Secs, true)))
}

pub fn format_wake_remaining(rem_s: i64) -> String {
    if rem_s <= 0 {
        return "due".into();
    }
    let h = rem_s / 3600;
    let m = (rem_s % 3600) / 60;
    let s = rem_s % 60;
    let mut out = String::new();
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 || out.is_empty() {
        out.push_str(&format!("{s}s"));
    }
    out
}

pub async fn cmd_wake(args: WakeArgs) -> Result<()> {
    let action_count = usize::from(args.in_dur.is_some())
        + usize::from(args.at.is_some())
        + usize::from(args.list)
        + usize::from(args.cancel.is_some());
    if action_count != 1 {
        bail!("specify exactly one of --in <duration>, --at <RFC3339>, --list, or --cancel <id>");
    }

    let config_dir = default_config_dir();
    let state_dir = default_state_dir();
    let org = resolve_org(&config_dir, args.org.as_deref())?;
    let pos = resolve_position(args.position.as_deref())?;
    let machine_id = load_machine_id(&state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir, state_dir, machine_id);

    if args.list {
        if args.note.is_some() {
            bail!("--note cannot be used with --list");
        }
        let mut path = format!(
            "/v1/timers?org={}&position={}",
            url_encode_q(&org.name),
            url_encode_q(&pos)
        );
        if args.all {
            path.push_str("&all=1");
        }
        let (st, resp) = client.authed("GET", &path, None, 15).await?;
        if st != 200 {
            bail!("wake list failed (HTTP {st}): {resp}");
        }
        if args.json {
            outln(&serde_json::to_string_pretty(&resp)?);
            return Ok(());
        }
        let timers = resp
            .get("timers")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if timers.is_empty() {
            let label = if args.all { "timer(s)" } else { "pending timer(s)" };
            outln(&format!("0 {label} for {}:{}", org.name, pos));
            return Ok(());
        }
        let now_s = Utc::now().timestamp();
        for t in &timers {
            let id = t.get("id").and_then(|v| v.as_str()).unwrap_or("?");
            let fire_at = t.get("fire_at").and_then(|v| v.as_str()).unwrap_or("?");
            let fire_ep = t.get("fire_at_epoch").and_then(|v| v.as_i64()).unwrap_or(now_s);
            let state = t.get("state").and_then(|v| v.as_str()).unwrap_or("pending");
            let note = t.get("note").and_then(|v| v.as_str()).unwrap_or("");
            let rem = format_wake_remaining(fire_ep - now_s);
            if args.all || state != "pending" {
                outln(&format!("{id}  [{state}]  {fire_at}  (in {rem})  {note}"));
            } else {
                outln(&format!("{id}  {fire_at}  (in {rem})  {note}"));
            }
        }
        return Ok(());
    }

    if let Some(ref raw_cancel) = args.cancel {
        if args.note.is_some() {
            bail!("--note cannot be used with --cancel");
        }
        let q_id = raw_cancel.trim();
        if q_id.is_empty() {
            bail!("--cancel requires a timer id or prefix");
        }
        let list_path = format!(
            "/v1/timers?org={}&position={}",
            url_encode_q(&org.name),
            url_encode_q(&pos)
        );
        let (lst, lresp) = client.authed("GET", &list_path, None, 15).await?;
        if lst != 200 {
            bail!("wake lookup failed (HTTP {lst}): {lresp}");
        }
        let timers = lresp
            .get("timers")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let exact = timers
            .iter()
            .filter_map(|t| t.get("id").and_then(|v| v.as_str()))
            .find(|id| *id == q_id)
            .map(String::from);
        let resolved_id = if let Some(eid) = exact {
            eid
        } else {
            let matches: Vec<String> = timers
                .iter()
                .filter_map(|t| t.get("id").and_then(|v| v.as_str()))
                .filter(|id| id.starts_with(q_id))
                .map(String::from)
                .collect();
            if matches.len() > 1 {
                bail!(
                    "ambiguous timer id prefix {q_id:?}: matches {} pending timers ({})",
                    matches.len(),
                    matches.join(", ")
                );
            } else if matches.len() == 1 {
                matches[0].clone()
            } else {
                q_id.to_string()
            }
        };
        let del_path = format!(
            "/v1/timers/{}?org={}&position={}",
            url_encode_q(&resolved_id),
            url_encode_q(&org.name),
            url_encode_q(&pos)
        );
        let (dst, dresp) = client.authed("DELETE", &del_path, None, 15).await?;
        if dst != 200 {
            bail!("wake cancel failed (HTTP {dst}): {dresp}");
        }
        if args.json {
            outln(&serde_json::to_string_pretty(&dresp)?);
        } else {
            outln(&format!("cancelled: {resolved_id}"));
        }
        return Ok(());
    }

    let raw_note = args
        .note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("--note \"...\" is required when scheduling a wake timer"))?;
    let (clean_note, _) = neutralize_mentions(raw_note);

    let now_s = Utc::now().timestamp();
    let (fire_at_epoch, fire_at) = if let Some(ref dur) = args.in_dur {
        let delay = parse_wake_duration(dur)?;
        let ep = now_s + delay;
        let iso = chrono::DateTime::from_timestamp(ep, 0)
            .ok_or_else(|| anyhow!("computed wake timestamp out of range"))?
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        (ep, iso)
    } else if let Some(ref at_raw) = args.at {
        parse_wake_at(at_raw, now_s)?
    } else {
        unreachable!()
    };

    let body = json!({
        "org": org.name,
        "position": pos,
        "fire_at_epoch": fire_at_epoch,
        "fire_at": fire_at,
        "note": clean_note,
    });
    let (st, resp) = client.authed("POST", "/v1/timers", Some(&body), 15).await?;
    if st != 200 && st != 201 {
        bail!("wake schedule failed (HTTP {st}): {resp}");
    }
    if args.json {
        outln(&serde_json::to_string_pretty(&resp)?);
    } else {
        let tid = resp.get("id").and_then(|v| v.as_str()).unwrap_or("?");
        let f_at = resp.get("fire_at").and_then(|v| v.as_str()).unwrap_or(&fire_at);
        let rem = format_wake_remaining(fire_at_epoch - now_s);
        outln(&format!(
            "scheduled: {tid} for {}:{} at {f_at} (in {rem}) — {clean_note}",
            org.name, pos
        ));
    }
    Ok(())
}

/// Native Rust zero-Python statusline renderer (reads optional JSON on stdin + OF_POSITION + queue count).
pub fn cmd_statusline() -> Result<()> {
    let mut stdin_buf = String::new();
    if !atty_stdin() {
        let _ = io::stdin().take(65536).read_to_string(&mut stdin_buf);
    }
    let stdin_json: Value = serde_json::from_str(&stdin_buf).unwrap_or(Value::Null);
    let pos = std::env::var("OF_POSITION")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            stdin_json
                .get("position")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "of".into());
    let model = stdin_json
        .pointer("/model/display_name")
        .or_else(|| stdin_json.pointer("/model/id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let state_dir = default_state_dir();
    let config_dir = default_config_dir();
    let org_name = resolve_org(&config_dir, None)
        .map(|o| o.name)
        .unwrap_or_default();
    let inbox = if !org_name.is_empty() {
        waiting_inbox_count(&state_dir, &org_name, &pos)
    } else {
        0
    };
    let mut parts = vec![pos];
    if !model.is_empty() {
        parts.push(model.to_string());
    }
    if inbox > 0 {
        parts.push(format!("inbox:{inbox}"));
    }
    println!("{}", parts.join(" · "));
    Ok(())
}

fn atty_stdin() -> bool {
    // Simple portable heuristic: check if stdin is a FIFO/file vs tty via metadata or env
    use std::os::unix::fs::FileTypeExt;
    fs::metadata("/dev/stdin")
        .map(|m| !m.file_type().is_fifo() && !m.is_file())
        .unwrap_or(false)
}

fn emit_hook_deny(event: &str, rule: &str, reason: &str) -> ! {
    if event == "PreToolUse" || event == "before_tool" {
        let reason_json = serde_json::to_string(&format!("of-hook deny ({rule}): {reason}"))
            .unwrap_or_else(|_| "\"denied by guard\"".into());
        println!(
            "{{\"hookSpecificOutput\": {{\"hookEventName\": \"PreToolUse\", \"permissionDecision\": \"deny\", \"permissionDecisionReason\": {reason_json}}}}}"
        );
    }
    eprintln!("of-hook deny ({rule}): {reason}");
    std::process::exit(2);
}

/// Native Rust zero-Python hook dispatcher (`of-rs hook-fast <event>`).
///
/// For blocking events (`PreToolUse`, `before_tool`, `UserPromptSubmit`), connects directly to
/// `doors/hook.sock` (or falls back to sibling `of-hook`) and fails closed (exit 2) on any deny
/// or runtime error.
pub fn cmd_hook_fast(event: &str, project: Option<PathBuf>) -> Result<()> {
    let is_blocking = matches!(event, "PreToolUse" | "before_tool" | "UserPromptSubmit");
    let mut raw = Vec::new();
    if let Err(e) = io::stdin().take(1024 * 1024).read_to_end(&mut raw) {
        if is_blocking {
            emit_hook_deny(event, "stdin_error", &format!("failed reading hook stdin: {e}"));
        }
        return Ok(());
    }
    let raw_str = match String::from_utf8(raw) {
        Ok(s) => s,
        Err(_) if is_blocking => emit_hook_deny(event, "invalid_payload", "non-UTF-8 hook stdin"),
        Err(_) => String::new(),
    };

    let mut payload: Value = if raw_str.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(&raw_str) {
            Ok(Value::Object(m)) => Value::Object(m),
            _ if is_blocking => emit_hook_deny(event, "invalid_payload", "malformed hook JSON"),
            _ => json!({}),
        }
    };

    if let Some(map) = payload.as_object_mut() {
        if map.get("position").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
            if let Ok(p) = std::env::var("OF_POSITION") {
                if !p.trim().is_empty() {
                    map.insert("position".into(), Value::String(p));
                }
            }
        }
        if map.get("org").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
            if let Ok(o) = std::env::var("OF_ORG") {
                if !o.trim().is_empty() {
                    map.insert("org".into(), Value::String(o));
                }
            }
        }
    }

    let state_dir = default_state_dir();
    let home_sock = expand_home("~/.local/state/of/doors/hook.sock");
    let sock_path = {
        let p = state_dir.join("doors").join("hook.sock");
        if p.exists() { p } else { home_sock }
    };
    let harness = payload
        .get("harness")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let resolved_proj = project.clone().or_else(|| {
        resolve_org(&default_config_dir(), None)
            .ok()
            .and_then(|o| o.path)
            .map(|p| expand_home(&p))
    });

    // 1. Fast path: persistent Rust supervisor hook.sock (~2ms)
    if sock_path.exists() {
        if let Ok(mut stream) = StdUnixStream::connect(&sock_path) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let mut req = json!({
                "event": event,
                "harness": harness,
                "payload": payload,
            });
            if let Some(ref pp) = resolved_proj {
                req["project"] = Value::String(pp.display().to_string());
            }
            let mut line = serde_json::to_string(&req)?;
            line.push('\n');
            if stream.write_all(line.as_bytes()).is_ok() {
                let mut resp = String::new();
                let mut buf = [0u8; 4096];
                while !resp.contains('\n') {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => resp.push_str(&String::from_utf8_lossy(&buf[..n])),
                    }
                }
                if let Ok(val) = serde_json::from_str::<Value>(resp.trim()) {
                    let rule = val.get("rule").and_then(|v| v.as_str()).unwrap_or("guard");
                    // On project_mismatch from a shared supervisor socket, fall through to per-project of-hook.
                    if rule != "project_mismatch" {
                        let decision = val.get("decision").and_then(|v| v.as_str()).unwrap_or("");
                        if decision == "allow" {
                            return Ok(());
                        }
                        if is_blocking || decision == "deny" {
                            let reason = val
                                .get("reason")
                                .and_then(|v| v.as_str())
                                .unwrap_or("denied by guard");
                            emit_hook_deny(event, rule, reason);
                        }
                        return Ok(());
                    }
                }
            }
        }
    }

    // 2. Fallback: sibling `of-hook` binary for blocking events (always fail-closed)
    if is_blocking {
        let Some(proj_path) = resolved_proj else {
            emit_hook_deny(event, "missing_project", "cannot resolve organization project");
        };
        let hook_bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("of-hook-rs")))
            .filter(|p| p.is_file())
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("of-hook")))
                    .filter(|p| p.is_file())
            });
        let Some(bin) = hook_bin else {
            emit_hook_deny(
                event,
                "missing_runtime",
                "neither hook.sock nor of-hook is available",
            );
        };
        let mut child = match Command::new(bin)
            .args(["run", "--project"])
            .arg(&proj_path)
            .args(["--event", event, "--harness", &harness])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => emit_hook_deny(event, "runtime_error", &format!("failed spawning of-hook: {e}")),
        };
        if let Some(mut sin) = child.stdin.take() {
            let _ = sin.write_all(serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into()).as_bytes());
        }
        let out = match child.wait_with_output() {
            Ok(o) => o,
            Err(e) => emit_hook_deny(event, "runtime_error", &format!("of-hook wait failed: {e}")),
        };
        if !out.status.success() {
            let reason = String::from_utf8_lossy(&out.stderr).trim().to_string();
            emit_hook_deny(
                event,
                "guard",
                if reason.is_empty() { "denied by guard" } else { &reason },
            );
        }
    }
    Ok(())
}

fn valid_studio_pos(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && !s.contains(':')
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Programmatic card answer helper used by Studio API (`/api/asks/answer`).
pub async fn answer_card_via_coord(
    org_name: &str,
    state_dir: &Path,
    ref_or_id: &str,
    answer: &str,
    by: &str,
) -> Result<String> {
    let config_dir = default_config_dir();
    let org = resolve_org(&config_dir, Some(org_name))?;
    let machine_id = load_machine_id(state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir, state_dir.to_path_buf(), machine_id.clone());
    let conn = open_ro_store(state_dir);
    let ask_id = match conn.as_ref() {
        Some(c) => resolve_ask_id(c, &org.name, ref_or_id)
            .ok_or_else(|| anyhow!("ask {ref_or_id:?} not found in organization {:?}", org.name))?,
        None => ref_or_id.to_string(),
    };
    let (clean_ans, _) = neutralize_mentions(answer);
    let ev = make_event(
        "of.agent_question_answered",
        &org.name,
        by,
        &machine_id,
        json!({
            "ask_id": ask_id,
            "ask_ids": [ask_id],
            "via": "studio-ui",
            "by": by,
            "answer": clean_ans,
        }),
    );
    let eid = ev["of.event.id"].as_str().unwrap_or("").to_string();
    let (st, resp) = client.post_batch_events(&org.name, &[ev]).await?;
    let rejected_n = resp
        .get("rejected")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if (st != 200 && st != 202) || rejected_n > 0 {
        bail!("failed to publish answer (HTTP {st}): {resp}");
    }
    Ok(eid)
}

#[derive(Debug, Clone)]
pub struct SendMsgReceipt {
    pub msg_id: String,
    pub authority: String,
    pub authority_reason: String,
}

/// Programmatic message send helper used by Studio API (`/api/send`).
pub async fn send_msg_via_coord(
    org_name: &str,
    state_dir: &Path,
    from_pos: &str,
    target: &str,
    text: &str,
    fyi: bool,
    authority: Option<&str>,
    authority_reason: Option<&str>,
) -> Result<SendMsgReceipt> {
    if !valid_studio_pos(from_pos) {
        bail!("invalid sender position {from_pos:?}");
    }
    let config_dir = default_config_dir();
    let org = resolve_org(&config_dir, Some(org_name))?;
    let (to_org, to_pos) = match target.split_once(':') {
        Some((o, p)) => (o.to_string(), p.to_string()),
        None => (org.name.clone(), target.to_string()),
    };
    if to_org != org.name {
        bail!("cross-organization send from {:?} to {:?} is not allowed via Studio API", org.name, to_org);
    }
    if !valid_studio_pos(&to_pos) {
        bail!("invalid recipient position {to_pos:?}");
    }
    let machine_id = load_machine_id(state_dir);
    let server_url = resolve_server_url(&org, &config_dir)?;
    let client = CoordHttpClient::new(server_url, config_dir, state_dir.to_path_buf(), machine_id);
    let (clean_text, _) = neutralize_mentions(text);
    let msg_id = Uuid::now_v7().to_string();
    let mut body = json!({
        "msg_id": msg_id,
        "from": format!("{}:{}", org.name, from_pos),
        "to": format!("{}:{}", to_org, to_pos),
        "text": clean_text,
        "priority": if fyi { "fyi" } else { "normal" },
    });
    if let Some(auth) = authority.map(str::trim).filter(|s| !s.is_empty()) {
        body["authority"] = json!(auth);
    }
    if let Some(reason) = authority_reason.map(str::trim).filter(|s| !s.is_empty()) {
        let bounded: String = reason.chars().take(160).collect();
        body["authority_reason"] = json!(bounded);
    }
    let (st, resp) = client.authed("POST", "/v1/messages", Some(&body), 15).await?;
    if st != 200 && st != 202 {
        bail!("send failed (HTTP {st}): {resp}");
    }
    Ok(SendMsgReceipt {
        msg_id: resp
            .get("msg_id")
            .or_else(|| resp.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or(&msg_id)
            .to_string(),
        authority: resp
            .get("authority")
            .and_then(|v| v.as_str())
            .unwrap_or("none")
            .to_string(),
        authority_reason: resp
            .get("authority_reason")
            .and_then(|v| v.as_str())
            .unwrap_or("no grant")
            .to_string(),
    })
}

#[derive(Debug, Clone)]
pub struct DoorListArgs {
    pub position: Option<String>,
    pub org: Option<String>,
    pub project: Option<PathBuf>,
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DoorProfileSummary {
    pub name: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_user: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub hosts: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deny_tools: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub verbs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DoorSummary {
    pub door: String,
    pub kind: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    pub profiles: Vec<DoorProfileSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_summary: Option<String>,
    pub invoke: String,
}

fn find_locked_doors(lock_packages: &Value) -> Option<&serde_json::Map<String, Value>> {
    let pkgs = lock_packages.as_object()?;
    for entry in pkgs.values() {
        if let Some(doors) = entry
            .get("configs")
            .and_then(|c| c.get("config/access.lua"))
            .and_then(|item| item.get("values"))
            .and_then(|vals| vals.get("doors"))
            .and_then(|d| d.as_object())
        {
            return Some(doors);
        }
    }
    for entry in pkgs.values() {
        if let Some(configs) = entry.get("configs").and_then(|c| c.as_object()) {
            for item in configs.values() {
                if let Some(doors) = item
                    .get("values")
                    .and_then(|vals| vals.get("doors"))
                    .and_then(|d| d.as_object())
                {
                    return Some(doors);
                }
            }
        }
    }
    None
}

fn str_list_matches_exact(val: Option<&Value>, position: &str) -> bool {
    position != "*"
        && val
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_str()).any(|s| s == position))
            .unwrap_or(false)
}

fn str_list_has_wildcard(val: Option<&Value>) -> bool {
    val.and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str()).any(|s| s == "*"))
        .unwrap_or(false)
}

fn str_list_matches_position(val: Option<&Value>, position: &str) -> bool {
    str_list_matches_exact(val, position) || str_list_has_wildcard(val)
}

fn derive_scope_summary(obj: &Value) -> Option<String> {
    if let Some(s) = obj
        .get("scope_summary")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(s.to_string());
    }
    let perm_part = obj
        .get("permissions")
        .and_then(|v| v.as_object())
        .and_then(|map| {
            let mut entries: Vec<String> = map
                .iter()
                .filter_map(|(k, v)| {
                    let vs = match v {
                        Value::String(s) => s.trim().to_string(),
                        Value::Bool(b) => b.to_string(),
                        Value::Number(n) => n.to_string(),
                        _ => return None,
                    };
                    if vs.is_empty() {
                        None
                    } else {
                        Some(format!("{k}:{vs}"))
                    }
                })
                .collect();
            entries.sort();
            if entries.is_empty() {
                None
            } else {
                Some(entries.join(", "))
            }
        });
    let repos = extract_string_vec(obj.get("repositories"));
    let repo_part = if repos.is_empty() {
        None
    } else {
        Some(format!("repos: {}", repos.join(", ")))
    };
    match (perm_part, repo_part) {
        (Some(p), Some(r)) => Some(format!("{p} ({r})")),
        (Some(p), None) => Some(p),
        (None, Some(r)) => Some(r),
        (None, None) => None,
    }
}

fn extract_string_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn extract_profile_hosts(profile: &Value, default_user: Option<&str>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let format_target = |raw: &str| -> String {
        let t = raw.trim();
        if t.contains('@') {
            t.to_string()
        } else if let Some(u) = default_user {
            format!("{u}@{t}")
        } else {
            t.to_string()
        }
    };
    if let Some(map) = profile.get("hosts").and_then(|v| v.as_object()) {
        for (alias, target_val) in map {
            if let Some(target) = target_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.insert(alias.clone(), format_target(target));
            }
        }
    } else if let Some(arr) = profile.get("hosts").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(h) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.insert(h.to_string(), format_target(h));
            }
        }
    }
    out
}

fn build_profile_summary(
    name: &str,
    profile: &Value,
    default_profile_name: Option<&str>,
) -> DoorProfileSummary {
    let is_default = profile.get("default").and_then(|v| v.as_bool()) == Some(true)
        || default_profile_name == Some(name);
    let default_user = profile
        .get("default_user")
        .or_else(|| profile.get("user"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let hosts = extract_profile_hosts(profile, default_user.as_deref());
    let scope_summary = derive_scope_summary(profile);
    DoorProfileSummary {
        name: name.to_string(),
        default: is_default,
        default_user,
        hosts,
        allow_tools: extract_string_vec(profile.get("allow_tools")),
        deny_tools: extract_string_vec(profile.get("deny_tools")),
        channels: extract_string_vec(profile.get("channels")),
        verbs: extract_string_vec(profile.get("verbs")),
        scope_summary,
    }
}

fn door_invoke_hint(door_name: &str, kind: &str, door_val: &Value) -> String {
    if kind == "ssh_door" || kind == "exec_door" {
        return format!(
            "of-rs door exec {door_name} <host> -- <cmd> | of-rs door ssh {door_name} <host> <cmd>"
        );
    }
    if kind == "mcp_door" || kind == "mcp_http" {
        return "configured MCP server endpoint (scoped by profile)".to_string();
    }
    if kind == "http_proxy" || door_val.get("upstream_host").is_some() {
        return "configured proxy client config (loopback door)".to_string();
    }
    if kind == "jwt_exchange_rs256"
        || kind.ends_with("_app")
        || kind.contains("token")
        || door_val.get("credential_host").is_some()
        || door_val.get("exchange_host").is_some()
    {
        return format!(
            "of-rs door credential {door_name} | of-rs door env {door_name} <ENV_VAR> -- <cmd>"
        );
    }
    if door_val.get("url").is_some() || door_val.get("bind").is_some() {
        return "configured HTTP door endpoint (scoped by profile)".to_string();
    }
    format!("door '{door_name}' ({kind})")
}

/// Extract non-secret metadata for all Doors accessible to `position` from locked `Benchfile.lock`
/// packages (`position = None` shows default doors/profiles only; `position = Some("*")` shows all).
pub fn collect_doors_from_lock(lock_packages: &Value, position: Option<&str>) -> Vec<DoorSummary> {
    let Some(doors) = find_locked_doors(lock_packages) else {
        return Vec::new();
    };
    let pos_filter = position.map(str::trim).filter(|s| !s.is_empty());
    let show_all = pos_filter == Some("*");

    let mut door_names: Vec<&String> = doors.keys().collect();
    door_names.sort();

    let mut summaries = Vec::new();
    for door_name in door_names {
        let Some(door_val) = doors.get(door_name) else {
            continue;
        };
        if !door_val.is_object() {
            continue;
        }
        let kind = door_val
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let door_default = door_val.get("default").and_then(|v| v.as_bool()) == Some(true);
        let default_profile_name = door_val.get("default_profile").and_then(|v| v.as_str());
        let door_matches_pos = match pos_filter {
            None => false,
            Some("*") => true,
            Some(pos) => {
                str_list_matches_position(door_val.get("positions"), pos)
                    || str_list_matches_position(door_val.get("identities"), pos)
            }
        };

        // Normalize profiles (map or array) into sorted (name, value) entries.
        let mut raw_profiles: Vec<(String, &Value)> = Vec::new();
        if let Some(pmap) = door_val.get("profiles").and_then(|v| v.as_object()) {
            for (pk, pv) in pmap {
                if pv.is_object() {
                    raw_profiles.push((pk.clone(), pv));
                }
            }
            raw_profiles.sort_by(|a, b| a.0.cmp(&b.0));
        } else if let Some(parr) = door_val.get("profiles").and_then(|v| v.as_array()) {
            for pv in parr {
                if let Some(pk) = pv.get("name").and_then(|v| v.as_str()) {
                    raw_profiles.push((pk.to_string(), pv));
                }
            }
            raw_profiles.sort_by(|a, b| a.0.cmp(&b.0));
        }

        let matched_profiles: Vec<DoorProfileSummary> = if raw_profiles.is_empty() {
            Vec::new()
        } else if show_all {
            raw_profiles
                .iter()
                .map(|(pk, pv)| build_profile_summary(pk, pv, default_profile_name))
                .collect()
        } else if let Some(pos) = pos_filter {
            let mut exact = Vec::new();
            let mut wildcards = Vec::new();
            let mut defaults = Vec::new();
            for (pk, pv) in &raw_profiles {
                let p_default = pv.get("default").and_then(|v| v.as_bool()) == Some(true)
                    || default_profile_name == Some(pk.as_str());
                let p_exact = str_list_matches_exact(pv.get("positions"), pos)
                    || str_list_matches_exact(pv.get("identities"), pos);
                let p_wild = str_list_has_wildcard(pv.get("positions"))
                    || str_list_has_wildcard(pv.get("identities"));
                if p_exact {
                    exact.push(build_profile_summary(pk, pv, default_profile_name));
                } else if p_wild {
                    wildcards.push(build_profile_summary(pk, pv, default_profile_name));
                } else if p_default {
                    defaults.push(build_profile_summary(pk, pv, default_profile_name));
                }
            }
            if !exact.is_empty() {
                exact
            } else if !wildcards.is_empty() {
                wildcards
            } else {
                defaults
            }
        } else {
            raw_profiles
                .iter()
                .filter(|(pk, pv)| {
                    pv.get("default").and_then(|v| v.as_bool()) == Some(true)
                        || default_profile_name == Some(pk.as_str())
                        || str_list_has_wildcard(pv.get("positions"))
                        || str_list_has_wildcard(pv.get("identities"))
                })
                .map(|(pk, pv)| build_profile_summary(pk, pv, default_profile_name))
                .collect()
        };

        let door_included = if raw_profiles.is_empty() {
            show_all || door_default || door_matches_pos
        } else {
            !matched_profiles.is_empty() || show_all || door_default || door_matches_pos
        };
        if !door_included {
            continue;
        }

        let invoke = door_invoke_hint(door_name, &kind, door_val);
        let door_scope_summary = if matched_profiles.is_empty() {
            derive_scope_summary(door_val)
        } else {
            None
        };
        summaries.push(DoorSummary {
            door: door_name.clone(),
            kind,
            default: door_default,
            profiles: matched_profiles,
            scope_summary: door_scope_summary,
            invoke,
        });
    }

    summaries
}

pub fn format_door_list_table(position: Option<&str>, doors: &[DoorSummary]) -> String {
    let pos_label = match position.map(str::trim).filter(|s| !s.is_empty()) {
        Some("*") => "* (all)".to_string(),
        Some(p) => p.to_string(),
        None => "(default only)".to_string(),
    };
    if doors.is_empty() {
        return format!("No doors assigned for position: {pos_label}");
    }

    let mut w_door = "DOOR".len();
    let mut w_kind = "KIND".len();
    let mut w_prof = "PROFILE".len();
    for d in doors {
        w_door = w_door.max(d.door.len());
        w_kind = w_kind.max(d.kind.len());
        if d.profiles.is_empty() {
            let p = if d.default { "(default)" } else { "-" };
            w_prof = w_prof.max(p.len());
        } else {
            for p in &d.profiles {
                w_prof = w_prof.max(p.name.len());
            }
        }
    }

    let indent = " ".repeat(w_door + 2 + w_kind + 2 + w_prof + 2);
    let mut lines = Vec::new();
    lines.push(format!("Doors for position: {pos_label}"));
    lines.push(String::new());
    lines.push(format!(
        "{:<w_door$}  {:<w_kind$}  {:<w_prof$}  DETAILS",
        "DOOR", "KIND", "PROFILE"
    ));

    for d in doors {
        if d.profiles.is_empty() {
            let p_col = if d.default { "(default)" } else { "-" };
            if let Some(ref scopes) = d.scope_summary {
                lines.push(format!(
                    "{:<w_door$}  {:<w_kind$}  {:<w_prof$}  scopes: {}",
                    d.door, d.kind, p_col, scopes
                ));
                lines.push(format!("{indent}invoke: {}", d.invoke));
            } else {
                lines.push(format!(
                    "{:<w_door$}  {:<w_kind$}  {:<w_prof$}  invoke: {}",
                    d.door, d.kind, p_col, d.invoke
                ));
            }
            continue;
        }
        let last_idx = d.profiles.len().saturating_sub(1);
        for (idx, p) in d.profiles.iter().enumerate() {
            let d_col = if idx == 0 { d.door.as_str() } else { "" };
            let k_col = if idx == 0 { d.kind.as_str() } else { "" };
            let mut details: Vec<String> = Vec::new();
            if let Some(ref scopes) = p.scope_summary {
                if !scopes.is_empty() {
                    details.push(format!("scopes: {scopes}"));
                }
            }
            if !p.allow_tools.is_empty() {
                details.push(format!("allow_tools: {}", p.allow_tools.join(", ")));
            }
            if !p.deny_tools.is_empty() {
                details.push(format!("deny_tools: {}", p.deny_tools.join(", ")));
            }
            if !p.channels.is_empty() {
                details.push(format!("channels: {}", p.channels.join(", ")));
            }
            if !p.verbs.is_empty() {
                details.push(format!("verbs: {}", p.verbs.join(", ")));
            }
            if !p.hosts.is_empty() {
                details.push("hosts:".to_string());
                for (alias, target) in &p.hosts {
                    details.push(format!("  {alias} -> {target}"));
                }
            }
            if idx == last_idx || details.is_empty() {
                details.push(format!("invoke: {}", d.invoke));
            }

            let first = details.first().map(String::as_str).unwrap_or("");
            lines.push(format!(
                "{:<w_door$}  {:<w_kind$}  {:<w_prof$}  {first}",
                d_col, k_col, p.name
            ));
            for extra in details.iter().skip(1) {
                lines.push(format!("{indent}{extra}"));
            }
        }
    }

    lines.join("\n")
}

/// Native `of-rs door list`: inspect locked `Benchfile.lock` doors for a position without secrets.
pub fn cmd_door_list(args: DoorListArgs) -> Result<()> {
    let position = args
        .position
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            std::env::var("OF_POSITION")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    let project = match args.project {
        Some(p) => p,
        None => match resolve_org(&default_config_dir(), args.org.as_deref()) {
            Ok(org) => {
                let p = org.path.as_deref().ok_or_else(|| {
                    anyhow!(
                        "organization {:?} has no path in orgs.yaml; pass --project <dir>",
                        org.name
                    )
                })?;
                expand_home(p)
            }
            Err(e) => {
                if args.org.is_none() && Path::new("Benchfile.lock").is_file() {
                    PathBuf::from(".")
                } else {
                    return Err(e);
                }
            }
        },
    };

    let lock_packages = of_lua_core::read_lock(&project)
        .with_context(|| format!("failed to load Benchfile.lock in {}", project.display()))?;
    let doors = collect_doors_from_lock(&lock_packages, position.as_deref());

    if args.json {
        let out = json!({
            "position": position,
            "doors": doors,
        });
        outln(&serde_json::to_string_pretty(&out)?);
    } else {
        outln(&format_door_list_table(position.as_deref(), &doors));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_card_prefix_prefers_short_or_initials() {
        let o1 = OrgConfig {
            name: "acme-corp".into(),
            path: None,
            server: None,
            short: Some("ac".into()),
            paths: vec![],
        };
        assert_eq!(org_card_prefix(&o1), "AC");

        let o2 = OrgConfig {
            name: "demo-lab".into(),
            path: None,
            server: None,
            short: None,
            paths: vec![],
        };
        assert_eq!(org_card_prefix(&o2), "DL");
    }

    #[test]
    fn resolve_ask_id_matches_ref_case_insensitively_and_scopes_org() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE view_asks (event_id TEXT PRIMARY KEY, org TEXT, ts TEXT, ask TEXT);
             CREATE TABLE event (event_id TEXT PRIMARY KEY, org TEXT, name TEXT, payload TEXT);
             INSERT INTO view_asks VALUES ('ev-1', 'acme', '2026-11-28T18:00:00Z', '{\"ref\":\"AC-42\"}');
             INSERT INTO view_asks VALUES ('ev-2', 'beta', '2026-11-28T18:00:00Z', '{\"ref\":\"BT-10\"}');",
        )
        .unwrap();
        assert_eq!(resolve_ask_id(&conn, "acme", "ac-42").as_deref(), Some("ev-1"));
        assert_eq!(resolve_ask_id(&conn, "acme", "BT-10"), None);
        assert_eq!(resolve_ask_id(&conn, "acme", "AC-99"), None);
    }

    #[test]
    fn a_cut_inbox_says_how_much_it_leaves_out() {
        assert_eq!(inbox_headline(3, 3, "ops"), "3 message(s) queued for ops");
        assert_eq!(inbox_headline(3, 0, "ops"), "3 message(s) queued for ops");
        assert!(inbox_headline(100, 1157, "ops").starts_with("100 of 1157 message(s) queued for ops; 1057 NOT LISTED"));
    }

    #[test]
    fn only_a_service_sends_an_alarm() {
        assert_eq!(send_priority(false, true, true).unwrap(), "urgent");
        assert!(send_priority(false, true, false).is_err());
        assert!(send_priority(true, true, true).is_err());
        assert_eq!(send_priority(true, false, false).unwrap(), "fyi");
        assert_eq!(send_priority(false, false, true).unwrap(), "normal");
    }

    #[test]
    fn waiting_inbox_count_reads_relay_object_shape() {
        let tmp = std::env::temp_dir().join(format!("of-inbox-test-{}", Uuid::now_v7()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(
            tmp.join("relay-queues.json"),
            r#"{"queues":{"acme:ops":{"n":3},"acme:dev":2,"acme:qa":[1,2,3,4]}}"#,
        )
        .unwrap();
        assert_eq!(waiting_inbox_count(&tmp, "acme", "ops"), 3);
        assert_eq!(waiting_inbox_count(&tmp, "acme", "dev"), 2);
        assert_eq!(waiting_inbox_count(&tmp, "acme", "qa"), 4);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn status_payload_carries_done_task_and_reopen_task_fields() {
        let done_pl = build_status_event_payload(
            "acme_ops",
            "working",
            None,
            Some("verified output"),
            Some("ev-task-1"),
            None,
        );
        assert_eq!(done_pl["position"], "acme_ops");
        assert_eq!(done_pl["state"], "working");
        assert_eq!(done_pl["done_task"], "ev-task-1");
        assert!(done_pl.get("reopen_task").is_none());
        assert_eq!(done_pl["note"], "verified output");

        let reopen_pl = build_status_event_payload(
            "acme_ops",
            "working",
            None,
            Some("needs rerun"),
            None,
            Some("ev-task-2"),
        );
        assert_eq!(reopen_pl["reopen_task"], "ev-task-2");
        assert!(reopen_pl.get("done_task").is_none());
        assert_eq!(reopen_pl["note"], "needs rerun");
    }

    #[test]
    fn build_who_rows_emits_structured_json_with_holder_and_presence() {
        let positions = json!([
            {
                "name": "acme_ops",
                "unit": "ops",
                "system": "infra",
                "status": "active",
                "summary": "Runs cluster operations",
                "holder": { "kind": "agent", "runtime": "worker", "session": "ses-1" }
            },
            {
                "name": "acme_done",
                "status": "finished"
            }
        ]);
        let mut panes = HashMap::new();
        panes.insert(
            "acme_ops".to_string(),
            PresenceRow {
                pane: "pane-7".into(),
                state: "idle".into(),
                machine_id: Some("mach-1".into()),
                person: Some("alice".into()),
                session_id: Some("ses-1".into()),
            },
        );
        let mut declared = HashMap::new();
        declared.insert("acme_ops".to_string(), ("working".into(), "".into()));

        let rows = build_who_rows("acme", Some(&positions), &panes, &declared);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "acme_ops");
        assert_eq!(rows[0]["position"], "acme_ops");
        assert_eq!(rows[0]["org"], "acme");
        assert_eq!(rows[0]["state"], "working");
        assert_eq!(rows[0]["pane"], "pane-7");
        assert_eq!(rows[0]["session_id"], "ses-1");
        assert_eq!(rows[0]["machine"], "mach-1");
        assert_eq!(rows[0]["holder"]["runtime"], "worker");
    }

    #[test]
    fn rejects_inactive_recipients_with_redirect_hint_and_allows_override() {
        let positions = vec![
            crate::relay::PositionSpec {
                org: "acme".into(),
                name: "ci_keeper".into(),
                session_id: String::new(),
                runtime: "agent".into(),
                machine: String::new(),
                aliases: vec!["runner_coord".into()],
                status: "active".into(),
                redirect_to: String::new(),
                boundary: String::new(),
                ops_counterpart: String::new(),
            },
            crate::relay::PositionSpec {
                org: "acme".into(),
                name: "runner_coord".into(),
                session_id: String::new(),
                runtime: "agent".into(),
                machine: String::new(),
                aliases: vec!["legacy_runner".into()],
                status: "parked".into(),
                redirect_to: "ci_keeper".into(),
                boundary: String::new(),
                ops_counterpart: String::new(),
            },
            crate::relay::PositionSpec {
                org: "acme".into(),
                name: "old_owner".into(),
                session_id: String::new(),
                runtime: "agent".into(),
                machine: String::new(),
                aliases: vec![],
                status: "closed".into(),
                redirect_to: String::new(),
                boundary: String::new(),
                ops_counterpart: String::new(),
            },
        ];

        assert!(check_recipient_active(&positions, "ci_keeper", false).is_ok());
        assert!(check_recipient_active(&positions, "founder", false).is_ok());

        let err_redirect = check_recipient_active(&positions, "runner_coord", false)
            .unwrap_err()
            .to_string();
        assert!(err_redirect.contains("parked"));
        assert!(err_redirect.contains("ci_keeper"));

        let err_alias = check_recipient_active(&positions, "legacy_runner", false)
            .unwrap_err()
            .to_string();
        assert!(err_alias.contains("runner_coord"));
        assert!(err_alias.contains("ci_keeper"));

        let err_closed = check_recipient_active(&positions, "old_owner", false)
            .unwrap_err()
            .to_string();
        assert!(err_closed.contains("closed"));
        assert!(err_closed.contains("of who"));

        assert!(check_recipient_active(&positions, "runner_coord", true).is_ok());
        assert!(check_recipient_active(&positions, "old_owner", true).is_ok());
    }

    #[test]
    fn eval_waiting_contact_allows_any_prior_exchange_and_blocks_blind_waits() {
        // Zero prior contact in either direction and no open ask -> refused
        let err_none = eval_waiting_contact("obs_keeper", "org_keeper", None, None, false)
            .unwrap_err()
            .to_string();
        assert!(err_none.contains("of send org_keeper"));

        // Peer sent a message (e.g. interim status update) -> allowed without forcing a wasteful ack
        assert!(eval_waiting_contact("obs_keeper", "org_keeper", None, Some(100.0), false).is_ok());
        assert!(eval_waiting_contact("obs_keeper", "org_keeper", Some(90.0), Some(100.0), false).is_ok());

        // We sent the latest message -> allowed
        assert!(eval_waiting_contact("obs_keeper", "org_keeper", Some(120.0), Some(100.0), false).is_ok());
        assert!(eval_waiting_contact("obs_keeper", "org_keeper", Some(120.0), None, false).is_ok());

        // Open ask to the peer -> allowed even with zero prior messages
        assert!(eval_waiting_contact("obs_keeper", "org_keeper", None, None, true).is_ok());
    }

    #[test]
    fn rejects_external_boundary_recipients_and_merges_topology_from_lock() {
        let tmp = std::env::temp_dir().join(format!("of-topo-lock-test-{}", Uuid::now_v7()));
        fs::create_dir_all(&tmp).unwrap();
        let lock_map = json!({
            "packages": {
                "org-pkg": {
                    "configs": {
                        "config/organization.lua": {
                            "values": {
                                "positions": [
                                    {
                                        "name": "ops_operator",
                                        "status": "active",
                                        "holder": { "runtime": "agent", "session": "sess-ops" }
                                    },
                                    {
                                        "name": "shared_builder",
                                        "status": "active",
                                        "holder": { "runtime": "agent", "session": "" }
                                    }
                                ]
                            }
                        }
                    }
                },
                "topo-pkg": {
                    "configs": {
                        "config/topology.lua": {
                            "values": {
                                "positions": {
                                    "shared_builder": {
                                        "boundary": "external_pr",
                                        "ops_counterpart": "ops_operator"
                                    },
                                    "ext_builder_with_counterpart": {
                                        "boundary": "external_pr",
                                        "ops_counterpart": "ops_operator"
                                    },
                                    "ext_builder_standalone": {
                                        "boundary": "external_queue"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        fs::write(tmp.join("Benchfile.lock"), lock_map.to_string()).unwrap();

        let positions = crate::relay::load_positions_from_lock("acme", &tmp);
        assert!(check_recipient_active(&positions, "ops_operator", false).is_ok());

        let err_merged = check_recipient_active(&positions, "shared_builder", false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err_merged,
            "recipient 'shared_builder' is an external seat (boundary: 'external_pr', counterpart: 'ops_operator'); contact it via 'external_pr' or route through 'ops_operator' instead (or pass --allow-inactive)"
        );

        let err_ext_cp = check_recipient_active(&positions, "ext_builder_with_counterpart", false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err_ext_cp,
            "recipient 'ext_builder_with_counterpart' is an external seat (boundary: 'external_pr', counterpart: 'ops_operator'); contact it via 'external_pr' or route through 'ops_operator' instead (or pass --allow-inactive)"
        );

        let err_ext_solo = check_recipient_active(&positions, "ext_builder_standalone", false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err_ext_solo,
            "recipient 'ext_builder_standalone' is an external seat (boundary: 'external_queue'); contact it via 'external_queue' instead (or pass --allow-inactive)"
        );

        // --allow-inactive / --force override allows external seats
        assert!(check_recipient_active(&positions, "ext_builder_with_counterpart", true).is_ok());
        assert!(check_recipient_active(&positions, "ext_builder_standalone", true).is_ok());

        // Also verify array shape in config/topology.lua
        let lock_arr = json!({
            "packages": {
                "topo-pkg": {
                    "configs": {
                        "config/topology.lua": {
                            "values": {
                                "positions": [
                                    {
                                        "name": "ext_arr_seat",
                                        "boundary": "external_pr",
                                        "ops_counterpart": "ops_operator"
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        });
        fs::write(tmp.join("Benchfile.lock"), lock_arr.to_string()).unwrap();
        let arr_positions = crate::relay::load_positions_from_lock("acme", &tmp);
        let err_arr = check_recipient_active(&arr_positions, "ext_arr_seat", false)
            .unwrap_err()
            .to_string();
        assert!(err_arr.contains("external_pr"));
        assert!(err_arr.contains("ops_operator"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn build_ask_amended_payload_matches_asks_lua_schema() {
        // Minimal text-only amendment must omit options & blocking so existing card fields stay intact
        let pl_min = build_ask_amended_payload(
            "019c0000-0000-7000-8000-000000000001",
            "ops_keeper",
            "Updated question checking @/etc/secret and alice@example.com",
            None,
            false,
            None,
            None,
            None,
        );
        assert_eq!(pl_min["ask_id"], "019c0000-0000-7000-8000-000000000001");
        assert_eq!(pl_min["by"], "ops_keeper");
        assert_eq!(
            pl_min["text"],
            "Updated question checking \u{ff20}/etc/secret and alice@example.com"
        );
        assert!(pl_min.get("options").is_none());
        assert!(pl_min.get("blocking").is_none());
        assert!(pl_min.get("version").is_none());
        assert_eq!(pl_min["changed"], json!(["text"]));

        // Full amendment with options, blocking, tags, due, reason
        let pl_full = build_ask_amended_payload(
            "019c0000-0000-7000-8000-000000000002",
            "ops_keeper",
            "Approve revised threshold?",
            Some("yes, 50% | no, keep 25%"),
            true,
            Some("ops, risk"),
            Some("2026-12-01T12:00:00Z"),
            Some("corrected threshold after review"),
        );
        assert_eq!(pl_full["ask_id"], "019c0000-0000-7000-8000-000000000002");
        assert_eq!(pl_full["by"], "ops_keeper");
        assert_eq!(pl_full["text"], "Approve revised threshold?");
        assert_eq!(pl_full["options"], json!(["yes, 50%", "no, keep 25%"]));
        assert_eq!(pl_full["blocking"], json!(true));
        assert_eq!(pl_full["tags"], json!(["ops", "risk"]));
        assert_eq!(pl_full["due"], "2026-12-01T12:00:00Z");
        assert_eq!(pl_full["reason"], "corrected threshold after review");
        assert_eq!(
            pl_full["changed"],
            json!(["text", "options", "blocking", "tags", "due"])
        );

        // `--due none` clears due to null
        let pl_due_none = build_ask_amended_payload(
            "019c0000-0000-7000-8000-000000000003",
            "ops_keeper",
            "No deadline now",
            None,
            false,
            None,
            Some("none"),
            None,
        );
        assert_eq!(pl_due_none["due"], Value::Null);
    }

    #[test]
    fn door_list_scopes_positions_formats_hosts_and_redacts_all_secrets() {
        let tmp = std::env::temp_dir().join(format!("of-door-list-test-{}", Uuid::now_v7()));
        fs::create_dir_all(&tmp).unwrap();
        let lock_doc = json!({
            "lockfile": 1,
            "packages": {
                "access-pkg": {
                    "configs": {
                        "config/access.lua": {
                            "values": {
                                "doors": {
                                    "exec-ops": {
                                        "kind": "ssh_door",
                                        "known_hosts_file": "/srv/secrets/known_hosts",
                                        "profiles": {
                                            "node-ops": {
                                                "positions": ["node_operator"],
                                                "default_user": "root",
                                                "identity_file": "/srv/secrets/node_ops_ed25519",
                                                "hosts": {
                                                    "edge-eu": "root@192.0.2.8",
                                                    "edge-us": "ops@192.0.2.7"
                                                }
                                            },
                                            "gw-admin": {
                                                "positions": ["net_admin"],
                                                "default_user": "root",
                                                "identity_file": "/srv/secrets/gw_admin_ed25519",
                                                "hosts": {
                                                    "gw-1": "198.51.100.1"
                                                }
                                            }
                                        }
                                    },
                                    "ssh-ro": {
                                        "kind": "exec_door",
                                        "profiles": {
                                            "hosts-ro": {
                                                "positions": ["node_operator"],
                                                "default_user": "readonly",
                                                "identity_file": "/srv/secrets/ro_key",
                                                "hosts": {
                                                    "edge-eu": "192.0.2.8"
                                                }
                                            }
                                        }
                                    },
                                    "cluster": {
                                        "kind": "http_proxy",
                                        "upstream_host": "203.0.113.1",
                                        "default_profile": "cluster-ro",
                                        "profiles": {
                                            "cluster-ro": {
                                                "default": true,
                                                "kubeconfig": "/srv/secrets/cluster-ro.kubeconfig",
                                                "positions": ["node_operator"]
                                            },
                                            "cluster-admin": {
                                                "kubeconfig": "/srv/secrets/cluster-admin.kubeconfig",
                                                "positions": ["cluster_keeper"]
                                            }
                                        }
                                    },
                                    "metrics": {
                                        "kind": "mcp_door",
                                        "default_profile": "metrics-ro",
                                        "headers_json_file": "/srv/secrets/metrics-headers.json",
                                        "headers_helper_cmd": "/srv/secrets/metrics-helper.sh",
                                        "profiles": {
                                            "metrics-ro": {
                                                "default": true,
                                                "deny_tools": ["*write*", "*delete*"]
                                            }
                                        }
                                    },
                                    "vault-mcp": {
                                        "kind": "mcp_door",
                                        "oauth_file": "/srv/secrets/vault-oauth.json",
                                        "bearer_token_file": "/srv/secrets/vault.token",
                                        "token": "raw-secret-token-value",
                                        "secret": "top-secret-value",
                                        "profiles": {
                                            "vault-ops": {
                                                "positions": ["sec_keeper"],
                                                "allow_tools": ["read_entry"],
                                                "deny_tools": ["*delete*"]
                                            }
                                        }
                                    },
                                    "vcs-token": {
                                        "kind": "jwt_exchange_rs256",
                                        "default": true,
                                        "pem_path": "/srv/secrets/vcs-app.pem",
                                        "token_helper_cmd": "/srv/secrets/token-helper.sh",
                                        "credential_host": "git.example.org"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });
        fs::write(tmp.join("Benchfile.lock"), lock_doc.to_string()).unwrap();

        let lock_pkgs = of_lua_core::read_lock(&tmp).unwrap();

        // 1. Authorized position sees ONLY its matching doors, profiles, and host aliases
        let ops_doors = collect_doors_from_lock(&lock_pkgs, Some("node_operator"));
        let ops_names: Vec<&str> = ops_doors.iter().map(|d| d.door.as_str()).collect();
        assert_eq!(
            ops_names,
            vec!["cluster", "exec-ops", "metrics", "ssh-ro", "vcs-token"]
        );

        let exec_ops = ops_doors.iter().find(|d| d.door == "exec-ops").unwrap();
        assert_eq!(exec_ops.profiles.len(), 1);
        assert_eq!(exec_ops.profiles[0].name, "node-ops");
        assert_eq!(
            exec_ops.profiles[0].hosts.get("edge-eu").map(String::as_str),
            Some("root@192.0.2.8")
        );
        assert_eq!(
            exec_ops.profiles[0].hosts.get("edge-us").map(String::as_str),
            Some("ops@192.0.2.7")
        );

        let ssh_ro = ops_doors.iter().find(|d| d.door == "ssh-ro").unwrap();
        assert_eq!(ssh_ro.profiles[0].name, "hosts-ro");
        assert_eq!(
            ssh_ro.profiles[0].hosts.get("edge-eu").map(String::as_str),
            Some("readonly@192.0.2.8")
        );

        // 2. Unauthorized position sees ONLY default doors/profiles (no restricted profiles)
        let unauth_doors = collect_doors_from_lock(&lock_pkgs, Some("guest_viewer"));
        let unauth_names: Vec<&str> = unauth_doors.iter().map(|d| d.door.as_str()).collect();
        assert_eq!(unauth_names, vec!["cluster", "metrics", "vcs-token"]);
        assert_eq!(
            unauth_doors.iter().find(|d| d.door == "cluster").unwrap().profiles[0].name,
            "cluster-ro"
        );

        // Empty position also shows defaults only
        let default_only = collect_doors_from_lock(&lock_pkgs, None);
        let default_names: Vec<&str> = default_only.iter().map(|d| d.door.as_str()).collect();
        assert_eq!(default_names, vec!["cluster", "metrics", "vcs-token"]);

        // Wildcard "*" shows every door and every profile
        let all_doors = collect_doors_from_lock(&lock_pkgs, Some("*"));
        let all_names: Vec<&str> = all_doors.iter().map(|d| d.door.as_str()).collect();
        assert_eq!(
            all_names,
            vec!["cluster", "exec-ops", "metrics", "ssh-ro", "vault-mcp", "vcs-token"]
        );
        assert_eq!(
            all_doors.iter().find(|d| d.door == "exec-ops").unwrap().profiles.len(),
            2
        );

        // 3. Secret and credential paths/values MUST NEVER appear in JSON or table output
        let json_out = serde_json::to_string_pretty(&all_doors).unwrap();
        let table_out = format_door_list_table(Some("*"), &all_doors);
        let combined = format!("{json_out}\n{table_out}");
        for forbidden in [
            "identity_file",
            "pem_path",
            "kubeconfig",
            "known_hosts",
            "headers_json_file",
            "headers_helper_cmd",
            "token_helper_cmd",
            "oauth_file",
            "bearer_token_file",
            "/srv/secrets/",
            "node_ops_ed25519",
            "gw_admin_ed25519",
            "vcs-app.pem",
            "raw-secret-token-value",
            "top-secret-value",
        ] {
            assert!(
                !combined.contains(forbidden),
                "door list output leaked forbidden secret/path substring: {forbidden}"
            );
        }

        // Table output contains human-readable host mappings and invoke hints
        let ops_table = format_door_list_table(Some("node_operator"), &ops_doors);
        assert!(ops_table.contains("edge-eu -> root@192.0.2.8"));
        assert!(ops_table.contains("edge-eu -> readonly@192.0.2.8"));
        assert!(ops_table.contains("of-rs door exec exec-ops"));
        assert!(ops_table.contains("*write*, *delete*"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn server_url_fallback_handles_wildcard_ipv6_and_tls() {
        let cfg_v4: crate::coord_server::CoordConfig =
            serde_yaml::from_str("host: 0.0.0.0\nport: 18201\n").unwrap();
        assert_eq!(server_url_from_coord_cfg(&cfg_v4), "http://127.0.0.1:18201");

        let cfg_v6: crate::coord_server::CoordConfig =
            serde_yaml::from_str("host: '::'\nport: 18202\n").unwrap();
        assert_eq!(server_url_from_coord_cfg(&cfg_v6), "http://[::1]:18202");

        let cfg_tls: crate::coord_server::CoordConfig = serde_yaml::from_str(
            "host: 0.0.0.0\nport: 18200\ntls:\n  host: 127.0.0.1\n  port: 18443\n  cert: /tmp/c.pem\n",
        )
        .unwrap();
        assert_eq!(server_url_from_coord_cfg(&cfg_tls), "https://127.0.0.1:18443");
    }

    #[test]
    fn from_is_own_checks_org_and_position_while_allowing_automation() {
        // Different position refused
        assert!(check_from_is_own(false, Some("ops_keeper"), Some("acme"), "acme", Some("other_pos")).is_err());
        // Different org prefix refused even when bare position matches
        assert!(check_from_is_own(false, Some("ops_keeper"), Some("acme"), "acme", Some("other_org:ops_keeper")).is_err());
        // Same org + same position allowed
        assert!(check_from_is_own(false, Some("ops_keeper"), Some("acme"), "acme", Some("acme:ops_keeper")).is_ok());
        assert!(check_from_is_own(false, Some("ops_keeper"), Some("acme"), "acme", Some("ops_keeper")).is_ok());
        // Automation acts for other positions
        assert!(check_from_is_own(true, Some("ops_keeper"), Some("acme"), "acme", Some("other_pos")).is_ok());
        // Unset OF_POSITION allowed
        assert!(check_from_is_own(false, None, None, "acme", Some("other_pos")).is_ok());
    }

    #[test]
    fn wake_duration_and_at_parsing_validates_formats_and_bounds() {
        assert_eq!(parse_wake_duration("5s").unwrap(), 5);
        assert_eq!(parse_wake_duration("30s").unwrap(), 30);
        assert_eq!(parse_wake_duration("5m").unwrap(), 300);
        assert_eq!(parse_wake_duration("2h").unwrap(), 7200);
        assert_eq!(parse_wake_duration("1h30m").unwrap(), 5400);
        assert_eq!(parse_wake_duration("1h30m15s").unwrap(), 5415);
        assert_eq!(parse_wake_duration("45").unwrap(), 45);
        assert_eq!(parse_wake_duration("24h").unwrap(), 86400);
        assert_eq!(parse_wake_duration("86400").unwrap(), 86400);

        for bad in [
            "",
            "   ",
            "0s",
            "4s",
            "4",
            "-10s",
            "+10s",
            "24h1s",
            "25h",
            "86401",
            "1h30",
            "1m2h",
            "5m5m",
            "10d",
            "abc",
            "99999999999999999999s",
        ] {
            assert!(parse_wake_duration(bad).is_err(), "expected error for duration {bad:?}");
        }

        let now = 1_796_000_000i64;
        let target_dt = chrono::DateTime::from_timestamp(now + 120, 0).unwrap();
        let target_utc = target_dt.to_rfc3339_opts(SecondsFormat::Secs, true);
        let (ep, iso) = parse_wake_at(&target_utc, now).unwrap();
        assert_eq!(ep, now + 120);
        assert_eq!(iso, target_utc);

        let offset = chrono::FixedOffset::east_opt(4 * 3600).unwrap();
        let target_off = target_dt
            .with_timezone(&offset)
            .to_rfc3339_opts(SecondsFormat::Secs, false);
        let (ep_off, iso_off) = parse_wake_at(&target_off, now).unwrap();
        assert_eq!(ep_off, now + 120);
        assert_eq!(iso_off, target_utc);

        let too_soon = chrono::DateTime::from_timestamp(now + 2, 0)
            .unwrap()
            .to_rfc3339();
        assert!(parse_wake_at(&too_soon, now).is_err());

        let too_far = chrono::DateTime::from_timestamp(now + 86401, 0)
            .unwrap()
            .to_rfc3339();
        assert!(parse_wake_at(&too_far, now).is_err());

        assert!(parse_wake_at("not-a-timestamp", now).is_err());

        assert_eq!(format_wake_remaining(0), "due");
        assert_eq!(format_wake_remaining(45), "45s");
        assert_eq!(format_wake_remaining(5400), "1h30m");
        assert_eq!(format_wake_remaining(5415), "1h30m15s");
    }

    #[test]
    fn door_list_resolves_token_door_profiles_and_renders_scope_summary() {
        let lock_packages = json!({
            "access-pkg": {
                "configs": {
                    "config/access.lua": {
                        "values": {
                            "doors": {
                                "vcs-broker": {
                                    "kind": "jwt_exchange_rs256",
                                    "private_key_path": "/srv/secrets/vcs-key.pem",
                                    "default_profile": "standard",
                                    "profiles": {
                                        "standard": {
                                            "positions": ["*"],
                                            "permissions": {
                                                "actions": "read",
                                                "contents": "write",
                                                "metadata": "read"
                                            }
                                        },
                                        "actions-write": {
                                            "positions": ["ci_keeper"],
                                            "permissions": {
                                                "actions": "write",
                                                "contents": "write",
                                                "metadata": "read"
                                            },
                                            "repositories": ["repo-a"]
                                        }
                                    }
                                },
                                "vcs-restricted": {
                                    "kind": "jwt_exchange_rs256",
                                    "pem_path": "/srv/secrets/vcs-restricted.pem",
                                    "profiles": {
                                        "release": {
                                            "positions": ["release_bot"],
                                            "scope_summary": "contents:write"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        let ci = collect_doors_from_lock(&lock_packages, Some("ci_keeper"));
        assert_eq!(ci.len(), 1);
        assert_eq!(ci[0].door, "vcs-broker");
        assert_eq!(ci[0].profiles.len(), 1);
        assert_eq!(ci[0].profiles[0].name, "actions-write");
        assert_eq!(
            ci[0].profiles[0].scope_summary.as_deref(),
            Some("actions:write, contents:write, metadata:read (repos: repo-a)")
        );
        let ci_table = format_door_list_table(Some("ci_keeper"), &ci);
        assert!(ci_table.contains("actions-write"));
        assert!(ci_table.contains("scopes: actions:write, contents:write, metadata:read (repos: repo-a)"));
        assert!(!ci_table.contains("/srv/secrets/"));

        let dev = collect_doors_from_lock(&lock_packages, Some("acme_dev"));
        assert_eq!(dev.len(), 1);
        assert_eq!(dev[0].profiles.len(), 1);
        assert_eq!(dev[0].profiles[0].name, "standard");
        assert_eq!(
            dev[0].profiles[0].scope_summary.as_deref(),
            Some("actions:read, contents:write, metadata:read")
        );

        let rel = collect_doors_from_lock(&lock_packages, Some("release_bot"));
        assert_eq!(rel.len(), 2);
        let restricted = rel.iter().find(|d| d.door == "vcs-restricted").unwrap();
        assert_eq!(restricted.profiles[0].name, "release");
        assert_eq!(restricted.profiles[0].scope_summary.as_deref(), Some("contents:write"));
    }
}
