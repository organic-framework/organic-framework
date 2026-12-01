-- Pure-Lua generic declarative command rule engine and signed org grant matcher.
-- Handles wrappers (command/env/exec/sudo/bash -c), global git flags (-C/-c), attached short-flag paths,
-- $HOME expansion, SSH jump/forward hosts, complete kubectl flags, and grant expiry/revocation.
local paths = require "lib.paths"
local M = {}

local SECRET_VAR_PARTS = {
  SECRET = true, TOKEN = true, PASSWORD = true, PASSWD = true, API_KEY = true,
  APIKEY = true, PRIVATE_KEY = true, ACCESS_KEY = true, CREDENTIAL = true, AUTH = true,
}

local WRAPPERS = { command = true, env = true, exec = true, nohup = true, nice = true, sudo = true, time = true, timeout = true }
local SHELLS   = { sh = true, bash = true, zsh = true, dash = true }
local SSH_SKIP_VAL = { ["-i"] = true, ["-p"] = true, ["-l"] = true, ["-F"] = true, ["-c"] = true, ["-b"] = true }
local KUBE_SKIP_VAL = {
  ["-n"] = true, ["--namespace"] = true, ["--context"] = true, ["--kubeconfig"] = true,
  ["--cluster"] = true, ["--server"] = true, ["-s"] = true, ["--token"] = true,
  ["--as"] = true, ["--as-group"] = true, ["--user"] = true, ["-f"] = true, ["-l"] = true,
  ["-o"] = true, ["--request-timeout"] = true, ["-v"] = true, ["--v"] = true,
  ["--certificate-authority"] = true, ["--client-certificate"] = true, ["--client-key"] = true,
  ["--cache-dir"] = true, ["--username"] = true, ["--password"] = true,
}

