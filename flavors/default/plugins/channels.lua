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
-- The buffer is capped (oldest dropped, with a warning).
--
-- Durable buffer: buffered events are written through to
-- ~/.rness/channels/buffer.json on every change, loaded when the plugin
-- starts and delivered to the session shown after a restart or crash, then
-- removed from the file. Entries older than `ttl_seconds` (default 24h) are
-- dropped, on load and on every tick. An unreadable file is moved aside to
-- buffer.json.corrupt and the buffer starts empty. Delivery is at-least-once:
-- a crash between the send and the file update can repeat one batch. Use one
-- rness process per `dir`: concurrent processes would overwrite each other's
-- buffer. Events steered straight into a running turn are never buffered.
--
-- The server's `instructions` reach the model as a context block while the
-- server is connected. `/channels` lists channel servers and buffered events.
--
-- Permission relay (`claude/channel/permission`): when a tool call waits for
-- approval and a channel server declared the capability, the server also gets
-- `notifications/claude/channel/permission_request` {request_id, tool_name,
-- description, input_preview} (a five-letter id from a-z without "l"; text
-- sanitized, credentials masked, long values elided like Claude Code does).
-- The local prompt stays open: whichever answer arrives first wins and the
-- other is closed. The server answers with `notifications/claude/channel/
-- permission` {request_id, behavior = "allow"|"deny"}; an id that is unknown,
-- already answered, or was sent to a different server is ignored. A verdict
-- applies to that one call. A server that reconnects mid-request is asked
-- again. Only servers connected with `channel = true` that declared the
-- capability are ever asked. Anyone who can reply through such a channel can
-- approve tool calls, so enable it only for servers that authenticate senders.
--
-- Configure via init.lua (all optional):
--   rness.channels = {
--     delivery = "queue",        -- or "steer"
--     max_buffer = 100,          -- events held while the session is busy
--     tick_seconds = 2,          -- retry/flush fallback interval (>= 1)
--     persist = true,            -- false: keep the buffer in memory only
--     ttl_seconds = 86400,       -- drop buffered events older than this (0: never)
--     dir = "/abs/path",         -- store directory (default $HOME/.rness/channels)
--     permission_relay = true,   -- false: never forward approval prompts
--   }

local config = rness.channels or {}
local DELIVERY = config.delivery or "queue"
if DELIVERY ~= "queue" and DELIVERY ~= "steer" then
  error("rness.channels.delivery must be \"queue\" or \"steer\", got " .. tostring(DELIVERY), 0)
end
local MAX_BUFFER = config.max_buffer or 100
local TICK = config.tick_seconds or 2
local PERSIST = config.persist ~= false
local TTL = config.ttl_seconds
if TTL == nil then TTL = 86400 end
if type(TTL) ~= "number" or TTL < 0 then
  error("rness.channels.ttl_seconds must be a number >= 0, got " .. tostring(TTL), 0)
end
local PERMISSION_RELAY = config.permission_relay ~= false
local DIR = config.dir or ((os.getenv("HOME") or ".") .. "/.rness/channels")
local STORE = DIR .. "/buffer.json"

-- Global so state survives plugin hot reload (the chunk re-runs on reload).
-- relay: open permission requests (by_id / by_ticket) and every id used so far.
_G.__rness_channels = _G.__rness_channels or {
  target = nil, buffer = {}, servers = {}, failures = 0, loaded = false,
  relay = { by_id = {}, by_ticket = {}, used = {}, used_order = {} },
}
local state = _G.__rness_channels
state.relay = state.relay or { by_id = {}, by_ticket = {}, used = {}, used_order = {} }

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

-- ── durable buffer ────────────────────────────────────────────────────────

local function expired(e, now)
  return TTL > 0 and now - e.ts > TTL
end

-- Write the buffer through to the store (an empty buffer removes the file).
-- Never raises: a failing disk must not lose in-memory delivery.
local function persist()
  if not PERSIST then return end
  if #state.buffer == 0 then
    os.remove(STORE)
    return
  end
  local ok, err = pcall(function()
    local tmp = STORE .. ".tmp." .. tostring(os.time()) .. "." .. tostring(math.random(1, 1 << 30))
    rness.fs.write(tmp, rness.json.encode({ version = 1, events = state.buffer }))
    local renamed, why = os.rename(tmp, STORE)
    if not renamed then
      os.remove(tmp)
      error(why, 0)
    end
  end)
  if not ok then rness.log.warn("channels: cannot persist the buffer to " .. STORE .. ": " .. tostring(err)) end
