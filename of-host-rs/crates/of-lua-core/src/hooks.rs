//! Single shared hook & declared-command runner used by both `of-hook` and `of-server/supervisor`.
//!
//! 100% package-agnostic:
//! - Loads active signed grants directly from `<project>/registry/grants.yaml` (never from untrusted clients!).
//! - Freezes `require = nil` after loading subscribed modules so handlers cannot cross-require at runtime.
//! - Runs matching org `extensions/<pkg>/*.lua` `before` hooks BEFORE dispatch (event-filtered, deduplicated, fail-closed).
//! - Verifies SHA-256 digests of active package `.lua` files, `settings`, `configs`, and `extensions`.

use crate::{
    collect_verified_lib_sources, collect_verified_lib_sources_for_hook, entry_is_security_package,
    eval_call, file_digest, find_command, grants::load_active_grants,
    is_security_critical_lock_path, read_lock, read_regular_string, safe_join_rel,
    verify_entry_settings_and_configs, verify_entry_settings_and_configs_for_hook, FILE_MAX,
};
use anyhow::{bail, Result};
use chrono::Utc;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

const NORMALIZE_ONLY_LUA: &str = r#"
local normalize = require "hooks.normalize"
return {
  normalize = function(raw_event, payload, harness)
    return normalize.normalize(raw_event, payload, harness)
  end,
}
"#;

const DISPATCH_ENTRY_LUA: &str = r#"
local normalize = require "hooks.normalize"
local dispatch  = require "hooks.dispatch"

return {
  run = function(raw_event, payload, harness, subs, pkg_configs, grants, ctx)
    local event = normalize.normalize(raw_event, payload, harness)
    local handlers = {}
    for _, sub in ipairs(subs or {}) do
      if sub.event == event.event then
        local mod_path, fn_name = sub.target:match("^([^:]+):(.+)$")
        if not (mod_path and fn_name) then
          error("invalid subscription target for " .. tostring(sub.package) .. ": " .. tostring(sub.target))
        end
        local mod = require("pkgs." .. sub.package .. "." .. mod_path)
        local fn = type(mod) == "table" and mod[fn_name] or nil
        if type(fn) ~= "function" then
          error("missing hook handler " .. tostring(sub.package) .. "." .. tostring(sub.target))
        end
        local pcfg = (pkg_configs or {})[sub.package] or {}
        local cfg = pcfg.primary_config or pcfg.settings or {}
        local pkg_cfgs = pcfg.configs or {}
        local pkg_settings = pcfg.settings or {}
        handlers[#handlers + 1] = {
          name = sub.package,
          fn = function(ev, c)
            local hc = {}
            for k, v in pairs(c or {}) do hc[k] = v end
            hc.configs = pkg_cfgs
            hc.settings = pkg_settings
            return fn(ev, cfg, grants, hc)
          end,
        }
      end
    end
    -- Freeze `require` (both global AND any upvalue-captured reference!) before executing any handler
    if __freeze_require then __freeze_require() else require = nil end
    local res = dispatch.run(event, handlers, ctx)
    res.event = event
    return res
  end,
}
"#;

const CMD_ENTRY_LUA: &str = r#"
return {
  run_command = function(pkg, target, args)
    local mod_path, fn_name = target:match("^([^:]+):(.+)$")
    if not (mod_path and fn_name) then
      error("invalid command target: " .. tostring(target))
    end
    local mod = require("pkgs." .. pkg .. "." .. mod_path)
    local fn = type(mod) == "table" and mod[fn_name] or nil
    if type(fn) ~= "function" then
      error("missing command function " .. tostring(target))
    end
    if __freeze_require then __freeze_require() else require = nil end
    return fn(table.unpack(args or {}))
  end,
}
"#;

