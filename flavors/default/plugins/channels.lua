-- Channels: MCP servers push events into the session (Claude Code's
-- `claude/channel` extension).
--
-- Opt in per server; this plugin is inert until one does:
--   rness.mcp.connect { name = "ci", command = "node", args = { "ci-channel.js" }, channel = true }
-- The server must declare capabilities.experimental["claude/channel"] and
-- send `notifications/claude/channel` with { content, meta? }. Each event
-- reaches the model as a user message:
--   <channel source="ci" severity="high">
--   build failed on main
--   </channel>
-- (meta keys that are not identifiers are dropped; values are XML-escaped;
-- a literal "</channel" in the content is neutralized).
--
-- Target: the session shown by the host (hook `session_focus`; follows a TUI
-- session switch). Events that arrive before any focus wait in the buffer.
--
-- Delivery: an idle session starts a turn at once. While a turn is running,
-- `delivery` decides:
--   "queue" (default) - hold events and deliver them together, as ONE
--                       message, when the session goes idle.
--   "steer"           - join the running turn at its next step boundary.
-- A busy session (compaction, command, reload) is retried on the next tick.
-- The buffer is capped (oldest dropped, with a warning). It lives in memory
-- only: events do not survive a restart.
--
-- The server's `instructions` reach the model as a context block while the
-- server is connected. `/channels` lists channel servers and buffered events.
--
-- Not supported yet: permission relay (`claude/channel/permission`). A server
-- declaring it is listed, but no tool-approval prompt is forwarded.
--
-- Configure via init.lua (all optional):
--   rness.channels = {
--     delivery = "queue",   -- or "steer"
--     max_buffer = 100,     -- events held while the session is busy
--     tick_seconds = 2,     -- retry/flush fallback interval (>= 1)
--   }

local config = rness.channels or {}
local DELIVERY = config.delivery or "queue"
if DELIVERY ~= "queue" and DELIVERY ~= "steer" then
  error("rness.channels.delivery must be \"queue\" or \"steer\", got " .. tostring(DELIVERY), 0)
end
local MAX_BUFFER = config.max_buffer or 100
local TICK = config.tick_seconds or 2

-- Global so state survives plugin hot reload (the chunk re-runs on reload).
_G.__rness_channels = _G.__rness_channels or { target = nil, buffer = {}, servers = {}, failures = 0 }
local state = _G.__rness_channels

-- ── formatting ────────────────────────────────────────────────────────────

local function attr(value)
  value = tostring(value):gsub("&", "&amp;"):gsub('"', "&quot;"):gsub("<", "&lt;"):gsub(">", "&gt;")
  -- Control bytes (line breaks) would break the one-line tag.
  return (value:gsub("%c", " "))
end

