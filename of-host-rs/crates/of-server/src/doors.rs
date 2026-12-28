//! Generic, zero-opinion Credential & Reverse-Proxy Doors for `of-supervisor`.
//!
//! Configured purely by whatever JSON manifest the organization's locked `"doors"`
//! command returns (zero hardcoded package, org, or tool names in Rust).
//!
//! Two generic primitives:
//! 1. `http_proxies`: loopback HTTP/1.1 (+ Upgrade/SPDY/WebSocket) reverse proxy to an
//!    upstream TLS endpoint, swapping per-identity ephemeral door Bearer tokens for real
//!    upstream Bearer tokens held strictly in supervisor RAM, emitting zero-secret client
//!    config files and audit-logging every request to SQLite.
//! 2. `token_doors`: Unix-socket (`doors.sock`, `0o600`) short-lived RS256 JWT -> Bearer
//!    token broker cached purely in supervisor RAM (zero token or lock files on disk).

use crate::decisions::StoreDir;
use crate::supervisor::bind_private_unix_socket;
use anyhow::{anyhow, Context, Result};
use axum::extract::{Path as AxumPath, State};
use base64::engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL};
use base64::Engine;
use of_lua_core::{collect_verified_lib_sources, eval_call, find_command, grants::load_active_grants, read_lock};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Cursor;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;

const MAX_REQ_HEAD_BYTES: usize = 64 * 1024;
const MAX_DOOR_LINE_BYTES: u64 = 64 * 1024;
const MAX_STREAM_FRAME_BYTES: usize = 4 * 1024 * 1024;

pub const STREAM_FRAME_STDIN: u8 = 0;
pub const STREAM_FRAME_STDOUT: u8 = 1;
pub const STREAM_FRAME_STDERR: u8 = 2;
pub const STREAM_FRAME_EOF_STDIN: u8 = 3;
pub const STREAM_FRAME_EXIT: u8 = 4;

pub async fn write_stream_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    tag: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    if payload.len() > MAX_STREAM_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "stream frame exceeds maximum length",
        ));
    }
    let len = payload.len() as u32;
    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&len.to_be_bytes());
    w.write_all(&hdr).await?;
    if !payload.is_empty() {
        w.write_all(payload).await?;
    }
    Ok(())
}

pub async fn read_stream_frame<R: AsyncRead + Unpin>(
    r: &mut R,
) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0u8; 1];
    let n = r.read(&mut tag).await?;
    if n == 0 {
        return Ok(None);
    }
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_STREAM_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream frame exceeds maximum length",
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload).await?;
    }
    Ok(Some((tag[0], payload)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSshArgs {
    pub target: String,
    pub command: String,
    pub stdin_null: bool,
}

/// Parse OpenSSH-compatible CLI arguments (`[ssh-opts...] [user@]target cmd...`),
/// discarding client-supplied auth/user/config flags because the supervisor enforces
/// its own key, user, known_hosts, and host allowlist.
pub fn parse_ssh_cli_args(args: &[String]) -> Result<ParsedSshArgs> {
    const VALUE_FLAGS: &[char] = &[
        'b', 'B', 'c', 'D', 'E', 'e', 'F', 'I', 'i', 'J', 'L', 'l', 'm', 'O', 'o', 'P', 'p', 'Q',
        'R', 'S', 'W', 'w',
    ];
    let mut i = 0usize;
    let mut stdin_null = false;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a.starts_with('-') && a.len() >= 2 && !a.starts_with("--") {
            let mut chars = a[1..].chars();
            let first = chars.next().unwrap_or(' ');
            if VALUE_FLAGS.contains(&first) {
                if a.len() == 2 {
                    i += 2;
                } else {
                    i += 1;
                }
            } else {
                if a[1..].contains('n') {
                    stdin_null = true;
                }
                i += 1;
            }
            continue;
        }
        break;
    }
    if i >= args.len() {
        return Err(anyhow!("missing target host in remote exec arguments"));
    }
    let raw_target = &args[i];
    let target = raw_target
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(raw_target)
        .to_string();
    let command = args[i + 1..].join(" ");
    if command.trim().is_empty() {
        return Err(anyhow!(
            "remote command is required (interactive login shells are disabled on exec doors)"
        ));
    }
    Ok(ParsedSshArgs {
        target,
        command,
        stdin_null,
    })
}

const STATIC_INVOKE_LUA: &str = r#"
return {
  invoke = function(mod_path, fn_name, args)
    local m = require(mod_path)
    local fn = type(m) == "table" and m[fn_name] or nil
    if type(fn) ~= "function" then
      error("no function " .. tostring(mod_path) .. "." .. tostring(fn_name))
    end
    return fn(table.unpack(args or {}))
  end,
}
"#;

#[derive(Debug, Deserialize)]
pub struct DoorManifest {
    #[serde(default)]
    pub socket: Option<String>,
    #[serde(default)]
    pub http_proxies: Vec<HttpProxySpec>,
    #[serde(default)]
    pub token_doors: Vec<TokenDoorSpec>,
    #[serde(default)]
    pub exec_doors: Vec<ExecDoorSpec>,
    #[serde(default)]
    pub mcp_doors: Vec<McpDoorSpec>,
}

fn deserialize_opt_string_or_vec<'de, D>(deserializer: D) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, SeqAccess, Visitor};
    struct StringOrVec;
    impl<'de> Visitor<'de> for StringOrVec {
        type Value = Option<Vec<String>>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a string, a sequence of strings, or null")
        }
        fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D2: serde::Deserializer<'de>>(self, d: D2) -> std::result::Result<Self::Value, D2::Error> {
            d.deserialize_any(self)
        }
        fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
            if v.is_empty() {
                Ok(None)
            } else {
                Ok(Some(vec![v.to_string()]))
            }
        }
        fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
            if v.is_empty() {
                Ok(None)
            } else {
                Ok(Some(vec![v]))
            }
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<String>()? {
                if !item.is_empty() {
                    out.push(item);
                }
            }
            if out.is_empty() {
                Ok(None)
            } else {
                Ok(Some(out))
            }
        }
    }
    deserializer.deserialize_option(StringOrVec)
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct McpDoorSpec {
    pub name: String,
    pub bind: String,
    #[serde(default)]
    pub upstream_url: Option<String>,
    #[serde(default)]
    pub oauth_file: Option<String>,
    #[serde(default)]
    pub bearer_token_file: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_vec")]
    pub headers_helper_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub emit_tokens_dir: Option<String>,
    /// Optional loopback-only compatibility path (e.g. `"/mcp"`) that maps to the door's
    /// `"default"` profile (still enforcing full tool policy + audit logging). Off by default.
    #[serde(default)]
    pub default_compat_path: Option<String>,
    #[serde(default)]
    pub profiles: Vec<McpProfileSpec>,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct McpProfileSpec {
    pub name: String,
    #[serde(default)]
    pub identities: Vec<String>,
    #[serde(default)]
    pub allow_tools: Vec<String>,
    #[serde(default)]
    pub deny_tools: Vec<String>,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct ExecDoorSpec {
    pub name: String,
    #[serde(default)]
    pub emit_tokens_dir: Option<String>,
    #[serde(default)]
    pub profiles: Vec<ExecProfileSpec>,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct ExecProfileSpec {
    pub name: String,
    pub identity_file: String,
    pub known_hosts_file: String,
    pub default_user: String,
    #[serde(default)]
    pub hosts: HashMap<String, String>,
    #[serde(default)]
    pub identities: Vec<String>,
    #[serde(default = "default_exec_timeout")]
    pub timeout_seconds: u64,
}

fn default_exec_timeout() -> u64 {
    60
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct HttpProxySpec {
    pub name: String,
    pub bind: String,
    #[serde(default)]
    pub upstream_host: String,
    #[serde(default)]
    pub upstream_port: Option<u16>,
    #[serde(default)]
    pub upstream_sni: Option<String>,
    #[serde(default)]
    pub use_system_roots: bool,
    #[serde(default)]
    pub auth_header_prefix: Option<String>,
    #[serde(default)]
    pub allowed_methods: Vec<String>,
    #[serde(default)]
    pub deny_path_patterns: Vec<String>,
    #[serde(default)]
    pub context_name: Option<String>,
    #[serde(default)]
    pub emit_client_configs_dir: Option<String>,
    #[serde(default)]
    pub default_symlink_path: Option<String>,
    #[serde(default)]
    pub profiles: Vec<ProxyProfileSpec>,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct ProxyProfileSpec {
    pub name: String,
    #[serde(default)]
    pub source_client_config: Option<String>,
    #[serde(default)]
    pub ca_pem_path: Option<String>,
    #[serde(default)]
    pub bearer_token_path: Option<String>,
    #[serde(default)]
    pub auth_header_prefix: Option<String>,
    #[serde(default)]
    pub headers_json_file: Option<String>,
    #[serde(default)]
    pub header_map: HashMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_vec")]
    pub token_helper_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub token_ttl_seconds: Option<u64>,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub identities: Vec<String>,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct TokenDoorProfile {
    /// `None`: no list was declared. An empty list lets nobody in.
    #[serde(default)]
    pub positions: Option<Vec<String>>,
    #[serde(default)]
    pub exchange_body: Option<Value>,
    #[serde(default)]
    pub scope_summary: Option<String>,
    #[serde(default)]
    pub default: bool,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct TokenDoorSpec {
    pub name: String,
    pub kind: String,
    pub issuer: String,
    pub pem_path: String,
    pub exchange_host: String,
    #[serde(default = "default_https_port")]
    pub exchange_port: u16,
    pub exchange_path: String,
    #[serde(default = "default_ttl")]
    pub ttl_seconds: u64,
    #[serde(default)]
    pub credential_host: Option<String>,
    #[serde(default)]
    pub credential_username: Option<String>,
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
    #[serde(default)]
    pub emit_tokens_dir: Option<String>,
    /// `None`: no list was declared, the door is open to everybody. An empty list lets nobody in.
    #[serde(default)]
    pub identities: Option<Vec<String>>,
    #[serde(default)]
    pub default_profile: Option<String>,
    #[serde(default)]
    pub exchange_body: Option<Value>,
    #[serde(default)]
    pub scope_summary: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, TokenDoorProfile>,
}

fn default_https_port() -> u16 {
    443
}
fn default_ttl() -> u64 {
    3300
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(p)
    }
}

fn random_door_token() -> Result<String> {
    let mut buf = [0u8; 32];
    let mut f = fs::File::open("/dev/urandom").context("opening /dev/urandom")?;
    std::io::Read::read_exact(&mut f, &mut buf)?;
    Ok(hex::encode(buf))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// A value a reload replaces as a whole. A reader takes the current one and keeps it for as long as
/// it needs; the lock is held only to clone or swap the `Arc`, never across an await.
struct Live<T>(RwLock<Arc<T>>);

impl<T> Live<T> {
    fn new(value: T) -> Self {
        Live(RwLock::new(Arc::new(value)))
    }

    fn now(&self) -> Arc<T> {
        Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn set(&self, value: T) {
        let next = Arc::new(value);
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = next;
    }
}

/// Whoever a door token stands for.
trait Bound {
    fn identity(&self) -> &str;
}

impl Bound for BoundIdentity {
    fn identity(&self) -> &str {
        &self.identity
    }
}

impl Bound for BoundMcpIdentity {
    fn identity(&self) -> &str {
        &self.identity
    }
}

impl Bound for BoundExecIdentity {
    fn identity(&self) -> &str {
        &self.identity
    }
}

/// Token doors bind the bare identity.
impl Bound for String {
    fn identity(&self) -> &str {
        self
    }
}

/// The token each identity of a running door already has; empty at start.
fn tokens_in_use<B: Bound>(bindings: &[(String, B)]) -> HashMap<String, String> {
    bindings
        .iter()
        .map(|(tok, bound)| (bound.identity().to_string(), tok.clone()))
        .collect()
}

/// The door token of `id`: the one in use if there is one, else the one kept in `emit_dir`, else a new one.
fn door_token(emit_dir: Option<&Path>, id: &str, in_use: &HashMap<String, String>) -> Result<String> {
    let path = emit_dir.map(|dir| dir.join(format!("{id}.token")));
    match (in_use.get(id), path) {
        (Some(tok), path) => {
            if let Some(p) = path {
                if read_stable_token(&p).is_none() {
                    write_stable_token(&p, tok)?;
                }
            }
            Ok(tok.clone())
        }
        (None, Some(p)) => load_or_create_stable_token(&p),
        (None, None) => random_door_token(),
    }
}

/// Create the folder a door hands its tokens out in (`0o700`).
fn prepare_emit_dir(configured: Option<&str>) -> Result<Option<PathBuf>> {
    let Some(dir) = configured.map(expand_home) else {
        return Ok(None);
    };
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(Some(dir))
}

/// The folders the doors hand their login files out in, each with the identities whose files stay.
#[derive(Default)]
struct LoginFolders(BTreeMap<PathBuf, BTreeSet<String>>);

impl LoginFolders {
    /// Everybody the manifest names, also in a profile that did not load or a door that did not open.
    fn declared_by(manifest: &DoorManifest) -> Self {
        let mut folders = Self::default();
        for door in &manifest.http_proxies {
            let folder = door.emit_client_configs_dir.as_deref();
            for prof in &door.profiles {
                folders.keep(folder, prof.identities.iter().map(String::as_str));
                folders.keep(folder, prof.default.then_some("default"));
            }
        }
        for door in &manifest.mcp_doors {
            for prof in &door.profiles {
                folders.keep(door.emit_tokens_dir.as_deref(), prof.identities.iter().map(String::as_str));
            }
        }
        for door in &manifest.token_doors {
            folders.keep(door.emit_tokens_dir.as_deref(), token_door_identities(door).iter().map(String::as_str));
        }
        for door in &manifest.exec_doors {
            for prof in &door.profiles {
                folders.keep(door.emit_tokens_dir.as_deref(), prof.identities.iter().map(String::as_str));
            }
        }
        folders
    }

    fn keep<'a>(&mut self, folder: Option<&str>, identities: impl IntoIterator<Item = &'a str>) {
        if let Some(dir) = folder {
            let kept = self.0.entry(expand_home(dir)).or_default();
            kept.extend(identities.into_iter().map(str::to_string));
        }
    }

    fn keep_bound<B: Bound>(&mut self, folder: Option<&str>, bindings: &[(String, B)]) {
        self.keep(folder, bindings.iter().map(|(_, bound)| bound.identity()));
    }

    /// Remove the login files of everybody else. Whatever a door did not write stays.
    fn remove_old_files(self) {
        // Two doors may share a folder and spell it differently.
        let mut folders: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
        for (dir, identities) in self.0 {
            if let Ok(dir) = fs::canonicalize(dir) {
                folders.entry(dir).or_default().extend(identities);
            }
        }
        for (dir, identities) in folders {
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            let mut removed = 0usize;
            for path in entries.flatten().map(|entry| entry.path()) {
                let identity = path.file_stem().and_then(|stem| stem.to_str());
                if identity.is_none_or(|id| identities.contains(id)) || !is_login_file(&path) {
                    continue;
                }
                match fs::remove_file(&path) {
                    Ok(()) => removed += 1,
                    Err(e) => eprintln!("of-doors: cannot remove the old login file {}: {e}", path.display()),
                }
            }
            if removed > 0 {
                eprintln!("of-doors: {}: removed {removed} login files of identities without access", dir.display());
            }
        }
    }
}

/// Whether a door wrote this file: one of its kinds, with a door token in it. A link is never one.
fn is_login_file(path: &Path) -> bool {
    if !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("token") => read_stable_token(path).is_some(),
        Some("url" | "kubeconfig") => fs::read_to_string(path).is_ok_and(|text| {
            text.split("/d/").skip(1).any(|rest| {
                rest.as_bytes().get(..64).is_some_and(|tok| tok.iter().all(u8::is_ascii_hexdigit))
            })
        }),
        _ => false,
    }
}

type ProxyBindings = Vec<(String, BoundIdentity)>;
type McpBindings = Vec<(String, BoundMcpIdentity)>;
type ExecBindings = Vec<(String, BoundExecIdentity)>;

#[derive(Clone)]
struct DynamicTokenSource {
    cmd: Vec<String>,
    ttl_seconds: u64,
    cache: Arc<Mutex<Option<CachedToken>>>,
}

#[derive(Clone)]
struct BoundIdentity {
    identity: String,
    profile: String,
    upstream_token: String,
    auth_header_prefix: String,
    extra_headers: Vec<(String, String)>,
    dynamic_token: Option<DynamicTokenSource>,
}

struct LoadedClientCred {
    ca_pem: Option<Vec<u8>>,
    token: String,
    extra_headers: Vec<(String, String)>,
    upstream_host: Option<String>,
    upstream_port: Option<u16>,
    dynamic_token: Option<DynamicTokenSource>,
}

const HELPER_TIMEOUT: Duration = Duration::from_secs(15);
const HELPER_MAX_OUTPUT_BYTES: usize = 64 * 1024;

fn is_rfc7230_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

fn validate_header_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(anyhow!("empty header name"));
    }
    if !name.bytes().all(is_rfc7230_tchar) {
        return Err(anyhow!("invalid RFC 7230 header name: {name:?}"));
    }
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "host" | "authorization" | "content-length" | "transfer-encoding" | "connection"
    ) {
        return Err(anyhow!("reserved header name not allowed in header_map: {name:?}"));
    }
    Ok(())
}

fn validate_header_value(label: &str, val: &str) -> Result<()> {
    if val
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t') || b == 0x7f)
    {
        return Err(anyhow!("{label} contains disallowed control/CRLF/NUL bytes"));
    }
    Ok(())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Validate and canonicalize an HTTP/1.1 request target for `deny_path_patterns` matching.
/// Fails closed (returns `Err`) on non-origin-form targets, backslashes, NUL/control chars,
/// malformed `%XX`, and double-encoded `%25`.
fn canonicalize_request_path(raw_target: &str) -> std::result::Result<String, String> {
    if !raw_target.starts_with('/') {
        return Err("request target must be origin-form starting with '/'".into());
    }
    if raw_target
        .bytes()
        .any(|b| b == b'\\' || b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err("request target contains disallowed control or backslash characters".into());
    }
    // Reject encoded NUL anywhere in raw target (including query/fragment).
    let raw_bytes = raw_target.as_bytes();
    for i in 0..raw_bytes.len().saturating_sub(2) {
        if raw_bytes[i] == b'%' && raw_bytes[i + 1] == b'0' && raw_bytes[i + 2] == b'0' {
            return Err("request target contains encoded NUL byte".into());
        }
    }
    // Strip ?query and #fragment
    let path_end = raw_target
        .find(|c| c == '?' || c == '#')
        .unwrap_or(raw_target.len());
    let path_part = &raw_target[..path_end];

    // Percent-decode once, rejecting malformed %XX, %25 (double-encoding), %00, %5c, control chars.
    let bytes = path_part.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("malformed percent-encoding in request target".into());
            }
            let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) else {
                return Err("malformed percent-encoding in request target".into());
            };
            let b = (hi << 4) | lo;
            if b == b'%' {
                return Err("double-encoded percent sequence (%25) is not allowed".into());
            }
            if b == 0 || b < 0x20 || b == 0x7f || b == b'\\' {
                return Err("disallowed encoded character in request target".into());
            }
            decoded.push(b);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let decoded_str =
        String::from_utf8(decoded).map_err(|_| "non-utf8 percent-decoded request target".to_string())?;

    // Collapse `//` and resolve `.` and `..` segments per RFC 3986.
    let trailing_slash = decoded_str.ends_with('/')
        || decoded_str.ends_with("/.")
        || decoded_str.ends_with("/..");
    let mut stack: Vec<&str> = Vec::new();
    for seg in decoded_str.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        Ok("/".to_string())
    } else if trailing_slash {
        Ok(format!("/{}/", stack.join("/")))
    } else {
        Ok(format!("/{}", stack.join("/")))
    }
}

fn validate_helper_binary(raw_bin: &str) -> Result<PathBuf> {
    if raw_bin.is_empty() || raw_bin.contains('\0') {
        return Err(anyhow!("invalid helper binary path"));
    }
    if Path::new(raw_bin)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(anyhow!("helper binary path must not contain '..'"));
    }
    let bin = expand_home(raw_bin);
    if !bin.is_absolute() {
        return Err(anyhow!(
            "helper binary must be an absolute path (bare PATH names are not allowed)"
        ));
    }
    if bin
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(anyhow!("resolved helper binary path must not contain '..'"));
    }
    Ok(bin)
}

fn run_helper_command(cmd_argv: &[String]) -> Result<String> {
    run_helper_command_with_timeout(cmd_argv, HELPER_TIMEOUT)
}

fn run_helper_command_with_timeout(cmd_argv: &[String], timeout: Duration) -> Result<String> {
    use std::io::Read;
    if cmd_argv.is_empty() {
        return Err(anyhow!("empty helper command"));
    }
    let bin = validate_helper_binary(&cmd_argv[0])?;
    let mut cmd = Command::new(&bin);
    for arg in &cmd_argv[1..] {
        cmd.arg(expand_home(arg));
    }
    let mut child = cmd
        .env("SSH_AUTH_SOCK", "")
        .env("OF_AUTOMATION", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning credential helper {}", bin.display()))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let cap = (HELPER_MAX_OUTPUT_BYTES as u64) + 1;
    let out_reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        if let Some(p) = stdout_pipe {
            p.take(cap).read_to_end(&mut buf)?;
        }
        Ok(buf)
    });
    let err_reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        if let Some(p) = stderr_pipe {
            p.take(cap).read_to_end(&mut buf)?;
        }
        Ok(buf)
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_reader.join();
                    let _ = err_reader.join();
                    return Err(anyhow!(
                        "credential helper timed out after {}s",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };

    let stdout_bytes = out_reader
        .join()
        .map_err(|_| anyhow!("credential helper stdout reader panicked"))??;
    let _stderr_bytes = err_reader
        .join()
        .map_err(|_| anyhow!("credential helper stderr reader panicked"))??;

    if stdout_bytes.len() > HELPER_MAX_OUTPUT_BYTES {
        return Err(anyhow!(
            "credential helper stdout exceeded {} byte limit",
            HELPER_MAX_OUTPUT_BYTES
        ));
    }
    if !status.success() {
        return Err(anyhow!(
            "credential helper failed (exit {:?})",
            status.code()
        ));
    }
    Ok(String::from_utf8_lossy(&stdout_bytes).trim().to_string())
}

fn parse_bearer_from_helper_output(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("credential helper returned empty output"));
    }
    let tok = if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed).context("parsing JSON from credential helper")?;
        if let Some(t) = v.get("token").or_else(|| v.get("access_token")).and_then(|x| x.as_str()) {
            t.trim().to_string()
        } else if let Some(obj) = v.as_object() {
            let mut found = None;
            for (k, val) in obj {
                if k.eq_ignore_ascii_case("authorization") {
                    if let Some(s) = val.as_str() {
                        let s = s.trim();
                        if let Some(rest) = s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")) {
                            found = Some(rest.trim().to_string());
                        } else {
                            found = Some(s.to_string());
                        }
                        break;
                    }
                }
            }
            found.ok_or_else(|| anyhow!("credential helper JSON missing token or Authorization header"))?
        } else {
            return Err(anyhow!("credential helper JSON missing token or Authorization header"));
        }
    } else {
        trimmed.to_string()
    };
    if tok.is_empty() {
        return Err(anyhow!("credential helper returned empty token"));
    }
    validate_header_value("credential helper token", &tok)?;
    Ok(tok)
}

