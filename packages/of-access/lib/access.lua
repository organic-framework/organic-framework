-- Pure-Lua declarative access compiler (`of-access`).
-- Compiles an organization's `config/access.lua` + verified `grants` into:
--   1. `door_plan(ctx)`       -> generic manifest consumed by `of-supervisor` (http_proxies + token_doors)
--   2. `resolve_position(ctx)`-> effective env/MCPs/doors for one position
--   3. `render_host(ctx)`     -> derived protected_paths, codex_domains, and nftables egress rules

local M = {}

local function get_access_config(ctx)
  if type(ctx) ~= "table" then return {} end
  if type(ctx.access) == "table" then return ctx.access end
  local configs = ctx.configs
  if type(configs) == "table" then
    local entry = configs["config/access.lua"]
    if type(entry) == "table" and type(entry.values) == "table" then
      return entry.values
    end
    for _, v in pairs(configs) do
      if type(v) == "table" and type(v.values) == "table" and type(v.values.doors) == "table" then
        return v.values
      end
    end
  end
  return {}
end

local function grant_matches_position(g, position)
  if type(g.subject) == "string" and g.subject ~= "" then
    return g.subject == position or g.subject == "*"
  end
  if type(g.positions) == "table" and #g.positions > 0 then
    for _, p in ipairs(g.positions) do
      if p == position or p == "*" then return true end
    end
    return false
  end
  local gpos = g.position or g.to or g.holder
  if type(gpos) == "string" and gpos ~= "" then
    return gpos == position or gpos == "*"
  end
  return false
end

local function has_grant(grants, position, grant_id, now_iso)
  if not grant_id or grant_id == "" then return true end
  if type(grants) ~= "table" then return false end
  for _, g in ipairs(grants) do
    if type(g) == "table" then
      local revoked = g.revoked ~= nil and g.revoked ~= false and g.revoked ~= ""
      local expired = type(g.expires) == "string" and g.expires ~= ""
        and type(now_iso) == "string" and now_iso ~= "" and g.expires <= now_iso
      local is_deny = g.effect == "deny"
      if not revoked and not expired and not is_deny and grant_matches_position(g, position) then
        local gid = g.id or g.grant_id
        local gscope = type(g.scope) == "string" and g.scope or nil
        if gid == grant_id or g.system == grant_id or gscope == grant_id then
          return true
        end
      end
    end
  end
  return false
end

local function list_contains(arr, val)
  if type(arr) ~= "table" then return false end
  for _, v in ipairs(arr) do
    if v == val then return true end
  end
  return false
end