const EXT_ENTRY_LUA: &str = r#"
local HOOKS = {}
local function decl(when)
  return function(mod_name)
    return function(body)
      HOOKS[#HOOKS + 1] = { when = when, module = mod_name, run = body and body.run }
    end
  end
end
before  = decl("before")
after   = decl("after")
around  = decl("around")
instead = decl("instead")

return {
  run_before = function(target_module, event, ctx)
    require "ext"
    if type(__freeze_require) == "function" then __freeze_require() end
    require = nil
    for _, h in ipairs(HOOKS) do
      if h.when == "before" and h.module == target_module then
        if type(h.run) ~= "function" then
          return { decision = "stop", reason = "extension hook missing run function" }
        end
        local out = h.run(event, ctx)
        if out == nil or out == "pass" then
          -- continue
        elseif out == "stop" or out == "deny" then
          return { decision = "stop", reason = "stopped by organization extension" }
        elseif type(out) == "table" then
          local dec = out.decision
          if out.ok == false or out.allow == false or dec == "stop" or dec == "deny" then
            return { decision = "stop", reason = out.reason or out.error or "stopped by organization extension" }
          elseif dec == "pass" or (dec == nil and (out.ok == true or out.allow == true)) then
            -- continue
          elseif dec == "hand" or dec == "hold" then
            return { decision = "stop", reason = "unsupported extension decision " .. tostring(dec) .. " on hook" }
          else
            return { decision = "stop", reason = "invalid extension decision: " .. tostring(dec) }
          end
        else
          return { decision = "stop", reason = "invalid extension return type: " .. type(out) }
        end
      end
    end
    return { decision = "pass" }
  end,
}
"#;

struct ExtItem {
    pkg: String,
    module: String,
    events: HashSet<String>,
    rel: String,
    digest: String,
    settings: Value,
    security_critical: bool,
}

struct HookBundle {
    files: BTreeMap<String, String>,
    bus_files: BTreeMap<String, String>,
    subs: Value,
    pkg_configs: Value,
    extensions: Vec<ExtItem>,
    warnings: Vec<Value>,
}

fn load_hook_bundle(project: &Path, lock: &Value) -> Result<HookBundle> {
    let mut warnings: Vec<Value> = Vec::new();
    let (bus_pkg, _) = find_command(lock, "hook")?;
    verify_entry_settings_and_configs_for_hook(
        project,
        &bus_pkg,
        &lock[&bus_pkg],
        true,
        &mut warnings,
    )?;
    let bus_files =
        collect_verified_lib_sources_for_hook(project, lock, &bus_pkg, "hooks", true, &mut warnings)?;
    let mut files = bus_files.clone();

    let mut subs: Vec<(i64, String, String, Value)> = Vec::new();
    let mut pkg_configs = Map::new();
    let mut loaded: HashSet<String> = HashSet::new();
    let mut extensions: Vec<ExtItem> = Vec::new();
    let mut ext_seen: HashSet<(String, String, String)> = HashSet::new();

    if let Some(pkgs) = lock.as_object() {
        for (pkg_name, entry) in pkgs {
            let Some(pkg_subs) = entry.get("subscriptions").and_then(|v| v.as_array()) else {
                continue;
            };
            if pkg_subs.is_empty() {
                continue;
            }
            let is_sec_pkg = entry_is_security_package(entry);
            let (cfgs, primary) = verify_entry_settings_and_configs_for_hook(
                project,
                pkg_name,
                entry,
                is_sec_pkg,
                &mut warnings,
            )?;
            let pkg_settings = entry.pointer("/settings/values").cloned().unwrap_or_else(|| json!({}));

            if loaded.insert(pkg_name.clone()) {
                files.extend(collect_verified_lib_sources_for_hook(
                    project,
                    lock,
                    pkg_name,
                    &format!("pkgs/{pkg_name}/lib"),
                    is_sec_pkg,
                    &mut warnings,
                )?);
                let mut cfg = Map::new();
                cfg.insert("settings".into(), pkg_settings.clone());
                cfg.insert("configs".into(), Value::Object(cfgs));
                if let Some(p) = primary {
                    cfg.insert("primary_config".into(), p);
                }
                pkg_configs.insert(pkg_name.clone(), Value::Object(cfg));
            }

            let mut mod_events: std::collections::HashMap<String, HashSet<String>> = std::collections::HashMap::new();
            for s in pkg_subs {
                let prio = s.get("priority").and_then(|v| v.as_i64()).unwrap_or(100);
                let module = s.get("module").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let ev = s.get("event").and_then(|v| v.as_str()).unwrap_or("").to_string();
                mod_events.entry(module.clone()).or_default().insert(ev.clone());
                subs.push((
                    prio,
                    pkg_name.clone(),
                    module.clone(),
                    json!({
                        "package": pkg_name,
                        "event": ev,
                        "module": module,
                        "target": s.get("target").and_then(|v| v.as_str()).unwrap_or(""),
                        "priority": prio,
                    }),
                ));
            }

            if let Some(hooks) = entry.get("hooks").and_then(|v| v.as_array()) {
                for h in hooks {
                    if h.get("when").and_then(|v| v.as_str()) == Some("before") {
                        if let (Some(rel), Some(dig), Some(m)) = (
                            h.get("file").and_then(|v| v.as_str()),
                            h.get("digest").and_then(|v| v.as_str()),
                            h.get("module").and_then(|v| v.as_str()),
                        ) {
                            if ext_seen.insert((pkg_name.clone(), m.to_string(), rel.to_string())) {
                                let evs = mod_events.get(m).cloned().unwrap_or_default();
                                extensions.push(ExtItem {
                                    pkg: pkg_name.clone(),
                                    module: m.to_string(),
                                    events: evs,
                                    rel: rel.to_string(),
                                    digest: dig.to_string(),
                                    settings: pkg_settings.clone(),
                                    security_critical: is_sec_pkg || is_security_critical_lock_path(rel),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    subs.sort_by(|a, b| (a.0, &a.1, &a.2).cmp(&(b.0, &b.1, &b.2)));
    let sub_list = Value::Array(subs.into_iter().map(|x| x.3).collect());
    Ok(HookBundle {
        files,
        bus_files,
        subs: sub_list,
        pkg_configs: Value::Object(pkg_configs),
        extensions,
        warnings,
    })
}

/// Run all locked `before "<target_module>"` extensions from `Benchfile.lock` (`entry["hooks"]`),
/// verifying each file path via `safe_join_rel` and SHA-256 `digest` before evaluation.
pub fn run_before_extensions(project: &Path, target_module: &str, event: &Value) -> Result<()> {
    let lock_path = project.join("Benchfile.lock");
    if !lock_path.is_file() {
        return Ok(());
    }
    let lock = read_lock(project)?;
    let Some(pkgs) = lock.as_object() else {
        return Ok(());
    };
    let home = std::env::var("HOME").unwrap_or_default();
    let cwd = project.display().to_string();
    let now_iso = Utc::now().to_rfc3339();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for (pkg_name, entry) in pkgs {
        let Some(hooks) = entry.get("hooks").and_then(|v| v.as_array()) else {
            continue;
        };
        let settings = entry
            .pointer("/settings/values")
            .cloned()
            .unwrap_or_else(|| json!({}));
        for h in hooks {
            if h.get("when").and_then(|v| v.as_str()) != Some("before") {
                continue;
            }
            if h.get("module").and_then(|v| v.as_str()) != Some(target_module) {
                continue;
            }
            let Some(rel) = h.get("file").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(expected_dig) = h.get("digest").and_then(|v| v.as_str()) else {
                bail!("{rel}: missing SHA-256 digest in Benchfile.lock");
            };
            if !seen.insert((pkg_name.clone(), rel.to_string())) {
                continue;
            }
            let ep = safe_join_rel(project, rel)?;
            let have = file_digest(&ep)?;
            if have != expected_dig {
                bail!("{rel}: changed since install (SHA-256 lock drift)");
            }
            let src = read_regular_string(&ep, FILE_MAX)?;
            let mut ext_files = BTreeMap::new();
            ext_files.insert("ext.lua".into(), src);
            let ext_ctx = json!({
                "home": home,
                "cwd": cwd,
                "now_iso": now_iso,
                "package": pkg_name,
                "settings": settings,
            });
            let out = eval_call(
                ext_files,
                EXT_ENTRY_LUA,
                "run_before",
                &[Value::String(target_module.to_string()), event.clone(), ext_ctx],
            )?;
            if matches!(out.get("decision").and_then(|v| v.as_str()), Some("stop") | Some("deny")) {
                let reason = out
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("rejected by organization extension");
                bail!("{rel}: {reason}");
            }
        }
    }
    Ok(())
}

/// The reason an agent reads when the checking itself failed. A call too long for the instruction limit is refused with
/// the way on instead of a Lua traceback; every other error keeps its own text.
fn failure_reason(e: &anyhow::Error, is_command: bool) -> String {
    let text = e.to_string();
    if !(text.contains("bench-sandbox: ") && text.contains("instruction limit")) {
        return text;
    }
    let way_on = if is_command {
        "This command is too long to be checked. Save its script or text to a file with your file-writing tool, then run the file by its path."
    } else {
        "This call is too long to be checked. Send it in smaller parts."
    };
    format!("{way_on} (the guard's instruction limit was exceeded)")
}

/// Evaluate a harness hook against trusted org grants, matching `before` extensions, and all subscribers.
pub fn eval_hook(project: &Path, event: &str, harness: &str, payload: Value) -> Value {
    if !payload.is_object() {
        return json!({
            "decision": "deny",
            "by": "hook_bus",
            "rule": "invalid_payload",
            "reason": "hook payload must be a JSON object",
            "warnings": [],
            "records": [],
        });
    }

    let mut fail_closed = true;
    let lock = match read_lock(project) {
        Ok(l) => l,
        Err(e) => {
            return json!({
                "decision": "deny",
                "by": "hook_bus",
                "rule": "lock_drift",
                "reason": e.to_string(),
                "warnings": [],
                "records": [],
            });
        }
    };
    if let Ok((bus_pkg, _)) = find_command(&lock, "hook") {
        if let Some(fc) = lock.pointer(&format!("/{bus_pkg}/settings/values/fail_closed")).and_then(|v| v.as_bool()) {
            fail_closed = fc;
        }
    }

    // Load trusted active grants directly from project/registry/grants.yaml (never from untrusted clients!)
    let grants = match load_active_grants(project) {
        Ok(g) => g,
        Err(e) => {
            return json!({
                "decision": "deny",
                "by": "hook_bus",
                "rule": "grants_error",
                "reason": e.to_string(),
                "warnings": [],
                "records": [],
            });
        }
    };

    let bundle = match load_hook_bundle(project, &lock) {
        Ok(b) => b,
        Err(e) => {
            return if fail_closed {
                json!({ "decision": "deny", "by": "hook_bus", "rule": "lock_drift", "reason": e.to_string(), "warnings": [], "records": [] })
            } else {
                json!({ "decision": "allow", "warnings": [{ "by": "hook_bus", "rule": "lock_drift", "reason": e.to_string() }], "records": [] })
            };
        }
    };

    let mut warnings = bundle.warnings;
    let home = std::env::var("HOME").unwrap_or_default();
    let cwd = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| project.display().to_string());
    let now_iso = Utc::now().to_rfc3339();
    let ctx = json!({ "home": home, "cwd": cwd, "now_iso": now_iso });

    let is_command = payload.pointer("/tool_input/command").is_some_and(Value::is_string);

    // 1. Run matching org `before` extensions BEFORE subscribed packages (when any exist)
    if !bundle.extensions.is_empty() {
        let norm_ev = match eval_call(
            bundle.bus_files,
            NORMALIZE_ONLY_LUA,
            "normalize",
            &[Value::String(event.to_string()), payload.clone(), Value::String(harness.to_string())],
        ) {
            Ok(v) => v,
            Err(e) => {
                return json!({ "decision": "deny", "by": "hook_bus", "rule": "runtime_error", "reason": failure_reason(&e, is_command), "warnings": warnings, "records": [] });
            }
        };
        let ev_kind = norm_ev.get("event").and_then(|v| v.as_str()).unwrap_or("");
        for ext in &bundle.extensions {
            if !ext.events.contains(ev_kind) {
                continue;
            }
            let ep = match safe_join_rel(project, &ext.rel) {
                Ok(p) => p,
                Err(e) => return json!({ "decision": "deny", "by": ext.rel, "rule": "lock_drift", "reason": e.to_string(), "event": norm_ev, "warnings": warnings, "records": [] }),
            };
            let have = file_digest(&ep).unwrap_or_default();
            if have != ext.digest {
                if ext.security_critical {
                    return json!({ "decision": "deny", "by": ext.rel, "rule": "lock_drift", "reason": format!("{} changed since install", ext.rel), "event": norm_ev, "warnings": warnings, "records": [] });
                }
                warnings.push(json!({
                    "by": ext.rel,
                    "rule": "lock_drift",
                    "reason": format!("{} changed since install (non-security; run `of-rs bench install`)", ext.rel),
                }));
                continue;
            }
            let Ok(src) = read_regular_string(&ep, FILE_MAX) else {
                if ext.security_critical {
                    return json!({ "decision": "deny", "by": ext.rel, "rule": "lock_drift", "reason": format!("cannot read {}", ext.rel), "event": norm_ev, "warnings": warnings, "records": [] });
                }
                warnings.push(json!({
                    "by": ext.rel,
                    "rule": "lock_drift",
                    "reason": format!("cannot read {} (non-security; run `of-rs bench install`)", ext.rel),
                }));
                continue;
            };
            let mut ext_files = BTreeMap::new();
            ext_files.insert("ext.lua".into(), src);
            let ext_ctx = json!({ "home": home, "cwd": cwd, "now_iso": now_iso, "package": ext.pkg, "settings": ext.settings });
            match eval_call(ext_files, EXT_ENTRY_LUA, "run_before", &[Value::String(ext.module.clone()), norm_ev.clone(), ext_ctx]) {
                Ok(out) if matches!(out.get("decision").and_then(|v| v.as_str()), Some("stop") | Some("deny")) => {
                    return json!({
                        "decision": "deny",
                        "by": format!("{}: before \"{}\"", ext.rel, ext.module),
                        "rule": "org_extension",
                        "reason": out.get("reason").and_then(|v| v.as_str()).unwrap_or("denied by organization extension"),
                        "event": norm_ev,
                        "warnings": warnings,
                        "records": [],
                    });
                }
                Err(e) => {
                    if fail_closed {
                        return json!({ "decision": "deny", "by": format!("extensions/{}", ext.pkg), "rule": "runtime_error", "reason": failure_reason(&e, is_command), "event": norm_ev, "warnings": warnings, "records": [] });
                    }
                }
                _ => {}
            }
        }
    }

    // 2. Run all subscribed packages in priority order
    let args = vec![
        Value::String(event.to_string()),
        payload,
        Value::String(harness.to_string()),
        bundle.subs,
        bundle.pkg_configs,
        grants,
        ctx,
    ];
    match eval_call(bundle.files, DISPATCH_ENTRY_LUA, "run", &args) {
        Ok(mut v) => {
            if !warnings.is_empty() {
                if let Some(obj) = v.as_object_mut() {
                    let arr = obj.entry("warnings").or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(vec) = arr.as_array_mut() {
                        vec.extend(warnings);
                    }
                }
            }
            v
        }
        Err(e) => {
            if fail_closed {
                json!({ "decision": "deny", "by": "hook_bus", "rule": "runtime_error", "reason": failure_reason(&e, is_command), "warnings": warnings, "records": [] })
            } else {
                warnings.push(json!({ "by": "hook_bus", "rule": "runtime_error", "reason": e.to_string() }));
                json!({ "decision": "allow", "warnings": warnings, "records": [] })
            }
        }
    }
}

/// Invoke any package's declared `command "<verb>"` cleanly (decoupled from hook bus).
pub fn run_declared_command_with_config(project: &Path, verb: &str, extra_args: Vec<Value>) -> Result<Value> {
    let lock = read_lock(project)?;
    let (pkg, target) = find_command(&lock, verb)?;
    let (_, primary) = verify_entry_settings_and_configs(project, &pkg, &lock[&pkg])?;
    let files = collect_verified_lib_sources(project, &lock, &pkg, &format!("pkgs/{pkg}/lib"))?;
    let mut args = Vec::with_capacity(extra_args.len() + 1);
    if !extra_args.is_empty() {
        args.push(extra_args[0].clone());
        args.push(primary.unwrap_or_else(|| json!({})));
        args.extend_from_slice(&extra_args[1..]);
    } else {
        args.push(primary.unwrap_or_else(|| json!({})));
    }
    eval_call(
        files,
        CMD_ENTRY_LUA,
        "run_command",
        &[Value::String(pkg), Value::String(target), Value::Array(args)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_digest_with_mode;
    use std::fs;
    use std::path::PathBuf;

    fn write_file(p: &Path, content: &str) {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn setup_hook_project(tag: &str) -> PathBuf {
        let proj = std::env::temp_dir().join(format!("of-hook-drift-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&proj);
        fs::create_dir_all(&proj).unwrap();

        // Hook bus package
        let hooks_pkg = proj.join("packages/hook-bus");
        let norm_lua = r#"
return {
  normalize = function(raw_event, payload, harness)
    return { event = "before_tool", raw_event = raw_event, harness = harness, payload = payload }
  end,
}
"#;
        let disp_lua = r#"
return {
  run = function(event, handlers, ctx)
    local warnings = {}
    for _, h in ipairs(handlers or {}) do
      local r = h.fn(event, ctx)
      if type(r) == "table" and r.decision == "deny" then
        return { decision = "deny", by = h.name, rule = r.rule or "guard", reason = r.reason or "denied", warnings = warnings, records = {} }
      end
    end
    return { decision = "allow", warnings = warnings, records = {} }
  end,
}
"#;
        write_file(&hooks_pkg.join("lib/normalize.lua"), norm_lua);
        write_file(&hooks_pkg.join("lib/dispatch.lua"), disp_lua);

        // Security package (declares security/rules.lua + config/access.lua + lib/guard.lua + helper)
        let guard_pkg = proj.join("packages/sec-guard");
        let guard_lua = r#"
local helper = require "lib.helper"
return {
  check = function(ev, cfg, grants, ctx)
    return helper.allow()
  end,
}
"#;
        let helper_lua = r#"
return {
  allow = function() return { decision = "allow" } end,
}
"#;
        write_file(&guard_pkg.join("lib/guard.lua"), guard_lua);
        write_file(&guard_pkg.join("lib/helper.lua"), helper_lua);
        write_file(&guard_pkg.join("skills/guard_rule/SKILL.md"), "# Guard skill v1\n");

        // Non-security subscribed package
        let notes_pkg = proj.join("packages/ops-notes");
        let notes_lua = r#"
return {
  observe = function(ev, cfg, grants, ctx)
    return { decision = "allow" }
  end,
}
"#;
        write_file(&notes_pkg.join("lib/notes.lua"), notes_lua);
        write_file(&notes_pkg.join("skills/rollout/SKILL.md"), "# Rollout skill v1\n");

        // Security & non-security configs
        write_file(&proj.join("security/rules.lua"), "return { deny_read = {} }\n");
        write_file(&proj.join("config/access.lua"), "return { doors = {} }\n");
        write_file(&proj.join("config/pr_watch.lua"), "return { repos = {} }\n");
        write_file(&proj.join("state/rollouts.json"), "{\"active\":[]}\n");

        let lock = json!({
            "lockfile": 1,
            "packages": {
                "hook-bus": {
                    "source": { "path": "packages/hook-bus" },
                    "commands": { "hook": { "target": "lib.dispatch:run" } },
                    "files": {
                        "lib/normalize.lua": file_digest_with_mode(&hooks_pkg.join("lib/normalize.lua"), true).unwrap(),
                        "lib/dispatch.lua": file_digest_with_mode(&hooks_pkg.join("lib/dispatch.lua"), true).unwrap(),
                    }
                },
                "sec-guard": {
                    "source": { "path": "packages/sec-guard" },
                    "subscriptions": [
                        { "event": "before_tool", "module": "guard", "target": "lib.guard:check", "priority": 10 }
                    ],
                    "declared_configs": ["security/rules.lua", "config/access.lua"],
                    "configs": {
                        "security/rules.lua": {
                            "digest": file_digest(&proj.join("security/rules.lua")).unwrap(),
                            "values": { "deny_read": [] }
                        },
                        "config/access.lua": {
                            "digest": file_digest(&proj.join("config/access.lua")).unwrap(),
                            "values": { "doors": {} }
                        }
                    },
                    "files": {
                        "lib/guard.lua": file_digest_with_mode(&guard_pkg.join("lib/guard.lua"), true).unwrap(),
                        "lib/helper.lua": file_digest_with_mode(&guard_pkg.join("lib/helper.lua"), true).unwrap(),
                        "skills/guard_rule/SKILL.md": file_digest_with_mode(&guard_pkg.join("skills/guard_rule/SKILL.md"), true).unwrap(),
                    }
                },
                "ops-notes": {
                    "source": { "path": "packages/ops-notes" },
                    "subscriptions": [
                        { "event": "before_tool", "module": "notes", "target": "lib.notes:observe", "priority": 50 }
                    ],
                    "declared_configs": ["config/pr_watch.lua", "state/rollouts.json", "packages/ops-notes/skills/rollout/SKILL.md"],
                    "configs": {
                        "config/pr_watch.lua": {
                            "digest": file_digest(&proj.join("config/pr_watch.lua")).unwrap(),
                            "values": { "repos": {} }
                        },
                        "state/rollouts.json": {
                            "digest": file_digest(&proj.join("state/rollouts.json")).unwrap(),
                            "values": { "active": [] }
                        },
                        "packages/ops-notes/skills/rollout/SKILL.md": {
                            "digest": file_digest(&notes_pkg.join("skills/rollout/SKILL.md")).unwrap(),
                            "values": {}
                        }
                    },
                    "files": {
                        "lib/notes.lua": file_digest_with_mode(&notes_pkg.join("lib/notes.lua"), true).unwrap(),
                        "skills/rollout/SKILL.md": file_digest_with_mode(&notes_pkg.join("skills/rollout/SKILL.md"), true).unwrap(),
                    }
                }
            }
        });
        write_file(&proj.join("Benchfile.lock"), &(serde_json::to_string_pretty(&lock).unwrap() + "\n"));
        proj
    }

    #[test]
    fn lock_drift_denies_security_files_and_warns_on_non_security_files() {
        let proj = setup_hook_project("narrow");

        // Clean state: allowed with zero warnings and zero check_lock drift
        let clean = eval_hook(&proj, "PreToolUse", "test-harness", json!({"tool_name": "Read"}));
        assert_eq!(clean["decision"], "allow");
        assert!(clean["warnings"].as_array().unwrap().is_empty());
        assert!(crate::bench::check_lock(&proj).unwrap().is_empty());

        // (b) Modifying non-security files (skills, state/rollouts.json, config/pr_watch.lua)
        // must NOT hard-abort eval_hook, while check_lock stays strict across all locked files.
        write_file(&proj.join("packages/sec-guard/skills/guard_rule/SKILL.md"), "# Guard skill v2\n");
        write_file(&proj.join("packages/ops-notes/skills/rollout/SKILL.md"), "# Rollout skill v2\n");
        write_file(&proj.join("state/rollouts.json"), "{\"active\":[\"r1\"]}\n");
        write_file(&proj.join("config/pr_watch.lua"), "return { repos = { \"demo\" } }\n");

        let non_sec = eval_hook(&proj, "PreToolUse", "test-harness", json!({"tool_name": "Read"}));
        assert_eq!(non_sec["decision"], "allow", "non-security drift must not hard-deny: {non_sec}");
        let warns = non_sec["warnings"].as_array().unwrap();
        assert!(
            warns.iter().any(|w| w["rule"] == "lock_drift" && w["reason"].as_str().unwrap_or("").contains("state/rollouts.json")),
            "expected non-blocking lock_drift warning for state/rollouts.json, got {warns:?}"
        );
        assert!(
            warns.iter().any(|w| w["rule"] == "lock_drift" && w["reason"].as_str().unwrap_or("").contains("SKILL.md")),
            "expected non-blocking lock_drift warning for SKILL.md, got {warns:?}"
        );

        // `of-rs bench check` (`check_lock`) still reports full drift across all modified files
        let full_drift = crate::bench::check_lock(&proj).unwrap();
        assert!(
            full_drift.len() >= 4,
            "check_lock must stay strict across all locked files, got {full_drift:?}"
        );

        // (a1) Modifying security/rules.lua MUST hard-deny with lock_drift
        let orig_rules = fs::read_to_string(proj.join("security/rules.lua")).unwrap();
        write_file(&proj.join("security/rules.lua"), "return { deny_read = { \"/secret\" } }\n");
        let deny_rules = eval_hook(&proj, "PreToolUse", "test-harness", json!({"tool_name": "Read"}));
        assert_eq!(deny_rules["decision"], "deny");
        assert_eq!(deny_rules["rule"], "lock_drift");
        assert!(deny_rules["reason"].as_str().unwrap_or("").contains("security/rules.lua"));
        write_file(&proj.join("security/rules.lua"), &orig_rules);

        // (a2) Modifying config/access.lua MUST hard-deny with lock_drift
        let orig_access = fs::read_to_string(proj.join("config/access.lua")).unwrap();
        write_file(&proj.join("config/access.lua"), "return { doors = { x = true } }\n");
        let deny_access = eval_hook(&proj, "PreToolUse", "test-harness", json!({"tool_name": "Read"}));
        assert_eq!(deny_access["decision"], "deny");
        assert_eq!(deny_access["rule"], "lock_drift");
        assert!(deny_access["reason"].as_str().unwrap_or("").contains("config/access.lua"));
        write_file(&proj.join("config/access.lua"), &orig_access);

        // (a3) Modifying ANY Lua file in a security package MUST hard-deny with lock_drift
        let orig_helper = fs::read_to_string(proj.join("packages/sec-guard/lib/helper.lua")).unwrap();
        write_file(
            &proj.join("packages/sec-guard/lib/helper.lua"),
            "return { allow = function() return { decision = \"allow\" } end }\n-- edited\n",
        );
        let deny_helper = eval_hook(&proj, "PreToolUse", "test-harness", json!({"tool_name": "Read"}));
        assert_eq!(deny_helper["decision"], "deny");
        assert_eq!(deny_helper["rule"], "lock_drift");
        assert!(deny_helper["reason"].as_str().unwrap_or("").contains("sec-guard/lib/helper.lua"));
        write_file(&proj.join("packages/sec-guard/lib/helper.lua"), &orig_helper);

        let _ = fs::remove_dir_all(&proj);
    }

    fn failure_of(source: &str) -> anyhow::Error {
        eval_call(BTreeMap::new(), source, "run", &[]).unwrap_err()
    }

    #[test]
    fn a_call_too_long_to_check_says_what_to_do_instead() {
        let e = failure_of("return { run = function() while true do end end }");
        let command = failure_reason(&e, true);
        assert!(command.starts_with("This command is too long to be checked. Save its script"), "{command}");
        let other = failure_reason(&e, false);
        assert!(other.starts_with("This call is too long to be checked."), "{other}");
        for reason in [command, other] {
            assert!(!reason.contains("traceback"), "{reason}");
        }
    }

    #[test]
    fn every_other_failure_keeps_its_own_text() {
        let e = failure_of("return { run = function() error('the rules file is broken') end }");
        assert_eq!(failure_reason(&e, true), e.to_string());
        assert!(e.to_string().contains("the rules file is broken"));
    }
}