/// Extract CA PEM and upstream auth credentials from kubeconfig, explicit files,
/// multi-header JSON file, or dynamic token helper command.
fn load_profile_cred(spec: &ProxyProfileSpec, use_system_roots: bool) -> Result<LoadedClientCred> {
    if let Some(cmd) = &spec.token_helper_cmd {
        let raw = run_helper_command(cmd)?;
        let token = parse_bearer_from_helper_output(&raw)?;
        let (ca_pem, upstream_host, upstream_port) = if raw.trim().starts_with('{') {
            let v: Value = serde_json::from_str(raw.trim()).context("parsing token helper JSON")?;
            let ca = v
                .get("ca_pem")
                .and_then(|x| x.as_str())
                .map(|s| s.as_bytes().to_vec())
                .or_else(|| {
                    v.get("ca_pem_b64")
                        .and_then(|x| x.as_str())
                        .and_then(|b| B64.decode(b.trim()).ok())
                });
            let uh = match v.get("upstream_host").and_then(|x| x.as_str()) {
                Some(s) => {
                    let s = s.trim();
                    if s.is_empty() {
                        None
                    } else {
                        validate_header_value("helper upstream_host", s)?;
                        if s.chars().any(char::is_whitespace) {
                            return Err(anyhow!("helper upstream_host contains whitespace"));
                        }
                        Some(s.to_string())
                    }
                }
                None => None,
            };
            let up = match v.get("upstream_port") {
                Some(Value::Null) | None => None,
                Some(val) => {
                    let p = val
                        .as_u64()
                        .ok_or_else(|| anyhow!("helper upstream_port must be an integer 1..=65535"))?;
                    if p == 0 || p > 65535 {
                        return Err(anyhow!("helper upstream_port {p} out of valid range 1..=65535"));
                    }
                    Some(p as u16)
                }
            };
            (ca, uh, up)
        } else {
            (None, None, None)
        };
        let ca_final = match ca_pem {
            Some(c) => Some(c),
            None if use_system_roots => None,
            None => match &spec.ca_pem_path {
                Some(p) => Some(fs::read(expand_home(p))?),
                None => return Err(anyhow!("profile {} missing ca_pem from helper or ca_pem_path", spec.name)),
            },
        };
        let ttl = spec.token_ttl_seconds.unwrap_or(45);
        let dyn_src = DynamicTokenSource {
            cmd: cmd.clone(),
            ttl_seconds: ttl,
            cache: Arc::new(Mutex::new(Some(CachedToken {
                token: token.clone(),
                expires_at: Instant::now() + Duration::from_secs(ttl),
            }))),
        };
        return Ok(LoadedClientCred {
            ca_pem: ca_final,
            token,
            extra_headers: Vec::new(),
            upstream_host,
            upstream_port,
            dynamic_token: Some(dyn_src),
        });
    }
    if let Some(src) = &spec.source_client_config {
        let path = expand_home(src);
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("reading source client config {}", path.display()))?;
        let doc: serde_yaml::Value = serde_yaml::from_str(&raw)
            .with_context(|| format!("parsing YAML client config {}", path.display()))?;
        let ca_b64 = doc
            .get("clusters")
            .and_then(|v| v.as_sequence())
            .and_then(|s| s.first())
            .and_then(|c| c.get("cluster"))
            .and_then(|c| c.get("certificate-authority-data"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing certificate-authority-data in {}", path.display()))?;
        let token = doc
            .get("users")
            .and_then(|v| v.as_sequence())
            .and_then(|s| s.first())
            .and_then(|u| u.get("user"))
            .and_then(|u| u.get("token"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing user.token in {}", path.display()))?
            .trim()
            .to_string();
        validate_header_value("source_client_config token", &token)?;
        let ca_pem = B64
            .decode(ca_b64.trim())
            .with_context(|| format!("decoding base64 CA in {}", path.display()))?;
        return Ok(LoadedClientCred {
            ca_pem: Some(ca_pem),
            token,
            extra_headers: Vec::new(),
            upstream_host: None,
            upstream_port: None,
            dynamic_token: None,
        });
    }
    let ca_pem = if use_system_roots && spec.ca_pem_path.is_none() {
        None
    } else {
        let ca_path = expand_home(
            spec.ca_pem_path
                .as_deref()
                .ok_or_else(|| anyhow!("profile {} missing source_client_config or ca_pem_path", spec.name))?,
        );
        Some(fs::read(&ca_path)?)
    };
    if let Some(hj) = &spec.headers_json_file {
        let path = expand_home(hj);
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("reading headers_json_file {}", path.display()))?;
        let v: Value = serde_json::from_str(&raw)
            .with_context(|| format!("parsing headers_json_file {}", path.display()))?;
        let mut hdrs = Vec::new();
        let mut keys: Vec<&String> = spec.header_map.keys().collect();
        keys.sort();
        for hdr_name in keys {
            validate_header_name(hdr_name)?;
            let json_key = &spec.header_map[hdr_name];
            let val = v
                .get(json_key)
                .and_then(|x| x.as_str())
                .ok_or_else(|| anyhow!("headers_json_file missing field {:?} for header {:?}", json_key, hdr_name))?
                .trim()
                .to_string();
            validate_header_value(&format!("header {hdr_name:?}"), &val)?;
            hdrs.push((hdr_name.clone(), val));
        }
        return Ok(LoadedClientCred {
            ca_pem,
            token: String::new(),
            extra_headers: hdrs,
            upstream_host: None,
            upstream_port: None,
            dynamic_token: None,
        });
    }
    let tok_path = expand_home(
        spec.bearer_token_path
            .as_deref()
            .ok_or_else(|| anyhow!("profile {} missing bearer_token_path", spec.name))?,
    );
    let token = fs::read_to_string(&tok_path)?.trim().to_string();
    validate_header_value("bearer_token_path token", &token)?;
    Ok(LoadedClientCred {
        ca_pem,
        token,
        extra_headers: Vec::new(),
        upstream_host: None,
        upstream_port: None,
        dynamic_token: None,
    })
}

fn write_zero_secret_client_config(
    path: &Path,
    bind: &str,
    context_name: &str,
    identity: &str,
    door_token: &str,
) -> Result<()> {
    // Use path-prefix door token (`/d/<token>`) so modern client-go (which refuses sending
    // Bearer headers over plain loopback HTTP) authenticates every REST/watch/exec/port-forward call.
    let body = format!(
        "apiVersion: v1\nkind: Config\nclusters:\n- name: {context_name}\n  cluster:\n    server: http://{bind}/d/{door_token}\ncontexts:\n- name: {context_name}\n  context:\n    cluster: {context_name}\n    user: {identity}\ncurrent-context: {context_name}\nusers:\n- name: {identity}\n  user: {{}}\n"
    );
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn build_tls_connector_from_ca(ca_pem: &[u8]) -> Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    let mut cursor = Cursor::new(ca_pem);
    let certs: Vec<_> = rustls_pemfile::certs(&mut cursor).collect::<std::result::Result<Vec<_>, _>>()?;
    if certs.is_empty() {
        return Err(anyhow!("no CA certificates found in PEM"));
    }
    for cert in certs {
        roots.add(cert)?;
    }
    let cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(cfg)))
}

fn build_webpki_tls_connector() -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(cfg))
}

fn parse_server_name(sni: &str) -> Result<ServerName<'static>> {
    if let Ok(ip) = sni.parse::<IpAddr>() {
        Ok(ServerName::IpAddress(ip.into()))
    } else {
        ServerName::try_from(sni.to_string()).map_err(|_| anyhow!("invalid SNI host: {sni:?}"))
    }
}

#[derive(Clone, Default)]
struct ProxyPolicy {
    allowed_methods: Vec<String>,
    deny_path_patterns: Vec<String>,
}

#[derive(Debug)]
enum ProxyRewriteErr {
    Unauthorized(&'static str),
    BadRequest {
        reason: String,
        actor: String,
        profile: String,
        method: String,
        target: String,
    },
    MethodNotAllowed {
        reason: String,
        actor: String,
        profile: String,
        method: String,
        target: String,
    },
    Forbidden {
        reason: String,
        actor: String,
        profile: String,
        method: String,
        target: String,
    },
    InvalidUpstreamHeader(String),
}

async fn resolve_bound_upstream_token(bound: &BoundIdentity) -> Result<String> {
    if let Some(dyn_src) = &bound.dynamic_token {
        {
            let guard = dyn_src.cache.lock().await;
            if let Some(c) = guard.as_ref() {
                if c.expires_at > Instant::now() + Duration::from_secs(5) {
                    return Ok(c.token.clone());
                }
            }
        }
        let cmd = dyn_src.cmd.clone();
        let raw = tokio::task::spawn_blocking(move || run_helper_command(&cmd)).await??;
        let tok = parse_bearer_from_helper_output(&raw)?;
        validate_header_value("refreshed dynamic token", &tok)?;
        {
            let mut guard = dyn_src.cache.lock().await;
            *guard = Some(CachedToken {
                token: tok.clone(),
                expires_at: Instant::now() + Duration::from_secs(dyn_src.ttl_seconds),
            });
        }
        return Ok(tok);
    }
    Ok(bound.upstream_token.clone())
}

/// Rewrite an HTTP/1.1 request head, authenticating the caller's door bearer token, enforcing
/// optional method/path policy, and swapping in the real upstream auth headers + upstream Host header.
fn rewrite_http1_head_with_policy(
    head_bytes: &[u8],
    bindings: &[(String, BoundIdentity)],
    upstream_host_hdr: &str,
    policy: &ProxyPolicy,
    resolved_token_override: Option<&str>,
) -> std::result::Result<(Vec<u8>, BoundIdentity, String, String), ProxyRewriteErr> {
    let head_str = std::str::from_utf8(head_bytes).map_err(|_| ProxyRewriteErr::Unauthorized("non-utf8 request head"))?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().ok_or(ProxyRewriteErr::Unauthorized("empty request"))?;
    let mut req_parts = req_line.split_whitespace();
    let method = req_parts.next().ok_or(ProxyRewriteErr::Unauthorized("missing method"))?.to_string();
    let raw_target = req_parts.next().ok_or(ProxyRewriteErr::Unauthorized("missing target"))?;
    let version = req_parts.next().ok_or(ProxyRewriteErr::Unauthorized("missing version"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(ProxyRewriteErr::Unauthorized("unsupported HTTP version"));
    }

    // Support both `/d/<door_token>/<rest>` path-prefix auth and `Authorization: Bearer <door_token>`
    let (path_tok, target): (Option<&str>, String) = if let Some(after) = raw_target.strip_prefix("/d/") {
        match after.find('/') {
            Some(idx) => (Some(&after[..idx]), after[idx..].to_string()),
            None => match after.find('?') {
                Some(qidx) => (Some(&after[..qidx]), format!("/{}", &after[qidx..])),
                None => (Some(after), "/".to_string()),
            },
        }
    } else {
        (None, raw_target.to_string())
    };

    let mut caller_tok: Option<&str> = path_tok;
    let mut is_upgrade = false;
    let mut kept_headers: Vec<&str> = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err(ProxyRewriteErr::Unauthorized("malformed header"));
        };
        let lower = name.trim().to_ascii_lowercase();
        let val_t = val.trim();
        if lower == "authorization" {
            if caller_tok.is_none() {
                if let Some(b) = val_t.strip_prefix("Bearer ") {
                    caller_tok = Some(b.trim());
                }
            }
            continue;
        }
        if lower == "host" {
            continue;
        }
        if lower == "connection" && val_t.to_ascii_lowercase().contains("upgrade") {
            is_upgrade = true;
        }
        if lower == "upgrade" {
            is_upgrade = true;
        }
        if lower == "connection" && !is_upgrade {
            continue;
        }
        kept_headers.push(line);
    }

    let Some(tok) = caller_tok else {
        return Err(ProxyRewriteErr::Unauthorized("missing bearer token"));
    };
    let bound = bindings
        .iter()
        .find(|(k, _)| ct_eq(k.as_bytes(), tok.as_bytes()))
        .map(|(_, v)| v.clone())
        .ok_or(ProxyRewriteErr::Unauthorized("invalid bearer token"))?;

    if !target.starts_with('/')
        || target.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err(ProxyRewriteErr::BadRequest {
            reason: "malformed request target".into(),
            actor: bound.identity.clone(),
            profile: bound.profile.clone(),
            method,
            target,
        });
    }

    if !policy.allowed_methods.is_empty()
        && !policy
            .allowed_methods
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&method))
    {
        return Err(ProxyRewriteErr::MethodNotAllowed {
            reason: format!("method {method} is not allowed by door policy"),
            actor: bound.identity.clone(),
            profile: bound.profile.clone(),
            method,
            target,
        });
    }
    if !policy.deny_path_patterns.is_empty() {
        let canonical = canonicalize_request_path(&target).map_err(|reason| ProxyRewriteErr::BadRequest {
            reason,
            actor: bound.identity.clone(),
            profile: bound.profile.clone(),
            method: method.clone(),
            target: target.clone(),
        })?;
        let canonical_trimmed = if canonical.len() > 1 {
            canonical.trim_end_matches('/')
        } else {
            canonical.as_str()
        };
        let denied = policy.deny_path_patterns.iter().any(|pat| {
            glob_match_ci(pat, &canonical)
                || glob_match_ci(pat, canonical_trimmed)
                || glob_match_ci(pat, &target)
        });
        if denied {
            return Err(ProxyRewriteErr::Forbidden {
                reason: format!("path {canonical} is denied by door policy"),
                actor: bound.identity.clone(),
                profile: bound.profile.clone(),
                method,
                target,
            });
        }
    }

    let effective_tok = resolved_token_override.unwrap_or(&bound.upstream_token);
    if let Err(e) = validate_header_value("auth_header_prefix", &bound.auth_header_prefix) {
        return Err(ProxyRewriteErr::InvalidUpstreamHeader(e.to_string()));
    }
    if !effective_tok.is_empty() {
        if let Err(e) = validate_header_value("upstream token", effective_tok) {
            return Err(ProxyRewriteErr::InvalidUpstreamHeader(e.to_string()));
        }
    }
    for (k, v) in &bound.extra_headers {
        if let Err(e) = validate_header_name(k).and_then(|_| validate_header_value("extra header", v)) {
            return Err(ProxyRewriteErr::InvalidUpstreamHeader(e.to_string()));
        }
    }

    let injected_names: Vec<String> = bound
        .extra_headers
        .iter()
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();

    let mut out = String::with_capacity(head_bytes.len() + 256);
    out.push_str(&format!("{method} {target} {version}\r\n"));
    out.push_str(&format!("Host: {upstream_host_hdr}\r\n"));
    if !effective_tok.is_empty() {
        out.push_str(&format!(
            "Authorization: {}{}\r\n",
            bound.auth_header_prefix, effective_tok
        ));
    }
    for (k, v) in &bound.extra_headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    if !is_upgrade {
        out.push_str("Connection: close\r\n");
    }
    for h in kept_headers {
        if let Some((hname, _)) = h.split_once(':') {
            if injected_names.iter().any(|n| n == &hname.trim().to_ascii_lowercase()) {
                continue;
            }
        }
        out.push_str(h);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    Ok((out.into_bytes(), bound, method, target))
}

fn json_http1_error_response(status_line: &str, message: &str) -> String {
    let body = format!("{}\n", json!({ "error": message }));
    format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

#[cfg(test)]
fn rewrite_http1_head(
    head_bytes: &[u8],
    bindings: &[(String, BoundIdentity)],
    upstream_host_hdr: &str,
) -> std::result::Result<(Vec<u8>, BoundIdentity, String, String), &'static str> {
    rewrite_http1_head_with_policy(
        head_bytes,
        bindings,
        upstream_host_hdr,
        &ProxyPolicy::default(),
        None,
    )
    .map_err(|_| "proxy rewrite failed")
}

async fn handle_http_proxy_conn<S>(
    mut client: S,
    door_name: String,
    org: String,
    stores: Arc<StoreDir>,
    live_bindings: Arc<Live<ProxyBindings>>,
    policy: Arc<ProxyPolicy>,
    tls: TlsConnector,
    upstream_addr: String,
    upstream_sni: ServerName<'static>,
    upstream_host_hdr: String,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() >= MAX_REQ_HEAD_BYTES {
            let _ = client.write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n").await;
            return;
        }
        match client.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };

    // Taken once the request is here, not when the connection opened: a reload may lie in between.
    let bindings = live_bindings.now();
    // First pass validates caller token + method/path policy
    let (mut rewritten, bound, method, target) =
        match rewrite_http1_head_with_policy(&buf[..head_end], &bindings, &upstream_host_hdr, &policy, None) {
            Ok(v) => v,
            Err(ProxyRewriteErr::Unauthorized(reason)) => {
                let stores_c = Arc::clone(&stores);
                let org_c = org.clone();
                let dn = door_name.clone();
                let reason_s = reason.to_string();
                tokio::task::spawn_blocking(move || {
                    let _ = stores_c.record_audit_event(
                        &org_c,
                        &format!("door:{dn}:unknown"),
                        "of.door_request",
                        "unknown",
                        &json!({
                            "door": dn,
                            "decision": "deny",
                            "status": 401,
                            "reason": reason_s,
                        }),
                    );
                });
                let resp = json_http1_error_response("401 Unauthorized", reason);
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
            Err(ProxyRewriteErr::BadRequest {
                reason,
                actor,
                profile,
                method,
                target,
            }) => {
                let stores_c = Arc::clone(&stores);
                let org_c = org.clone();
                let dn = door_name.clone();
                let reason_c = reason.clone();
                tokio::task::spawn_blocking(move || {
                    let _ = stores_c.record_audit_event(
                        &org_c,
                        &format!("door:{dn}:{actor}"),
                        "of.door_request",
                        &actor,
                        &json!({
                            "door": dn,
                            "profile": profile,
                            "method": method,
                            "path": target,
                            "decision": "deny",
                            "status": 400,
                            "reason": reason_c,
                        }),
                    );
                });
                let resp = json_http1_error_response("400 Bad Request", &reason);
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
            Err(ProxyRewriteErr::MethodNotAllowed {
                reason,
                actor,
                profile,
                method,
                target,
            }) => {
                let stores_c = Arc::clone(&stores);
                let org_c = org.clone();
                let dn = door_name.clone();
                let reason_c = reason.clone();
                tokio::task::spawn_blocking(move || {
                    let _ = stores_c.record_audit_event(
                        &org_c,
                        &format!("door:{dn}:{actor}"),
                        "of.door_request",
                        &actor,
                        &json!({
                            "door": dn,
                            "profile": profile,
                            "method": method,
                            "path": target,
                            "decision": "deny",
                            "status": 405,
                            "reason": reason_c,
                        }),
                    );
                });
                let resp = json_http1_error_response("405 Method Not Allowed", &reason);
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
            Err(ProxyRewriteErr::Forbidden {
                reason,
                actor,
                profile,
                method,
                target,
            }) => {
                let stores_c = Arc::clone(&stores);
                let org_c = org.clone();
                let dn = door_name.clone();
                let reason_c = reason.clone();
                tokio::task::spawn_blocking(move || {
                    let _ = stores_c.record_audit_event(
                        &org_c,
                        &format!("door:{dn}:{actor}"),
                        "of.door_request",
                        &actor,
                        &json!({
                            "door": dn,
                            "profile": profile,
                            "method": method,
                            "path": target,
                            "decision": "deny",
                            "status": 403,
                            "reason": reason_c,
                        }),
                    );
                });
                let resp = json_http1_error_response("403 Forbidden", &reason);
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
            Err(ProxyRewriteErr::InvalidUpstreamHeader(reason)) => {
                eprintln!("of-doors: http_proxy '{}' invalid upstream header configuration: {}", door_name, reason);
                let resp = json_http1_error_response("502 Bad Gateway", "invalid upstream credential configuration");
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
        };

    // If the bound identity uses a dynamic token helper (e.g. short-lived STS/OIDC token), refresh in RAM if expired
    if bound.dynamic_token.is_some() {
        match resolve_bound_upstream_token(&bound).await {
            Ok(fresh_tok) => {
                match rewrite_http1_head_with_policy(
                    &buf[..head_end],
                    &bindings,
                    &upstream_host_hdr,
                    &policy,
                    Some(&fresh_tok),
                ) {
                    Ok((r2, _, _, _)) => rewritten = r2,
                    Err(e) => {
                        eprintln!("of-doors: http_proxy '{}' rewrite with refreshed token failed: {:?}", door_name, e);
                        let resp = json_http1_error_response("502 Bad Gateway", "dynamic token refresh failed");
                        let _ = client.write_all(resp.as_bytes()).await;
                        return;
                    }
                }
            }
            Err(e) => {
                eprintln!("of-doors: http_proxy '{}' dynamic token refresh failed: {e}", door_name);
                let resp = json_http1_error_response("502 Bad Gateway", "dynamic token refresh failed");
                let _ = client.write_all(resp.as_bytes()).await;
                return;
            }
        }
    }
    let trailing = &buf[head_end..];

    // Audit-log asynchronously to SQLite (never blocks the hot proxy path)
    let stores_c = Arc::clone(&stores);
    let org_c = org.clone();
    let actor = bound.identity.clone();
    let stream_id = format!("door:{door_name}:{actor}");
    let audit_payload = json!({
        "door": door_name,
        "profile": bound.profile,
        "method": method,
        "path": target,
    });
    tokio::task::spawn_blocking(move || {
        let _ = stores_c.record_audit_event(&org_c, &stream_id, "of.door_request", &actor, &audit_payload);
    });

    let tcp_up = match TcpStream::connect(&upstream_addr).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("of-doors: http_proxy '{}' upstream connect failed: {e}", door_name);
            let resp = json_http1_error_response("502 Bad Gateway", "upstream connect failed");
            let _ = client.write_all(resp.as_bytes()).await;
            return;
        }
    };
    let mut tls_up = match tls.connect(upstream_sni, tcp_up).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("of-doors: http_proxy '{}' upstream TLS handshake failed: {e}", door_name);
            let resp = json_http1_error_response("502 Bad Gateway", "upstream TLS handshake failed");
            let _ = client.write_all(resp.as_bytes()).await;
            return;
        }
    };

    if tls_up.write_all(&rewritten).await.is_err() {
        return;
    }
    if !trailing.is_empty() && tls_up.write_all(trailing).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut tls_up).await;
}

fn resolve_upstream_port(spec_port: Option<u16>, helper_port: Option<u16>) -> Result<u16> {
    if let Some(p) = spec_port {
        if p > 0 {
            return Ok(p);
        }
    }
    if let Some(hp) = helper_port {
        if hp == 0 {
            return Err(anyhow!("invalid helper upstream_port 0 (must be 1..=65535)"));
        }
        return Ok(hp);
    }
    Ok(default_https_port())
}

impl HttpProxySpec {
    /// Everything a reload may not change: the spec without who may use it and with which profile.
    fn without_identities(&self) -> Self {
        let mut fixed = self.clone();
        for prof in &mut fixed.profiles {
            prof.identities.clear();
            prof.default = false; // it only adds the identity "default"
        }
        fixed.profiles.sort_by(|a, b| a.name.cmp(&b.name));
        fixed
    }
}

/// What a profile's credential says about the upstream. A door connects with what it read at start.
#[derive(PartialEq)]
struct UpstreamFacts {
    ca_pem: Option<Vec<u8>>,
    host: Option<String>,
    port: Option<u16>,
}

struct LoadedProxyProfile {
    auth_header_prefix: String,
    cred: LoadedClientCred,
}

impl LoadedProxyProfile {
    /// Host and port count only where the spec leaves them to the credential.
    fn upstream_facts(&self, spec: &HttpProxySpec) -> UpstreamFacts {
        UpstreamFacts {
            ca_pem: self.cred.ca_pem.clone(),
            host: self.cred.upstream_host.clone().filter(|_| spec.upstream_host.trim().is_empty()),
            port: self.cred.upstream_port.filter(|_| !spec.upstream_port.is_some_and(|p| p > 0)),
        }
    }
}