local function format_event(ev)
  local parts = { '<channel source="' .. attr(ev.server) .. '"' }
  local keys = {}
  for k in pairs(type(ev.meta) == "table" and ev.meta or {}) do
    -- `source` is the server's name and cannot be overridden by meta.
    if type(k) == "string" and k ~= "source" and k:match("^[%w_]+$") then keys[#keys + 1] = k end
  end
  table.sort(keys)
  for _, k in ipairs(keys) do
    parts[#parts + 1] = " " .. k .. '="' .. attr(ev.meta[k]) .. '"'
  end
  parts[#parts + 1] = ">\n"
  -- A literal closing tag in the content must not end the block early.
  local content = tostring(ev.content):gsub("<(/%s*[Cc][Hh][Aa][Nn][Nn][Ee][Ll])", "&lt;%1")
  parts[#parts + 1] = content
  parts[#parts + 1] = "\n</channel>"
  return table.concat(parts)
end

-- ── delivery ──────────────────────────────────────────────────────────────

local function is_busy(err)
  return tostring(err):find("session is busy", 1, true) ~= nil
end

-- The server name(s) recorded as the message source.
local function source_of(events)
  local seen, names = {}, {}
  for _, e in ipairs(events) do
    if not seen[e.server] then
      seen[e.server] = true
      names[#names + 1] = e.server
    end
  end
  return table.concat(names, ", ")
end

local function join(events)
  local texts = {}
  for _, e in ipairs(events) do texts[#texts + 1] = e.text end
  return table.concat(texts, "\n")
end

local function buffer_event(e)
  local buffer = state.buffer
  buffer[#buffer + 1] = e
  while #buffer > MAX_BUFFER do
    table.remove(buffer, 1)
    rness.log.warn("channels: buffer full (" .. MAX_BUFFER .. "), dropped the oldest event")
  end
end

local function phase(sid)
  local ok, p = pcall(rness.session.phase, sid)
  return ok and p or nil
end

-- Deliver the whole buffer as one message when the target is idle.
local function flush()
  local sid = state.target
  if not sid or #state.buffer == 0 then return end
  if phase(sid) ~= "idle" then return end
  local events = state.buffer
  local ok, err = pcall(rness.session.channel, sid, source_of(events), join(events))
  if ok then
    state.buffer, state.failures = {}, 0
  elseif not is_busy(err) then
    -- Compaction/command/reload in progress is retried silently; anything
    -- else (session gone, ...) is given up on after a few attempts.
    state.failures = state.failures + 1
    rness.log.warn("channels: delivery to " .. sid .. " failed (" .. state.failures .. "/3): " .. tostring(err))
    if state.failures >= 3 then state.buffer, state.failures = {}, 0 end
  end
end

local function on_event(ev)
  if type(ev) ~= "table" or type(ev.content) ~= "string" or type(ev.server) ~= "string" then return end
  local e = { server = ev.server, text = format_event(ev) }
  local sid = state.target
  if sid and DELIVERY == "steer" and phase(sid) == "running" then
    local ok, err = pcall(rness.session.channel, sid, e.server, e.text, { steer = true })
    if ok then return end
    if not is_busy(err) then
      rness.log.warn("channels: steer to " .. sid .. " failed: " .. tostring(err))
    end
  end
  buffer_event(e)
  flush()
end

rness.hook.on("channel", on_event)

rness.hook.on("channel_ready", function(ev)
  if type(ev) ~= "table" or type(ev.server) ~= "string" then return end
  state.servers[ev.server] = {
    channel = ev.channel == true,
    permission = ev.permission == true,
    instructions = type(ev.instructions) == "string" and ev.instructions or nil,
  }
end)

rness.hook.on("session_focus", function(ev)
  if type(ev) == "table" and type(ev.session) == "string" and ev.session ~= "" then
    state.target = ev.session
    flush()
  end
end)

rness.hook.on("session_idle", function() flush() end)
rness.hook.on("turn_end", function() flush() end)
rness.timer.every(TICK, flush)

-- ── model context ─────────────────────────────────────────────────────────

rness.context.ensure {
  name = "channels",
  render = function()
    local names = {}
    for name, info in pairs(state.servers) do
      if info.channel then names[#names + 1] = name end
    end
    if #names == 0 then return nil end
    table.sort(names)
    local lines = {
      "MCP channel servers connected: " .. table.concat(names, ", ")
        .. '. Their events arrive as user messages: <channel source="..." ...>content</channel>.',
    }
    for _, name in ipairs(names) do
      local text = state.servers[name].instructions
      if text and text:match("%S") then
        lines[#lines + 1] = "Instructions from " .. name .. ": " .. text
      end
    end
    return table.concat(lines, "\n")
  end,
}

-- ── /channels ─────────────────────────────────────────────────────────────

rness.commands.register {
  name = "channels",
  description = "List MCP channel servers and buffered events",
  run = function()
    local counts, names = {}, {}
    for _, e in ipairs(state.buffer) do counts[e.server] = (counts[e.server] or 0) + 1 end
    for name in pairs(state.servers) do names[#names + 1] = name end
    table.sort(names)
    if #names == 0 then
      return { message = "No channel servers (connect one with rness.mcp.connect{channel = true})." }
    end
    local lines = {}
    for _, name in ipairs(names) do
      local info = state.servers[name]
      local line = name .. "  " .. (info.channel and "channel" or "no claude/channel capability")
      if info.permission then line = line .. "  (permission relay not supported)" end
      if counts[name] then line = line .. "  " .. counts[name] .. " buffered" end
      lines[#lines + 1] = line
    end
    lines[#lines + 1] = "delivery: " .. DELIVERY .. "  target: " .. (state.target or "(none yet)")
    return { message = table.concat(lines, "\n") }
  end,
}