local function split_segments_with_ops(cmd)
  local segs, cur, quote = {}, {}, nil
  local i, n = 1, #cmd
  while i <= n do
    local c = cmd:sub(i, i)
    if quote then
      if quote == '"' and c == "\\" and i < n then
        cur[#cur + 1] = c
        i = i + 1; cur[#cur + 1] = cmd:sub(i, i)
      elseif quote == '"' and c == "$" and cmd:sub(i + 1, i + 1) == "(" then
        -- Extract nested `$(...)` command substitution inside double quotes and evaluate recursively.
        local start_i = i + 2
        local pdepth, j, inner_q = 1, start_i, nil
        while j <= n and pdepth > 0 do
          local cj = cmd:sub(j, j)
          if inner_q then
            if inner_q == '"' and cj == "\\" and j < n then
              j = j + 1
            elseif cj == inner_q then
              inner_q = nil
            end
          elseif cj == "'" or cj == '"' then
            inner_q = cj
          elseif cj == "(" then
            pdepth = pdepth + 1
          elseif cj == ")" then
            pdepth = pdepth - 1
          end
          j = j + 1
        end
        local inner = cmd:sub(start_i, pdepth == 0 and (j - 2) or n)
        for _, sub in ipairs(split_segments_with_ops(inner)) do
          segs[#segs + 1] = sub
        end
        i = j - 1
      elseif quote == '"' and c == "`" then
        local j = i + 1
        while j <= n do
          local cj = cmd:sub(j, j)
          if cj == "\\" and j < n then j = j + 2
          elseif cj == "`" then break
          else j = j + 1 end
        end
        local inner = cmd:sub(i + 1, j - 1)
        for _, sub in ipairs(split_segments_with_ops(inner)) do
          segs[#segs + 1] = sub
        end
        i = j
      else
        cur[#cur + 1] = c
        if c == quote then
          quote = nil
        end
      end
    elseif c == "'" or c == '"' then
      quote = c; cur[#cur + 1] = c
    elseif c == "\\" and i < n then
      cur[#cur + 1] = c; i = i + 1; cur[#cur + 1] = cmd:sub(i, i)
    elseif c == "&" and ((i > 1 and cmd:sub(i - 1, i - 1) == ">") or cmd:sub(i + 1, i + 1) == ">") then
      -- Preserve fd duplications (`2>&1`, `>&2`) and `&>` redirections inside the current segment.
      cur[#cur + 1] = c
    elseif c == "|" and i > 1 and cmd:sub(i - 1, i - 1) == ">" then
      -- Preserve noclobber redirection (`>|`) inside the current segment.
      cur[#cur + 1] = c
    elseif c == ";" or c == "\n" or c == "(" or c == ")" or c == "`"
           or (c == "$" and cmd:sub(i + 1, i + 1) == "(")
           or c == "&" or c == "|" then
      local op = c
      local nxt = cmd:sub(i + 1, i + 1)
      if (c == "&" or c == "|") and nxt == c then
        op = c .. c
        i = i + 1
      elseif c == "|" and nxt == "&" then
        op = "|&"
        i = i + 1
      elseif c == "$" and nxt == "(" then
        op = "$("
        i = i + 1
      end
      local s = table.concat(cur):match("^%s*(.-)%s*$")
      if s ~= "" then segs[#segs + 1] = { text = s, op = op } end
      cur = {}
    else
      cur[#cur + 1] = c
    end
    i = i + 1
  end
  local tail = table.concat(cur):match("^%s*(.-)%s*$")
  if tail ~= "" then segs[#segs + 1] = { text = tail, op = nil } end
  return segs
end

local function tokenize(seg)
  local toks, write_targets, cur, quote = {}, {}, {}, nil
  local expect_write = false
  local function flush()
    if #cur > 0 then
      local tok = table.concat(cur)
      cur = {}
      toks[#toks + 1] = tok
      if expect_write then
        write_targets[#write_targets + 1] = tok
        expect_write = false
      end
    end
  end
  local i, n = 1, #seg
  while i <= n do
    local c = seg:sub(i, i)
    if quote then
      if c == "\\" and quote == '"' and i < n then
        i = i + 1; cur[#cur + 1] = seg:sub(i, i)
      elseif c == quote then
        quote = nil
      else
        cur[#cur + 1] = c
      end
    elseif c == "'" or c == '"' then
      quote = c
    elseif c == "\\" and i < n then
      i = i + 1; cur[#cur + 1] = seg:sub(i, i)
    elseif c == "<" or c == ">" then
      -- Handle fd prefixes like `1>`, `2>`, `&>`
      if c == ">" and #cur == 1 and (cur[1] == "1" or cur[1] == "2" or cur[1] == "&") then
        cur = {}
      else
        flush()
      end
      if c == ">" then
        expect_write = true
        local nxt = seg:sub(i + 1, i + 1)
        if nxt == ">" or nxt == "|" or nxt == "&" then
          i = i + 1
          if nxt == "&" then expect_write = false end -- e.g., 2>&1
        end
      else
        if seg:sub(i + 1, i + 1) == "<" then i = i + 1 end
      end
    elseif c:match("%s") then
      flush()
    else
      cur[#cur + 1] = c
    end
    i = i + 1
  end
  flush()
  return toks, write_targets
end

local function strip_env_and_wrappers(toks)
  local env, idx = {}, 1
  while idx <= #toks do
    local t = toks[idx]
    if t:match("^[A-Za-z_][A-Za-z0-9_]*=") then
      local k, v = t:match("^([A-Za-z_][A-Za-z0-9_]*)=(.*)$")
      env[k] = v
      idx = idx + 1
    else
      local base = t:match("([^/]+)$") or t
      local wbase = base:lower()
      if WRAPPERS[wbase] and idx < #toks then
        idx = idx + 1
        while idx <= #toks and toks[idx]:sub(1, 1) == "-" do
          local fl = toks[idx]
          idx = idx + 1
          if fl == "--" then break end
          if (wbase == "env" and (fl == "-u" or fl == "-C" or fl == "-S"))
             or (wbase == "nice" and fl == "-n")
             or (wbase == "timeout" and (fl == "-s" or fl == "-k" or fl == "--signal" or fl == "--kill-after"))
             or (wbase == "sudo" and (fl == "-u" or fl == "-g" or fl == "-C" or fl == "-h" or fl == "-p")) then
            idx = idx + 1
          end
        end
        if wbase == "timeout" and idx <= #toks and toks[idx]:match("^%d") then
          idx = idx + 1
        end
      else
        break
      end
    end
  end
  local rest = {}
  for j = idx, #toks do rest[#rest + 1] = toks[j] end
  return env, rest
end

-- Normalize global leading flags for git (`git -C /repo --no-pager commit` -> effective subcmd `commit`, cwd `/repo`)
local function effective_args(base, rest, cwd, home)
  if base ~= "git" then return rest, cwd end
  local out = { rest[1] }
  local eff_cwd = cwd
  local j = 2
  while j <= #rest do
    local a = rest[j]
    if a == "-C" and rest[j + 1] then
      eff_cwd = paths.normalize_path(rest[j + 1], eff_cwd, home)
      j = j + 2
    elseif a:sub(1, 2) == "-C" and #a > 2 then
      eff_cwd = paths.normalize_path(a:sub(3), eff_cwd, home)
      j = j + 1
    elseif a == "-c" or a == "--git-dir" or a == "--work-tree" then
      j = j + 2
    elseif (a:sub(1, 2) == "-c" and #a > 2)
        or a == "--no-pager" or a == "-p" or a == "--paginate" or a == "--bare"
        or a:sub(1, 10) == "--git-dir=" or a:sub(1, 12) == "--work-tree=" then
      j = j + 1
    else
      for k = j, #rest do out[#out + 1] = rest[k] end
      break
    end
  end
  return out, eff_cwd
end

local function is_secret_var_name(var)
  local up = tostring(var or ""):upper()
  for part in up:gmatch("[^_]+") do
    if SECRET_VAR_PARTS[part] then return var end
  end
  if up:find("API_KEY", 1, true) or up:find("PRIVATE_KEY", 1, true) or up:find("ACCESS_KEY", 1, true) then
    return var
  end
  return nil
end

local function has_secret_var(text)
  for var in text:gmatch("%${?([A-Za-z_][A-Za-z0-9_]*)}?") do
    local hit = is_secret_var_name(var)
    if hit then return hit end
  end
  return nil
end

local function matches_val(val, spec)
  if type(spec) == "string" then return val == spec end
  if type(spec) == "table" then
    for _, x in ipairs(spec) do if val == x then return true end end
  end
  return false
end

local function collect_positions(target, spec)
  if type(spec) == "string" and spec ~= "" then
    target[spec] = true
  elseif type(spec) == "table" then
    for _, x in ipairs(spec) do
      if type(x) == "string" and x ~= "" then
        target[x] = true
      end
    end
  end
end

local function resolve_allowed_positions(rule, access_cfg)
  local has_spec = rule.allowed_positions ~= nil
    or rule.allow_from_door ~= nil
    or rule.allow_from_doors ~= nil
  if not has_spec then return nil end

  local allowed = {}
  collect_positions(allowed, rule.allowed_positions)

  local door_names = {}
  if type(rule.allow_from_door) == "string" and rule.allow_from_door ~= "" then
    door_names[#door_names + 1] = rule.allow_from_door
  elseif type(rule.allow_from_door) == "table" then
    for _, dn in ipairs(rule.allow_from_door) do
      if type(dn) == "string" and dn ~= "" then door_names[#door_names + 1] = dn end
    end
  end
  if type(rule.allow_from_doors) == "string" and rule.allow_from_doors ~= "" then
    door_names[#door_names + 1] = rule.allow_from_doors
  elseif type(rule.allow_from_doors) == "table" then
    for _, dn in ipairs(rule.allow_from_doors) do
      if type(dn) == "string" and dn ~= "" then door_names[#door_names + 1] = dn end
    end
  end

  local doors = type(access_cfg) == "table" and type(access_cfg.doors) == "table" and access_cfg.doors or nil
  if doors then
    for _, dn in ipairs(door_names) do
      local d = doors[dn]
      if type(d) == "table" then
        if d.default == true then
          allowed["*"] = true
        end
        collect_positions(allowed, d.positions)
        collect_positions(allowed, d.identities)
        if type(d.profiles) == "table" then
          for _, prof in pairs(d.profiles) do
            if type(prof) == "table" then
              collect_positions(allowed, prof.positions)
            end
          end
        end
      end
    end
  end
  return allowed
end

local function match_rule(rule, base, env, rest, seg, cwd, home, position, access_cfg)
  if rule.cmd and not matches_val(base, rule.cmd) then return nil end
  if rule.unless_env and env[rule.unless_env] and env[rule.unless_env] ~= "" then return nil end
  if rule.exempt_positions and position ~= "" and matches_val(position, rule.exempt_positions) then
    return nil
  end
  local eff, eff_cwd = effective_args(base, rest, cwd, home)
  if rule.max_args ~= nil and (#eff - 1) > rule.max_args then return nil end
  if rule.arg2 and not matches_val(eff[2], rule.arg2) then return nil end
  if rule.arg3 and not matches_val(eff[3], rule.arg3) then return nil end
  if rule.any_args then
    local found = false
    for j = 2, #eff do
      if matches_val(eff[j], rule.any_args) then found = true; break end
    end
    if not found then return nil end
  end
  if rule.unless_substrings then
    local hay = " " .. table.concat(eff, " ") .. " "
    if rule.lower then hay = hay:lower() end
    local all_ok = true
    for _, sub in ipairs(rule.unless_substrings) do
      if not hay:find(rule.lower and sub:lower() or sub, 1, true) then
        all_ok = false
        break
      end
    end
    if all_ok then return nil end
  end
  local allowed_pos = resolve_allowed_positions(rule, access_cfg)
  if allowed_pos then
    if position ~= "" and (allowed_pos[position] or allowed_pos["*"]) then
      return nil
    end
    local who = (position ~= "" and position) or "unknown"
    return rule.reason or ("position '" .. who .. "' is not authorized to run `" .. base .. "`")
  end
  if rule.secret_var then
    local sv = has_secret_var(seg)
    if not sv and base == "printenv" then
      for j = 2, #eff do
        if eff[j]:sub(1, 1) ~= "-" then
          sv = is_secret_var_name(eff[j])
          if sv then break end
        end
      end
    end
    if not sv then return nil end
    return (rule.reason or "printing secret-shaped variable") .. " ($" .. sv .. ")"
  end
  if rule.all_substrings then
    local hay = " " .. table.concat(eff, " ") .. " "
    if rule.lower then hay = hay:lower() end
    for _, sub in ipairs(rule.all_substrings) do
      if not hay:find(rule.lower and sub:lower() or sub, 1, true) then return nil end
    end
  end
  if rule.any_substrings then
    local hay = " " .. table.concat(eff, " ") .. " "
    if rule.lower then hay = hay:lower() end
    local hit = false
    for _, sub in ipairs(rule.any_substrings) do
      if hay:find(rule.lower and sub:lower() or sub, 1, true) then hit = true; break end
    end
    if not hit then return nil end
  end
  if rule.target_equals_home then
    local target = eff[3] and paths.normalize_path(eff[3], eff_cwd, home) or eff_cwd
    if home == "" or target ~= home then return nil end
  end
  if rule.pattern and not seg:match(rule.pattern) then return nil end
  return rule.reason or ("denied by rule " .. tostring(rule.id or "command_rule"))
end

local function grant_applies(g, position, now_iso)
  if g.revoked ~= nil and g.revoked ~= false and g.revoked ~= "" then return false end
  if type(g.expires) == "string" and g.expires ~= "" and type(now_iso) == "string" and now_iso ~= "" then
    if g.expires < now_iso then return false end
  end
  if type(g.subject) == "string" and g.subject ~= "" then
    return g.subject == position or g.subject == "*"
  end
  if type(g.positions) == "table" and #g.positions > 0 then
    for _, p in ipairs(g.positions) do
      if p == position or p == "*" then return true end
    end
    return false
  end
  return true
end

local function match_ssh_host(tok, host_globs, g)
  for part in tok:gmatch("[^,]+") do
    local target = part:match("@([^:%s/]+)") or part:match("^([^:%s/]+)")
    if target then
      for _, host_glob in ipairs(host_globs or {}) do
        if paths.match_glob(target:lower(), host_glob:lower(), "") then
          return { decision = "deny", rule = g.id or "grant:ssh",
                   reason = "host " .. target .. " denied by grant " .. (g.id or "") }
        end
      end
    end
  end
  return nil
end

local function check_grants(head, rest, grants, position, now_iso)
  for _, g in ipairs(grants or {}) do
    if g.effect == "deny" and type(g.scope) == "table" and grant_applies(g, position, now_iso) then
      if g.scope.cli and head == g.scope.cli.command then
        local pats = g.scope.cli.args_match
        if type(pats) ~= "table" or #pats == 0 then
          return { decision = "deny", rule = g.id or "grant:cli", reason = g.reason or ("denied by grant " .. (g.id or "")) }
        end
        local joined = table.concat(rest, " ")
        for _, pat in ipairs(pats) do
          if joined:find(pat, 1, true) then
            return { decision = "deny", rule = g.id or "grant:cli", reason = g.reason or ("denied by grant " .. (g.id or "")) }
          end
        end
      end
      if g.scope.ssh and (head == "ssh" or head == "scp" or head == "rsync") then
        local skip_next = false
        for j = 2, #rest do
          local tok = rest[j]
          if skip_next then
            skip_next = false
          elseif SSH_SKIP_VAL[tok] then
            skip_next = true
          elseif tok == "-o" then
            -- Inspect ProxyCommand inside `-o ...`
            local next_v = rest[j + 1] or ""
            if next_v:lower():find("proxycommand", 1, true) then
              for word in next_v:gmatch("%S+") do
                local res = match_ssh_host(word, g.scope.ssh.hosts, g)
                if res then return res end
              end
            end
            skip_next = true
          elseif tok:sub(1, 2) == "-o" and #tok > 2 then
            local opt_v = tok:sub(3)
            if opt_v:lower():find("proxycommand", 1, true) then
              for word in opt_v:gmatch("%S+") do
                local res = match_ssh_host(word, g.scope.ssh.hosts, g)
                if res then return res end
              end
            end
          elseif tok:sub(1, 2) == "-J" and #tok > 2 then
            local res = match_ssh_host(tok:sub(3), g.scope.ssh.hosts, g)
            if res then return res end
          elseif (tok:sub(1, 2) == "-L" or tok:sub(1, 2) == "-R" or tok:sub(1, 2) == "-W") and #tok > 2 then
            local spec = tok:sub(3)
            local fwd = spec:match("^[^:]*:([^:%s]+):%d+$") or spec:match("^([^:%s]+):%d+$")
            local res = match_ssh_host(fwd or spec, g.scope.ssh.hosts, g)
            if res then return res end
          elseif tok == "-J" or tok == "-L" or tok == "-R" or tok == "-W" then
            skip_next = false
          elseif tok:sub(1, 1) ~= "-" then
            -- Also check host inside `-L 8080:host:80` or `-W host:22`
            local fwd = tok:match("^[^:]*:([^:%s]+):%d+$") or tok:match("^([^:%s]+):%d+$")
            local res = match_ssh_host(fwd or tok, g.scope.ssh.hosts, g)
            if res then return res end
          end
        end
      end
      if g.scope.kubectl and head == "kubectl" then
        local kverb, skip_next = nil, false
        for j = 2, #rest do
          local tok = rest[j]
          if skip_next then skip_next = false
          elseif KUBE_SKIP_VAL[tok] then skip_next = true
          elseif tok:sub(1, 1) ~= "-" then kverb = tok; break end
        end
        for _, verb in ipairs(g.scope.kubectl.verbs or {}) do
          if kverb == verb then
            return { decision = "deny", rule = g.id or "grant:kubectl",
                     reason = "kubectl " .. verb .. " denied by grant " .. (g.id or "") }
          end
        end
      end
    end
  end
  return nil
end

local DEST_CMDS = { cp = true, mv = true, ln = true, install = true }
local DIRECT_WRITE_CMDS = {
  rm = true, rmdir = true, truncate = true, shred = true, tee = true,
  touch = true, chmod = true, chown = true, chgrp = true, chflags = true, mkdir = true,
}
local SKIP_NEXT_FLAGS = {
  cp = { ["-S"] = true, ["--suffix"] = true, ["-t"] = true, ["--target-directory"] = true, ["-Z"] = true, ["--context"] = true },
  mv = { ["-S"] = true, ["--suffix"] = true, ["-t"] = true, ["--target-directory"] = true, ["-Z"] = true, ["--context"] = true },
  ln = { ["-S"] = true, ["--suffix"] = true, ["-t"] = true, ["--target-directory"] = true },
  install = { ["-S"] = true, ["--suffix"] = true, ["-t"] = true, ["--target-directory"] = true, ["-m"] = true, ["--mode"] = true, ["-o"] = true, ["--owner"] = true, ["-g"] = true, ["--group"] = true, ["-Z"] = true, ["--context"] = true },
  truncate = { ["-s"] = true, ["--size"] = true, ["-r"] = true, ["--reference"] = true },
  shred = { ["-n"] = true, ["--iterations"] = true, ["-s"] = true, ["--size"] = true },
  touch = { ["-d"] = true, ["--date"] = true, ["-r"] = true, ["--reference"] = true, ["-t"] = true },
  mkdir = { ["-m"] = true, ["--mode"] = true, ["-Z"] = true, ["--context"] = true },
  chmod = { ["--reference"] = true },
  chown = { ["--reference"] = true },
  chgrp = { ["--reference"] = true },
}

-- Return ONLY actual write-target path operands for file-mutating commands (never rest[1] binary,
-- never read-only sources on cp/ln/install/dd, never non-in-place sed/perl, never python scripts).
local function extract_write_targets(base, rest)
  if #rest < 2 then return nil end

  if base == "dd" then
    local out = {}
    for j = 2, #rest do
      local a = rest[j]
      if a:sub(1, 3) == "of=" and #a > 3 then
        out[#out + 1] = a:sub(4)
      end
    end
    return (#out > 0) and out or nil
  end

  if base == "sed" then
    local in_place = false
    local has_expr = false
    local pos = {}
    local end_opts = false
    local j = 2
    while j <= #rest do
      local a = rest[j]
      if end_opts then
        pos[#pos + 1] = a
        j = j + 1
      elseif a == "--" then
        end_opts = true
        j = j + 1
      elseif a == "-i" then
        in_place = true
        -- BSD sed accepts `-i ''` as an empty backup suffix argument
        if rest[j + 1] == "" then j = j + 2 else j = j + 1 end
      elseif a:sub(1, 2) == "-i" or a == "--in-place" or a:sub(1, 11) == "--in-place=" then
        in_place = true
        j = j + 1
      elseif a == "-e" or a == "--expression" or a == "-f" or a == "--file" then
        has_expr = true
        j = j + 2
      elseif a:sub(1, 2) == "-e" or a:sub(1, 13) == "--expression=" or a:sub(1, 2) == "-f" or a:sub(1, 7) == "--file=" then
        has_expr = true
        j = j + 1
      elseif a:sub(1, 1) == "-" and #a > 1 then
        if a:sub(2, 2) ~= "-" and a:find("i", 2, true) then
          in_place = true
        end
        j = j + 1
      else
        pos[#pos + 1] = a
        j = j + 1
      end
    end
    if not in_place then return nil end
    local start_idx = has_expr and 1 or 2
    if start_idx > #pos then return nil end
    local out = {}
    for k = start_idx, #pos do out[#out + 1] = pos[k] end
    return out
  end

  if base == "perl" then
    local in_place = false
    local has_expr = false
    local pos = {}
    local end_opts = false
    local j = 2
    while j <= #rest do
      local a = rest[j]
      if end_opts then
        pos[#pos + 1] = a
        j = j + 1
      elseif a == "--" then
        end_opts = true
        j = j + 1
      elseif a == "-e" or a == "-E" then
        has_expr = true
        j = j + 2
      elseif a == "-I" or a == "-M" or a == "-m" then
        j = j + 2
      elseif a:sub(1, 1) == "-" and #a > 1 then
        local flags = a:sub(2)
        if flags:find("i", 1, true) then in_place = true end
        if flags:find("e", 1, true) or flags:find("E", 1, true) then
          has_expr = true
          -- `-pie` followed by code in the next arg
          if flags:sub(-1) == "e" or flags:sub(-1) == "E" then
            j = j + 1
          end
        end
        j = j + 1
      else
        pos[#pos + 1] = a
        j = j + 1
      end
    end
    if not in_place then return nil end
    local start_idx = has_expr and 1 or 2
    if start_idx > #pos then return nil end
    local out = {}
    for k = start_idx, #pos do out[#out + 1] = pos[k] end
    return out
  end

  if DEST_CMDS[base] then
    local skip_map = SKIP_NEXT_FLAGS[base] or {}
    local target_dir = nil
    local pos = {}
    local end_opts = false
    local j = 2
    while j <= #rest do
      local a = rest[j]
      if end_opts then
        pos[#pos + 1] = a
        j = j + 1
      elseif a == "--" then
        end_opts = true
        j = j + 1
      elseif a == "-t" or a == "--target-directory" then
        target_dir = rest[j + 1]
        j = j + 2
      elseif a:sub(1, 19) == "--target-directory=" then
        target_dir = a:sub(20)
        j = j + 1
      elseif a:sub(1, 2) == "-t" and #a > 2 then
        target_dir = a:sub(3)
        j = j + 1
      elseif skip_map[a] then
        j = j + 2
      elseif a:sub(1, 1) == "-" and #a > 1 then
        j = j + 1
      else
        pos[#pos + 1] = a
        j = j + 1
      end
    end
    local out = {}
    if base == "mv" then
      for _, p in ipairs(pos) do out[#out + 1] = p end
      if target_dir and target_dir ~= "" then out[#out + 1] = target_dir end
    else
      if target_dir and target_dir ~= "" then
        out[#out + 1] = target_dir
      elseif #pos >= 1 then
        out[#out + 1] = pos[#pos]
      end
    end
    return (#out > 0) and out or nil
  end

  if DIRECT_WRITE_CMDS[base] then
    local skip_map = SKIP_NEXT_FLAGS[base] or {}
    local has_ref = false
    local pos = {}
    local end_opts = false
    local j = 2
    while j <= #rest do
      local a = rest[j]
      if end_opts then
        pos[#pos + 1] = a
        j = j + 1
      elseif a == "--" then
        end_opts = true
        j = j + 1
      elseif a == "--reference" then
        has_ref = true
        j = j + 2
      elseif a:sub(1, 12) == "--reference=" then
        has_ref = true
        j = j + 1
      elseif skip_map[a] then
        j = j + 2
      elseif a:sub(1, 1) == "-" and #a > 1 then
        j = j + 1
      else
        pos[#pos + 1] = a
        j = j + 1
      end
    end
    local start_idx = 1
    if (base == "chmod" or base == "chown" or base == "chgrp" or base == "chflags") and not has_ref then
      start_idx = 2
    end
    if start_idx > #pos then return nil end
    local out = {}
    for k = start_idx, #pos do out[#out + 1] = pos[k] end
    return out
  end

  return nil
end

-- Built-in deterministic PreToolUse guards: OF-SECRET-DIFF and OF-SECRET-DUMP.
local SECRET_DATA_EXTS = {
  yaml = true, yml = true, json = true, toml = true, env = true,
  txt = true, ini = true, cfg = true, conf = true, properties = true, xml = true,
}
local SECRET_ARTIFACT_EXTS = {
  pem = true, key = true, p12 = true, pfx = true, jks = true,
  tfstate = true, tfvars = true, token = true, kubeconfig = true,
}
local SECRET_SSH_KEYS = {
  id_rsa = true, id_ed25519 = true, id_ecdsa = true, id_dsa = true,
}
local DIFF_META_FLAGS = {
  ["--stat"] = true, ["--name-only"] = true, ["--name-status"] = true,
  ["--numstat"] = true, ["--shortstat"] = true, ["--summary"] = true,
  ["--no-patch"] = true, ["-s"] = true, ["--dirstat"] = true, ["--raw"] = true,
}
local DIFF_SKIP_VAL_FLAGS = {
  ["-n"] = true, ["--max-count"] = true, ["--format"] = true, ["--pretty"] = true,
  ["--author"] = true, ["--committer"] = true, ["--grep"] = true,
  ["--since"] = true, ["--after"] = true, ["--until"] = true, ["--before"] = true,
  ["-U"] = true, ["--unified"] = true, ["-S"] = true, ["-G"] = true,
}
local DIFF_FILTER_CMDS = {
  grep = true, egrep = true, fgrep = true, rg = true, ripgrep = true,
  awk = true, gawk = true, mawk = true, nawk = true,
}
local SECRET_DIFF_KEYWORDS = {
  "token", "secret", "key", "password", "passwd", "private_key", "api_key", "bearer",
}
local DOCKER_GLOBAL_VAL_FLAGS = {
  ["-H"] = true, ["--host"] = true, ["--context"] = true, ["-c"] = true,
  ["--config"] = true, ["-l"] = true, ["--log-level"] = true,
  ["--tlscacert"] = true, ["--tlscert"] = true, ["--tlskey"] = true,
  ["--url"] = true, ["--identity"] = true, ["--connection"] = true,
}

local function unwrap_door_env(base, rest, ci)
  if (base == "of-rs" or base == "of") and rest[2] == "door" and rest[3] == "env" then
    for j = 4, #rest - 1 do
      if rest[j] == "--" then
        local inner_toks = {}
        for k = j + 1, #rest do inner_toks[#inner_toks + 1] = rest[k] end
        local _, inner_rest = strip_env_and_wrappers(inner_toks)
        local ih = inner_rest[1]
        if ih then
          local ib = ih:match("([^/]+)$") or ih
          if ci then ib = ib:lower() end
          return ib, inner_rest
        end
        break
      end
    end
  end
  return base, rest
end

local function is_secret_basename(b)
  if b == "" then return false end
  if b == ".env" or b:match("^%.env%.[a-z0-9_.-]+$") then return true end
  if SECRET_SSH_KEYS[b] then return true end
  if b == "credentials" or b == ".credentials" or b == "kubeconfig" then return true end
  if b:match("%.tfstate%.backup$") then return true end
  local ext = b:match("%.([a-z0-9]+)$")
  if ext and SECRET_ARTIFACT_EXTS[ext] then return true end
  if ext and SECRET_DATA_EXTS[ext] then
    if b:match("^credentials%.[a-z0-9]+$") then return true end
    if b:match("^secrets?%.[a-z0-9]+$") then return true end
    if b:match("%.secrets?%.[a-z0-9]+$") then return true end
    if b:match("^tokens?%.[a-z0-9]+$") then return true end
    if b:match("%.tokens?%.[a-z0-9]+$") then return true end
  end
  return false
end

local function is_secret_filename(tok)
  if type(tok) ~= "string" or tok == "" then return false end
  local candidates = { tok }
  local cleaned = tok:gsub("^:%([^)]*%)", "")
  if cleaned ~= tok then candidates[#candidates + 1] = cleaned end
  local colon = cleaned:find(":", 1, true)
  if colon and colon < #cleaned then
    candidates[#candidates + 1] = cleaned:sub(colon + 1)
  end
  for _, cand in ipairs(candidates) do
    local p = cand:gsub("^:/+", ""):gsub("^%./+", ""):lower()
    local b = p:match("([^/]+)$") or p
    if is_secret_basename(b) then return true end
  end
  return false
end

local function classify_diff_segment(base, rest, cwd, home)
  local eff = effective_args(base, rest, cwd, home)
  local sub = eff[2]
  if base == "git" and (sub == "diff" or sub == "show") then
    local has_meta, explicit_patch, secret_hit = false, false, nil
    local after_dash, skip_next = false, false
    for j = 3, #eff do
      local a = eff[j]
      if skip_next then
        skip_next = false
      elseif not after_dash and a == "--" then
        after_dash = true
      elseif not after_dash and a:sub(1, 1) == "-" then
        if a == "-p" or a == "--patch" or a == "-u" or a == "--patch-with-raw" or a == "--patch-with-stat" then
          explicit_patch = true
        elseif DIFF_META_FLAGS[a] or a:sub(1, 7) == "--stat=" or a:sub(1, 10) == "--dirstat=" then
          has_meta = true
        elseif DIFF_SKIP_VAL_FLAGS[a] then
          skip_next = true
        end
      else
        if not secret_hit and is_secret_filename(a) then
          secret_hit = a
        end
      end
    end
    if has_meta and not explicit_patch then
      return false, nil
    end
    return true, secret_hit
  elseif base == "git" and sub == "log" then
    local has_patch, no_patch, secret_hit = false, false, nil
    local after_dash, skip_next = false, false
    for j = 3, #eff do
      local a = eff[j]
      if skip_next then
        skip_next = false
      elseif not after_dash and a == "--" then
        after_dash = true
      elseif not after_dash and a:sub(1, 1) == "-" then
        if a == "-p" or a == "--patch" or a == "-u" or a == "--patch-with-raw" or a == "--patch-with-stat" then
          has_patch = true
        elseif a == "--no-patch" or a == "-s" then
          no_patch = true
        elseif DIFF_SKIP_VAL_FLAGS[a] then
          skip_next = true
        end
      else
        if not secret_hit and is_secret_filename(a) then
          secret_hit = a
        end
      end
    end
    if has_patch and not no_patch then
      return true, secret_hit
    end
    return false, nil
  elseif base == "gh" and sub == "pr" and eff[3] == "diff" then
    local has_meta, explicit_patch = false, false
    for j = 4, #eff do
      local a = eff[j]
      if a == "--patch" then
        explicit_patch = true
      elseif DIFF_META_FLAGS[a] then
        has_meta = true
      end
    end
    if has_meta and not explicit_patch then
      return false, nil
    end
    return true, nil
  end
  return false, nil
end

local function pattern_matches_removed_line(pat)
  if type(pat) ~= "string" or pat == "" then return false end
  local i, n = 1, #pat
  while i <= n do
    local c = pat:sub(i, i)
    if c == "^" then
      local prev = (i > 1) and pat:sub(i - 1, i - 1) or ""
      if prev ~= "[" and prev ~= "\\" then
        local tail = pat:sub(i + 1)
        if tail:sub(1, 1) == "-" or tail:sub(1, 2) == "\\-" then
          return true
        elseif tail:sub(1, 1) == "[" and tail:sub(2, 2) ~= "^" then
          local close = tail:find("]", 2, true)
          if close then
            local cls = tail:sub(2, close - 1)
            if cls:find("-", 1, true) then return true end
          end
        elseif tail:sub(1, 1) == "(" then
          local close = tail:find(")", 2, true)
          if close then
            local grp = tail:sub(2, close - 1)
            grp = grp:gsub("^%?:?", "")
            for alt in grp:gmatch("[^|]+") do
              if alt == "-" or alt == "\\-" then return true end
            end
          end
        end
      end
    end
    i = i + 1
  end
  return false
end

local function pattern_has_secret_keyword(pat)
  if type(pat) ~= "string" or pat == "" then return false end
  local low = pat:lower()
  for _, kw in ipairs(SECRET_DIFF_KEYWORDS) do
    if low:find(kw, 1, true) then return true end
  end
  return false
end

local function analyze_diff_filter(base, rest)
  local b = base:lower()
  if not DIFF_FILTER_CMDS[b] then return nil end
  local is_awk = (b == "awk" or b == "gawk" or b == "mawk" or b == "nawk")
  local count_only = false
  local patterns = {}
  local has_explicit_pat = false

  if is_awk then
    local j = 2
    local end_opts = false
    while j <= #rest do
      local a = rest[j]
      if end_opts then
        patterns[#patterns + 1] = a
        break
      elseif a == "--" then
        end_opts = true
        j = j + 1
      elseif a == "-F" or a == "-v" or a == "-f" or a == "-W"
             or a == "--field-separator" or a == "--assign" or a == "--file" then
        j = j + 2
      elseif a:sub(1, 1) == "-" and #a > 1 then
        j = j + 1
      else
        patterns[#patterns + 1] = a
        break
      end
    end
  else
    local j = 2
    local end_opts = false
    local skip_next_val = {
      ["-f"] = true, ["--file"] = true, ["-m"] = true, ["--max-count"] = true,
      ["-A"] = true, ["--after-context"] = true, ["-B"] = true, ["--before-context"] = true,
      ["-C"] = true, ["--context"] = true, ["-g"] = true, ["--glob"] = true,
      ["-t"] = true, ["--type"] = true, ["-T"] = true, ["--type-not"] = true,
      ["--color"] = true, ["--colour"] = true, ["--label"] = true,
    }
    while j <= #rest do
      local a = rest[j]
      if end_opts then
        if not has_explicit_pat then
          patterns[#patterns + 1] = a
          has_explicit_pat = true
        end
        j = j + 1
      elseif a == "--" then
        end_opts = true
        j = j + 1
      elseif a == "--count" or a == "--count-matches" then
        count_only = true
        j = j + 1
      elseif a == "-e" or a == "--regexp" then
        if rest[j + 1] then
          patterns[#patterns + 1] = rest[j + 1]
          has_explicit_pat = true
        end
        j = j + 2
      elseif a:sub(1, 9) == "--regexp=" then
        patterns[#patterns + 1] = a:sub(10)
        has_explicit_pat = true
        j = j + 1
      elseif skip_next_val[a] then
        j = j + 2
      elseif a:sub(1, 2) == "--" then
        j = j + 1
      elseif a:sub(1, 1) == "-" and #a > 1 then
        local k = 2
        local consumed_next = false
        while k <= #a do
          local fl = a:sub(k, k)
          if fl == "c" then
            count_only = true
          elseif fl == "e" then
            if k < #a then
              patterns[#patterns + 1] = a:sub(k + 1)
              has_explicit_pat = true
            elseif rest[j + 1] then
              patterns[#patterns + 1] = rest[j + 1]
              has_explicit_pat = true
              consumed_next = true
            end
            break
          elseif fl == "f" or fl == "m" or fl == "A" or fl == "B" or fl == "C"
                 or fl == "g" or fl == "t" or fl == "T" or fl == "d" or fl == "D" then
            if k == #a then consumed_next = true end
            break
          end
          k = k + 1
        end
        j = j + (consumed_next and 2 or 1)
      else
        if not has_explicit_pat then
          patterns[#patterns + 1] = a
          has_explicit_pat = true
        end
        j = j + 1
      end
    end
  end

  local has_removed, has_secret = false, false
  for _, pat in ipairs(patterns) do
    if pattern_matches_removed_line(pat) then has_removed = true end
    if pattern_has_secret_keyword(pat) then has_secret = true end
  end
  return {
    is_filter = true,
    count_only = count_only,
    has_removed = has_removed,
    has_secret = has_secret,
  }
end

local function is_k8s_secret_resource(res)
  if type(res) ~= "string" or res == "" then return false end
  for part in res:lower():gmatch("[^,]+") do
    local kind = part:match("^([^/]+)") or part
    if kind == "secret" or kind == "secrets" or kind == "secret.v1." or kind == "secrets.v1." then
      return true
    end
  end
  return false
end

local function check_secret_dump(base, rest)
  local b = base:lower()
  if b == "kubectl" then
    local verb, resource, out_fmt, has_template = nil, nil, nil, false
    local j = 2
    while j <= #rest do
      local a = rest[j]
      if a == "-o" or a == "--output" then
        out_fmt = rest[j + 1] or ""
        j = j + 2
      elseif a:sub(1, 3) == "-o=" then
        out_fmt = a:sub(4)
        j = j + 1
      elseif a:sub(1, 2) == "-o" and #a > 2 then
        out_fmt = a:sub(3)
        j = j + 1
      elseif a:sub(1, 9) == "--output=" then
        out_fmt = a:sub(10)
        j = j + 1
      elseif a == "--template" then
        has_template = true
        j = j + 2
      elseif a:sub(1, 11) == "--template=" then
        has_template = true
        j = j + 1
      elseif KUBE_SKIP_VAL[a] then
        j = j + 2
      elseif a:sub(1, 1) == "-" then
        j = j + 1
      else
        if not verb then
          verb = a:lower()
        elseif not resource then
          resource = a
        end
        j = j + 1
      end
    end
    if verb == "get" and is_k8s_secret_resource(resource) then
      local fmt = out_fmt and out_fmt:lower() or nil
      if has_template and fmt ~= "name" then
        return {
          decision = "deny",
          rule = "OF-SECRET-DUMP",
          reason = "dumping raw Kubernetes secret payloads via --template is denied; use `kubectl get secrets`, `-o name`, `kubectl describe secret`, or `-o jsonpath='{.metadata...}'` instead",
        }
      end
      if fmt and fmt ~= "" and fmt ~= "name" and fmt ~= "wide" then
        if fmt:sub(1, 9) == "jsonpath=" then
          local jp = fmt:sub(10)
          local safe_meta = jp:find("%.metadata") ~= nil
            and jp:find("%.data") == nil
            and jp:find("%.stringdata") == nil
          if not safe_meta then
            return {
              decision = "deny",
              rule = "OF-SECRET-DUMP",
              reason = "dumping Kubernetes secret data via jsonpath is denied; restrict jsonpath to `.metadata` fields or use `-o name` / `kubectl describe secret`",
            }
          end
        elseif fmt == "yaml" or fmt == "json"
            or fmt:sub(1, 11) == "go-template"
            or fmt:sub(1, 8) == "jsonpath"
            or fmt:sub(1, 14) == "custom-columns"
            or fmt == "template" or fmt == "templatefile" then
          return {
            decision = "deny",
            rule = "OF-SECRET-DUMP",
            reason = "dumping raw Kubernetes secret payloads (`-o " .. out_fmt .. "`) is denied; use `kubectl get secrets`, `-o name`, `kubectl describe secret`, or `-o jsonpath='{.metadata...}'` instead",
          }
        end
      end
    end
  elseif b == "docker" or b == "podman" then
    local j = 2
    local sub1, sub2 = nil, nil
    while j <= #rest do
      local a = rest[j]
      if DOCKER_GLOBAL_VAL_FLAGS[a] then
        j = j + 2
      elseif a:sub(1, 1) == "-" then
        j = j + 1
      else
        sub1 = a:lower()
        j = j + 1
        break
      end
    end
    local args_start = nil
    if sub1 == "inspect" then
      args_start = j
    elseif sub1 == "container" then
      while j <= #rest do
        local a = rest[j]
        if a:sub(1, 1) ~= "-" then
          sub2 = a:lower()
          j = j + 1
          break
        end
        j = j + 1
      end
      if sub2 == "inspect" then
        args_start = j
      end
    end
    if args_start then
      local fmt_val = nil
      local k = args_start
      while k <= #rest do
        local a = rest[k]
        if a == "--help" or a == "-h" then
          return nil
        elseif a == "--format" or a == "-f" then
          fmt_val = rest[k + 1] or ""
          k = k + 2
        elseif a:sub(1, 9) == "--format=" then
          fmt_val = a:sub(10)
          k = k + 1
        elseif a:sub(1, 3) == "-f=" then
          fmt_val = a:sub(4)
          k = k + 1
        elseif a:sub(1, 2) == "-f" and #a > 2 then
          fmt_val = a:sub(3)
          k = k + 1
        else
          k = k + 1
        end
      end
      if not fmt_val or fmt_val == "" then
        return {
          decision = "deny",
          rule = "OF-SECRET-DUMP",
          reason = "raw `" .. b .. " inspect` without `--format` dumps full Config.Env secrets; pass `--format '{{.State.Status}}'` (or another non-Env field)",
        }
      end
      local low_fmt = fmt_val:lower()
      if low_fmt:find("%.config%.env")
         or low_fmt:match("{{%s*%.%s*}}")
         or low_fmt:match("{{%s*json%s+%.%s*}}")
         or low_fmt:match("{{%s*%.config%s*}}")
         or low_fmt:match("{{%s*json%s+%.config%s*}}") then
        return {
          decision = "deny",
          rule = "OF-SECRET-DUMP",
          reason = "`" .. b .. " inspect` format exposes container environment secrets (`.Config.Env`); inspect specific non-secret fields like `{{.State.Status}}`, `{{.Image}}`, or `{{.Id}}` instead",
        }
      end
    end
  end
  return nil
end

local function check_inner(cmd, rules, grants, ctx, depth)
  if type(cmd) ~= "string" or cmd == "" then return nil end
  if depth > 3 then
    return {
      decision = "deny",
      rule = "depth_limit",
      reason = "nested shell command exceeds maximum inspection depth",
    }
  end
  local home = (ctx and ctx.home) or ""
  local cwd = (ctx and ctx.cwd) or ""
  local position = (ctx and ctx.position) or ""
  local now_iso = (ctx and ctx.now_iso) or ""
  local access_cfg = (ctx and ctx.access) or (ctx and type(ctx.configs) == "table" and ctx.configs["config/access.lua"]) or nil
  local ci = rules and rules.case_insensitive == true
  local deny_read_except = rules and rules.deny_read_except or nil
  local secret_guards_enabled = not (rules and rules.disable_builtin_secret_guards == true)
  local cmd_rules = {}
  for _, r in ipairs((rules and rules.command_rules) or {}) do cmd_rules[#cmd_rules + 1] = r end
  for _, r in ipairs((rules and rules.deny_commands) or {}) do cmd_rules[#cmd_rules + 1] = r end
  local checked_read = {}
  local checked_write = {}
  local diff_pipe_active = false
  local diff_pipe_saw_removed = false

  for _, seg_item in ipairs(split_segments_with_ops(cmd)) do
    local seg = seg_item.text
    local seg_op = seg_item.op
    local is_pipe_out = (seg_op == "|" or seg_op == "|&")
    local toks, write_targets = tokenize(seg)
    local env, rest = strip_env_and_wrappers(toks)

    -- Check env-prefix assignment values against deny_read (e.g. KUBECONFIG=~/.kube/admin.yaml)
    for _, v in pairs(env) do
      if type(v) == "string" and v ~= "" then
        local norm = paths.normalize_path(v, cwd, home)
        local hit = paths.match_denied(norm, rules and rules.deny_read, deny_read_except, home, ci)
        if hit then
          return {
            decision = "deny",
            rule = "G5",
            reason = "command environment references protected path (" .. hit .. ")",
          }
        end
      end
    end

    -- Check shell write-redirection targets (`>`, `>>`, `>|`) against deny_write and deny_read
    for _, wt in ipairs(write_targets) do
      if type(wt) == "string" and wt ~= "" then
        local norm = paths.normalize_path(wt, cwd, home)
        local whit = paths.match_any(norm, rules and rules.deny_write, home, ci)
        if whit then
          return {
            decision = "deny",
            rule = "deny_write",
            reason = "shell redirection writes to protected path (" .. whit .. ")",
          }
        end
        local rhit = paths.match_denied(norm, rules and rules.deny_read, deny_read_except, home, ci)
        if rhit then
          return {
            decision = "deny",
            rule = "G5",
            reason = "shell redirection references protected path (" .. rhit .. ")",
          }
        end
      end
    end

    local head = rest[1]
    if head then
      local base = head:match("([^/]+)$") or head
      if ci then base = base:lower() end

      -- Recursively inspect `bash -c "..."`, `bash -ec "..."`, `sh -lc "..."` payloads
      if SHELLS[base] then
        for j = 2, #rest - 1 do
          if rest[j]:match("^%-[A-Za-z]*c$") then
            local sub_res = check_inner(rest[j + 1], rules, grants, ctx, depth + 1)
            if sub_res then return sub_res end
          end
        end
      end

      -- Built-in deterministic secret diff & secret dump guards (enabled by default).
      if secret_guards_enabled then
        local eff_base, eff_rest = unwrap_door_env(base, rest, ci)
        local is_diff, secret_target = classify_diff_segment(eff_base, eff_rest, cwd, home)
        if is_diff then
          if secret_target then
            return {
              decision = "deny",
              rule = "OF-SECRET-DIFF",
              reason = "diff/show/patch targeting secret-bearing file (" .. secret_target .. ") is denied; use --stat / --name-only, count matches (grep -c), or inspect added lines only (grep -E '^\\+[^+]')",
            }
          end
          diff_pipe_active = is_pipe_out
          diff_pipe_saw_removed = false
        elseif diff_pipe_active then
          local filt = analyze_diff_filter(eff_base, eff_rest)
          if filt and filt.is_filter then
            if filt.count_only then
              diff_pipe_active = false
              diff_pipe_saw_removed = false
            else
              if (filt.has_removed and filt.has_secret) or (diff_pipe_saw_removed and filt.has_secret) then
                return {
                  decision = "deny",
                  rule = "OF-SECRET-DIFF",
                  reason = "filtering removed diff lines for secret keywords is denied; use --stat / --name-only, count matches (grep -c), or inspect added lines only (grep -E '^\\+[^+]')",
                }
              end
              if filt.has_removed then
                diff_pipe_saw_removed = true
              end
              diff_pipe_active = is_pipe_out
            end
          else
            diff_pipe_active = is_pipe_out
            if not is_pipe_out then diff_pipe_saw_removed = false end
          end
        else
          diff_pipe_active = false
          diff_pipe_saw_removed = false
        end

        local dump_res = check_secret_dump(eff_base, eff_rest)
        if dump_res then return dump_res end
      end

      for _, rule in ipairs(cmd_rules) do
        local reason = match_rule(rule, base, env, rest, seg, cwd, home, position, access_cfg)
        if reason then
          return { decision = "deny", rule = rule.id or "command_rule", reason = reason }
        end
      end

      -- Check ALL tokens (including j=1 for `< ~/.ssh/id_ed25519` redirection segments!),
      -- key=value args, and attached short-flag paths (`-i~/.ssh/id_ed25519`) against deny_read.
      for j = 1, #rest do
        local arg = rest[j]
        local candidate = nil
        local eq = arg:find("=", 1, true)
        if eq then
          candidate = arg:sub(eq + 1)
        elseif arg:sub(1, 1) == "-" and #arg > 2 and arg:sub(2, 2) ~= "-" then
          local tail = arg:sub(3)
          if tail:sub(1, 1) == "/" or tail:sub(1, 1) == "~" or tail:sub(1, 1) == "$" then
            candidate = tail
          end
        elseif arg:sub(1, 1) ~= "-" then
          candidate = arg
        end
        if candidate and candidate ~= "" and not checked_read[candidate] then
          checked_read[candidate] = true
          local norm = paths.normalize_path(candidate, cwd, home)
          local hit = paths.match_denied(norm, rules and rules.deny_read, deny_read_except, home, ci)
          if hit then
            return { decision = "deny", rule = "G5",
                     reason = "command references protected path (" .. hit .. ")" }
          end
        end
      end

      -- File-mutating commands check ONLY their actual write-target operands against deny_write
      -- (using a separate checked_write cache so prior read segments cannot mask a later write).
      local mut_targets = extract_write_targets(base, rest)
      if mut_targets then
        for _, wt in ipairs(mut_targets) do
          if type(wt) == "string" and wt ~= "" and not checked_write[wt] then
            checked_write[wt] = true
            local norm = paths.normalize_path(wt, cwd, home)
            local whit = paths.match_any(norm, rules and rules.deny_write, home, ci)
            if whit then
              return { decision = "deny", rule = "G21",
                       reason = "command `" .. base .. "` modifies protected path (" .. whit .. ")" }
            end
          end
        end
      end

      local gres = check_grants(base, rest, grants, position, now_iso)
      if gres then return gres end
    else
      diff_pipe_active = false
      diff_pipe_saw_removed = false
    end
  end
  return nil
end

function M.check(cmd, rules, grants, ctx)
  return check_inner(cmd, rules, grants, ctx, 0)
end

return M