/// One entry per profile of the spec, in its order; `None` where the credential could not be loaded.
fn load_proxy_profiles(spec: &HttpProxySpec) -> Vec<Option<LoadedProxyProfile>> {
    let mut loaded = Vec::with_capacity(spec.profiles.len());
    for prof in &spec.profiles {
        let prefix = prof
            .auth_header_prefix
            .clone()
            .or_else(|| spec.auth_header_prefix.clone())
            .unwrap_or_else(|| "Bearer ".to_string());
        let cred = validate_header_value("auth_header_prefix", &prefix)
            .and_then(|_| load_profile_cred(prof, spec.use_system_roots));
        loaded.push(match cred {
            Ok(cred) => Some(LoadedProxyProfile {
                auth_header_prefix: prefix,
                cred,
            }),
            Err(e) => {
                eprintln!("of-doors: skipping proxy profile {}/{}: {e}", spec.name, prof.name);
                None
            }
        });
    }
    loaded
}

/// Bind every identity of the spec and write its token and client config. `running` is what the door
/// serves now (empty at start): its tokens stay, and a profile whose credential did not load keeps
/// the identities it had, as far as the spec still names them.
fn bind_proxy_identities(
    spec: &HttpProxySpec,
    loaded: &[Option<LoadedProxyProfile>],
    running: &[(String, BoundIdentity)],
) -> Result<ProxyBindings> {
    let config_host_port = if spec.bind.starts_with("unix:") {
        "127.0.0.1:18320"
    } else {
        spec.bind.as_str()
    };
    let ctx_name = spec.context_name.as_deref().unwrap_or(&spec.name);
    let emit_dir = prepare_emit_dir(spec.emit_client_configs_dir.as_deref())?;
    let in_use = tokens_in_use(running);

    let mut bindings: ProxyBindings = Vec::new();
    for (prof, loaded) in spec.profiles.iter().zip(loaded) {
        let mut ids = prof.identities.clone();
        if prof.default && !ids.iter().any(|x| x == "default") {
            ids.insert(0, "default".to_string());
        }
        let Some(loaded) = loaded else {
            let kept = running
                .iter()
                .filter(|(_, b)| b.profile == prof.name && ids.contains(&b.identity));
            bindings.extend(kept.cloned());
            continue;
        };
        for id in ids {
            let door_tok = door_token(emit_dir.as_deref(), &id, &in_use)?;
            if let Some(dir) = &emit_dir {
                let out_path = dir.join(format!("{id}.kubeconfig"));
                write_zero_secret_client_config(&out_path, config_host_port, ctx_name, &id, &door_tok)?;
            }
            bindings.push((
                door_tok,
                BoundIdentity {
                    identity: id,
                    profile: prof.name.clone(),
                    upstream_token: loaded.cred.token.clone(),
                    auth_header_prefix: loaded.auth_header_prefix.clone(),
                    extra_headers: loaded.cred.extra_headers.clone(),
                    dynamic_token: loaded.cred.dynamic_token.clone(),
                },
            ));
        }
    }

    if let (Some(dir), Some(sym)) = (&emit_dir, &spec.default_symlink_path) {
        let def_cfg = dir.join("default.kubeconfig");
        let sym_path = expand_home(sym);
        let in_place = fs::read_link(&sym_path).is_ok_and(|to| to == def_cfg);
        if def_cfg.is_file() && !in_place {
            if let Some(parent) = sym_path.parent() {
                fs::create_dir_all(parent)?;
            }
            if sym_path.is_symlink() || sym_path.is_file() {
                let _ = fs::remove_file(&sym_path);
            }
            #[cfg(unix)]
            let _ = std::os::unix::fs::symlink(&def_cfg, &sym_path);
        }
    }
    Ok(bindings)
}

struct RunningProxy {
    spec: HttpProxySpec,
    upstream: HashMap<String, UpstreamFacts>,
    bindings: Arc<Live<ProxyBindings>>,
}

impl RunningProxy {
    fn reload(&self, spec: &HttpProxySpec) -> Result<ListChange> {
        if self.spec.without_identities() != spec.without_identities() {
            return Err(needs_restart());
        }
        let loaded = load_proxy_profiles(spec);
        for (prof, loaded) in spec.profiles.iter().zip(&loaded) {
            let (Some(was), Some(loaded)) = (self.upstream.get(&prof.name), loaded) else {
                continue;
            };
            if *was != loaded.upstream_facts(spec) {
                return Err(needs_restart());
            }
        }
        let running = self.bindings.now();
        let next = bind_proxy_identities(spec, &loaded, &running)?;
        let change = ListChange::between(
            &placement(&running, |b| b.profile.clone()),
            &placement(&next, |b| b.profile.clone()),
        );
        self.bindings.set(next);
        Ok(change)
    }
}

async fn start_http_proxy(spec: HttpProxySpec, org: String, stores: Arc<StoreDir>) -> Result<RunningProxy> {
    let unix_bind: Option<PathBuf> = spec.bind.strip_prefix("unix:").map(expand_home);
    let tcp_bind: Option<SocketAddr> = if unix_bind.is_none() {
        let addr: SocketAddr = spec
            .bind
            .parse()
            .with_context(|| format!("invalid bind address {:?} for proxy {}", spec.bind, spec.name))?;
        if !addr.ip().is_loopback() {
            return Err(anyhow!("refusing non-loopback proxy bind {} for door {}", addr, spec.name));
        }
        Some(addr)
    } else {
        None
    };
    let loaded = load_proxy_profiles(&spec);
    let bindings = bind_proxy_identities(&spec, &loaded, &[])?;
    let upstream: HashMap<String, UpstreamFacts> = spec
        .profiles
        .iter()
        .zip(&loaded)
        .filter_map(|(prof, l)| Some((prof.name.clone(), l.as_ref()?.upstream_facts(&spec))))
        .collect();
    if upstream.is_empty() {
        return Err(anyhow!("door {} loaded 0 valid profiles", spec.name));
    }
    let first_ca = loaded.iter().flatten().find_map(|l| l.cred.ca_pem.clone());
    let helper_upstream_host = loaded.iter().flatten().find_map(|l| l.cred.upstream_host.clone());
    let helper_upstream_port = loaded.iter().flatten().find_map(|l| l.cred.upstream_port);
    let tls = if let Some(ca_pem) = first_ca {
        build_tls_connector_from_ca(&ca_pem)?
    } else if spec.use_system_roots {
        build_webpki_tls_connector()
    } else {
        return Err(anyhow!("door {} missing CA PEM and use_system_roots is false", spec.name));
    };
    let eff_host = if !spec.upstream_host.trim().is_empty() {
        let h = spec.upstream_host.trim().to_string();
        validate_header_value("upstream_host", &h)?;
        h
    } else {
        helper_upstream_host
            .ok_or_else(|| anyhow!("door {} missing upstream_host (neither configured nor returned by helper)", spec.name))?
    };
    let eff_port = resolve_upstream_port(spec.upstream_port, helper_upstream_port)?;
    let sni_str = spec
        .upstream_sni
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| eff_host.clone());
    let upstream_sni = parse_server_name(&sni_str)?;
    let upstream_addr = format!("{eff_host}:{eff_port}");
    let upstream_host_hdr = if eff_port == 443 {
        eff_host.clone()
    } else {
        format!("{eff_host}:{eff_port}")
    };

    let count = bindings.len();
    let live_bindings = Arc::new(Live::new(bindings));
    let running = RunningProxy {
        upstream,
        bindings: Arc::clone(&live_bindings),
        spec: spec.clone(),
    };
    let policy_arc = Arc::new(ProxyPolicy {
        allowed_methods: spec.allowed_methods.clone(),
        deny_path_patterns: spec.deny_path_patterns.clone(),
    });
    let door_name = spec.name;

    if let Some(sock_path) = unix_bind {
        #[cfg(unix)]
        {
            let listener = bind_private_unix_socket(&sock_path)?;
            eprintln!(
                "of-doors: http_proxy '{}' listening on unix:{} -> {} ({} identities)",
                door_name,
                sock_path.display(),
                upstream_addr,
                count
            );
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else { continue };
                    let dn = door_name.clone();
                    let org_c = org.clone();
                    let st_c = Arc::clone(&stores);
                    let b_c = Arc::clone(&live_bindings);
                    let pol_c = Arc::clone(&policy_arc);
                    let tls_c = tls.clone();
                    let ua = upstream_addr.clone();
                    let sni_c = upstream_sni.clone();
                    let host_c = upstream_host_hdr.clone();
                    tokio::spawn(async move {
                        handle_http_proxy_conn(stream, dn, org_c, st_c, b_c, pol_c, tls_c, ua, sni_c, host_c).await;
                    });
                }
            });
            return Ok(running);
        }
        #[cfg(not(unix))]
        {
            let _ = sock_path;
            return Err(anyhow!("unix socket proxy bind is supported on Unix only"));
        }
    }

    let bind_addr = tcp_bind.expect("validated tcp bind");
    let listener = TcpListener::bind(bind_addr).await?;
    eprintln!(
        "of-doors: http_proxy '{}' listening on {} -> {} ({} identities)",
        door_name, bind_addr, upstream_addr, count
    );

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let dn = door_name.clone();
            let org_c = org.clone();
            let st_c = Arc::clone(&stores);
            let b_c = Arc::clone(&live_bindings);
            let pol_c = Arc::clone(&policy_arc);
            let tls_c = tls.clone();
            let ua = upstream_addr.clone();
            let sni_c = upstream_sni.clone();
            let uh = upstream_host_hdr.clone();
            tokio::spawn(async move {
                handle_http_proxy_conn(stream, dn, org_c, st_c, b_c, pol_c, tls_c, ua, sni_c, uh).await;
            });
        }
    });

    Ok(running)
}

struct CachedToken {
    token: String,
    expires_at: Instant,
}

struct TokenDoorRuntime {
    spec: TokenDoorSpec,
    bindings: Vec<(String, String)>,
    /// Cached upstream tokens isolated per `(door_name, profile_name)`. A reload keeps it: the
    /// profiles themselves cannot change in one.
    cache: Arc<Mutex<HashMap<(String, String), CachedToken>>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTokenProfile<'a> {
    pub name: String,
    pub exchange_body: Option<&'a Value>,
    pub scope_summary: Option<&'a str>,
}

/// Resolve the active token profile for `position`.
/// Exact position matches take precedence over wildcard `"*"` (deterministic sorted order).
/// Returns `None` (caller gets 403) when `profiles` is non-empty and no profile matches.
pub fn resolve_token_profile<'a>(
    spec: &'a TokenDoorSpec,
    position: &str,
) -> Option<ResolvedTokenProfile<'a>> {
    let pos = position.trim();
    if spec.profiles.is_empty() {
        if let Some(ids) = &spec.identities {
            if !ids.iter().any(|id| id == pos || id == "*") {
                return None;
            }
        }
        return Some(ResolvedTokenProfile {
            name: "default".to_string(),
            exchange_body: spec.exchange_body.as_ref(),
            scope_summary: spec.scope_summary.as_deref(),
        });
    }

    let make = |name: &str, prof: &'a TokenDoorProfile| ResolvedTokenProfile {
        name: name.to_string(),
        exchange_body: prof.exchange_body.as_ref().or(spec.exchange_body.as_ref()),
        scope_summary: prof
            .scope_summary
            .as_deref()
            .or(spec.scope_summary.as_deref()),
    };

    if !pos.is_empty() && pos != "*" {
        for (pname, prof) in &spec.profiles {
            if prof.names(pos) {
                return Some(make(pname, prof));
            }
        }
    }

    if let Some(dp_name) = spec.default_profile.as_deref() {
        if let Some(dp) = spec.profiles.get(dp_name) {
            if dp.names("*") {
                return Some(make(dp_name, dp));
            }
        }
    }
    for (pname, prof) in &spec.profiles {
        if prof.names("*") {
            return Some(make(pname, prof));
        }
    }

    if let Some(dp_name) = spec.default_profile.as_deref() {
        if let Some(dp) = spec.profiles.get(dp_name) {
            if dp.positions.is_none() {
                return Some(make(dp_name, dp));
            }
        }
    }
    for (pname, prof) in &spec.profiles {
        if prof.default && prof.positions.is_none() {
            return Some(make(pname, prof));
        }
    }

    None
}

fn format_exchange_body(exchange_body: Option<&Value>) -> Result<Option<String>> {
    match exchange_body {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed: Value = serde_json::from_str(trimmed)
                .context("invalid JSON in token door exchange_body")?;
            if trimmed.contains('\r') || trimmed.contains('\n') {
                Ok(Some(serde_json::to_string(&parsed)?))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(v) => Ok(Some(serde_json::to_string(v)?)),
    }
}

fn build_token_exchange_request(
    spec: &TokenDoorSpec,
    jwt: &str,
    exchange_body: Option<&Value>,
) -> Result<String> {
    let mut sorted_headers: Vec<(&String, &String)> = spec.extra_headers.iter().collect();
    sorted_headers.sort_by(|a, b| a.0.cmp(b.0));
    let mut extra = String::new();
    for (k, v) in sorted_headers {
        extra.push_str(&format!("{k}: {v}\r\n"));
    }
    let body = format_exchange_body(exchange_body)?.unwrap_or_else(|| "{}".to_string());
    Ok(format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n{}User-Agent: of-supervisor-doors/1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        spec.exchange_path,
        spec.exchange_host,
        jwt,
        extra,
        body.len(),
        body
    ))
}

fn verify_token_door_caller(bindings: &[(String, String)], dtok: &str) -> Result<String, String> {
    if dtok.is_empty() {
        return Err("unauthorized: missing door_token".into());
    }
    let b = dtok.as_bytes();
    for (expected, identity) in bindings {
        let a = expected.as_bytes();
        if a.len() == b.len() {
            let mut diff = 0u8;
            for (x, y) in a.iter().zip(b.iter()) {
                diff |= x ^ y;
            }
            if diff == 0 {
                return Ok(identity.clone());
            }
        }
    }
    Err("unauthorized: invalid door_token".into())
}