end

-- Drop entries past their TTL. Returns true when something was dropped.
local function purge_expired()
  if TTL == 0 or #state.buffer == 0 then return false end
  local now, kept = os.time(), {}
  for _, e in ipairs(state.buffer) do
    if not expired(e, now) then kept[#kept + 1] = e end
  end
  if #kept == #state.buffer then return false end
  rness.log.warn("channels: dropped " .. (#state.buffer - #kept) .. " buffered event(s) older than " .. TTL .. "s")
  state.buffer = kept
  return true
end

-- Read the store once per process (hot reload keeps the live buffer).
local function load_store()
  if state.loaded then return end
  state.loaded = true
  if not PERSIST or not rness.fs.exists(STORE) then return end
  local ok, decoded = pcall(function() return rness.json.decode(rness.fs.read(STORE)) end)
  if not ok or type(decoded) ~= "table" or type(decoded.events) ~= "table" then
    local aside = STORE .. ".corrupt"
    os.remove(aside)
    local moved = os.rename(STORE, aside)
    rness.log.warn("channels: buffer store " .. STORE .. " is unreadable"
      .. (moved and "; moved to " .. aside or "") .. "; starting empty")
    return
  end
  local now, kept = os.time(), {}
  for _, e in ipairs(decoded.events) do
    if type(e) == "table" and type(e.server) == "string" and type(e.text) == "string"
        and type(e.ts) == "number" and e.text ~= "" then
      -- A timestamp from the future (clock change) counts as now.
      kept[#kept + 1] = { server = e.server, text = e.text, ts = math.min(e.ts, now) }
    end
  end
  state.buffer = kept
  purge_expired()
  while #state.buffer > MAX_BUFFER do table.remove(state.buffer, 1) end
  persist()
  if #state.buffer > 0 then
    rness.log.info("channels: restored " .. #state.buffer .. " buffered event(s) from " .. STORE)
  end
end

local function buffer_event(e)
  local buffer = state.buffer
  buffer[#buffer + 1] = e
  while #buffer > MAX_BUFFER do
    table.remove(buffer, 1)
    rness.log.warn("channels: buffer full (" .. MAX_BUFFER .. "), dropped the oldest event")
  end
  persist()
end

local function phase(sid)
  local ok, p = pcall(rness.session.phase, sid)
  return ok and p or nil
end

-- Deliver the whole buffer as one message when the target is idle.
local function flush()
  if purge_expired() then persist() end
  local sid = state.target
  if not sid or #state.buffer == 0 then return end
  if phase(sid) ~= "idle" then return end
  local events = state.buffer
  local ok, err = pcall(rness.session.channel, sid, source_of(events), join(events))
  if ok then
    state.buffer, state.failures = {}, 0
    persist()
  elseif not is_busy(err) then
    -- Compaction/command/reload in progress is retried silently; anything
    -- else (session gone, ...) is given up on after a few attempts.
    state.failures = state.failures + 1
    rness.log.warn("channels: delivery to " .. sid .. " failed (" .. state.failures .. "/3): " .. tostring(err))
    if state.failures >= 3 then
      state.buffer, state.failures = {}, 0
      persist()
    end
  end
end

local function on_event(ev)
  if type(ev) ~= "table" or type(ev.content) ~= "string" or type(ev.server) ~= "string" then return end
  local e = { server = ev.server, text = format_event(ev), ts = os.time() }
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

rness.hook.on("session_focus", function(ev)
  if type(ev) == "table" and type(ev.session) == "string" and ev.session ~= "" then
    state.target = ev.session
    flush()
  end
end)

rness.hook.on("session_idle", function() flush() end)
rness.hook.on("turn_end", function() flush() end)
rness.timer.every(TICK, flush)
load_store()

-- ── permission relay ─────────────────────────────────────────────────────

-- Claude Code's id alphabet: a-z without "l" (never reads as 1 or I).
local ID_LETTERS = "abcdefghijkmnopqrstuvwxyz"
local MAX_USED_IDS = 2000

local function new_request_id()
  local relay = state.relay
  while true do
    local chars = {}
    for i = 1, 5 do
      local at = math.random(1, #ID_LETTERS)
      chars[i] = ID_LETTERS:sub(at, at)
    end
    local id = table.concat(chars)
    -- An id is never reused in this process: a late verdict for an old
    -- prompt must not be able to answer a newer one.
    if not relay.used[id] then
      relay.used[id] = true
      relay.used_order[#relay.used_order + 1] = id
      if #relay.used_order > MAX_USED_IDS then
        relay.used[table.remove(relay.used_order, 1)] = nil
      end
      return id
    end
  end
end

local function code_point_class(cp)
  if cp < 32 or cp == 127 or (cp >= 0x80 and cp < 0xA0) then return " " end
  if cp == 0x2028 or cp == 0x2029 or cp == 0xA0 or cp == 0x3000 or (cp >= 0x2000 and cp <= 0x200A) then return " " end
  -- soft hyphen, zero-width, bidi marks/overrides/isolates, BOM, tag characters
  if cp == 0xAD or (cp >= 0x200B and cp <= 0x200F) or (cp >= 0x202A and cp <= 0x202E)
      or (cp >= 0x2060 and cp <= 0x206F) or cp == 0xFEFF or (cp >= 0xE0000 and cp <= 0xE007F) then
    return ""
  end
  -- quote and angle-bracket lookalikes become the plain ASCII character
  if cp == 0x2018 or cp == 0x2019 or cp == 0x201A or cp == 0x201B or cp == 0x2032 or cp == 0xFF07
      or cp == 0x2BC then
    return "'"
  end
  if cp == 0x201C or cp == 0x201D or cp == 0x201E or cp == 0x201F or cp == 0x2033 or cp == 0xFF02 then
    return '"'
  end
  if cp == 0x2039 or cp == 0x2329 or cp == 0x27E8 or cp == 0x3008 or cp == 0xFF1C or cp == 0x276C then
    return "<"
  end
  if cp == 0x203A or cp == 0x232A or cp == 0x27E9 or cp == 0x3009 or cp == 0xFF1E or cp == 0x276D then
    return ">"
  end
  return nil
end

-- Recognizable provider credentials: prefix + token body, masked whole.
local SECRET_PATTERNS = {
  { "sk%-[%w_%-]+", 20 }, { "gh[pousr]_%w+", 20 }, { "github_pat_[%w_]+", 20 },
  { "xox[abprs]%-[%w%-]+", 10 }, { "AKIA[%u%d]+", 20 }, { "AIza[%w_%-]+", 30 },
  { "glpat%-[%w_%-]+", 20 }, { "npm_%w+", 20 },
}

local function mask_secrets(text)
  for _, entry in ipairs(SECRET_PATTERNS) do
    text = text:gsub(entry[1], function(token)
      if #token >= entry[2] then return "[REDACTED]" end
    end)
  end
  return text
end

-- Display text for a remote approver: invisible and direction characters
-- removed, lookalike quotes/brackets flattened, whitespace folded, secrets masked.
local function sanitize(text)
  text = mask_secrets(tostring(text))
  text = text:gsub(utf8.charpattern, function(ch)
    local ok, cp = pcall(utf8.codepoint, ch)
    if not ok then return "?" end
    return code_point_class(cp)
  end)
  text = text:gsub("%s+", " ")
  return (text:gsub("^ ", ""):gsub(" $", ""))
end

local MAX_CODE_POINTS = 3500

-- Whole up to MAX_CODE_POINTS; longer keeps start and end around a counted marker.
local function elide(text)
  local n = utf8.len(text)
  if not n or n <= MAX_CODE_POINTS then return text end
  local head = MAX_CODE_POINTS // 2
  local tail = MAX_CODE_POINTS - head
  return text:sub(1, utf8.offset(text, head + 1) - 1)
    .. "⋯ " .. (n - head - tail) .. " code points elided ⋯"
    .. text:sub(utf8.offset(text, n - tail + 1))
end

local function clean(text) return elide(sanitize(text)) end

local function describe(ev)
  local args = type(ev.args) == "table" and ev.args or {}
  local text = type(args.description) == "string" and args.description:match("%S") and args.description
    or (ev.tool == "Bash" and "Run shell command")
    or ("Use the " .. tostring(ev.tool) .. " tool")
  return clean(text)
end

-- The arguments as JSON-shaped display text, limited per top-level field.
local function preview(args)
  if type(args) ~= "table" then return clean(tostring(args)) end
  local keys = {}
  for k in pairs(args) do keys[#keys + 1] = tostring(k) end
  table.sort(keys)
  local parts = {}
  for _, k in ipairs(keys) do
    local value = args[k]
    local shown
    if type(value) == "string" then
      shown = rness.json.encode(elide(sanitize(value)))
    else
      local ok, encoded = pcall(rness.json.encode, value)
      shown = ok and elide(sanitize(encoded)) or "(value unserializable)"
    end
    parts[#parts + 1] = rness.json.encode(sanitize(k)) .. ": " .. shown
  end
  return "{" .. table.concat(parts, ", ") .. "}"
end

local function send_request(server, entry)
  local ok, err = pcall(rness.mcp.notify, server, "notifications/claude/channel/permission_request", entry.params)
  if not ok then
    -- Not connected right now: a reconnect (channel_ready) asks again.
    rness.log.warn("channels: cannot relay permission request to " .. server .. ": " .. tostring(err))
  end
end

local function relay_targets()
  local names = {}
  for name, info in pairs(state.servers) do
    if info.channel and info.permission then names[#names + 1] = name end
  end
  table.sort(names)
  return names
end

local function on_approval_open(ev)
  if not PERMISSION_RELAY or type(ev) ~= "table" or type(ev.ticket) ~= "number" then return end
  local targets = relay_targets()
  if #targets == 0 then return end
  local id = new_request_id()
  local entry = {
    ticket = ev.ticket,
    targets = {},
    params = {
      request_id = id,
      tool_name = clean(ev.tool),
      description = describe(ev),
      input_preview = preview(ev.args),
    },
  }
  state.relay.by_id[id] = entry
  state.relay.by_ticket[ev.ticket] = id
  for _, name in ipairs(targets) do
    entry.targets[name] = true
    send_request(name, entry)
  end
end

local function on_approval_close(ev)
  if type(ev) ~= "table" then return end
  local id = state.relay.by_ticket[ev.ticket]
  state.relay.by_ticket[ev.ticket] = nil
  if id then state.relay.by_id[id] = nil end
end

local function on_permission(ev)
  if not PERMISSION_RELAY or type(ev) ~= "table" or type(ev.request_id) ~= "string" then return end
  local entry = state.relay.by_id[ev.request_id:lower()]
  -- Unknown, already answered or never sent to this server: ignored.
  if not entry or not entry.targets[ev.server] then
    rness.log.info("channels: ignored permission verdict from " .. tostring(ev.server) .. " (no open request " .. ev.request_id .. ")")
    return
  end
  if ev.behavior ~= "allow" and ev.behavior ~= "deny" then return end
  -- First answer wins; whatever the engine says, the id is spent.
  state.relay.by_id[ev.request_id:lower()] = nil
  state.relay.by_ticket[entry.ticket] = nil
  rness.approval.resolve(entry.ticket, ev.behavior)
end

if PERMISSION_RELAY then
  rness.hook.on("approval_open", on_approval_open)
  rness.hook.on("approval_close", on_approval_close)
  rness.hook.on("channel_permission", on_permission)
end

rness.hook.on("channel_ready", function(ev)
  if type(ev) ~= "table" or type(ev.server) ~= "string" then return end
  state.servers[ev.server] = {
    channel = ev.channel == true,
    permission = ev.permission == true,
    instructions = type(ev.instructions) == "string" and ev.instructions or nil,
  }
  if not PERMISSION_RELAY then return end
  -- A (re)connected server has lost the prompts that were open: ask again
  -- with the same id. A server that no longer declares the capability can no
  -- longer answer; one that newly qualifies mid-request joins it.
  local qualifies = ev.channel == true and ev.permission == true
  for _, entry in pairs(state.relay.by_id) do
    if qualifies then
      entry.targets[ev.server] = true
      send_request(ev.server, entry)
    else
      entry.targets[ev.server] = nil
    end
  end
end)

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
      local held = #state.buffer > 0 and (" " .. #state.buffer .. " restored event(s) wait for a session.") or ""
      return { message = "No channel servers (connect one with rness.mcp.connect{channel = true})." .. held }
    end
    local lines = {}
    for _, name in ipairs(names) do
      local info = state.servers[name]
      local line = name .. "  " .. (info.channel and "channel" or "no claude/channel capability")
      if info.channel and info.permission then
        line = line .. (PERMISSION_RELAY and "  permission relay on" or "  permission relay off (rness.channels.permission_relay)")
      end
      if counts[name] then line = line .. "  " .. counts[name] .. " buffered" end
      lines[#lines + 1] = line
    end
    local open = 0
    for _ in pairs(state.relay.by_id) do open = open + 1 end
    lines[#lines + 1] = "delivery: " .. DELIVERY .. "  target: " .. (state.target or "(none yet)")
      .. (PERSIST and "  store: " .. STORE or "  store: off")
    if open > 0 then lines[#lines + 1] = open .. " permission request(s) open" end
    return { message = table.concat(lines, "\n") }
  end,
}
