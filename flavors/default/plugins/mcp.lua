-- MCP servers: `/mcp` slash command, sign-in notices, and a note to the
-- model when a server's tools are missing because it needs a login.
--
--   /mcp                     list servers and their state
--   /mcp login <name>        browser sign-in (OAuth), then connect
--   /mcp logout <name>       forget (and revoke) the server's tokens
--   /mcp reconnect <name>    reconnect (e.g. after `rness mcp login` in a terminal)
--
-- Signing in never starts by itself: a server that needs it is reported
-- (a notice in the session, and a one-time note to the model) and stays
-- listed as "needs_login" until `/mcp login <name>`.
--
-- Configure via init.lua:
--   rness.mcp_ui = {
--     model = true,         -- false: do not tell the model about servers needing login
--     open_browser = true,  -- false: only show the sign-in address (e.g. over SSH)
--   }

local config = rness.mcp_ui or {}
local function flag(key)
  local value = config[key]
  if value == nil then return true end
  if type(value) ~= "boolean" then
    error("rness.mcp_ui." .. key .. " must be true or false, got " .. tostring(value))
  end
  return value
end
local tell_model, open_browser = flag("model"), flag("open_browser")

local function trim(s) return (s or ""):match("^%s*(.-)%s*$") end

local function needing_login()
  local names = {}
  for _, server in ipairs(rness.mcp.status()) do
    if server.state == "needs_login" then names[#names + 1] = server.name end
  end
  return names
end

local function names_of(states)
  local names = {}
  for _, server in ipairs(states) do names[#names + 1] = server.name end
  return names
end

local function listing()
  local servers = rness.mcp.status()
  if #servers == 0 then return "No MCP servers configured." end
  local lines = {}
  for _, s in ipairs(servers) do
    local line = s.name .. "  " .. s.state
    if s.url then line = line .. "  " .. s.url end
    if s.state == "needs_login" then line = line .. "  → /mcp login " .. s.name end
    lines[#lines + 1] = line
  end
  return table.concat(lines, "\n")
end

local function need_name(verb, name)
  if name == "" then error("Usage: /mcp " .. verb .. " <name>", 0) end
  return name
end

rness.commands.register {
  name = "mcp",
  description = "List MCP servers, or sign in / out / reconnect one",
  usage = "[login|logout|reconnect <name>]",
  arguments = { "login", "logout", "reconnect" },
  complete = function(ctx)
    local verb = trim(ctx.raw_input):match("^(%S+)")
    local choices = {}
    if verb == "login" or verb == "logout" or verb == "reconnect" then
      local names = verb == "login" and needing_login() or names_of(rness.mcp.status())
      if verb == "login" and #names == 0 then names = names_of(rness.mcp.status()) end
      for _, name in ipairs(names) do choices[#choices + 1] = verb .. " " .. name end
    else
      for _, v in ipairs({ "login", "logout", "reconnect" }) do choices[#choices + 1] = v end
    end
    return choices
  end,
  run = function(ctx)
    local input = trim(ctx.raw_input)
    local verb, rest = input:match("^(%S+)%s*(.-)$")
    if not verb or verb == "list" then
      return { message = listing(), data = { servers = rness.mcp.status() } }
    end
    local name = need_name(verb, trim(rest))
    if verb == "login" then
      local tools = rness.mcp.login(name, {
        open_browser = open_browser,
        on_url = function(url)
          rness.session.notify(ctx.session,
            "Signing in to MCP server '" .. name .. "'. If the browser didn't open, visit:\n\n"
            .. url .. "\n\nWaiting for authorization… (no browser here? run "
            .. "`rness mcp login --manual <url>` in a terminal, then /mcp reconnect " .. name .. ")")
        end,
      })
      return { message = "Signed in to '" .. name .. "'; " .. #tools .. " tools available." }
    elseif verb == "logout" then
      local removed = rness.mcp.logout(name)
      return { message = removed and ("Signed out of '" .. name .. "'.")
        or ("No stored sign-in for '" .. name .. "'.") }
    elseif verb == "reconnect" then
      local tools = rness.mcp.reconnect(name)
      return { message = "Reconnected '" .. name .. "'; " .. #tools .. " tools available." }
    end
    error("Usage: /mcp [login|logout|reconnect <name>]", 0)
  end,
}

-- Per session: the set of servers already announced (to the person and to
-- the model), so each is mentioned once until its state changes.
local notified, told = {}, {}

local function key(names) table.sort(names); return table.concat(names, ",") end

local function is_root(ev) return not (type(ev.parent) == "string" and ev.parent ~= "") end

local function notify(sid)
  local names = needing_login()
  local k = key(names)
  if #names == 0 or notified[sid] == k then return end
  notified[sid] = k
  local lines = {}
  for _, name in ipairs(names) do lines[#lines + 1] = "  /mcp login " .. name end
  rness.session.notify(sid, "MCP " .. (#names == 1 and "server needs" or "servers need")
    .. " a sign-in: " .. table.concat(names, ", ") .. "\n" .. table.concat(lines, "\n"))
end

rness.hook.on("session_start", function(ev)
  if is_root(ev) and type(ev.session) == "string" then notify(ev.session) end
end)
rness.hook.on("turn_end", function(ev)
  if type(ev.session) == "string" then notify(ev.session) end
end)

if tell_model then
  rness.hook.on("pre_step", function(ev, next)
    local decision = next()
    local names = needing_login()
    local k = key(names)
    if told[ev.session] == k then return decision end
    told[ev.session] = k
    if #names == 0 then return decision end
    local text = "MCP " .. (#names == 1 and "server " or "servers ") .. table.concat(names, ", ")
      .. (#names == 1 and " is" or " are") .. " configured but not signed in, so "
      .. (#names == 1 and "its" or "their") .. " tools are unavailable. If the task needs "
      .. (#names == 1 and "it" or "them") .. ", ask the user to run "
      .. (#names == 1 and ("/mcp login " .. names[1]) or "/mcp login <name>") .. "."
    local kind = (decision and decision.kind) or "enter"
    local messages = (decision and decision.messages) or {}
    if type(messages) == "string" or messages.text then messages = { messages } end
    messages[#messages + 1] = { text = text, tag = "mcp" }
    return { kind = kind, messages = messages }
  end)
end