fn sign_rs256_jwt(issuer: &str, pem_path: &Path) -> Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let hdr = B64URL.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = B64URL.encode(format!(r#"{{"iat":{},"exp":{},"iss":"{}"}}"#, now - 60, now + 540, issuer));
    let signing_input = format!("{hdr}.{payload}");

    let mut child = Command::new("openssl")
        .args(["dgst", "-sha256", "-sign"])
        .arg(pem_path)
        .env("SSH_AUTH_SOCK", "")
        .env("OF_AUTOMATION", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning openssl for RS256 signing")?;
    if let Some(mut stdin) = child.stdin.take() {
        std::io::Write::write_all(&mut stdin, signing_input.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "openssl signing failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let sig = B64URL.encode(&out.stdout);
    Ok(format!("{signing_input}.{sig}"))
}

async fn exchange_jwt_for_token(
    spec: &TokenDoorSpec,
    exchange_body: Option<&Value>,
) -> Result<String> {
    let pem = expand_home(&spec.pem_path);
    let issuer = spec.issuer.clone();
    let jwt = tokio::task::spawn_blocking(move || sign_rs256_jwt(&issuer, &pem)).await??;
    let req = build_token_exchange_request(spec, &jwt, exchange_body)?;

    let tls = build_webpki_tls_connector();
    let sni = parse_server_name(&spec.exchange_host)?;
    let raw = tokio::time::timeout(Duration::from_secs(30), async {
        let tcp = TcpStream::connect((spec.exchange_host.as_str(), spec.exchange_port)).await?;
        let mut stream = tls.connect(sni, tcp).await?;
        stream.write_all(req.as_bytes()).await?;
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await?;
        Ok::<Vec<u8>, anyhow::Error>(buf)
    })
    .await
    .map_err(|_| anyhow!("token exchange timed out after 30s"))??;

    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from token exchange"))?;
    let head = std::str::from_utf8(&raw[..sep]).unwrap_or("");
    let status_line = head.lines().next().unwrap_or("");
    let body_raw = &raw[sep + 4..];

    // Support both plain JSON and Transfer-Encoding: chunked responses
    let body_bytes = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(body_raw)?
    } else {
        body_raw.to_vec()
    };

    if !status_line.contains(" 200 ") && !status_line.contains(" 201 ") {
        return Err(anyhow!(
            "token exchange HTTP error ({status_line}): {}",
            String::from_utf8_lossy(&body_bytes).chars().take(240).collect::<String>()
        ));
    }
    let val: Value = serde_json::from_slice(&body_bytes)?;
    let tok = val
        .get("token")
        .or_else(|| val.get("access_token"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("token exchange response missing 'token' field"))?;
    Ok(tok.to_string())
}

fn decode_chunked(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < input.len() {
        let Some(crlf) = input[i..].windows(2).position(|w| w == b"\r\n") else { break };
        let size_str = std::str::from_utf8(&input[i..i + crlf])?.split(';').next().unwrap_or("").trim();
        let sz = usize::from_str_radix(size_str, 16)?;
        i += crlf + 2;
        if sz == 0 {
            break;
        }
        if i + sz > input.len() {
            return Err(anyhow!("truncated chunked body"));
        }
        out.extend_from_slice(&input[i..i + sz]);
        i += sz + 2;
    }
    Ok(out)
}

async fn get_or_mint_token_with<F, Fut>(
    rt: &TokenDoorRuntime,
    actor: &str,
    minter: F,
) -> std::result::Result<(String, String, Option<String>, bool), (u16, String)>
where
    F: FnOnce(TokenDoorSpec, Option<Value>) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let Some(resolved) = resolve_token_profile(&rt.spec, actor) else {
        return Err((
            403,
            format!(
                "forbidden: position '{}' has no matching profile on door '{}'",
                actor, rt.spec.name
            ),
        ));
    };
    let profile_name = resolved.name.clone();
    let scope_summary = resolved.scope_summary.map(String::from);
    let body_owned = resolved.exchange_body.cloned();
    let cache_key = (rt.spec.name.clone(), profile_name.clone());

    let mut guard = rt.cache.lock().await;
    if let Some(c) = guard.get(&cache_key) {
        if c.expires_at > Instant::now() + Duration::from_secs(300) {
            return Ok((c.token.clone(), profile_name, scope_summary, false));
        }
    }
    let tok = minter(rt.spec.clone(), body_owned)
        .await
        .map_err(|e| (502, e.to_string()))?;
    guard.insert(
        cache_key,
        CachedToken {
            token: tok.clone(),
            expires_at: Instant::now() + Duration::from_secs(rt.spec.ttl_seconds),
        },
    );
    Ok((tok, profile_name, scope_summary, true))
}

async fn get_or_mint_token(
    rt: &TokenDoorRuntime,
    actor: &str,
    org: &str,
    stores: &Arc<StoreDir>,
) -> std::result::Result<(String, String, Option<String>), (u16, String)> {
    let (tok, profile_name, scope_summary, minted) =
        get_or_mint_token_with(rt, actor, |spec, body| async move {
            exchange_jwt_for_token(&spec, body.as_ref()).await
        })
        .await?;
    if minted {
        let stores_c = Arc::clone(stores);
        let org_c = org.to_string();
        let dn = rt.spec.name.clone();
        let actor_c = actor.to_string();
        let prof_c = profile_name.clone();
        let scope_c = scope_summary.clone();
        tokio::task::spawn_blocking(move || {
            let _ = stores_c.record_audit_event(
                &org_c,
                &format!("door:{dn}"),
                "of.door_token_mint",
                &actor_c,
                &json!({
                    "door": dn,
                    "actor": actor_c,
                    "profile": prof_c,
                    "scope_summary": scope_c,
                }),
            );
        });
    }
    Ok((tok, profile_name, scope_summary))
}

#[derive(Clone)]
struct BoundExecIdentity {
    identity: String,
    profile: ExecProfileSpec,
}

fn resolve_exec_target<'a>(
    bindings: &'a [(String, BoundExecIdentity)],
    door_token: &str,
    target: &str,
) -> std::result::Result<(&'a BoundExecIdentity, &'a str), &'static str> {
    let bound = bindings
        .iter()
        .find(|(k, _)| ct_eq(k.as_bytes(), door_token.as_bytes()))
        .map(|(_, v)| v)
        .ok_or("invalid exec door token")?;
    let resolved = bound
        .profile
        .hosts
        .get(target)
        .map(|s| s.as_str())
        .ok_or("target host not in profile allowlist")?;
    Ok((bound, resolved))
}

async fn run_scoped_remote_exec(
    door_name: &str,
    bound: &BoundExecIdentity,
    target: &str,
    resolved_host: &str,
    remote_cmd: &str,
    org: &str,
    stores: &Arc<StoreDir>,
) -> Value {
    let key_path = expand_home(&bound.profile.identity_file);
    let kh_path = expand_home(&bound.profile.known_hosts_file);
    if !key_path.is_file() {
        return json!({ "ok": false, "error": format!("missing key file {}", key_path.display()) });
    }
    let user_host = if resolved_host.contains('@') {
        resolved_host.to_string()
    } else {
        format!("{}@{}", bound.profile.default_user, resolved_host)
    };
    let timeout_s = bound.profile.timeout_seconds.clamp(5, 300);

    let mut cmd = tokio::process::Command::new("/usr/bin/ssh");
    cmd.env("SSH_AUTH_SOCK", "")
        .env("OF_AUTOMATION", "1")
        .args([
            "-F", "/dev/null",
            "-o", "BatchMode=yes",
            "-o", "IdentityAgent=none",
            "-o", "IdentitiesOnly=yes",
            "-o", "ForwardAgent=no",
            "-o", "StrictHostKeyChecking=yes",
            "-o", "ConnectTimeout=10",
            "-o", &format!("UserKnownHostsFile={}", kh_path.display()),
            "-i",
        ])
        .arg(&key_path)
        .arg(&user_host)
        .arg("--")
        .arg(remote_cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let res = tokio::time::timeout(Duration::from_secs(timeout_s), cmd.output()).await;
    let (exit_code, stdout, stderr, err_opt) = match res {
        Ok(Ok(out)) => (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stdout).to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
            None,
        ),
        Ok(Err(e)) => (127, String::new(), String::new(), Some(format!("exec spawn failed: {e}"))),
        Err(_) => (124, String::new(), String::new(), Some(format!("remote exec timed out after {timeout_s}s"))),
    };

    let stores_c = Arc::clone(stores);
    let org_c = org.to_string();
    let actor = bound.identity.clone();
    let stream_id = format!("door:{door_name}:{actor}");
    let preview: String = remote_cmd.chars().take(180).collect();
    let audit = json!({
        "door": door_name,
        "profile": bound.profile.name,
        "target": target,
        "host": resolved_host,
        "cmd": preview,
        "exit_code": exit_code,
    });
    tokio::task::spawn_blocking(move || {
        let _ = stores_c.record_audit_event(&org_c, &stream_id, "of.door_exec", &actor, &audit);
    });

    if let Some(err) = err_opt {
        json!({ "ok": false, "exit_code": exit_code, "error": err })
    } else {
        json!({ "ok": true, "exit_code": exit_code, "stdout": stdout, "stderr": stderr })
    }
}

async fn run_scoped_remote_stream(
    door_name: &str,
    bound: &BoundExecIdentity,
    target: &str,
    resolved_host: &str,
    remote_cmd: &str,
    org: &str,
    stores: &Arc<StoreDir>,
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut writer: tokio::net::unix::OwnedWriteHalf,
) {
    let key_path = expand_home(&bound.profile.identity_file);
    let kh_path = expand_home(&bound.profile.known_hosts_file);
    if !key_path.is_file() {
        let mut msg = json!({ "ok": false, "error": format!("missing key file {}", key_path.display()) }).to_string();
        msg.push('\n');
        let _ = writer.write_all(msg.as_bytes()).await;
        return;
    }
    if remote_cmd.trim().is_empty() {
        let mut msg = json!({ "ok": false, "error": "remote command is required" }).to_string();
        msg.push('\n');
        let _ = writer.write_all(msg.as_bytes()).await;
        return;
    }

    let user_host = if resolved_host.contains('@') {
        resolved_host.to_string()
    } else {
        format!("{}@{}", bound.profile.default_user, resolved_host)
    };
    let timeout_s = bound.profile.timeout_seconds.max(600).min(3600);

    let mut cmd = tokio::process::Command::new("/usr/bin/ssh");
    cmd.env("SSH_AUTH_SOCK", "")
        .env("OF_AUTOMATION", "1")
        .args([
            "-F", "/dev/null",
            "-T",
            "-o", "BatchMode=yes",
            "-o", "IdentityAgent=none",
            "-o", "IdentitiesOnly=yes",
            "-o", "ForwardAgent=no",
            "-o", "StrictHostKeyChecking=yes",
            "-o", "ConnectTimeout=10",
            "-o", &format!("UserKnownHostsFile={}", kh_path.display()),
            "-i",
        ])
        .arg(&key_path)
        .arg(&user_host)
        .arg("--")
        .arg(remote_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let mut msg = json!({ "ok": false, "error": format!("exec spawn failed: {e}") }).to_string();
            msg.push('\n');
            let _ = writer.write_all(msg.as_bytes()).await;
            return;
        }
    };

    if writer.write_all(b"{\"ok\":true}\n").await.is_err() || writer.flush().await.is_err() {
        let _ = child.kill().await;
        return;
    }

    let child_stdin = child.stdin.take();
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();

    let (tx, mut rx) = tokio::sync::mpsc::channel::<(u8, Vec<u8>)>(64);

    let writer_task = tokio::spawn(async move {
        let mut failed = false;
        while let Some((tag, payload)) = rx.recv().await {
            if write_stream_frame(&mut writer, tag, &payload).await.is_err() {
                failed = true;
                break;
            }
            if rx.is_empty() && writer.flush().await.is_err() {
                failed = true;
                break;
            }
        }
        (writer, failed)
    });

    let tx_out = tx.clone();
    let stdout_task = tokio::spawn(async move {
        let mut total = 0u64;
        if let Some(mut out) = child_stdout {
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match out.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n as u64;
                        if tx_out.send((STREAM_FRAME_STDOUT, buf[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        total
    });

    let tx_err = tx.clone();
    let stderr_task = tokio::spawn(async move {
        let mut total = 0u64;
        if let Some(mut err) = child_stderr {
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match err.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n as u64;
                        if tx_err.send((STREAM_FRAME_STDERR, buf[..n].to_vec())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        total
    });

    let stdin_task = tokio::spawn(async move {
        let mut total = 0u64;
        let mut cin = child_stdin;
        loop {
            match read_stream_frame(&mut reader).await {
                Ok(Some((STREAM_FRAME_STDIN, payload))) => {
                    total += payload.len() as u64;
                    if let Some(ref mut sin) = cin {
                        if sin.write_all(&payload).await.is_err() {
                            cin = None;
                        }
                    }
                }
                Ok(Some((STREAM_FRAME_EOF_STDIN, _))) | Ok(None) | Err(_) => {
                    drop(cin);
                    break;
                }
                Ok(Some(_)) => {}
            }
        }
        total
    });

    let exit_code: i32 = match tokio::time::timeout(Duration::from_secs(timeout_s), child.wait()).await {
        Ok(Ok(status)) => status.code().unwrap_or(1),
        Ok(Err(_)) => 127,
        Err(_) => {
            let _ = child.kill().await;
            let _ = tx
                .send((
                    STREAM_FRAME_STDERR,
                    format!("of-doors: remote stream timed out after {timeout_s}s\n").into_bytes(),
                ))
                .await;
            124
        }
    };

    let bytes_out = tokio::time::timeout(Duration::from_secs(2), stdout_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    let bytes_err = tokio::time::timeout(Duration::from_secs(2), stderr_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    stdin_task.abort();
    let bytes_in = stdin_task.await.unwrap_or(0);

    drop(tx);
    if let Ok((mut writer, false)) = writer_task.await {
        let _ = write_stream_frame(&mut writer, STREAM_FRAME_EXIT, &exit_code.to_be_bytes()).await;
        let _ = writer.flush().await;
    }

    let stores_c = Arc::clone(stores);
    let org_c = org.to_string();
    let actor = bound.identity.clone();
    let stream_id = format!("door:{door_name}:{actor}");
    let preview: String = remote_cmd.chars().take(180).collect();
    let audit = json!({
        "door": door_name,
        "profile": bound.profile.name,
        "target": target,
        "host": resolved_host,
        "cmd": preview,
        "stream": true,
        "bytes_in": bytes_in,
        "bytes_out": bytes_out + bytes_err,
        "exit_code": exit_code,
    });
    tokio::task::spawn_blocking(move || {
        let _ = stores_c.record_audit_event(&org_c, &stream_id, "of.door_exec", &actor, &audit);
    });
}

impl TokenDoorProfile {
    fn names(&self, position: &str) -> bool {
        self.positions.iter().flatten().any(|p| p == position)
    }
}

/// Whom a token door hands a token to; "default" stands for everybody.
fn token_door_identities(spec: &TokenDoorSpec) -> Vec<String> {
    if !spec.profiles.is_empty() {
        let mut id_set = BTreeSet::new();
        for prof in spec.profiles.values() {
            for p in prof.positions.iter().flatten() {
                if p == "*" {
                    id_set.insert("default".to_string());
                } else if !p.is_empty() {
                    id_set.insert(p.clone());
                }
            }
        }
        if let Some(list) = &spec.identities {
            for id in list {
                if id == "*" {
                    id_set.insert("default".to_string());
                } else if !id.is_empty() {
                    id_set.insert(id.clone());
                }
            }
        }
        if resolve_token_profile(spec, "default").is_some() {
            id_set.insert("default".to_string());
        }
        id_set
            .into_iter()
            .filter(|id| resolve_token_profile(spec, id).is_some())
            .collect()
    } else {
        match &spec.identities {
            Some(list) => {
                let mut id_set = BTreeSet::new();
                for id in list {
                    if id == "*" {
                        id_set.insert("default".to_string());
                    } else if !id.is_empty() {
                        id_set.insert(id.clone());
                    }
                }
                id_set.into_iter().collect()
            }
            None => vec!["default".to_string()],
        }
    }
}

impl TokenDoorRuntime {
    fn placement(&self) -> Placement {
        placement(&self.bindings, |id| {
            resolve_token_profile(&self.spec, id).map(|p| p.name).unwrap_or_default()
        })
    }
}

impl TokenDoorSpec {
    /// Everything a reload may not change: the spec without who may use it and with which profile.
    fn without_identities(&self) -> Self {
        let mut fixed = self.clone();
        fixed.identities = None;
        for prof in fixed.profiles.values_mut() {
            prof.positions = None;
        }
        fixed
    }

    /// A list of this door names everybody, by `"*"` or `"default"`.
    fn lists_everybody(&self) -> bool {
        self.identities
            .iter()
            .chain(self.profiles.values().filter_map(|p| p.positions.as_ref()))
            .flatten()
            .any(|id| id == "*" || id == "default")
    }
}

/// Bind every identity of a token door and write its token. `running` is the door as it serves now.
fn bind_token_door(spec: &TokenDoorSpec, running: Option<&TokenDoorRuntime>) -> Result<TokenDoorRuntime> {
    let emit_dir = prepare_emit_dir(spec.emit_tokens_dir.as_deref())?;
    let in_use = running.map(|rt| tokens_in_use(&rt.bindings)).unwrap_or_default();
    let mut ids = token_door_identities(spec);
    // A token door that never declared a list serves everybody. A reload must not turn a list into that.
    if running.is_some() && !in_use.contains_key("default") && !spec.lists_everybody() {
        let named = ids.len();
        ids.retain(|id| id != "default");
        if ids.len() < named {
            eprintln!(
                "of-doors: reload: token:{} no longer declares a list, which opens it to everybody at the next start; a reload does not open it",
                spec.name
            );
        }
    }
    let mut bindings = Vec::new();
    for id in ids {
        bindings.push((door_token(emit_dir.as_deref(), &id, &in_use)?, id));
    }
    Ok(TokenDoorRuntime {
        spec: spec.clone(),
        bindings,
        cache: running.map(|rt| Arc::clone(&rt.cache)).unwrap_or_default(),
    })
}

impl ExecDoorSpec {
    /// Everything a reload may not change: the spec without who may use it and with which profile.
    fn without_identities(&self) -> Self {
        let mut fixed = self.clone();
        for prof in &mut fixed.profiles {
            prof.identities.clear();
        }
        fixed.profiles.sort_by(|a, b| a.name.cmp(&b.name));
        fixed
    }
}

/// Bind every identity of an exec door and write its token. `running` is what the door serves now
/// (empty at start): a profile whose key is missing keeps the identities it had, as far as the spec
/// still names them.
fn bind_exec_identities(spec: &ExecDoorSpec, running: &[(String, BoundExecIdentity)]) -> Result<ExecBindings> {
    let emit_dir = prepare_emit_dir(spec.emit_tokens_dir.as_deref())?;
    let in_use = tokens_in_use(running);
    let mut bindings: ExecBindings = Vec::new();
    for prof in &spec.profiles {
        let key_p = expand_home(&prof.identity_file);
        if !key_p.is_file() {
            eprintln!("of-doors: skipping exec profile {}/{}: missing key {}", spec.name, prof.name, key_p.display());
            let kept = running
                .iter()
                .filter(|(_, b)| b.profile.name == prof.name && prof.identities.contains(&b.identity));
            bindings.extend(kept.cloned());
            continue;
        }
        for id in &prof.identities {
            bindings.push((
                door_token(emit_dir.as_deref(), id, &in_use)?,
                BoundExecIdentity {
                    identity: id.clone(),
                    profile: prof.clone(),
                },
            ));
        }
    }
    Ok(bindings)
}

/// The doors behind the doors socket, by name. An exec door nobody may use is not in it.
#[derive(Default)]
struct SocketDoors {
    tokens: BTreeMap<String, Arc<TokenDoorRuntime>>,
    execs: BTreeMap<String, Arc<ExecBindings>>,
}

struct RunningSocket {
    path: PathBuf,
    /// Every exec door declared at start, also one with nobody in its lists.
    exec_specs: Vec<ExecDoorSpec>,
    doors: Arc<Live<SocketDoors>>,
}

impl RunningSocket {
    fn reload(&self, path: &Path, token_specs: &[TokenDoorSpec], exec_specs: &[ExecDoorSpec]) {
        let running = self.doors.now();
        let mut next = SocketDoors {
            tokens: running.tokens.clone(),
            execs: running.execs.clone(),
        };
        let same_socket = || if self.path == path { Ok(()) } else { Err(needs_restart()) };

        for (name, rt) in &running.tokens {
            let done = same_socket().and_then(|_| {
                let spec = only_named(token_specs, name, |s| s.name.as_str())?;
                if rt.spec.without_identities() != spec.without_identities() {
                    return Err(needs_restart());
                }
                let bound = bind_token_door(spec, Some(rt.as_ref()))?;
                let change = ListChange::between(&rt.placement(), &bound.placement());
                next.tokens.insert(name.clone(), Arc::new(bound));
                Ok(change)
            });
            report_reload("token", name, done);
        }
        for was in &self.exec_specs {
            let done = same_socket().and_then(|_| {
                let spec = only_named(exec_specs, &was.name, |s| s.name.as_str())?;
                if was.without_identities() != spec.without_identities() {
                    return Err(needs_restart());
                }
                let before = running.execs.get(&was.name).cloned().unwrap_or_default();
                let bound = bind_exec_identities(spec, &before)?;
                let change = ListChange::between(
                    &placement(&before, |b| b.profile.name.clone()),
                    &placement(&bound, |b| b.profile.name.clone()),
                );
                if bound.is_empty() {
                    next.execs.remove(&was.name);
                } else {
                    next.execs.insert(was.name.clone(), Arc::new(bound));
                }
                Ok(change)
            });
            report_reload("exec", &was.name, done);
        }
        self.doors.set(next);
    }
}

async fn start_doors_socket(
    sock_path: PathBuf,
    token_specs: Vec<TokenDoorSpec>,
    exec_specs: Vec<ExecDoorSpec>,
    org: String,
    stores: Arc<StoreDir>,
) -> Result<(Vec<String>, RunningSocket)> {
    let listener = bind_private_unix_socket(&sock_path)?;
    let mut doors = SocketDoors::default();
    let mut active_names = Vec::new();
    for spec in &token_specs {
        let bound = bind_token_door(spec, None)?;
        active_names.push(format!("token:{}", spec.name));
        doors.tokens.insert(spec.name.clone(), Arc::new(bound));
    }
    for spec in &exec_specs {
        let bindings = bind_exec_identities(spec, &[])?;
        if !bindings.is_empty() {
            eprintln!("of-doors: exec door '{}' armed ({} identities)", spec.name, bindings.len());
            active_names.push(format!("exec:{}", spec.name));
            doors.execs.insert(spec.name.clone(), Arc::new(bindings));
        }
    }
    eprintln!(
        "of-doors: socket {} serving {} door(s): {}",
        sock_path.display(),
        active_names.len(),
        active_names.join(", ")
    );
    let live_doors = Arc::new(Live::new(doors));
    let running = RunningSocket {
        path: sock_path,
        exec_specs,
        doors: Arc::clone(&live_doors),
    };

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let live_c = Arc::clone(&live_doors);
            let org_c = org.clone();
            let st_c = Arc::clone(&stores);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                if (&mut reader).take(MAX_DOOR_LINE_BYTES).read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }
                match serde_json::from_str::<Value>(&line) {
                    Err(e) => {
                        let mut out = json!({ "ok": false, "error": format!("bad JSON: {e}") }).to_string();
                        out.push('\n');
                        let _ = w.write_all(out.as_bytes()).await;
                    }
                    Ok(req) => {
                        // Held to the end of this request: a running stream keeps what it began with.
                        let doors = live_c.now();
                        let action = req.get("action").and_then(|v| v.as_str()).unwrap_or("token");
                        let door = req.get("door").and_then(|v| v.as_str()).unwrap_or("");
                        if action == "stream" {
                            let dtok = req.get("door_token").and_then(|v| v.as_str()).unwrap_or("");
                            let target = req.get("target").and_then(|v| v.as_str()).unwrap_or("");
                            let cmd_str = req.get("command").and_then(|v| v.as_str()).unwrap_or("");
                            match doors.execs.get(door) {
                                None => {
                                    let mut out = json!({ "ok": false, "error": format!("unknown exec door {door:?}") }).to_string();
                                    out.push('\n');
                                    let _ = w.write_all(out.as_bytes()).await;
                                }
                                Some(bindings) => match resolve_exec_target(bindings, dtok, target) {
                                    Err(reason) => {
                                        let mut out = json!({ "ok": false, "error": reason }).to_string();
                                        out.push('\n');
                                        let _ = w.write_all(out.as_bytes()).await;
                                    }
                                    Ok((bound, resolved)) => {
                                        run_scoped_remote_stream(
                                            door, bound, target, resolved, cmd_str, &org_c, &st_c, reader, w,
                                        )
                                        .await;
                                    }
                                },
                            }
                            return;
                        }
                        let resp = if action == "exec" {
                            let dtok = req.get("door_token").and_then(|v| v.as_str()).unwrap_or("");
                            let target = req.get("target").and_then(|v| v.as_str()).unwrap_or("");
                            let cmd_str = req.get("command").and_then(|v| v.as_str()).unwrap_or("");
                            match doors.execs.get(door) {
                                None => json!({ "ok": false, "error": format!("unknown exec door {door:?}") }),
                                Some(bindings) => match resolve_exec_target(bindings, dtok, target) {
                                    Err(reason) => json!({ "ok": false, "error": reason }),
                                    Ok((bound, resolved)) => {
                                        run_scoped_remote_exec(door, bound, target, resolved, cmd_str, &org_c, &st_c).await
                                    }
                                },
                            }
                        } else {
                            let dtok = req.get("door_token").and_then(|v| v.as_str()).unwrap_or("");
                            match doors.tokens.get(door) {
                                None => json!({ "ok": false, "error": format!("unknown door {door:?}") }),
                                Some(rt) => match verify_token_door_caller(&rt.bindings, dtok) {
                                    Err(reason) => json!({ "ok": false, "status": 401, "error": reason }),
                                    Ok(actor) => match get_or_mint_token(rt, &actor, &org_c, &st_c).await {
                                        Ok((tok, profile_name, scope_summary)) => json!({
                                            "ok": true,
                                            "actor": actor,
                                            "profile": profile_name,
                                            "scope_summary": scope_summary,
                                            "token": tok,
                                            "host": rt.spec.credential_host,
                                            "username": rt.spec.credential_username,
                                        }),
                                        Err((status, msg)) => json!({ "ok": false, "status": status, "error": msg }),
                                    },
                                },
                            }
                        };
                        let mut out = resp.to_string();
                        out.push('\n');
                        let _ = w.write_all(out.as_bytes()).await;
                    }
                }
            });
        }
    });

    Ok((active_names, running))
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct OAuthTokenFile {
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default)]
    server_url: Option<String>,
    #[serde(default)]
    issuer: Option<String>,
    #[serde(default)]
    token_endpoint: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: u64,
    #[serde(default)]
    scopes: Vec<String>,
}

#[derive(Clone)]
struct BoundMcpIdentity {
    identity: String,
    profile: String,
    allow_tools: Vec<String>,
    deny_tools: Vec<String>,
}

struct McpDoorState {
    name: String,
    org: String,
    stores: Arc<StoreDir>,
    upstream_url: String,
    oauth_path: Option<PathBuf>,
    oauth: Mutex<Option<OAuthTokenFile>>,
    static_bearer: Option<String>,
    bindings: Live<McpBindings>,
}

fn read_stable_token(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let t = raw.trim();
    (t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit())).then(|| t.to_string())
}

fn write_stable_token(path: &Path, tok: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, format!("{tok}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn load_or_create_stable_token(path: &Path) -> Result<String> {
    if let Some(tok) = read_stable_token(path) {
        return Ok(tok);
    }
    let tok = random_door_token()?;
    write_stable_token(path, &tok)?;
    Ok(tok)
}

fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let s: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star_pi, mut star_si) = (None::<usize>, 0usize);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_si = si;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn mcp_tool_allowed(tool_name: &str, allow_tools: &[String], deny_tools: &[String]) -> bool {
    if deny_tools.iter().any(|pat| glob_match_ci(pat, tool_name)) {
        return false;
    }
    if !allow_tools.is_empty() && !allow_tools.iter().any(|pat| glob_match_ci(pat, tool_name)) {
        return false;
    }
    true
}

fn filter_mcp_tools_list_body(body: &[u8], content_type: &str, allow: &[String], deny: &[String]) -> Option<Vec<u8>> {
    if allow.is_empty() && deny.is_empty() {
        return None;
    }
    let filter_obj = |v: &mut Value| -> bool {
        if let Some(tools) = v.pointer_mut("/result/tools").and_then(|t| t.as_array_mut()) {
            tools.retain(|item| {
                item.get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| mcp_tool_allowed(n, allow, deny))
                    .unwrap_or(false)
            });
            return true;
        }
        false
    };
    let filter_val = |v: &mut Value| -> bool {
        if let Some(arr) = v.as_array_mut() {
            let mut any = false;
            for item in arr.iter_mut() {
                if filter_obj(item) {
                    any = true;
                }
            }
            any
        } else {
            filter_obj(v)
        }
    };
    if content_type.to_ascii_lowercase().contains("text/event-stream") {
        let raw = std::str::from_utf8(body).ok()?;
        let mut changed = false;
        let mut out_lines = Vec::new();
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                let data_str = rest.strip_prefix(' ').unwrap_or(rest);
                if let Ok(mut v) = serde_json::from_str::<Value>(data_str) {
                    if filter_val(&mut v) {
                        changed = true;
                        out_lines.push(format!("data: {}", v));
                        continue;
                    }
                }
            }
            out_lines.push(line.to_string());
        }
        if changed {
            let mut s = out_lines.join("\n");
            s.push('\n');
            return Some(s.into_bytes());
        }
        return None;
    }
    let mut val: Value = serde_json::from_slice(body).ok()?;
    if filter_val(&mut val) {
        return serde_json::to_vec(&val).ok();
    }
    None
}

enum McpPostDecision {
    Allow {
        rpc_method: String,
        rpc_tool: String,
        has_tools_list: bool,
    },
    DenyTool {
        rpc_id: Value,
        tool: String,
    },
    BadRequest(String),
}

fn inspect_mcp_post_body(body: &[u8], allow_tools: &[String], deny_tools: &[String]) -> McpPostDecision {
    let val: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return McpPostDecision::BadRequest(format!("invalid JSON-RPC body: {e}")),
    };
    let items: Vec<&Value> = match &val {
        Value::Object(_) => vec![&val],
        Value::Array(arr) if !arr.is_empty() => arr.iter().collect(),
        _ => return McpPostDecision::BadRequest("JSON-RPC body must be an object or non-empty array".into()),
    };
    let mut first_method = String::new();
    let mut first_tool = String::new();
    let mut has_tools_list = false;
    for item in items {
        let Some(obj) = item.as_object() else {
            return McpPostDecision::BadRequest("JSON-RPC batch element must be an object".into());
        };
        let m = obj.get("method").and_then(|x| x.as_str()).unwrap_or("");
        if first_method.is_empty() && !m.is_empty() {
            first_method = m.to_string();
        }
        if m == "tools/list" {
            has_tools_list = true;
        }
        if m == "tools/call" {
            let tool = item
                .pointer("/params/name")
                .and_then(|n| n.as_str())
                .unwrap_or("");
            if first_tool.is_empty() && !tool.is_empty() {
                first_tool = tool.to_string();
            }
            if !mcp_tool_allowed(tool, allow_tools, deny_tools) {
                return McpPostDecision::DenyTool {
                    rpc_id: obj.get("id").cloned().unwrap_or(Value::Null),
                    tool: tool.to_string(),
                };
            }
        }
    }
    McpPostDecision::Allow {
        rpc_method: first_method,
        rpc_tool: first_tool,
        has_tools_list,
    }
}

struct ParsedUrl {
    is_https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl> {
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(anyhow!("unsupported URL scheme: {url:?}"));
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().context("invalid port in URL")?),
        None => (authority.to_string(), if is_https { 443 } else { 80 }),
    };
    Ok(ParsedUrl { is_https, host, port, path_and_query })
}

fn url_encode_form(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

struct ChannelByteStream {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<axum::body::Bytes>>,
}

impl futures_core::Stream for ChannelByteStream {
    type Item = std::io::Result<axum::body::Bytes>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

struct UpstreamHttpStream {
    status_code: u16,
    content_type: String,
    mcp_session_id: Option<String>,
    is_chunked: bool,
    prefix: Vec<u8>,
    stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
}

#[derive(Clone, Copy, Debug)]
struct McpTrustedIdentity<'a> {
    position: &'a str,
    profile: &'a str,
}

fn loopback_upstream_ip_literal(host: &str) -> Option<std::net::IpAddr> {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    unbracketed
        .parse::<std::net::IpAddr>()
        .ok()
        .filter(|ip| ip.is_loopback())
}

fn sanitize_upstream_header_value<'a>(name: &str, raw: &'a str, single_valued: bool) -> Result<&'a str> {
    let val = raw.trim();
    if val.is_empty() {
        return Err(anyhow!("empty upstream header value for {name}"));
    }
    if val.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(anyhow!("control character rejected in upstream header {name}"));
    }
    if single_valued && val.contains(',') {
        return Err(anyhow!("ambiguous comma-delimited value rejected in upstream header {name}"));
    }
    Ok(val)
}