--- The positions of `list` that hold the grant. nil: no list was declared, so everybody may use it.
--- An empty list lets nobody in, also when the last grant ran out. A grant without a list names
--- nobody the host could check, so that is an empty list too.
local function granted_positions(list, grants, grant_id, now_iso)
  if list == nil and (not grant_id or grant_id == "") then return nil end
  local out = {}
  for _, pos in ipairs(list or {}) do
    if has_grant(grants, pos, grant_id, now_iso) then
      out[#out + 1] = pos
    end
  end
  return out
end

local function json_escape_str(s)
  return '"' .. s:gsub('[%z\1-\31\\"]', function(c)
    if c == '"' then return '\\"'
    elseif c == "\\" then return "\\\\"
    elseif c == "\b" then return "\\b"
    elseif c == "\f" then return "\\f"
    elseif c == "\n" then return "\\n"
    elseif c == "\r" then return "\\r"
    elseif c == "\t" then return "\\t"
    else return string.format("\\u%04x", c:byte())
    end
  end) .. '"'
end

local function is_json_array(t)
  local n = #t
  if n == 0 then return false end
  local count = 0
  for k in pairs(t) do
    if type(k) ~= "number" or k < 1 or k > n or math.floor(k) ~= k then
      return false
    end
    count = count + 1
  end
  return count == n
end

local function json_encode(v)
  local tv = type(v)
  if v == nil then
    return "null"
  elseif tv == "boolean" then
    return v and "true" or "false"
  elseif tv == "number" then
    return tostring(v)
  elseif tv == "string" then
    return json_escape_str(v)
  elseif tv == "table" then
    if is_json_array(v) then
      local items = {}
      for i = 1, #v do
        items[#items + 1] = json_encode(v[i])
      end
      return "[" .. table.concat(items, ",") .. "]"
    else
      local keys = {}
      for k in pairs(v) do keys[#keys + 1] = k end
      table.sort(keys, function(a, b) return tostring(a) < tostring(b) end)
      local items = {}
      for _, k in ipairs(keys) do
        items[#items + 1] = json_escape_str(tostring(k)) .. ":" .. json_encode(v[k])
      end
      return "{" .. table.concat(items, ",") .. "}"
    end
  end
  return "null"
end

local function compile_token_exchange_body(door_kind, spec)
  if type(spec) ~= "table" then return nil end
  if type(spec.exchange_body) == "string" and spec.exchange_body ~= "" then
    return spec.exchange_body
  elseif type(spec.exchange_body) == "table" and next(spec.exchange_body) ~= nil then
    return json_encode(spec.exchange_body)
  end
  if door_kind == "github_app" then
    local body = {}
    if type(spec.permissions) == "table" and next(spec.permissions) ~= nil then
      body.permissions = spec.permissions
    end
    if type(spec.repositories) == "table" and #spec.repositories > 0 then
      body.repositories = spec.repositories
    end
    if type(spec.repository_ids) == "table" and #spec.repository_ids > 0 then
      body.repository_ids = spec.repository_ids
    end
    if next(body) ~= nil then
      return json_encode(body)
    end
  end
  return nil
end

local function compile_scope_summary(spec)
  if type(spec) ~= "table" then return nil end
  if type(spec.scope_summary) == "string" and spec.scope_summary ~= "" then
    return spec.scope_summary
  end
  local perm_part = nil
  if type(spec.permissions) == "table" and next(spec.permissions) ~= nil then
    local pkeys = {}
    for k in pairs(spec.permissions) do pkeys[#pkeys + 1] = k end
    table.sort(pkeys, function(a, b) return tostring(a) < tostring(b) end)
    local parts = {}
    for _, k in ipairs(pkeys) do
      parts[#parts + 1] = tostring(k) .. ":" .. tostring(spec.permissions[k])
    end
    perm_part = table.concat(parts, ", ")
  end
  local repo_part = nil
  if type(spec.repositories) == "table" and #spec.repositories > 0 then
    repo_part = "repos: " .. table.concat(spec.repositories, ", ")
  end
  if perm_part and repo_part then
    return perm_part .. " (" .. repo_part .. ")"
  end
  return perm_part or repo_part
end

local function resolve_token_door_profile(d, pnames, position, grants, now_iso)
  if type(d.profiles) ~= "table" or #pnames == 0 then
    local list = d.positions or d.identities
    if type(list) == "table" then
      local exact = position ~= "*" and list_contains(list, position)
      local wild = list_contains(list, "*")
      if (exact or wild or d.default == true) and has_grant(grants, position, d.require_grant, now_iso) then
        return "default", (exact and position or "default"), compile_token_exchange_body(d.kind, d), compile_scope_summary(d)
      end
      return nil
    end
    if granted_positions(nil, grants, d.require_grant, now_iso) == nil then
      return "default", "default", compile_token_exchange_body(d.kind, d), compile_scope_summary(d)
    end
    return nil
  end

  local function finish(pk, p, identity)
    local body = compile_token_exchange_body(d.kind, p) or compile_token_exchange_body(d.kind, d)
    local summary = compile_scope_summary(p) or compile_scope_summary(d)
    return pk, identity, body, summary
  end

  -- 1. Exact position match takes precedence over wildcard "*"
  if position ~= "*" then
    for _, pk in ipairs(pnames) do
      local p = d.profiles[pk]
      if type(p) == "table" then
        local plist = p.positions or p.identities
        if list_contains(plist, position) and has_grant(grants, position, p.require_grant, now_iso) then
          return finish(pk, p, position)
        end
      end
    end
  end

  -- 2. Wildcard "*" match (preferring default_profile if it also matches "*")
  if type(d.default_profile) == "string" and type(d.profiles[d.default_profile]) == "table" then
    local dp = d.profiles[d.default_profile]
    local plist = dp.positions or dp.identities
    if list_contains(plist, "*") and has_grant(grants, position, dp.require_grant, now_iso) then
      return finish(d.default_profile, dp, "default")
    end
  end
  for _, pk in ipairs(pnames) do
    local p = d.profiles[pk]
    if type(p) == "table" then
      local plist = p.positions or p.identities
      if list_contains(plist, "*") and has_grant(grants, position, p.require_grant, now_iso) then
        return finish(pk, p, "default")
      end
    end
  end

  -- 3. Explicit default_profile / p.default fallback when it declares no positions list
  if type(d.default_profile) == "string" and type(d.profiles[d.default_profile]) == "table" then
    local dp = d.profiles[d.default_profile]
    local plist = dp.positions or dp.identities
    if granted_positions(plist, grants, dp.require_grant, now_iso) == nil then
      return finish(d.default_profile, dp, "default")
    end
  end
  for _, pk in ipairs(pnames) do
    local p = d.profiles[pk]
    if type(p) == "table" and p.default == true then
      local plist = p.positions or p.identities
      if granted_positions(plist, grants, p.require_grant, now_iso) == nil then
        return finish(pk, p, "default")
      end
    end
  end

  return nil
end

local function normalize_cmd(v)
  if type(v) == "string" and v ~= "" then
    return { v }
  elseif type(v) == "table" and #v > 0 then
    local out = {}
    for _, item in ipairs(v) do
      if type(item) == "string" and item ~= "" then
        out[#out + 1] = item
      end
    end
    return (#out > 0) and out or nil
  end
  return nil
end

--- Build the generic supervisor DoorManifest from `config/access.lua`.
function M.door_plan(ctx)
  local cfg = get_access_config(ctx)
  local doors = cfg.doors or {}
  local state_dir = (ctx and ctx.state_dir) or "~/.local/state/of"
  local grants = (ctx and ctx.grants) or {}
  local now_iso = (ctx and ctx.now_iso) or ""

  local http_proxies = {}
  local token_doors = {}
  local exec_doors = {}
  local mcp_doors = {}

  -- Deterministic key order
  local names = {}
  for k in pairs(doors) do names[#names + 1] = k end
  table.sort(names)

  for _, name in ipairs(names) do
    local d = doors[name]
    if type(d) == "table" then
      if d.kind == "kube" or d.kind == "http_proxy" then
        local profiles = {}
        local pnames = {}
        for pk in pairs(d.profiles or {}) do pnames[#pnames + 1] = pk end
        table.sort(pnames)
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            local allowed_ids = {}
            for _, pos in ipairs(p.positions or {}) do
              if has_grant(grants, pos, p.require_grant, now_iso) then
                allowed_ids[#allowed_ids + 1] = pos
              end
            end
            profiles[#profiles + 1] = {
              name = pk,
              source_client_config = p.source_client_config or p.kubeconfig,
              ca_pem_path = p.ca_pem_path,
              bearer_token_path = p.bearer_token_path,
              auth_header_prefix = p.auth_header_prefix or d.auth_header_prefix,
              headers_json_file = p.headers_json_file,
              header_map = p.header_map,
              token_helper_cmd = normalize_cmd(p.token_helper_cmd),
              token_ttl_seconds = p.token_ttl_seconds,
              default = (p.default == true) or (d.default_profile == pk),
              identities = (#allowed_ids > 0) and allowed_ids or nil,
            }
          end
        end
        http_proxies[#http_proxies + 1] = {
          name = name,
          bind = d.bind or "127.0.0.1:18320",
          upstream_host = d.upstream_host,
          upstream_port = d.upstream_port,
          upstream_sni = d.upstream_sni or d.upstream_host,
          use_system_roots = (d.use_system_roots == true) or nil,
          auth_header_prefix = d.auth_header_prefix,
          allowed_methods = (type(d.allowed_methods) == "table" and #d.allowed_methods > 0) and d.allowed_methods or nil,
          deny_path_patterns = (type(d.deny_path_patterns) == "table" and #d.deny_path_patterns > 0) and d.deny_path_patterns or nil,
          context_name = d.context_name or d.cluster or name,
          emit_client_configs_dir = d.emit_client_configs_dir or (state_dir .. "/doors/" .. name),
          default_symlink_path = d.default_symlink_path,
          profiles = (#profiles > 0) and profiles or nil,
        }
      elseif d.kind == "github_app" or d.kind == "jwt_exchange_rs256" then
        local extra = {}
        for ek, ev in pairs(d.extra_headers or {}) do extra[ek] = ev end
        if d.kind == "github_app" then
          if not extra["Accept"] then extra["Accept"] = "application/vnd.github+json" end
          if not extra["X-GitHub-Api-Version"] then extra["X-GitHub-Api-Version"] = "2022-11-28" end
        end
        local allowed_ids = granted_positions(d.positions or d.identities, grants, d.require_grant, now_iso)
        local top_exchange_body = compile_token_exchange_body(d.kind, d)
        local top_scope_summary = compile_scope_summary(d)
        local compiled_profiles = nil
        if type(d.profiles) == "table" and next(d.profiles) ~= nil then
          compiled_profiles = {}
          local pnames = {}
          for pk in pairs(d.profiles) do pnames[#pnames + 1] = pk end
          table.sort(pnames)
          for _, pk in ipairs(pnames) do
            local p = d.profiles[pk]
            if type(p) == "table" then
              compiled_profiles[pk] = {
                positions = granted_positions(p.positions or p.identities, grants, p.require_grant, now_iso),
                exchange_body = compile_token_exchange_body(d.kind, p),
                scope_summary = compile_scope_summary(p),
                default = (p.default == true) or (d.default_profile == pk) or nil,
              }
            end
          end
        end
        token_doors[#token_doors + 1] = {
          name = name,
          kind = "jwt_exchange_rs256",
          issuer = tostring(d.app_id or d.issuer or ""),
          pem_path = d.pem_path or d.private_key_path,
          exchange_host = d.exchange_host or "api.github.com",
          exchange_port = d.exchange_port or 443,
          exchange_path = d.exchange_path or ("/app/installations/" .. tostring(d.installation_id or "") .. "/access_tokens"),
          ttl_seconds = d.ttl_seconds or 3300,
          credential_host = d.credential_host or "github.com",
          credential_username = d.credential_username or "x-access-token",
          extra_headers = extra,
          emit_tokens_dir = d.emit_tokens_dir or (state_dir .. "/doors/" .. name),
          identities = allowed_ids,
          default_profile = d.default_profile,
          exchange_body = top_exchange_body,
          scope_summary = top_scope_summary,
          profiles = compiled_profiles,
        }
      elseif d.kind == "ssh_door" or d.kind == "exec_door" then
        local profiles = {}
        local pnames = {}
        for pk in pairs(d.profiles or {}) do pnames[#pnames + 1] = pk end
        table.sort(pnames)
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            local allowed_ids = {}
            for _, pos in ipairs(p.positions or {}) do
              if has_grant(grants, pos, p.require_grant, now_iso) then
                allowed_ids[#allowed_ids + 1] = pos
              end
            end
            profiles[#profiles + 1] = {
              name = pk,
              identity_file = p.identity_file or p.key_path,
              known_hosts_file = p.known_hosts_file or d.known_hosts_file,
              default_user = p.default_user or p.user or "root",
              hosts = p.hosts or {},
              identities = (#allowed_ids > 0) and allowed_ids or nil,
              timeout_seconds = p.timeout_seconds or 60,
            }
          end
        end
        exec_doors[#exec_doors + 1] = {
          name = name,
          emit_tokens_dir = d.emit_tokens_dir or (state_dir .. "/doors/" .. name),
          profiles = (#profiles > 0) and profiles or nil,
        }
      elseif d.kind == "mcp_door" then
        local profiles = {}
        local pnames = {}
        for pk in pairs(d.profiles or {}) do pnames[#pnames + 1] = pk end
        table.sort(pnames)
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            local allowed_ids = {}
            if (p.default == true or d.default_profile == pk) and (not p.require_grant or p.require_grant == "") then
              allowed_ids[#allowed_ids + 1] = "default"
            end
            for _, pos in ipairs(p.positions or {}) do
              if has_grant(grants, pos, p.require_grant, now_iso) then
                allowed_ids[#allowed_ids + 1] = pos
              end
            end
            profiles[#profiles + 1] = {
              name = pk,
              identities = (#allowed_ids > 0) and allowed_ids or nil,
              allow_tools = (type(p.allow_tools) == "table" and #p.allow_tools > 0) and p.allow_tools or nil,
              deny_tools = (type(p.deny_tools) == "table" and #p.deny_tools > 0) and p.deny_tools or nil,
            }
          end
        end
        mcp_doors[#mcp_doors + 1] = {
          name = name,
          bind = d.bind,
          upstream_url = d.upstream_url,
          oauth_file = d.oauth_file,
          bearer_token_file = d.bearer_token_file,
          headers_helper_cmd = normalize_cmd(d.headers_helper_cmd),
          emit_tokens_dir = d.emit_tokens_dir or (state_dir .. "/doors/mcp/" .. name),
          default_compat_path = d.default_compat_path,
          profiles = (#profiles > 0) and profiles or nil,
        }
      end
    end
  end

  return {
    socket = cfg.socket or (state_dir .. "/doors/doors.sock"),
    http_proxies = (#http_proxies > 0) and http_proxies or nil,
    token_doors = (#token_doors > 0) and token_doors or nil,
    exec_doors = (#exec_doors > 0) and exec_doors or nil,
    mcp_doors = (#mcp_doors > 0) and mcp_doors or nil,
  }
end

--- Resolve effective env vars, kubeconfig path, and MCPs for a single position.
function M.resolve_position(ctx)
  local cfg = get_access_config(ctx)
  local doors = cfg.doors or {}
  local position = (ctx and ctx.position) or "default"
  local state_dir = (ctx and ctx.state_dir) or "~/.local/state/of"
  local grants = (ctx and ctx.grants) or {}
  local now_iso = (ctx and ctx.now_iso) or ""

  local env = {}
  local mcps = {}
  local profiles = {}

  local door_names = {}
  for k in pairs(doors) do door_names[#door_names + 1] = k end
  table.sort(door_names)

  for _, name in ipairs(door_names) do
    local d = doors[name]
    if type(d) == "table" then
      local pnames = {}
      for pk in pairs(d.profiles or {}) do pnames[#pnames + 1] = pk end
      table.sort(pnames)

      if d.kind == "kube" or d.kind == "http_proxy" then
        local chosen = nil
        local matched_identity = nil
        local fallback_profile = d.default_profile
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            if p.default == true and not fallback_profile then
              fallback_profile = pk
            end
            if list_contains(p.positions, position) and has_grant(grants, position, p.require_grant, now_iso) then
              chosen = pk
              matched_identity = position
              break
            end
          end
        end
        if not chosen and fallback_profile then
          local fp = d.profiles and d.profiles[fallback_profile]
          if type(fp) ~= "table" or has_grant(grants, position, fp.require_grant, now_iso) then
            chosen = fallback_profile
            matched_identity = "default"
          end
        end
        if chosen and matched_identity then
          local emit_dir = d.emit_client_configs_dir or (state_dir .. "/doors/" .. name)
          profiles[name] = { profile = chosen, identity = matched_identity }
          if d.kind == "kube" then
            env["KUBECONFIG"] = emit_dir .. "/" .. matched_identity .. ".kubeconfig"
          end
        end
      elseif d.kind == "mcp_http" then
        if d.default == true or list_contains(d.positions, position) then
          local mname = d.mcp_name or name
          mcps[mname] = { url = d.url, mode = d.mode or "read-only" }
        end
      elseif d.kind == "mcp_door" then
        local chosen = nil
        local matched_identity = nil
        local fallback_profile = d.default_profile
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" then
            if p.default == true and not fallback_profile then
              fallback_profile = pk
            end
            if list_contains(p.positions, position) and has_grant(grants, position, p.require_grant, now_iso) then
              chosen = pk
              matched_identity = position
              break
            end
          end
        end
        if not chosen and fallback_profile then
          local fp = d.profiles and d.profiles[fallback_profile]
          if type(fp) ~= "table" or has_grant(grants, position, fp.require_grant, now_iso) then
            chosen = fallback_profile
            matched_identity = "default"
          end
        end
        if chosen and matched_identity then
          local emit_dir = d.emit_tokens_dir or (state_dir .. "/doors/mcp/" .. name)
          local mname = d.mcp_name or name
          profiles[name] = { profile = chosen, identity = matched_identity }
          mcps[mname] = { url_file = emit_dir .. "/" .. matched_identity .. ".url", mode = chosen }
        end
      elseif d.kind == "ssh_door" or d.kind == "exec_door" then
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" and list_contains(p.positions, position) and has_grant(grants, position, p.require_grant, now_iso) then
            local host_names = {}
            for hname in pairs(p.hosts or {}) do host_names[#host_names + 1] = hname end
            table.sort(host_names)
            profiles[name] = { profile = pk, identity = position, hosts = host_names }
            break
          end
        end
      elseif d.kind == "github_app" or d.kind == "jwt_exchange_rs256" then
        local chosen, matched_identity, ex_body, summary = resolve_token_door_profile(d, pnames, position, grants, now_iso)
        if chosen and matched_identity then
          profiles[name] = {
            profile = chosen,
            identity = matched_identity,
            exchange_body = ex_body,
            scope_summary = summary,
          }
        end
      elseif d.kind == "slack_door" then
        local matched = {}
        for _, pk in ipairs(pnames) do
          local p = d.profiles[pk]
          if type(p) == "table" and list_contains(p.positions, position) and has_grant(grants, position, p.require_grant, now_iso) then
            matched[#matched + 1] = {
              profile = pk,
              channels = p.channels or {},
              verbs = p.verbs or { "read" },
              require_approval = (p.require_approval == true),
              allow_mentions = (p.allow_mentions == true),
              rate_limit = p.rate_limit,
            }
          end
        end
        if #matched > 0 then
          profiles[name] = matched
          if d.url then
            mcps[name] = { url = d.url, mode = "scoped" }
          end
        end
      end
    end
  end

  return {
    position = position,
    profiles = profiles,
    env = env,
    mcps = mcps,
  }
end

--- Batch-resolve effective env/MCPs/doors for a list of position names in one Lua call.
function M.resolve_all_positions(ctx)
  ctx = type(ctx) == "table" and ctx or {}
  local out = {}
  for _, pos in ipairs(ctx.positions or {}) do
    if type(pos) == "string" and pos ~= "" then
      out[pos] = M.resolve_position({
        access = ctx.access,
        configs = ctx.configs,
        state_dir = ctx.state_dir,
        grants = ctx.grants,
        now_iso = ctx.now_iso,
        position = pos,
      })
    end
  end
  return out
end

--- Render host artifacts (protected secret paths, Codex proxy domains, nftables egress) from config/access.lua.
function M.render_host(ctx)
  local cfg = get_access_config(ctx)
  local doors = cfg.doors or {}
  local egress = cfg.egress or {}

  local protected = {}
  local seen = {}
  local function add_prot(p)
    if type(p) == "string" and p ~= "" and not seen[p] then
      seen[p] = true
      protected[#protected + 1] = p
    end
  end
  local function add_prot_cmd(cmd)
    local norm = normalize_cmd(cmd)
    if not norm then return end
    for _, elem in ipairs(norm) do
      if elem:find("/", 1, true) or elem:sub(1, 1) == "~" or elem:sub(1, 1) == "$" then
        add_prot(elem)
      end
    end
  end

  for _, d in pairs(doors) do
    if type(d) == "table" then
      add_prot(d.pem_path)
      add_prot(d.private_key_path)
      add_prot(d.token_path)
      add_prot(d.read_token_path)
      add_prot(d.write_token_path)
      add_prot(d.oauth_file)
      add_prot(d.bearer_token_file)
      add_prot_cmd(d.headers_helper_cmd)
      for _, p in pairs(d.profiles or {}) do
        if type(p) == "table" then
          add_prot(p.source_client_config or p.kubeconfig)
          add_prot(p.bearer_token_path)
          add_prot(p.headers_json_file)
          add_prot_cmd(p.token_helper_cmd)
          add_prot(p.identity_file or p.key_path)
        end
      end
    end
  end
  for _, p in ipairs(cfg.extra_protected_paths or {}) do
    add_prot(p)
  end
  table.sort(protected)

  return {
    protected_paths = protected,
    codex_domains = egress.allow_domains or {},
    deny_endpoints = egress.deny_endpoints or {},
  }
end

return M