fn build_upstream_http_head(
    method: &str,
    parsed: &ParsedUrl,
    bearer: Option<&str>,
    content_type: Option<&str>,
    accept: Option<&str>,
    mcp_session_id: Option<&str>,
    trusted_identity: Option<McpTrustedIdentity<'_>>,
    body_len: usize,
) -> Result<(String, Option<std::net::IpAddr>)> {
    let host_hdr = if (parsed.is_https && parsed.port == 443) || (!parsed.is_https && parsed.port == 80) {
        parsed.host.clone()
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: of-supervisor-doors/1.0\r\nConnection: close\r\n",
        parsed.path_and_query
    );
    if let Some(tok) = bearer {
        if !tok.trim().is_empty() {
            let safe_tok = sanitize_upstream_header_value("Authorization", tok, false)?;
            head.push_str(&format!("Authorization: Bearer {safe_tok}\r\n"));
        }
    }
    if let Some(ct) = content_type {
        let safe_ct = sanitize_upstream_header_value("Content-Type", ct, false)?;
        head.push_str(&format!("Content-Type: {safe_ct}\r\n"));
    }
    if let Some(acc) = accept {
        let safe_acc = sanitize_upstream_header_value("Accept", acc, false)?;
        head.push_str(&format!("Accept: {safe_acc}\r\n"));
    }
    if let Some(sid) = mcp_session_id {
        let safe_sid = sanitize_upstream_header_value("Mcp-Session-Id", sid, false)?;
        head.push_str(&format!("Mcp-Session-Id: {safe_sid}\r\n"));
    }
    // Inject single-valued trusted supervisor identity headers ONLY to literal loopback IP upstreams
    // (127.0.0.0/8 or ::1), never trusting hostname strings like "localhost" that depend on DNS/hosts.
    // Client-supplied X-OF-Position / X-OF-Profile headers are never forwarded because only the
    // explicit allowlist above is emitted.
    let mut vetted_loopback_ip = None;
    if let Some(id) = trusted_identity {
        if let Some(ip) = loopback_upstream_ip_literal(&parsed.host) {
            let safe_pos = sanitize_upstream_header_value("X-OF-Position", id.position, true)?;
            let safe_prof = sanitize_upstream_header_value("X-OF-Profile", id.profile, true)?;
            head.push_str(&format!("X-OF-Position: {safe_pos}\r\n"));
            head.push_str(&format!("X-OF-Profile: {safe_prof}\r\n"));
            vetted_loopback_ip = Some(ip);
        }
    }
    if body_len > 0 || method == "POST" {
        head.push_str(&format!("Content-Length: {body_len}\r\n"));
    }
    head.push_str("\r\n");
    Ok((head, vetted_loopback_ip))
}

async fn open_upstream_http(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    content_type: Option<&str>,
    accept: Option<&str>,
    mcp_session_id: Option<&str>,
    trusted_identity: Option<McpTrustedIdentity<'_>>,
    body: &[u8],
) -> Result<UpstreamHttpStream> {
    let parsed = parse_http_url(url)?;
    let (head, vetted_loopback_ip) = build_upstream_http_head(
        method,
        &parsed,
        bearer,
        content_type,
        accept,
        mcp_session_id,
        trusted_identity,
        body.len(),
    )?;

    let (mut boxed, buf, sep) = tokio::time::timeout(Duration::from_secs(30), async {
        let tcp = if let Some(ip) = vetted_loopback_ip {
            TcpStream::connect(SocketAddr::new(ip, parsed.port)).await?
        } else {
            TcpStream::connect((parsed.host.as_str(), parsed.port)).await?
        };
        let mut boxed: Box<dyn tokio::io::AsyncRead + Unpin + Send> = if parsed.is_https {
            let tls = build_webpki_tls_connector();
            let sni = parse_server_name(&parsed.host)?;
            let mut s = tls.connect(sni, tcp).await?;
            s.write_all(head.as_bytes()).await?;
            if !body.is_empty() {
                s.write_all(body).await?;
            }
            s.flush().await?;
            Box::new(s)
        } else {
            let mut s = tcp;
            s.write_all(head.as_bytes()).await?;
            if !body.is_empty() {
                s.write_all(body).await?;
            }
            s.flush().await?;
            Box::new(s)
        };

        // Read ONLY up to the HTTP response header boundary (\r\n\r\n) so SSE streams stay live.
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        let sep = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if buf.len() > 64 * 1024 {
                return Err(anyhow!("upstream HTTP response headers exceeded 64 KiB"));
            }
            let n = boxed.read(&mut tmp).await?;
            if n == 0 {
                return Err(anyhow!("malformed HTTP response from upstream (EOF before headers)"));
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        Ok::<_, anyhow::Error>((boxed, buf, sep))
    })
    .await
    .map_err(|_| anyhow!("upstream HTTP connect/headers timed out after 30s"))??;
    let _ = &mut boxed;

    let head_str = std::str::from_utf8(&buf[..sep]).unwrap_or("");
    let status_line = head_str.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(502);

    let mut resp_ct = "application/json".to_string();
    let mut resp_sid: Option<String> = None;
    let mut is_chunked = false;
    for line in head_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vt = v.trim();
            if kl == "content-type" {
                resp_ct = vt.to_string();
            } else if kl == "mcp-session-id" {
                resp_sid = Some(vt.to_string());
            } else if kl == "transfer-encoding" && vt.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }
    let prefix = buf[sep + 4..].to_vec();
    Ok(UpstreamHttpStream {
        status_code,
        content_type: resp_ct,
        mcp_session_id: resp_sid,
        is_chunked,
        prefix,
        stream: boxed,
    })
}

async fn finish_buffered_http(mut up: UpstreamHttpStream) -> Result<(u16, String, Option<String>, Vec<u8>)> {
    let mut raw = up.prefix;
    up.stream.read_to_end(&mut raw).await?;
    let body_bytes = if up.is_chunked {
        decode_chunked(&raw)?
    } else {
        raw
    };
    Ok((up.status_code, up.content_type, up.mcp_session_id, body_bytes))
}

fn spawn_sse_proxy_body(
    mut up: UpstreamHttpStream,
    filter_tools: bool,
    allow_tools: Vec<String>,
    deny_tools: Vec<String>,
) -> axum::body::Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<axum::body::Bytes>>(32);
    tokio::spawn(async move {
        let mut raw_buf = up.prefix;
        let mut pending_bytes: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 8192];
        let mut eof = false;

        loop {
            let decoded_chunk: Vec<u8> = if up.is_chunked {
                let mut out = Vec::new();
                let mut consumed = 0usize;
                let mut done_chunked = false;
                while consumed < raw_buf.len() {
                    let Some(crlf) = raw_buf[consumed..].windows(2).position(|w| w == b"\r\n") else {
                        break;
                    };
                    let sz_s = std::str::from_utf8(&raw_buf[consumed..consumed + crlf])
                        .unwrap_or("")
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim();
                    let Ok(sz) = usize::from_str_radix(sz_s, 16) else {
                        done_chunked = true;
                        break;
                    };
                    let Some(data_start) = consumed.checked_add(crlf).and_then(|x| x.checked_add(2)) else {
                        done_chunked = true;
                        break;
                    };
                    if sz == 0 {
                        done_chunked = true;
                        consumed = raw_buf.len();
                        break;
                    }
                    let Some(chunk_end) = data_start.checked_add(sz) else {
                        done_chunked = true;
                        break;
                    };
                    let Some(next_off) = chunk_end.checked_add(2) else {
                        done_chunked = true;
                        break;
                    };
                    if next_off > raw_buf.len() {
                        break;
                    }
                    out.extend_from_slice(&raw_buf[data_start..chunk_end]);
                    consumed = next_off;
                }
                if consumed > 0 {
                    raw_buf.drain(..consumed);
                }
                if done_chunked {
                    eof = true;
                }
                out
            } else {
                std::mem::take(&mut raw_buf)
            };

            if !decoded_chunk.is_empty() {
                if filter_tools {
                    pending_bytes.extend_from_slice(&decoded_chunk);
                    let mut out_bytes: Vec<u8> = Vec::new();
                    while let Some(nl) = pending_bytes.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = pending_bytes.drain(..=nl).collect();
                        if let Some(filtered) = filter_mcp_tools_list_body(
                            &line_bytes,
                            "text/event-stream",
                            &allow_tools,
                            &deny_tools,
                        ) {
                            out_bytes.extend_from_slice(&filtered);
                            if !out_bytes.ends_with(b"\n") {
                                out_bytes.push(b'\n');
                            }
                        } else {
                            out_bytes.extend_from_slice(&line_bytes);
                        }
                    }
                    if !out_bytes.is_empty() && tx.send(Ok(axum::body::Bytes::from(out_bytes))).await.is_err() {
                        return;
                    }
                } else if tx.send(Ok(axum::body::Bytes::from(decoded_chunk))).await.is_err() {
                    return;
                }
            }

            if eof {
                if filter_tools && !pending_bytes.is_empty() {
                    let final_out = filter_mcp_tools_list_body(
                        &pending_bytes,
                        "text/event-stream",
                        &allow_tools,
                        &deny_tools,
                    )
                    .unwrap_or(pending_bytes);
                    let _ = tx.send(Ok(axum::body::Bytes::from(final_out))).await;
                }
                break;
            }
            match up.stream.read(&mut tmp).await {
                Ok(0) => {
                    eof = true;
                }
                Ok(n) => {
                    raw_buf.extend_from_slice(&tmp[..n]);
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });
    axum::body::Body::from_stream(ChannelByteStream { rx })
}

async fn send_upstream_http(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    content_type: Option<&str>,
    accept: Option<&str>,
    mcp_session_id: Option<&str>,
    body: &[u8],
) -> Result<(u16, String, Option<String>, Vec<u8>)> {
    let up = open_upstream_http(method, url, bearer, content_type, accept, mcp_session_id, None, body).await?;
    finish_buffered_http(up).await
}

async fn get_mcp_bearer(state: &McpDoorState, force_refresh: bool) -> Result<Option<String>> {
    if let Some(sb) = &state.static_bearer {
        return Ok(Some(sb.clone()));
    }
    let mut guard = state.oauth.lock().await;
    let Some(oa) = guard.as_mut() else {
        return Ok(None);
    };
    let now_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let exp_s = if oa.expires_at > 1_000_000_000_000 {
        oa.expires_at / 1000
    } else {
        oa.expires_at
    };
    let needs_refresh = force_refresh || oa.access_token.is_empty() || (exp_s > 0 && now_s + 120 >= exp_s);
    if !needs_refresh {
        return Ok(Some(oa.access_token.clone()));
    }

    let token_ep = oa
        .token_endpoint
        .as_deref()
        .ok_or_else(|| anyhow!("OAuth token expired and no token_endpoint configured"))?;
    let refresh_tok = oa
        .refresh_token
        .as_deref()
        .ok_or_else(|| anyhow!("OAuth token expired and no refresh_token available"))?;
    let client_id = oa
        .client_id
        .as_deref()
        .ok_or_else(|| anyhow!("OAuth token expired and no client_id available"))?;

    let mut form = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}",
        url_encode_form(refresh_tok),
        url_encode_form(client_id)
    );
    if let Some(cs) = oa.client_secret.as_deref() {
        if !cs.is_empty() {
            form.push_str(&format!("&client_secret={}", url_encode_form(cs)));
        }
    }
    let (st, _ct, _sid, resp_body) = send_upstream_http(
        "POST",
        token_ep,
        None,
        Some("application/x-www-form-urlencoded"),
        Some("application/json"),
        None,
        form.as_bytes(),
    )
    .await?;
    if !(200..300).contains(&st) {
        return Err(anyhow!(
            "OAuth refresh failed (HTTP {st}): {}",
            String::from_utf8_lossy(&resp_body).chars().take(240).collect::<String>()
        ));
    }
    let v: Value = serde_json::from_slice(&resp_body)?;
    let new_at = v
        .get("access_token")
        .and_then(|x| x.as_str())
        .ok_or_else(|| anyhow!("OAuth refresh response missing access_token"))?;
    oa.access_token = new_at.to_string();
    if let Some(new_rt) = v.get("refresh_token").and_then(|x| x.as_str()) {
        if !new_rt.is_empty() {
            oa.refresh_token = Some(new_rt.to_string());
        }
    }
    let expires_in = v.get("expires_in").and_then(|x| x.as_u64()).unwrap_or(3600);
    oa.expires_at = now_s + expires_in;

    if let Some(path) = &state.oauth_path {
        let tmp = path.with_extension("tmp");
        let serialized = serde_json::to_string_pretty(&*oa)?;
        if fs::write(&tmp, serialized).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            }
            let _ = fs::rename(&tmp, path);
        }
    }
    Ok(Some(oa.access_token.clone()))
}

async fn handle_mcp_door_request(
    State(state): State<Arc<McpDoorState>>,
    AxumPath(door_token): AxumPath<String>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let bindings = state.bindings.now();
    let Some((_, bound)) = bindings.iter().find(|(k, _)| ct_eq(k.as_bytes(), door_token.as_bytes())) else {
        let stores_c = Arc::clone(&state.stores);
        let org_c = state.org.clone();
        let dn = state.name.clone();
        tokio::task::spawn_blocking(move || {
            let _ = stores_c.record_audit_event(
                &org_c,
                &format!("door:{dn}"),
                "of.door_mcp_call",
                "unknown",
                &json!({ "door": dn, "decision": "deny", "reason": "invalid_door_token" }),
            );
        });
        return (StatusCode::UNAUTHORIZED, "{\"error\":\"invalid door token\"}\n").into_response();
    };
    handle_mcp_door_bound(Arc::clone(&state), bound, method, headers, body).await
}

async fn handle_mcp_door_default_compat(
    State(state): State<Arc<McpDoorState>>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let bindings = state.bindings.now();
    let Some((_, bound)) = bindings.iter().find(|(_, b)| b.identity == "default") else {
        return (StatusCode::UNAUTHORIZED, "{\"error\":\"no default profile configured\"}\n").into_response();
    };
    handle_mcp_door_bound(Arc::clone(&state), bound, method, headers, body).await
}

async fn handle_mcp_door_bound(
    state: Arc<McpDoorState>,
    bound: &BoundMcpIdentity,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::{HeaderValue, StatusCode};
    use axum::response::IntoResponse;

    let mut rpc_method = String::new();
    let mut rpc_tool = String::new();
    let mut has_tools_list = false;
    if method == axum::http::Method::POST && !body.is_empty() {
        match inspect_mcp_post_body(&body, &bound.allow_tools, &bound.deny_tools) {
            McpPostDecision::Allow {
                rpc_method: m,
                rpc_tool: t,
                has_tools_list: tl,
            } => {
                rpc_method = m;
                rpc_tool = t;
                has_tools_list = tl;
            }
            McpPostDecision::BadRequest(msg) => {
                return (
                    StatusCode::BAD_REQUEST,
                    [(axum::http::header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                    json!({ "error": msg }).to_string(),
                )
                    .into_response();
            }
            McpPostDecision::DenyTool { rpc_id, tool } => {
                let stores_c = Arc::clone(&state.stores);
                let org_c = state.org.clone();
                let dn = state.name.clone();
                let id_c = bound.identity.clone();
                let prof_c = bound.profile.clone();
                let tool_c = tool.clone();
                tokio::task::spawn_blocking(move || {
                    let _ = stores_c.record_audit_event(
                        &org_c,
                        &format!("door:{dn}"),
                        "of.door_mcp_call",
                        &id_c,
                        &json!({
                            "door": dn,
                            "profile": prof_c,
                            "method": "tools/call",
                            "tool": tool_c,
                            "decision": "deny",
                            "reason": "tool_denied_by_door_policy",
                        }),
                    );
                });
                let err_body = json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "error": {
                        "code": -32001,
                        "message": format!("tool {:?} is denied by door {:?} policy for profile {:?}", tool, state.name, bound.profile),
                    }
                });
                return (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                    err_body.to_string(),
                )
                    .into_response();
            }
        }
    }

    let req_ct = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .or(Some("application/json"));
    let req_accept = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .or(Some("application/json, text/event-stream"));
    let req_sid = headers.get("mcp-session-id").and_then(|v| v.to_str().ok());

    let bearer = match get_mcp_bearer(&state, false).await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("of-doors: mcp '{}' door auth failed: {e}", state.name);
            return (StatusCode::BAD_GATEWAY, format!("{}\n", json!({ "error": "door auth failed" }))).into_response();
        }
    };

    let trusted_identity = McpTrustedIdentity {
        position: &bound.identity,
        profile: &bound.profile,
    };

    let mut upstream_res = open_upstream_http(
        method.as_str(),
        &state.upstream_url,
        bearer.as_deref(),
        req_ct,
        req_accept,
        req_sid,
        Some(trusted_identity),
        &body,
    )
    .await;

    // On HTTP 401 with OAuth configured, force-refresh once and retry
    if matches!(&upstream_res, Ok(up) if up.status_code == 401) && state.oauth_path.is_some() {
        if let Ok(new_bearer) = get_mcp_bearer(&state, true).await {
            upstream_res = open_upstream_http(
                method.as_str(),
                &state.upstream_url,
                new_bearer.as_deref(),
                req_ct,
                req_accept,
                req_sid,
                Some(trusted_identity),
                &body,
            )
            .await;
        }
    }

    let up = match upstream_res {
        Ok(r) => r,
        Err(e) => {
            eprintln!("of-doors: mcp '{}' upstream error: {e}", state.name);
            return (StatusCode::BAD_GATEWAY, format!("{}\n", json!({ "error": "upstream error" }))).into_response();
        }
    };

    let st = up.status_code;
    let resp_ct = up.content_type.clone();
    let resp_sid = up.mcp_session_id.clone();
    let is_sse = resp_ct.to_ascii_lowercase().contains("text/event-stream");
    let filter_tools = has_tools_list && (200..300).contains(&st);

    let resp_axum_body = if is_sse {
        spawn_sse_proxy_body(up, filter_tools, bound.allow_tools.clone(), bound.deny_tools.clone())
    } else {
        let (_, _, _, mut resp_body) = match finish_buffered_http(up).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("of-doors: mcp '{}' upstream body error: {e}", state.name);
                return (StatusCode::BAD_GATEWAY, format!("{}\n", json!({ "error": "upstream body error" }))).into_response();
            }
        };
        if filter_tools {
            if let Some(filtered) = filter_mcp_tools_list_body(&resp_body, &resp_ct, &bound.allow_tools, &bound.deny_tools) {
                resp_body = filtered;
            }
        }
        axum::body::Body::from(resp_body)
    };

    let stores_c = Arc::clone(&state.stores);
    let org_c = state.org.clone();
    let dn = state.name.clone();
    let id_c = bound.identity.clone();
    let prof_c = bound.profile.clone();
    let m_c = if rpc_method.is_empty() { method.as_str().to_string() } else { rpc_method };
    let t_c = rpc_tool;
    tokio::task::spawn_blocking(move || {
        let _ = stores_c.record_audit_event(
            &org_c,
            &format!("door:{dn}"),
            "of.door_mcp_call",
            &id_c,
            &json!({
                "door": dn,
                "profile": prof_c,
                "method": m_c,
                "tool": t_c,
                "status": st,
                "decision": "allow",
            }),
        );
    });

    let status = StatusCode::from_u16(st).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = axum::http::Response::builder().status(status);
    if let Ok(hv) = HeaderValue::from_str(&resp_ct) {
        builder = builder.header(axum::http::header::CONTENT_TYPE, hv);
    }
    if let Some(sid) = resp_sid {
        if let Ok(hv) = HeaderValue::from_str(&sid) {
            builder = builder.header("mcp-session-id", hv);
        }
    }
    builder
        .body(resp_axum_body)
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "response build error").into_response())
}

impl McpDoorSpec {
    /// Everything a reload may not change: the spec without who may use it and with which profile.
    fn without_identities(&self) -> Self {
        let mut fixed = self.clone();
        for prof in &mut fixed.profiles {
            prof.identities.clear();
        }
        fixed.profiles.sort_by(|a, b| a.name.cmp(&b.name));
        fixed
    }
}

/// Bind every identity of the spec and write its token and URL. `running` is what the door serves
/// now (empty at start).
fn bind_mcp_identities(spec: &McpDoorSpec, running: &[(String, BoundMcpIdentity)]) -> Result<McpBindings> {
    let emit_dir = prepare_emit_dir(spec.emit_tokens_dir.as_deref())?;
    let in_use = tokens_in_use(running);
    let mut bindings: McpBindings = Vec::new();
    for prof in &spec.profiles {
        for id in &prof.identities {
            let dtok = door_token(emit_dir.as_deref(), id, &in_use)?;
            if let Some(dir) = &emit_dir {
                let up = dir.join(format!("{id}.url"));
                let tmp = up.with_extension("tmp");
                fs::write(&tmp, format!("http://{}/d/{dtok}\n", spec.bind))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
                }
                fs::rename(&tmp, &up)?;
            }
            bindings.push((
                dtok,
                BoundMcpIdentity {
                    identity: id.clone(),
                    profile: prof.name.clone(),
                    allow_tools: prof.allow_tools.clone(),
                    deny_tools: prof.deny_tools.clone(),
                },
            ));
        }
    }
    Ok(bindings)
}

struct RunningMcpDoor {
    spec: McpDoorSpec,
    state: Arc<McpDoorState>,
}

impl RunningMcpDoor {
    fn reload(&self, spec: &McpDoorSpec) -> Result<ListChange> {
        if self.spec.without_identities() != spec.without_identities() {
            return Err(needs_restart());
        }
        let running = self.state.bindings.now();
        let next = bind_mcp_identities(spec, &running)?;
        let change = ListChange::between(
            &placement(&running, |b| b.profile.clone()),
            &placement(&next, |b| b.profile.clone()),
        );
        self.state.bindings.set(next);
        Ok(change)
    }
}

async fn start_mcp_door(spec: McpDoorSpec, org: String, stores: Arc<StoreDir>) -> Result<RunningMcpDoor> {
    let bind_addr: SocketAddr = spec
        .bind
        .parse()
        .with_context(|| format!("invalid bind address {:?} for mcp door {}", spec.bind, spec.name))?;
    if !bind_addr.ip().is_loopback() {
        return Err(anyhow!("refusing non-loopback mcp door bind {} for {}", bind_addr, spec.name));
    }

    let (oauth_path, oauth_val) = if let Some(p_str) = &spec.oauth_file {
        let p = expand_home(p_str);
        let raw = fs::read_to_string(&p).with_context(|| format!("reading oauth_file {}", p.display()))?;
        let parsed: OAuthTokenFile = serde_json::from_str(&raw)
            .with_context(|| format!("parsing oauth_file {}", p.display()))?;
        (Some(p), Some(parsed))
    } else {
        (None, None)
    };

    let static_bearer = if let Some(p_str) = &spec.bearer_token_file {
        let p = expand_home(p_str);
        let tok = fs::read_to_string(&p)?.trim().to_string();
        validate_header_value("bearer_token_file", &tok)?;
        Some(tok)
    } else if let Some(h_cmd) = &spec.headers_helper_cmd {
        let raw = run_helper_command(h_cmd)?;
        Some(parse_bearer_from_helper_output(&raw)?)
    } else {
        None
    };

    let upstream_url = spec
        .upstream_url
        .clone()
        .or_else(|| oauth_val.as_ref().and_then(|o| o.server_url.clone()))
        .ok_or_else(|| anyhow!("mcp door {} missing upstream_url or oauth_file.server_url", spec.name))?;

    let bindings = bind_mcp_identities(&spec, &[])?;
    let count = bindings.len();
    let door_name = spec.name.clone();
    let state = Arc::new(McpDoorState {
        name: door_name.clone(),
        org,
        stores,
        upstream_url,
        oauth_path,
        oauth: Mutex::new(oauth_val),
        static_bearer,
        bindings: Live::new(bindings),
    });

    let mut router = axum::Router::new()
        .route("/d/:door_token", axum::routing::any(handle_mcp_door_request));
    // Without a "default" identity this path answers 401; a reload may add or remove that identity.
    if let Some(ref cpath) = spec.default_compat_path {
        let p = cpath.trim();
        if p.starts_with('/') && !p.starts_with("/d/") && p != "/d" {
            router = router.route(p, axum::routing::any(handle_mcp_door_default_compat));
        }
    }
    let router = router.with_state(Arc::clone(&state));

    let listener = TcpListener::bind(bind_addr).await?;
    eprintln!(
        "of-doors: mcp_door '{}' listening on {} ({} identities)",
        door_name, bind_addr, count
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(RunningMcpDoor { spec, state })
}

fn needs_restart() -> anyhow::Error {
    anyhow!("more than its identities changed, that needs a restart")
}

/// The profiles each identity of a door has.
type Placement = BTreeMap<String, BTreeSet<String>>;

fn placement<B: Bound>(bindings: &[(String, B)], profile_of: impl Fn(&B) -> String) -> Placement {
    let mut placed = Placement::new();
    for (_, bound) in bindings {
        placed
            .entry(bound.identity().to_string())
            .or_default()
            .insert(profile_of(bound));
    }
    placed
}

/// What a reload did to the list of one door.
#[derive(Debug, PartialEq)]
struct ListChange {
    now: usize,
    added: usize,
    removed: usize,
    /// Identities that stay, with another profile than before: their rights changed.
    moved: usize,
}

impl ListChange {
    fn between(before: &Placement, after: &Placement) -> Self {
        ListChange {
            now: after.len(),
            added: after.keys().filter(|id| !before.contains_key(*id)).count(),
            removed: before.keys().filter(|id| !after.contains_key(*id)).count(),
            moved: after
                .iter()
                .filter(|(id, profiles)| before.get(*id).is_some_and(|was| was != *profiles))
                .count(),
        }
    }
}

/// One line per door and reload: names and counts, never a token.
fn report_reload(kind: &str, name: &str, done: Result<ListChange>) {
    match done {
        Ok(c) => eprintln!(
            "of-doors: reload: {kind}:{name} serves {} identities ({} added, {} removed, {} with another profile)",
            c.now, c.added, c.removed, c.moved
        ),
        Err(e) => eprintln!("of-doors: reload: {kind}:{name} stays as it is: {e:#}"),
    }
}

/// The one spec of this name.
fn only_named<'a, S>(specs: &'a [S], name: &str, name_of: fn(&S) -> &str) -> Result<&'a S> {
    let mut found = specs.iter().filter(|s| name_of(s) == name);
    match (found.next(), found.next()) {
        (Some(spec), None) => Ok(spec),
        (None, _) => Err(anyhow!("it is no longer declared, closing it needs a restart")),
        (Some(_), Some(_)) => Err(anyhow!("it is declared more than once, that needs a restart")),
    }
}

/// Evaluate the organization's locked `"doors"` command. `None` when no package provides one.
fn evaluate_door_manifest(
    project: &Path,
    org: &str,
    state_dir: &Path,
    lock: &Value,
    grants: Value,
) -> Result<Option<DoorManifest>> {
    let Ok((pkg, target)) = find_command(lock, "doors") else {
        return Ok(None);
    };
    let Some((module, function)) = target.split_once(':') else {
        return Err(anyhow!("invalid doors command target {target:?}"));
    };
    let files = collect_verified_lib_sources(project, lock, &pkg, "lib")
        .with_context(|| format!("failed to load {pkg} lib sources"))?;
    // Collect any locked config values declared by the doors package
    let cfg_val = lock
        .pointer(&format!("/{pkg}/configs"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let ctx_arg = json!({
        "org": org,
        "project": project.display().to_string(),
        "state_dir": state_dir.display().to_string(),
        "configs": cfg_val,
        "grants": grants,
    });
    let manifest_val = eval_call(
        files,
        STATIC_INVOKE_LUA,
        "invoke",
        &[
            Value::String(module.to_string()),
            Value::String(function.to_string()),
            Value::Array(vec![ctx_arg]),
        ],
    )
    .with_context(|| format!("evaluating {pkg}/{target} failed"))?;
    let manifest: DoorManifest =
        serde_json::from_value(manifest_val).with_context(|| format!("invalid door manifest from {pkg}"))?;
    Ok(Some(manifest))
}

impl DoorManifest {
    fn socket_path(&self, state_dir: &Path) -> PathBuf {
        self.socket
            .as_deref()
            .map(expand_home)
            .unwrap_or_else(|| state_dir.join("doors").join("doors.sock"))
    }
}

#[derive(Default)]
struct RunningDoors {
    proxies: Vec<RunningProxy>,
    mcps: Vec<RunningMcpDoor>,
    socket: Option<RunningSocket>,
}

/// The doors this process opened, and how to give them new lists of identities while they are open.
pub struct DeclaredDoors {
    project: PathBuf,
    org: String,
    state_dir: PathBuf,
    /// Locked for a whole reload, so reloads run one after the other. Serving never takes it.
    running: std::sync::Mutex<RunningDoors>,
}

impl DeclaredDoors {
    /// Read `Benchfile.lock` again and reload from it. Blocks on files, Lua and credential helpers.
    pub fn reload_from_disk(&self) -> Result<()> {
        self.reload(&read_lock(&self.project)?)
    }

    /// Give every open door the identities `lock` declares for it, and nothing else: a door that
    /// differs in anything else stays as it is, and no door is opened or closed. On an error
    /// nothing changed.
    pub fn reload(&self, lock: &Value) -> Result<()> {
        let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        // At start unreadable grants count as none; here that would empty lists that are in use.
        let grants = load_active_grants(&self.project).context("reading the active grants")?;
        let manifest = evaluate_door_manifest(&self.project, &self.org, &self.state_dir, lock, grants)?
            .ok_or_else(|| anyhow!("no locked package provides a doors command"))?;

        for door in &running.proxies {
            let name = &door.spec.name;
            let done = only_named(&manifest.http_proxies, name, |s| s.name.as_str()).and_then(|s| door.reload(s));
            report_reload("http", name, done);
        }
        for door in &running.mcps {
            let name = &door.spec.name;
            let done = only_named(&manifest.mcp_doors, name, |s| s.name.as_str()).and_then(|s| door.reload(s));
            report_reload("mcp", name, done);
        }
        if let Some(socket) = &running.socket {
            socket.reload(
                &manifest.socket_path(&self.state_dir),
                &manifest.token_doors,
                &manifest.exec_doors,
            );
        }
        let mut folders = LoginFolders::declared_by(&manifest);
        running.keep_served(&mut folders);
        folders.remove_old_files();
        for door in running.not_open(&manifest) {
            eprintln!("of-doors: reload: {door} is declared but not open, opening it needs a restart");
        }
        Ok(())
    }
}

impl RunningDoors {
    /// A door that a reload left as it is may serve more identities than the manifest names now.
    fn keep_served(&self, folders: &mut LoginFolders) {
        for door in &self.proxies {
            folders.keep_bound(door.spec.emit_client_configs_dir.as_deref(), &door.bindings.now());
        }
        for door in &self.mcps {
            folders.keep_bound(door.spec.emit_tokens_dir.as_deref(), &door.state.bindings.now());
        }
        if let Some(socket) = &self.socket {
            let open = socket.doors.now();
            for door in open.tokens.values() {
                folders.keep_bound(door.spec.emit_tokens_dir.as_deref(), &door.bindings);
            }
            for spec in &socket.exec_specs {
                if let Some(bindings) = open.execs.get(&spec.name) {
                    folders.keep_bound(spec.emit_tokens_dir.as_deref(), bindings);
                }
            }
        }
    }

    /// The doors of the manifest that this process did not open at start.
    fn not_open(&self, manifest: &DoorManifest) -> Vec<String> {
        let mut open: HashSet<String> = HashSet::new();
        open.extend(self.proxies.iter().map(|d| format!("http:{}", d.spec.name)));
        open.extend(self.mcps.iter().map(|d| format!("mcp:{}", d.spec.name)));
        if let Some(socket) = &self.socket {
            open.extend(socket.doors.now().tokens.keys().map(|name| format!("token:{name}")));
            open.extend(socket.exec_specs.iter().map(|s| format!("exec:{}", s.name)));
        }
        let mut declared: Vec<String> = Vec::new();
        declared.extend(manifest.http_proxies.iter().map(|s| format!("http:{}", s.name)));
        declared.extend(manifest.mcp_doors.iter().map(|s| format!("mcp:{}", s.name)));
        declared.extend(manifest.token_doors.iter().map(|s| format!("token:{}", s.name)));
        declared.extend(manifest.exec_doors.iter().map(|s| format!("exec:{}", s.name)));
        declared.retain(|door| !open.contains(door));
        declared
    }
}

/// Reload the doors on every hangup signal, one reload after the other. Signals that arrive during
/// a reload lead to one more.
#[cfg(unix)]
pub async fn reload_on_hangup(mut hangups: tokio::signal::unix::Signal, doors: Arc<DeclaredDoors>) {
    while hangups.recv().await.is_some() {
        let doors_c = Arc::clone(&doors);
        match tokio::task::spawn_blocking(move || doors_c.reload_from_disk()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("of-doors: reload: nothing changed: {e:#}"),
            Err(e) => eprintln!("of-doors: reload stopped: {e}"),
        }
    }
}

/// Discover and launch all doors declared by the organization's locked `"doors"` command. Returns the
/// names of the doors that opened and the handle that reloads their lists.
pub async fn start_declared_doors(
    project: &Path,
    org: &str,
    state_dir: &Path,
    lock: &Value,
    stores: Arc<StoreDir>,
) -> (Vec<String>, Arc<DeclaredDoors>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut active_doors = Vec::new();
    let mut running = RunningDoors::default();
    let grants = load_active_grants(project);
    // Without the grants, whoever has access only by one would look like somebody without any.
    let everybody_is_named = grants.is_ok();
    match evaluate_door_manifest(project, org, state_dir, lock, grants.unwrap_or_else(|_| json!([]))) {
        Ok(None) => {}
        Err(e) => eprintln!("of-doors: {e:#}"),
        Ok(Some(manifest)) => {
            let sock = manifest.socket_path(state_dir);
            if everybody_is_named {
                LoginFolders::declared_by(&manifest).remove_old_files();
            }
            for proxy in manifest.http_proxies {
                match start_http_proxy(proxy, org.to_string(), Arc::clone(&stores)).await {
                    Ok(door) => {
                        active_doors.push(format!("http:{}", door.spec.name));
                        running.proxies.push(door);
                    }
                    Err(e) => eprintln!("of-doors: failed to start http proxy: {e}"),
                }
            }
            for mcp in manifest.mcp_doors {
                match start_mcp_door(mcp, org.to_string(), Arc::clone(&stores)).await {
                    Ok(door) => {
                        active_doors.push(format!("mcp:{}", door.spec.name));
                        running.mcps.push(door);
                    }
                    Err(e) => eprintln!("of-doors: failed to start mcp door: {e}"),
                }
            }
            if !manifest.token_doors.is_empty() || !manifest.exec_doors.is_empty() {
                match start_doors_socket(sock, manifest.token_doors, manifest.exec_doors, org.to_string(), stores).await {
                    Ok((names, socket)) => {
                        active_doors.extend(names);
                        running.socket = Some(socket);
                    }
                    Err(e) => eprintln!("of-doors: failed to start doors socket: {e}"),
                }
            }
        }
    }
    let doors = DeclaredDoors {
        project: project.to_path_buf(),
        org: org.to_string(),
        state_dir: state_dir.to_path_buf(),
        running: std::sync::Mutex::new(running),
    };
    (active_doors, Arc::new(doors))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_bearer_and_preserves_upgrade() {
        let bindings = vec![(
            "door-tok-123".to_string(),
            BoundIdentity {
                identity: "obs_keeper".into(),
                profile: "obs".into(),
                upstream_token: "real-upstream-secret".into(),
                auth_header_prefix: "Bearer ".into(),
                extra_headers: Vec::new(),
                dynamic_token: None,
            },
        )];
        let req = b"POST /api/v1/namespaces/monitoring/pods/p1/portforward HTTP/1.1\r\nHost: 127.0.0.1:18320\r\nAuthorization: Bearer door-tok-123\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\n\r\n";
        let (out, bound, method, path) = rewrite_http1_head(req, &bindings, "192.0.2.1:6443").unwrap();
        let out_s = String::from_utf8(out).unwrap();
        assert_eq!(bound.identity, "obs_keeper");
        assert_eq!(method, "POST");
        assert!(path.contains("/portforward"));
        assert!(out_s.contains("Authorization: Bearer real-upstream-secret\r\n"));
        assert!(out_s.contains("Host: 192.0.2.1:6443\r\n"));
        assert!(out_s.contains("Upgrade: SPDY/3.1\r\n"));
        assert!(!out_s.contains("door-tok-123"));
        assert!(!out_s.contains("Connection: close"));
    }

    #[test]
    fn rewrites_path_prefix_door_token_and_strips_from_target() {
        let bindings = vec![(
            "abc999".to_string(),
            BoundIdentity {
                identity: "default".into(),
                profile: "ro".into(),
                upstream_token: "real-tok".into(),
                auth_header_prefix: "Bearer ".into(),
                extra_headers: Vec::new(),
                dynamic_token: None,
            },
        )];
        let req = b"GET /d/abc999/api/v1/namespaces?timeout=32s HTTP/1.1\r\nHost: 127.0.0.1:18320\r\n\r\n";
        let (out, bound, method, path) = rewrite_http1_head(req, &bindings, "192.0.2.1:6443").unwrap();
        let out_s = String::from_utf8(out).unwrap();
        assert_eq!(bound.identity, "default");
        assert_eq!(method, "GET");
        assert_eq!(path, "/api/v1/namespaces?timeout=32s");
        assert!(out_s.starts_with("GET /api/v1/namespaces?timeout=32s HTTP/1.1\r\n"));
        assert_eq!(out_s.contains("Authorization: Bearer real-tok\r\n"), true);
        assert!(!out_s.contains("abc999"));
    }

    #[test]
    fn token_door_authorizes_bound_position_and_rejects_others() {
        let bindings = vec![
            ("tok-pos-a".to_string(), "pos_a".to_string()),
            ("tok-pos-b".to_string(), "pos_b".to_string()),
        ];
        assert_eq!(verify_token_door_caller(&bindings, "tok-pos-a").unwrap(), "pos_a");
        assert!(verify_token_door_caller(&bindings, "wrong-tok").is_err());
        assert!(verify_token_door_caller(&bindings, "").is_err());
    }

    #[test]
    fn exec_door_enforces_token_and_host_allowlist() {
        let mut hosts = HashMap::new();
        hosts.insert("node-a".into(), "192.0.2.7".into());
        let bindings = vec![(
            "exec-tok-1".into(),
            BoundExecIdentity {
                identity: "hosts_keeper".into(),
                profile: ExecProfileSpec {
                    name: "ro".into(),
                    identity_file: "/dev/null".into(),
                    known_hosts_file: "/dev/null".into(),
                    default_user: "reader".into(),
                    hosts,
                    identities: vec!["hosts_keeper".into()],
                    timeout_seconds: 30,
                },
            },
        )];
        let (b, h) = resolve_exec_target(&bindings, "exec-tok-1", "node-a").unwrap();
        assert_eq!(b.identity, "hosts_keeper");
        assert_eq!(h, "192.0.2.7");
        assert!(resolve_exec_target(&bindings, "exec-tok-1", "evil-host").is_err());
        assert!(resolve_exec_target(&bindings, "wrong-tok", "node-a").is_err());
    }

    #[test]
    fn rejects_invalid_bearer() {
        let bindings = vec![(
            "good".to_string(),
            BoundIdentity {
                identity: "default".into(),
                profile: "ro".into(),
                upstream_token: "secret".into(),
                auth_header_prefix: "Bearer ".into(),
                extra_headers: Vec::new(),
                dynamic_token: None,
            },
        )];
        let req = b"GET /api/v1/namespaces HTTP/1.1\r\nHost: 127.0.0.1:18320\r\nAuthorization: Bearer wrong\r\n\r\n";
        assert!(rewrite_http1_head(req, &bindings, "192.0.2.1:6443").is_err());
    }

    #[test]
    fn proxy_enforces_method_path_policy_and_custom_headers() {
        let bindings = vec![(
            "tok1".to_string(),
            BoundIdentity {
                identity: "auditor".into(),
                profile: "ro".into(),
                upstream_token: "upstream-key".into(),
                auth_header_prefix: "Token token=".into(),
                extra_headers: vec![("X-Custom-Key".into(), "val-1".into())],
                dynamic_token: None,
            },
        )];
        let pol = ProxyPolicy {
            allowed_methods: vec!["GET".into()],
            deny_path_patterns: vec!["*/secrets*".into(), "/users*".into()],
        };
        let ok_req = b"GET /api/v1/nodes HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\nX-Custom-Key: spoofed\r\n\r\n";
        let (out, _, _, _) =
            rewrite_http1_head_with_policy(ok_req, &bindings, "api.example.test", &pol, None).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("Authorization: Token token=upstream-key\r\n"));
        assert!(s.contains("X-Custom-Key: val-1\r\n"));
        assert!(!s.contains("spoofed"));

        let post_req = b"POST /api/v1/nodes HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n";
        assert!(matches!(
            rewrite_http1_head_with_policy(post_req, &bindings, "api.example.test", &pol, None),
            Err(ProxyRewriteErr::MethodNotAllowed { .. })
        ));

        let denied_req = b"GET /api/v1/namespaces/default/secrets HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n";
        assert!(matches!(
            rewrite_http1_head_with_policy(denied_req, &bindings, "api.example.test", &pol, None),
            Err(ProxyRewriteErr::Forbidden { .. })
        ));

        // Traversal, slash collapse, and single percent-encoding bypass attempts must be denied
        for bypass_req in [
            b"GET /api/v1/foo/../secrets HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
            b"GET /api//v1/./secrets?watch=1 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
            b"GET /%75sers/admin HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
            b"GET /a/../users HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
        ] {
            assert!(
                matches!(
                    rewrite_http1_head_with_policy(bypass_req, &bindings, "api.example.test", &pol, None),
                    Err(ProxyRewriteErr::Forbidden { .. })
                ),
                "expected Forbidden for {:?}",
                String::from_utf8_lossy(bypass_req)
            );
        }

        // Malformed, non-origin-form, backslash, NUL, and double-encoded targets must fail closed with 400
        for bad_req in [
            b"GET http://evil.test/api/v1/nodes HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
            b"GET /api\\secrets HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
            b"GET /api/%5csecrets HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
            b"GET /api/%00nodes HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
            b"GET /api/%252e%252e/secrets HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
            b"GET /api/%ZZnodes HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok1\r\n\r\n".as_slice(),
        ] {
            assert!(
                matches!(
                    rewrite_http1_head_with_policy(bad_req, &bindings, "api.example.test", &pol, None),
                    Err(ProxyRewriteErr::BadRequest { .. })
                ),
                "expected BadRequest for {:?}",
                String::from_utf8_lossy(bad_req)
            );
        }

        assert_eq!(
            parse_bearer_from_helper_output(r#"{"Authorization":"Bearer secret-123"}"#).unwrap(),
            "secret-123"
        );
        assert_eq!(
            parse_bearer_from_helper_output(r#"{"token":"tok-abc"}"#).unwrap(),
            "tok-abc"
        );
        // Reject CRLF / NUL injection in helper token output
        assert!(parse_bearer_from_helper_output("tok\r\nX-Injected: 1").is_err());
        assert!(parse_bearer_from_helper_output("tok\0null").is_err());
    }

    #[test]
    fn door_header_and_helper_hardening_checks() {
        assert!(validate_header_name("X-Custom-Key").is_ok());
        assert!(validate_header_name("Host").is_err());
        assert!(validate_header_name("authorization").is_err());
        assert!(validate_header_name("Content-Length").is_err());
        assert!(validate_header_name("Transfer-Encoding").is_err());
        assert!(validate_header_name("Connection").is_err());
        assert!(validate_header_name("Bad Header").is_err());
        assert!(validate_header_name("Bad:Header").is_err());
        assert!(validate_header_value("test", "ok-value").is_ok());
        assert!(validate_header_value("test", "bad\r\nvalue").is_err());
        assert!(validate_header_value("test", "bad\nvalue").is_err());
        assert!(validate_header_value("test", "bad\0value").is_err());

        // Helper binary must be absolute and free of `..`
        assert!(validate_helper_binary("python3").is_err());
        assert!(validate_helper_binary("./helper.sh").is_err());
        assert!(validate_helper_binary("/usr/local/../bin/helper").is_err());
        assert!(validate_helper_binary("/usr/bin/env").is_ok());

        // Explicit non-zero upstream_port cannot be overridden by helper
        assert_eq!(resolve_upstream_port(Some(8443), Some(6443)).unwrap(), 8443);
        assert_eq!(resolve_upstream_port(None, Some(6443)).unwrap(), 6443);
        assert_eq!(resolve_upstream_port(None, None).unwrap(), 443);
        assert!(resolve_upstream_port(None, Some(0)).is_err());

        // Deserialize string or array for headers_helper_cmd and token_helper_cmd
        let mcp_str: McpDoorSpec = serde_json::from_value(json!({
            "name": "m1",
            "bind": "127.0.0.1:18399",
            "headers_helper_cmd": "/usr/local/bin/helper"
        }))
        .unwrap();
        assert_eq!(mcp_str.headers_helper_cmd, Some(vec!["/usr/local/bin/helper".to_string()]));
        let mcp_arr: McpDoorSpec = serde_json::from_value(json!({
            "name": "m2",
            "bind": "127.0.0.1:18399",
            "headers_helper_cmd": ["/usr/local/bin/helper", "--flag"]
        }))
        .unwrap();
        assert_eq!(
            mcp_arr.headers_helper_cmd,
            Some(vec!["/usr/local/bin/helper".to_string(), "--flag".to_string()])
        );
        let prof_str: ProxyProfileSpec = serde_json::from_value(json!({
            "name": "p1",
            "token_helper_cmd": "/usr/local/bin/tok"
        }))
        .unwrap();
        assert_eq!(prof_str.token_helper_cmd, Some(vec!["/usr/local/bin/tok".to_string()]));

        // JSON error body formatting escapes quotes cleanly
        let resp = json_http1_error_response("403 Forbidden", "bad \"quoted\" path");
        assert!(resp.contains(r#"{"error":"bad \"quoted\" path"}"#));
    }

    #[test]
    fn mcp_tool_policy_filters_denied_and_lists() {
        let deny = vec!["*create*".into(), "*delete*".into()];
        assert!(mcp_tool_allowed("list_invoices", &[], &deny));
        assert!(!mcp_tool_allowed("create_journal", &[], &deny));
        assert!(!mcp_tool_allowed("DELETE_bill", &[], &deny));

        let resp = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "tools": [
                    { "name": "list_invoices" },
                    { "name": "create_journal" },
                    { "name": "get_contact" }
                ]
            }
        });
        let raw = serde_json::to_vec(&resp).unwrap();
        let filtered = filter_mcp_tools_list_body(&raw, "application/json", &[], &deny).unwrap();
        let val: Value = serde_json::from_slice(&filtered).unwrap();
        let names: Vec<&str> = val["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["list_invoices", "get_contact"]);

        // SSE without space after "data:" must also be filtered
        let sse = format!("event: message\ndata:{}\n", resp);
        let filtered_sse =
            filter_mcp_tools_list_body(sse.as_bytes(), "text/event-stream", &[], &deny).unwrap();
        let sse_str = String::from_utf8(filtered_sse).unwrap();
        assert!(!sse_str.contains("create_journal"));
        assert!(sse_str.contains("list_invoices"));

        // JSON-RPC 2.0 batch array with a denied tools/call MUST be denied
        let batch = json!([
            { "jsonrpc": "2.0", "id": 1, "method": "tools/list" },
            { "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "delete_bill" } }
        ]);
        assert!(matches!(
            inspect_mcp_post_body(&serde_json::to_vec(&batch).unwrap(), &[], &deny),
            McpPostDecision::DenyTool { tool, .. } if tool == "delete_bill"
        ));

        // Malformed non-JSON POST fails closed (BadRequest)
        assert!(matches!(
            inspect_mcp_post_body(b"not-json", &[], &deny),
            McpPostDecision::BadRequest(_)
        ));
    }

    #[test]
    fn parses_ssh_transport_args_and_strips_user_and_opts() {
        let args: Vec<String> = vec![
            "-C",
            "-o",
            "ControlMaster=auto",
            "-oBatchMode=yes",
            "-l",
            "root",
            "-i",
            "/ignored/key",
            "-p",
            "2222",
            "-Tn",
            "admin@node-a",
            "/bin/sh",
            "-c",
            "echo hi",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let p = parse_ssh_cli_args(&args).unwrap();
        assert_eq!(p.target, "node-a");
        assert_eq!(p.command, "/bin/sh -c echo hi");
        assert!(p.stdin_null);

        let empty_cmd: Vec<String> = vec!["node-a".into()];
        assert!(parse_ssh_cli_args(&empty_cmd).is_err());
    }

    #[tokio::test]
    async fn round_trips_binary_stream_frames() {
        let mut buf = Vec::new();
        write_stream_frame(&mut buf, STREAM_FRAME_STDIN, b"\x00\xffhello\n")
            .await
            .unwrap();
        write_stream_frame(&mut buf, STREAM_FRAME_EOF_STDIN, &[])
            .await
            .unwrap();
        write_stream_frame(&mut buf, STREAM_FRAME_EXIT, &42i32.to_be_bytes())
            .await
            .unwrap();

        let mut cur = Cursor::new(buf);
        let f1 = read_stream_frame(&mut cur).await.unwrap().unwrap();
        assert_eq!(f1, (STREAM_FRAME_STDIN, b"\x00\xffhello\n".to_vec()));
        let f2 = read_stream_frame(&mut cur).await.unwrap().unwrap();
        assert_eq!(f2, (STREAM_FRAME_EOF_STDIN, Vec::new()));
        let f3 = read_stream_frame(&mut cur).await.unwrap().unwrap();
        assert_eq!(f3.0, STREAM_FRAME_EXIT);
        assert_eq!(i32::from_be_bytes(f3.1.try_into().unwrap()), 42);
        assert!(read_stream_frame(&mut cur).await.unwrap().is_none());
    }

    fn sample_profiled_token_door() -> TokenDoorSpec {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "standard".to_string(),
            TokenDoorProfile {
                positions: Some(vec!["*".to_string()]),
                exchange_body: Some(Value::String(
                    r#"{"permissions":{"actions":"read","contents":"write"}}"#.to_string(),
                )),
                scope_summary: Some("actions:read, contents:write".to_string()),
                default: true,
            },
        );
        profiles.insert(
            "actions-write".to_string(),
            TokenDoorProfile {
                positions: Some(vec!["ci_keeper".to_string(), "bot_operator".to_string()]),
                exchange_body: Some(json!({
                    "permissions": { "actions": "write", "contents": "write" },
                    "repositories": ["repo-a"]
                })),
                scope_summary: Some("actions:write, contents:write (repos: repo-a)".to_string()),
                default: false,
            },
        );
        let mut extra_headers = HashMap::new();
        extra_headers.insert("Accept".to_string(), "application/vnd.vcs+json".to_string());
        TokenDoorSpec {
            name: "vcs".to_string(),
            kind: "jwt_exchange_rs256".to_string(),
            issuer: "1001".to_string(),
            pem_path: "/dev/null".to_string(),
            exchange_host: "api.vcs.example.test".to_string(),
            exchange_port: 443,
            exchange_path: "/app/installations/99/access_tokens".to_string(),
            ttl_seconds: 3300,
            credential_host: Some("git.example.test".to_string()),
            credential_username: Some("x-access-token".to_string()),
            extra_headers,
            emit_tokens_dir: None,
            identities: None,
            default_profile: Some("standard".to_string()),
            exchange_body: None,
            scope_summary: None,
            profiles,
        }
    }

    #[test]
    fn token_door_profile_resolution_exact_overrides_wildcard_and_denies_unmatched() {
        let spec = sample_profiled_token_door();

        // Exact position match beats "*" wildcard
        let ci = resolve_token_profile(&spec, "ci_keeper").unwrap();
        assert_eq!(ci.name, "actions-write");
        assert_eq!(
            ci.scope_summary,
            Some("actions:write, contents:write (repos: repo-a)")
        );

        // Unlisted position falls back to "*" wildcard ("standard")
        let dev = resolve_token_profile(&spec, "acme_dev").unwrap();
        assert_eq!(dev.name, "standard");
        assert_eq!(dev.scope_summary, Some("actions:read, contents:write"));

        // Restricted door with no "*" and no default_profile denies unmatched positions
        let mut restricted = sample_profiled_token_door();
        restricted.default_profile = None;
        restricted.profiles.remove("standard");
        assert_eq!(
            resolve_token_profile(&restricted, "ci_keeper").unwrap().name,
            "actions-write"
        );
        assert!(resolve_token_profile(&restricted, "acme_dev").is_none());

        // Backward compatibility when profiles map is empty
        let mut legacy = sample_profiled_token_door();
        legacy.profiles.clear();
        legacy.default_profile = None;
        let leg = resolve_token_profile(&legacy, "any_agent").unwrap();
        assert_eq!(leg.name, "default");
        assert!(leg.exchange_body.is_none());
    }

    #[test]
    fn token_exchange_request_formats_json_body_and_empty_fallback() {
        let spec = sample_profiled_token_door();

        // 1. String exchange_body (canonical JSON)
        let std_prof = resolve_token_profile(&spec, "acme_dev").unwrap();
        let req_str = build_token_exchange_request(&spec, "jwt-abc", std_prof.exchange_body).unwrap();
        let expected_std_body = r#"{"permissions":{"actions":"read","contents":"write"}}"#;
        assert!(req_str.starts_with("POST /app/installations/99/access_tokens HTTP/1.1\r\n"));
        assert!(req_str.contains("Content-Type: application/json\r\n"));
        assert!(req_str.contains(&format!("Content-Length: {}\r\n", expected_std_body.len())));
        assert!(req_str.ends_with(&format!("\r\n\r\n{expected_std_body}")));

        // 2. Structured Value::Object exchange_body
        let ci_prof = resolve_token_profile(&spec, "ci_keeper").unwrap();
        let req_obj = build_token_exchange_request(&spec, "jwt-xyz", ci_prof.exchange_body).unwrap();
        let (_, body_part) = req_obj.split_once("\r\n\r\n").unwrap();
        assert!(req_obj.contains(&format!("Content-Length: {}\r\n", body_part.len())));
        let parsed: Value = serde_json::from_str(body_part).unwrap();
        assert_eq!(parsed["permissions"]["actions"], "write");
        assert_eq!(parsed["repositories"], json!(["repo-a"]));

        // 3. Absent exchange_body preserves legacy empty-object POST behavior
        let req_empty = build_token_exchange_request(&spec, "jwt-0", None).unwrap();
        assert!(req_empty.contains("Content-Type: application/json\r\n"));
        assert!(req_empty.contains("Content-Length: 2\r\n"));
        assert!(req_empty.ends_with("\r\n\r\n{}"));

        // 4. Invalid JSON string fails closed
        let bad = Value::String("{not-valid-json".to_string());
        assert!(build_token_exchange_request(&spec, "jwt-bad", Some(&bad)).is_err());
    }

    #[tokio::test]
    async fn token_door_cache_isolates_profiles_and_denies_unauthorized_with_403() {
        let spec = sample_profiled_token_door();
        let rt = TokenDoorRuntime {
            spec,
            bindings: Vec::new(),
            cache: Arc::new(Mutex::new(HashMap::new())),
        };

        let mint_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // First call for regular position mints a "standard" token
        let c1 = Arc::clone(&mint_calls);
        let (tok_dev, prof_dev, _, minted1) = get_or_mint_token_with(&rt, "acme_dev", move |_, body| {
            c1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                let s = format_exchange_body(body.as_ref())?.unwrap_or_default();
                assert!(s.contains(r#""actions":"read""#), "unexpected body: {s}");
                Ok("tok-standard-1".to_string())
            }
        })
        .await
        .unwrap();
        assert_eq!(tok_dev, "tok-standard-1");
        assert_eq!(prof_dev, "standard");
        assert!(minted1);
        assert_eq!(mint_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Another position on the same "standard" profile hits the cache without re-minting
        let c2 = Arc::clone(&mint_calls);
        let (tok_dev2, prof_dev2, _, minted2) =
            get_or_mint_token_with(&rt, "acme_qa", move |_, _| {
                c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move { Ok("should-not-mint".to_string()) }
            })
            .await
            .unwrap();
        assert_eq!(tok_dev2, "tok-standard-1");
        assert_eq!(prof_dev2, "standard");
        assert!(!minted2);
        assert_eq!(mint_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // High-privilege position "ci_keeper" MUST NOT reuse "standard" cache; mints separately
        let c3 = Arc::clone(&mint_calls);
        let (tok_ci, prof_ci, _, minted3) =
            get_or_mint_token_with(&rt, "ci_keeper", move |_, body| {
                c3.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    let s = format_exchange_body(body.as_ref())?.unwrap_or_default();
                    assert!(s.contains(r#""actions":"write""#), "unexpected body: {s}");
                    Ok("tok-actions-write-1".to_string())
                }
            })
            .await
            .unwrap();
        assert_eq!(tok_ci, "tok-actions-write-1");
        assert_eq!(prof_ci, "actions-write");
        assert!(minted3);
        assert_eq!(mint_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Low-privilege position MUST NEVER receive the cached high-privilege token
        let (tok_dev_again, prof_dev_again, _, minted4) =
            get_or_mint_token_with(&rt, "acme_dev", |_, _| async move {
                Ok("should-not-mint".to_string())
            })
            .await
            .unwrap();
        assert_eq!(tok_dev_again, "tok-standard-1");
        assert_eq!(prof_dev_again, "standard");
        assert!(!minted4);

        // Restricted door without matching profile returns 403
        let mut restricted_spec = sample_profiled_token_door();
        restricted_spec.default_profile = None;
        restricted_spec.profiles.remove("standard");
        let rt_restricted = TokenDoorRuntime {
            spec: restricted_spec,
            bindings: Vec::new(),
            cache: Arc::new(Mutex::new(HashMap::new())),
        };
        let err = get_or_mint_token_with(&rt_restricted, "acme_dev", |_, _| async move {
            Ok("never".to_string())
        })
        .await
        .unwrap_err();
        assert_eq!(err.0, 403);
    }

    #[test]
    fn mcp_upstream_head_injects_trusted_identity_only_for_loopback_ip_literals_and_rejects_controls() {
        let id = McpTrustedIdentity {
            position: "acme_worker",
            profile: "worker-ops",
        };
        for url in [
            "http://127.0.0.1:18373/mcp",
            "http://[::1]:18371/mcp",
        ] {
            let parsed = parse_http_url(url).unwrap();
            let (head, vetted_ip) = build_upstream_http_head(
                "POST",
                &parsed,
                Some("upstream-secret"),
                Some("application/json"),
                Some("application/json"),
                Some("sess-1"),
                Some(id),
                2,
            )
            .unwrap();
            assert!(vetted_ip.is_some_and(|ip| ip.is_loopback()));
            let pos_lines: Vec<&str> = head
                .lines()
                .filter(|l| l.to_ascii_lowercase().starts_with("x-of-position:"))
                .collect();
            let prof_lines: Vec<&str> = head
                .lines()
                .filter(|l| l.to_ascii_lowercase().starts_with("x-of-profile:"))
                .collect();
            assert_eq!(pos_lines, vec!["X-OF-Position: acme_worker"]);
            assert_eq!(prof_lines, vec!["X-OF-Profile: worker-ops"]);
        }

        // Hostname "localhost" (DNS/hosts-dependent) and external hosts MUST NOT receive X-OF-* headers
        for non_literal_url in [
            "http://localhost:18371/mcp",
            "https://mcp.example.com/v1",
        ] {
            let ext = parse_http_url(non_literal_url).unwrap();
            let (ext_head, vetted_ip) = build_upstream_http_head(
                "POST",
                &ext,
                Some("upstream-secret"),
                Some("application/json"),
                None,
                None,
                Some(id),
                2,
            )
            .unwrap();
            assert!(vetted_ip.is_none());
            assert!(!ext_head.to_ascii_lowercase().contains("x-of-position"));
            assert!(!ext_head.to_ascii_lowercase().contains("x-of-profile"));
        }

        // CRLF, C0 controls (0x00..0x1f), DEL (0x7f), and comma in single-valued identity MUST fail closed
        let local = parse_http_url("http://127.0.0.1:18373/mcp").unwrap();
        for bad_sid in [
            "sid\r\nX-OF-Position: acme_admin",
            "sid\x0bval",
            "sid\x1bval",
            "sid\x7fval",
            "sid\tval",
        ] {
            assert!(
                build_upstream_http_head(
                    "POST",
                    &local,
                    Some("tok"),
                    Some("application/json"),
                    None,
                    Some(bad_sid),
                    Some(id),
                    2,
                )
                .is_err(),
                "expected error for control byte in {bad_sid:?}"
            );
        }
        for bad_pos in ["acme_worker, acme_admin", "acme\x7fworker", "acme\x01worker"] {
            let bad_id = McpTrustedIdentity {
                position: bad_pos,
                profile: "worker-ops",
            };
            assert!(build_upstream_http_head(
                "POST",
                &local,
                Some("tok"),
                Some("application/json"),
                None,
                None,
                Some(bad_id),
                2,
            )
            .is_err());
        }
    }

    #[tokio::test]
    async fn handle_mcp_door_bound_strips_spoofed_identity_and_injects_bound_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let upstream_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let raw = String::from_utf8_lossy(&buf).to_string();
            let _ = tx.send(raw);
            let resp_body = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let tmp_dir = std::env::temp_dir().join(format!(
            "of-mcp-id-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let stores = Arc::new(StoreDir::new(&tmp_dir).unwrap());
        let bound = BoundMcpIdentity {
            identity: "acme_worker".into(),
            profile: "worker-ops".into(),
            allow_tools: vec!["lease_status".into()],
            deny_tools: vec![],
        };
        let state = Arc::new(McpDoorState {
            name: "runner_lease".into(),
            org: "test-org".into(),
            stores,
            upstream_url: format!("http://{}/mcp", addr),
            oauth_path: None,
            oauth: Mutex::new(None),
            static_bearer: Some("real-upstream-secret".into()),
            bindings: Live::new(vec![]),
        });

        // Client attempts to spoof BOTH single and duplicate X-OF-Position / X-OF-Profile headers
        let mut req_headers = axum::http::HeaderMap::new();
        req_headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        req_headers.append(
            axum::http::header::HeaderName::from_static("x-of-position"),
            axum::http::HeaderValue::from_static("acme_admin"),
        );
        req_headers.append(
            axum::http::header::HeaderName::from_static("x-of-position"),
            axum::http::HeaderValue::from_static("acme_auditor"),
        );
        req_headers.insert(
            axum::http::header::HeaderName::from_static("x-of-profile"),
            axum::http::HeaderValue::from_static("worker-admin"),
        );

        let body = axum::body::Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        let resp = handle_mcp_door_bound(state, &bound, axum::http::Method::POST, req_headers, body).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);

        let captured = rx.await.unwrap();
        upstream_task.await.unwrap();
        let _ = fs::remove_dir_all(&tmp_dir);

        let head_only = captured.split("\r\n\r\n").next().unwrap_or("");
        let pos_lines: Vec<&str> = head_only
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("x-of-position:"))
            .collect();
        let prof_lines: Vec<&str> = head_only
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("x-of-profile:"))
            .collect();
        assert_eq!(pos_lines, vec!["X-OF-Position: acme_worker"]);
        assert_eq!(prof_lines, vec!["X-OF-Profile: worker-ops"]);
        assert!(!head_only.contains("acme_admin"));
        assert!(!head_only.contains("acme_auditor"));
        assert!(!head_only.contains("worker-admin"));
        assert!(head_only.contains("Authorization: Bearer real-upstream-secret"));
    }

    /// An organization whose one locked package hands out the door manifest written in its lock.
    struct ReloadBed {
        dir: PathBuf,
    }

    impl ReloadBed {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("of-rl-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let bed = ReloadBed { dir };
            fs::create_dir_all(bed.plan_file().parent().unwrap()).unwrap();
            fs::write(
                bed.plan_file(),
                "return { doors = function(ctx) return ctx.configs[\"config/doors.lua\"].values end }\n",
            )
            .unwrap();
            bed
        }

        fn project(&self) -> PathBuf {
            self.dir.join("org")
        }

        fn plan_file(&self) -> PathBuf {
            self.project().join(".bench/packages/acme-doors/lib/plan.lua")
        }

        fn path(&self, rel: &str) -> String {
            self.dir.join(rel).display().to_string()
        }

        fn write_manifest(&self, manifest: &Value) {
            let lock = json!({
                "lockfile": 1,
                "packages": { "acme-doors": {
                    "commands": { "doors": { "target": "lib.plan:doors" } },
                    "files": { "lib/plan.lua": of_lua_core::file_digest(&self.plan_file()).unwrap() },
                    "configs": { "config/doors.lua": { "values": manifest } },
                }},
            });
            fs::write(self.project().join("Benchfile.lock"), lock.to_string()).unwrap();
        }

        async fn start(&self, manifest: &Value) -> (Vec<String>, Arc<DeclaredDoors>) {
            self.write_manifest(manifest);
            let state = self.dir.join("state");
            let stores = Arc::new(StoreDir::new(&state).unwrap());
            let lock = read_lock(&self.project()).unwrap();
            start_declared_doors(&self.project(), "acme", &state, &lock, stores).await
        }

        fn token(&self, door: &str, identity: &str) -> String {
            fs::read_to_string(self.dir.join(door).join(format!("{identity}.token")))
                .unwrap()
                .trim()
                .to_string()
        }
    }

    impl Drop for ReloadBed {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    async fn soon<F: std::future::Future>(step: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(20), step).await.expect("timed out")
    }

    /// Read until `end` was seen or the peer closed.
    async fn read_until<S: AsyncRead + Unpin>(stream: &mut S, end: &str) -> String {
        let mut got = Vec::new();
        while !got.ends_with(end.as_bytes()) {
            match stream.read_u8().await {
                Ok(b) => got.push(b),
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&got).to_string()
    }

    async fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port()
    }

    /// A TLS upstream that accepts every upgrade and then echoes. Returns its port; its certificate
    /// is written to `up.crt`.
    async fn start_echo_upstream(bed: &ReloadBed) -> u16 {
        let _ = rustls::crypto::ring::default_provider().install_default();
        fs::write(
            bed.path("tls.cnf"),
            "[req]\ndistinguished_name=dn\nprompt=no\nx509_extensions=v3\n[dn]\nCN=upstream.example.test\n\
             [v3]\nbasicConstraints=critical,CA:FALSE\nsubjectAltName=IP:127.0.0.1\n",
        )
        .unwrap();
        let made = Command::new("openssl")
            .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2"])
            .args(["-config", &bed.path("tls.cnf"), "-keyout", &bed.path("up.key"), "-out", &bed.path("up.crt")])
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let certs: Vec<_> = rustls_pemfile::certs(&mut Cursor::new(fs::read(bed.path("up.crt")).unwrap()))
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        let key = rustls_pemfile::private_key(&mut Cursor::new(fs::read(bed.path("up.key")).unwrap()))
            .unwrap()
            .unwrap();
        let cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                    read_until(&mut tls, "\r\n\r\n").await;
                    let head = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n";
                    if tls.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let mut buf = [0u8; 256];
                    while let Ok(n) = tls.read(&mut buf).await {
                        if n == 0 || tls.write_all(&buf[..n]).await.is_err() || tls.flush().await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    fn proxy_manifest(bed: &ReloadBed, upstream_port: u16, identities: &[&str]) -> Value {
        json!({ "http_proxies": [{
            "name": "api",
            "bind": format!("unix:{}", bed.path("api.sock")),
            "upstream_host": "127.0.0.1",
            "upstream_port": upstream_port,
            "emit_client_configs_dir": bed.path("api"),
            "profiles": [{
                "name": "ro",
                "ca_pem_path": bed.path("up.crt"),
                "bearer_token_path": bed.path("up.cred"),
                "identities": identities,
            }],
        }]})
    }

    /// Open a connection through the proxy; returns it with the status line it was answered.
    async fn open_proxy(bed: &ReloadBed, token: &str) -> (tokio::net::UnixStream, String) {
        let mut conn = tokio::net::UnixStream::connect(bed.path("api.sock")).await.unwrap();
        let req = format!("GET /d/{token}/echo HTTP/1.1\r\nHost: door\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n");
        conn.write_all(req.as_bytes()).await.unwrap();
        let head = soon(read_until(&mut conn, "\r\n\r\n")).await;
        (conn, head.lines().next().unwrap_or("").to_string())
    }

    async fn assert_echoes(conn: &mut tokio::net::UnixStream, line: &str) {
        conn.write_all(line.as_bytes()).await.unwrap();
        assert_eq!(soon(read_until(conn, "\n")).await, line);
    }

    #[tokio::test]
    async fn reload_changes_who_may_use_a_proxy_and_keeps_open_connections() {
        let bed = ReloadBed::new("proxy");
        let port = start_echo_upstream(&bed).await;
        fs::write(bed.path("up.cred"), "upstream-secret\n").unwrap();
        let (names, doors) = bed.start(&proxy_manifest(&bed, port, &["acme_writer"])).await;
        assert_eq!(names, vec!["http:api"]);

        let writer = bed.token("api", "acme_writer");
        let (mut open, status) = open_proxy(&bed, &writer).await;
        assert!(status.contains(" 101 "), "{status}");
        assert_echoes(&mut open, "before\n").await;

        // Added: gets in; the open connection and the token of the other one stay
        bed.write_manifest(&proxy_manifest(&bed, port, &["acme_writer", "acme_reader"]));
        doors.reload_from_disk().unwrap();
        let reader = bed.token("api", "acme_reader");
        assert!(open_proxy(&bed, &reader).await.1.contains(" 101 "));
        assert_eq!(bed.token("api", "acme_writer"), writer);
        assert!(open_proxy(&bed, &writer).await.1.contains(" 101 "));
        assert_echoes(&mut open, "after adding\n").await;

        // Removed: refused, also on a connection that was opened before and sends its request after
        let mut early = tokio::net::UnixStream::connect(bed.path("api.sock")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        bed.write_manifest(&proxy_manifest(&bed, port, &["acme_reader"]));
        doors.reload_from_disk().unwrap();
        assert!(open_proxy(&bed, &writer).await.1.contains(" 401 "));
        early
            .write_all(format!("GET /d/{writer}/echo HTTP/1.1\r\nHost: door\r\n\r\n").as_bytes())
            .await
            .unwrap();
        assert!(soon(read_until(&mut early, "\r\n\r\n")).await.contains(" 401 "));
        assert!(open_proxy(&bed, &reader).await.1.contains(" 101 "));
        assert_echoes(&mut open, "after removing\n").await;
    }

    #[tokio::test]
    async fn reload_leaves_a_proxy_alone_when_more_than_its_lists_changed() {
        let bed = ReloadBed::new("proxy-fixed");
        let port = start_echo_upstream(&bed).await;
        fs::write(bed.path("up.cred"), "upstream-secret\n").unwrap();
        let (_, doors) = bed.start(&proxy_manifest(&bed, port, &["acme_writer"])).await;
        let writer = bed.token("api", "acme_writer");

        let wanted = proxy_manifest(&bed, port, &["acme_reader"]);
        for (field, value) in [
            ("bind", json!(format!("unix:{}", bed.path("other.sock")))),
            ("upstream_port", json!(1)),
            ("allowed_methods", json!(["POST"])),
        ] {
            let mut changed = wanted.clone();
            changed["http_proxies"][0][field] = value;
            bed.write_manifest(&changed);
            doors.reload_from_disk().unwrap();
            assert!(open_proxy(&bed, &writer).await.1.contains(" 101 "), "{field}");
            assert!(!Path::new(&bed.path("api/acme_reader.token")).exists(), "{field}");
        }
        assert!(!Path::new(&bed.path("other.sock")).exists());

        // The CA file has the same path but another content
        let ca = fs::read_to_string(bed.path("up.crt")).unwrap();
        fs::write(bed.path("up.crt"), format!("{ca}{ca}")).unwrap();
        bed.write_manifest(&wanted);
        doors.reload_from_disk().unwrap();
        assert!(open_proxy(&bed, &writer).await.1.contains(" 101 "));
        fs::write(bed.path("up.crt"), ca).unwrap();

        // A new door is not opened and one that is gone is not closed
        let mut renamed = wanted.clone();
        renamed["http_proxies"][0]["name"] = json!("api2");
        renamed["http_proxies"][0]["bind"] = json!(format!("unix:{}", bed.path("other.sock")));
        bed.write_manifest(&renamed);
        doors.reload_from_disk().unwrap();
        assert!(!Path::new(&bed.path("other.sock")).exists());
        assert!(open_proxy(&bed, &writer).await.1.contains(" 101 "));

        // Only the lists differ again
        bed.write_manifest(&wanted);
        doors.reload_from_disk().unwrap();
        assert!(open_proxy(&bed, &writer).await.1.contains(" 401 "));
        assert!(open_proxy(&bed, &bed.token("api", "acme_reader")).await.1.contains(" 101 "));
    }

    #[tokio::test]
    async fn reload_keeps_the_identities_of_a_profile_whose_credential_fails() {
        let bed = ReloadBed::new("proxy-cred");
        let port = start_echo_upstream(&bed).await;
        fs::write(bed.path("up.cred"), "upstream-secret\n").unwrap();
        let (_, doors) = bed
            .start(&proxy_manifest(&bed, port, &["acme_writer", "acme_auditor"]))
            .await;
        let writer = bed.token("api", "acme_writer");
        let auditor = bed.token("api", "acme_auditor");

        fs::remove_file(bed.path("up.cred")).unwrap();
        bed.write_manifest(&proxy_manifest(&bed, port, &["acme_writer", "acme_reader"]));
        doors.reload_from_disk().unwrap();
        assert!(open_proxy(&bed, &writer).await.1.contains(" 101 "));
        assert!(open_proxy(&bed, &auditor).await.1.contains(" 401 "));
        assert!(!Path::new(&bed.path("api/acme_reader.token")).exists());

        fs::write(bed.path("up.cred"), "upstream-secret\n").unwrap();
        doors.reload_from_disk().unwrap();
        assert!(open_proxy(&bed, &writer).await.1.contains(" 101 "));
        assert!(open_proxy(&bed, &bed.token("api", "acme_reader")).await.1.contains(" 101 "));
    }

    /// An event-stream upstream: one event at once, the second when `go` turns true.
    async fn start_event_upstream(go: tokio::sync::watch::Receiver<bool>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut go = go.clone();
                tokio::spawn(async move {
                    read_until(&mut tcp, "\r\n\r\n").await;
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                    let _ = tcp.write_all(format!("{head}data: first\n\n").as_bytes()).await;
                    let _ = go.wait_for(|on| *on).await;
                    let _ = tcp.write_all(b"data: second\n\n").await;
                });
            }
        });
        port
    }

    async fn open_mcp(port: u16, path: &str) -> (TcpStream, String) {
        let mut conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        conn.write_all(format!("GET {path} HTTP/1.1\r\nHost: door\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let head = soon(read_until(&mut conn, "\r\n\r\n")).await;
        (conn, head.lines().next().unwrap_or("").to_string())
    }

    #[tokio::test]
    async fn reload_changes_who_may_use_an_mcp_door_and_keeps_open_streams() {
        let bed = ReloadBed::new("mcp");
        let (go, go_rx) = tokio::sync::watch::channel(false);
        let upstream = start_event_upstream(go_rx).await;
        let port = free_port().await;
        let manifest = |bind_port: u16, identities: &[&str]| {
            json!({ "mcp_doors": [{
                "name": "notes",
                "bind": format!("127.0.0.1:{bind_port}"),
                "upstream_url": format!("http://127.0.0.1:{upstream}/mcp"),
                "emit_tokens_dir": bed.path("notes"),
                "default_compat_path": "/mcp",
                "profiles": [{ "name": "ro", "identities": identities }],
            }]})
        };
        let (names, doors) = bed.start(&manifest(port, &["acme_writer"])).await;
        assert_eq!(names, vec!["mcp:notes"]);
        let writer = bed.token("notes", "acme_writer");
        let (mut open, status) = open_mcp(port, &format!("/d/{writer}")).await;
        assert!(status.contains(" 200 "), "{status}");
        assert!(soon(read_until(&mut open, "data: first\n\n")).await.ends_with("data: first\n\n"));
        assert!(open_mcp(port, "/mcp").await.1.contains(" 401 "));

        // Another bind address: the door stays as it is
        bed.write_manifest(&manifest(free_port().await, &["acme_reader"]));
        doors.reload_from_disk().unwrap();
        assert!(open_mcp(port, &format!("/d/{writer}")).await.1.contains(" 200 "));
        assert!(!Path::new(&bed.path("notes/acme_reader.token")).exists());

        bed.write_manifest(&manifest(port, &["acme_writer", "acme_reader", "default"]));
        doors.reload_from_disk().unwrap();
        let reader = bed.token("notes", "acme_reader");
        assert!(open_mcp(port, &format!("/d/{reader}")).await.1.contains(" 200 "));
        assert!(open_mcp(port, "/mcp").await.1.contains(" 200 "));
        assert_eq!(bed.token("notes", "acme_writer"), writer);
        let url = fs::read_to_string(bed.path("notes/acme_reader.url")).unwrap();
        assert_eq!(url.trim(), format!("http://127.0.0.1:{port}/d/{reader}"));

        bed.write_manifest(&manifest(port, &["acme_reader"]));
        doors.reload_from_disk().unwrap();
        assert!(open_mcp(port, &format!("/d/{writer}")).await.1.contains(" 401 "));
        assert!(open_mcp(port, "/mcp").await.1.contains(" 401 "));

        // The stream opened before all of this still delivers
        go.send(true).unwrap();
        assert!(soon(read_until(&mut open, "data: second\n\n")).await.ends_with("data: second\n\n"));
    }

    fn socket_manifest(bed: &ReloadBed, identities: &[&str]) -> Value {
        let mut token_door = json!({
            "name": "vcs",
            "kind": "jwt_exchange_rs256",
            "issuer": "1001",
            "pem_path": "/dev/null",
            "exchange_host": "api.vcs.example.test",
            "exchange_path": "/tokens",
            "emit_tokens_dir": bed.path("vcs"),
        });
        let mut exec_profile = json!({
            "name": "hosts-ro",
            "identity_file": bed.path("exec.id"),
            "known_hosts_file": bed.path("known_hosts"),
            "default_user": "hosts-ro",
            "hosts": { "node-a": "192.0.2.10" },
        });
        if !identities.is_empty() {
            token_door["identities"] = json!(identities);
            exec_profile["identities"] = json!(identities);
        }
        json!({
            "socket": bed.path("doors.sock"),
            "token_doors": [token_door],
            "exec_doors": [{ "name": "hosts", "emit_tokens_dir": bed.path("hosts"), "profiles": [exec_profile] }],
        })
    }

    async fn ask_socket(bed: &ReloadBed, req: Value) -> Value {
        let mut conn = tokio::net::UnixStream::connect(bed.path("doors.sock")).await.unwrap();
        conn.write_all(format!("{req}\n").as_bytes()).await.unwrap();
        serde_json::from_str(&soon(read_until(&mut conn, "\n")).await).unwrap()
    }

    async fn token_answer(bed: &ReloadBed, door_token: &str) -> Value {
        ask_socket(bed, json!({ "action": "token", "door": "vcs", "door_token": door_token })).await
    }

    /// Asks for a host that is not on the list, so a caller the door knows is told that and no more.
    async fn exec_answer(bed: &ReloadBed, door_token: &str) -> String {
        let req = json!({ "action": "exec", "door": "hosts", "door_token": door_token, "target": "node-z", "command": "true" });
        ask_socket(bed, req).await["error"].as_str().unwrap_or("").to_string()
    }

    /// Put an upstream token into the token door's cache, so that no test asks an issuer.
    async fn seed_token_cache(doors: &DeclaredDoors) {
        let rt = {
            let running = doors.running.lock().unwrap();
            let open = running.socket.as_ref().unwrap().doors.now();
            Arc::clone(&open.tokens["vcs"])
        };
        rt.cache.lock().await.insert(
            ("vcs".to_string(), "default".to_string()),
            CachedToken {
                token: "short-lived".to_string(),
                expires_at: Instant::now() + Duration::from_secs(3000),
            },
        );
    }

    #[tokio::test]
    async fn reload_changes_who_may_use_token_and_exec_doors() {
        const KNOWN: &str = "target host not in profile allowlist";
        let bed = ReloadBed::new("socket");
        fs::write(bed.path("exec.id"), "placeholder\n").unwrap();
        let (names, doors) = bed.start(&socket_manifest(&bed, &["acme_writer"])).await;
        assert_eq!(names, vec!["token:vcs", "exec:hosts"]);
        seed_token_cache(&doors).await;
        let (vcs_writer, hosts_writer) = (bed.token("vcs", "acme_writer"), bed.token("hosts", "acme_writer"));
        assert_eq!(token_answer(&bed, &vcs_writer).await["token"], "short-lived");
        assert_eq!(exec_answer(&bed, &hosts_writer).await, KNOWN);

        bed.write_manifest(&socket_manifest(&bed, &["acme_writer", "acme_reader"]));
        doors.reload_from_disk().unwrap();
        let (vcs_reader, hosts_reader) = (bed.token("vcs", "acme_reader"), bed.token("hosts", "acme_reader"));
        let answer = token_answer(&bed, &vcs_reader).await;
        assert_eq!((&answer["actor"], &answer["token"]), (&json!("acme_reader"), &json!("short-lived")));
        assert_eq!(exec_answer(&bed, &hosts_reader).await, KNOWN);
        assert_eq!(bed.token("vcs", "acme_writer"), vcs_writer);
        assert_eq!(bed.token("hosts", "acme_writer"), hosts_writer);

        bed.write_manifest(&socket_manifest(&bed, &["acme_reader"]));
        doors.reload_from_disk().unwrap();
        assert_eq!(token_answer(&bed, &vcs_writer).await["status"], 401);
        assert_eq!(exec_answer(&bed, &hosts_writer).await, "invalid exec door token");
        assert_eq!(token_answer(&bed, &vcs_reader).await["ok"], true);

        // Another host list is more than who may use the door
        let mut changed = socket_manifest(&bed, &["acme_writer"]);
        changed["exec_doors"][0]["profiles"][0]["hosts"]["node-z"] = json!("192.0.2.11");
        changed["token_doors"][0]["exchange_path"] = json!("/other");
        bed.write_manifest(&changed);
        doors.reload_from_disk().unwrap();
        assert_eq!(token_answer(&bed, &vcs_writer).await["status"], 401);
        assert_eq!(exec_answer(&bed, &hosts_reader).await, KNOWN);
    }

    #[tokio::test]
    async fn reload_with_empty_lists_lets_nobody_in() {
        let bed = ReloadBed::new("empty");
        fs::write(bed.path("exec.id"), "placeholder\n").unwrap();
        let (_, doors) = bed.start(&socket_manifest(&bed, &["acme_writer"])).await;
        seed_token_cache(&doors).await;
        let (vcs, hosts) = (bed.token("vcs", "acme_writer"), bed.token("hosts", "acme_writer"));

        bed.write_manifest(&socket_manifest(&bed, &[]));
        for _ in 0..2 {
            doors.reload_from_disk().unwrap();
            assert_eq!(token_answer(&bed, &vcs).await["status"], 401);
            assert_eq!(exec_answer(&bed, &hosts).await, "unknown exec door \"hosts\"");
            assert!(!Path::new(&bed.path("vcs/default.token")).exists());
        }

        // Nor does a list that is taken out altogether open a running door
        let mut no_list = socket_manifest(&bed, &[]);
        no_list["token_doors"][0].as_object_mut().unwrap().remove("identities");
        bed.write_manifest(&no_list);
        doors.reload_from_disk().unwrap();
        assert_eq!(token_answer(&bed, &vcs).await["status"], 401);
        assert!(!Path::new(&bed.path("vcs/default.token")).exists());

        bed.write_manifest(&socket_manifest(&bed, &["acme_writer"]));
        doors.reload_from_disk().unwrap();
        // Who comes back gets a new token; the old one stays refused
        assert_eq!(token_answer(&bed, &vcs).await["status"], 401);
        assert_eq!(exec_answer(&bed, &hosts).await, "invalid exec door token");
        assert_eq!(token_answer(&bed, &bed.token("vcs", "acme_writer")).await["ok"], true);
        let known = exec_answer(&bed, &bed.token("hosts", "acme_writer")).await;
        assert_eq!(known, "target host not in profile allowlist");
    }

    #[test]
    fn an_empty_list_lets_nobody_in_and_a_missing_one_everybody() {
        let served = |fields: Value| -> Vec<String> {
            let mut door = json!({
                "name": "vcs", "kind": "app", "issuer": "1", "pem_path": "/unused.pem",
                "exchange_host": "127.0.0.1", "exchange_path": "/",
            });
            for (key, value) in fields.as_object().unwrap() {
                door[key] = value.clone();
            }
            let spec: TokenDoorSpec = serde_json::from_value(door).unwrap();
            let ids = token_door_identities(&spec);
            assert_eq!(ids.is_empty(), resolve_token_profile(&spec, "default").is_none());
            assert_eq!(ids.is_empty(), resolve_token_profile(&spec, "acme_writer").is_none());
            ids
        };
        let nobody: Vec<String> = Vec::new();

        assert_eq!(served(json!({})), ["default"]);
        assert_eq!(served(json!({ "identities": [] })), nobody);
        assert_eq!(served(json!({ "profiles": { "read": { "default": true } } })), ["default"]);
        assert_eq!(served(json!({ "profiles": { "read": { "default": true, "positions": [] } } })), nobody);
        assert_eq!(served(json!({ "default_profile": "read", "profiles": { "read": {} } })), ["default"]);
        assert_eq!(served(json!({ "default_profile": "read", "profiles": { "read": { "positions": [] } } })), nobody);
    }

    #[test]
    fn a_reload_reports_an_identity_that_got_another_profile() {
        let door = |list: Value| -> TokenDoorRuntime {
            let spec: TokenDoorSpec = serde_json::from_value(json!({
                "name": "vcs", "kind": "app", "issuer": "1", "pem_path": "/unused.pem",
                "exchange_host": "127.0.0.1", "exchange_path": "/", "profiles": list,
            }))
            .unwrap();
            bind_token_door(&spec, None).unwrap()
        };
        let before = door(json!({ "read": { "positions": ["a", "b", "c"] }, "write": { "positions": ["d"] } }));
        let after = door(json!({ "read": { "positions": ["a", "e"] }, "write": { "positions": ["d", "b"] } }));
        assert_eq!(
            ListChange::between(&before.placement(), &after.placement()),
            ListChange { now: 4, added: 1, removed: 1, moved: 1 }
        );
    }

    /// An MCP door per entry: its name, its folder and who may use it.
    async fn folders_manifest(doors: &[(&str, String, &[&str])]) -> Value {
        let mut declared = Vec::new();
        for (name, folder, identities) in doors {
            declared.push(json!({
                "name": name,
                "bind": format!("127.0.0.1:{}", free_port().await),
                "upstream_url": "http://127.0.0.1:9/mcp",
                "emit_tokens_dir": folder,
                "profiles": [{ "name": "ro", "identities": identities }],
            }));
        }
        json!({ "mcp_doors": declared })
    }

    fn files_in(bed: &ReloadBed, folder: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(bed.path(folder))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_reload_removes_the_login_files_of_whoever_lost_access() {
        let bed = ReloadBed::new("files");
        let mut manifest = folders_manifest(&[("notes", bed.path("notes"), &["acme_reader", "acme_writer"])]).await;
        let (_, doors) = bed.start(&manifest).await;
        let reader = bed.token("notes", "acme_reader");
        // Not written by a door: another kind, no door token inside, a link
        fs::write(bed.path("notes/acme_writer.txt"), "note").unwrap();
        fs::write(bed.path("notes/other.token"), "from somebody else\n").unwrap();
        fs::write(bed.path("notes/other.url"), "http://127.0.0.1:1/d/short\n").unwrap();
        std::os::unix::fs::symlink(bed.path("notes/acme_reader.token"), bed.path("notes/link.token")).unwrap();
        let kept = ["acme_reader.token", "acme_reader.url", "acme_writer.txt", "link.token", "other.token", "other.url"];

        manifest["mcp_doors"][0]["profiles"][0]["identities"] = json!(["acme_reader"]);
        bed.write_manifest(&manifest);
        doors.reload_from_disk().unwrap();
        assert_eq!(files_in(&bed, "notes"), kept);
        assert_eq!(bed.token("notes", "acme_reader"), reader);

        // A door that needs a restart still serves whom it served, so their files stay
        manifest["mcp_doors"][0]["upstream_url"] = json!("http://127.0.0.1:9/other");
        manifest["mcp_doors"][0]["profiles"][0]["identities"] = json!([]);
        bed.write_manifest(&manifest);
        doors.reload_from_disk().unwrap();
        assert_eq!(files_in(&bed, "notes"), kept);
    }

    #[tokio::test]
    async fn a_start_removes_old_login_files_unless_the_grants_cannot_be_read() {
        let bed = ReloadBed::new("start-files");
        let token = "ab".repeat(32);
        let old = || {
            fs::create_dir_all(bed.path("notes")).unwrap();
            write_stable_token(Path::new(&bed.path("notes/gone.token")), &token).unwrap();
            fs::write(bed.path("notes/gone.url"), format!("http://127.0.0.1:1/d/{token}\n")).unwrap();
            write_zero_secret_client_config(Path::new(&bed.path("notes/gone.kubeconfig")), "127.0.0.1:1", "api", "gone", &token)
                .unwrap();
        };
        let reader = ["acme_reader.token", "acme_reader.url"];

        old();
        bed.start(&folders_manifest(&[("notes", bed.path("notes"), &["acme_reader"])]).await).await;
        assert_eq!(files_in(&bed, "notes"), reader);

        old();
        fs::create_dir_all(bed.project().join("registry")).unwrap();
        fs::write(bed.project().join("registry/grants.yaml"), "grants: [").unwrap();
        bed.start(&folders_manifest(&[("notes", bed.path("notes"), &["acme_reader"])]).await).await;
        assert_eq!(files_in(&bed, "notes"), [&reader[..], &["gone.kubeconfig", "gone.token", "gone.url"]].concat());
    }

    #[tokio::test]
    async fn doors_that_share_a_folder_leave_each_others_login_files() {
        let bed = ReloadBed::new("shared-files");
        let spelled_differently = format!("{}/./", bed.path("both"));
        let both = [("notes", bed.path("both"), &["acme_reader"][..]), ("mail", spelled_differently, &["acme_writer"][..])];
        let (_, doors) = bed.start(&folders_manifest(&both).await).await;
        doors.reload_from_disk().unwrap();
        assert_eq!(files_in(&bed, "both"), ["acme_reader.token", "acme_reader.url", "acme_writer.token", "acme_writer.url"]);
    }

    #[test]
    fn a_profile_that_did_not_load_keeps_its_login_files() {
        let bed = ReloadBed::new("unloaded-files");
        fs::create_dir_all(bed.path("api")).unwrap();
        for id in ["acme_reader", "default", "gone"] {
            write_stable_token(Path::new(&bed.path(&format!("api/{id}.token"))), &"cd".repeat(32)).unwrap();
        }
        let mut manifest = proxy_manifest(&bed, 9, &["acme_reader"]);
        manifest["http_proxies"][0]["profiles"][0]["default"] = json!(true);
        LoginFolders::declared_by(&serde_json::from_value(manifest).unwrap()).remove_old_files();
        assert_eq!(files_in(&bed, "api"), ["acme_reader.token", "default.token"]);
    }

    #[tokio::test]
    async fn reload_from_a_broken_lock_changes_nothing() {
        let bed = ReloadBed::new("broken");
        fs::write(bed.path("exec.id"), "placeholder\n").unwrap();
        let (_, doors) = bed.start(&socket_manifest(&bed, &["acme_writer"])).await;
        seed_token_cache(&doors).await;
        let writer = bed.token("vcs", "acme_writer");
        let lock_file = bed.project().join("Benchfile.lock");

        // Not JSON, no lock at all, a manifest of the wrong shape, no doors command
        fs::write(&lock_file, "{ \"lockfile\": 1, ").unwrap();
        assert!(doors.reload_from_disk().is_err());
        fs::remove_file(&lock_file).unwrap();
        assert!(doors.reload_from_disk().is_err());
        bed.write_manifest(&json!({ "token_doors": "none" }));
        assert!(doors.reload_from_disk().is_err());
        fs::write(&lock_file, "{ \"lockfile\": 1, \"packages\": {} }").unwrap();
        assert!(doors.reload_from_disk().is_err());

        // Grants that cannot be read must not count as none
        bed.write_manifest(&socket_manifest(&bed, &["acme_reader"]));
        fs::create_dir_all(bed.project().join("registry")).unwrap();
        fs::write(bed.project().join("registry/grants.yaml"), "grants: [").unwrap();
        assert!(doors.reload_from_disk().is_err());
        fs::remove_file(bed.project().join("registry/grants.yaml")).unwrap();

        // A package file that does not match the lock
        let plan = fs::read_to_string(bed.plan_file()).unwrap();
        fs::write(bed.plan_file(), format!("{plan}-- edited\n")).unwrap();
        assert!(doors.reload_from_disk().is_err());

        assert_eq!(token_answer(&bed, &writer).await["ok"], true);
        assert!(!Path::new(&bed.path("vcs/acme_reader.token")).exists());

        fs::write(bed.plan_file(), plan).unwrap();
        doors.reload_from_disk().unwrap();
        assert_eq!(token_answer(&bed, &writer).await["status"], 401);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hangup_signal_reloads_the_doors() {
        use tokio::signal::unix::{signal, SignalKind};
        let bed = ReloadBed::new("hangup");
        fs::write(bed.path("exec.id"), "placeholder\n").unwrap();
        let hangups = signal(SignalKind::hangup()).unwrap();
        let (_, doors) = bed.start(&socket_manifest(&bed, &["acme_writer"])).await;
        seed_token_cache(&doors).await;
        tokio::spawn(reload_on_hangup(hangups, doors));

        for identity in ["acme_reader", "acme_auditor"] {
            bed.write_manifest(&socket_manifest(&bed, &["acme_writer", identity]));
            let sent = Command::new("kill")
                .args(["-HUP", &std::process::id().to_string()])
                .status()
                .unwrap();
            assert!(sent.success());
            soon(async {
                let token_file = bed.dir.join("vcs").join(format!("{identity}.token"));
                while !token_file.exists() || token_answer(&bed, &bed.token("vcs", identity)).await["ok"] != true {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
        }
    }
}
