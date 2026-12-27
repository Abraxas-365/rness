# MCP channels

A channel is an MCP server that pushes events (webhooks, alerts, chat messages) into your session so the model can react to things happening outside the terminal. rness implements Claude Code's `claude/channel` contract.

Source: [`flavors/default/plugins/channels.lua`](../../flavors/default/plugins/channels.lua), enabled by default and inert until a server opts in.

## Opt in

Opt-in is per server, in a post-mount Lua plugin:

```lua
rness.mcp.connect {
  name = "ci",
  command = "node", args = { "ci-channel.js" },
  channel = true,
}
```

Without `channel = true` a server's channel notifications are ignored.

## What the server does

- Declares `capabilities.experimental["claude/channel"] = {}` in its `initialize` result. A server without it is listed (`channel_ready` with `channel = false`) and its events are dropped. `claude/channel/permission` (see [Permission relay](#permission-relay)) and `instructions` are read too. A capability counts as declared when its value is an object (`{}`) or `true`; `false`/`null` mean not declared.
- Sends `notifications/claude/channel` with `{ content = string, meta? = { key = string } }`. Meta keys must be identifiers (letters, digits, underscore); other keys and non-string values are dropped silently. Sizes are capped.

## What the model sees

```
<channel source="ci" severity="high">
build failed on main
</channel>
```

`source` is the server name (meta cannot override it). Meta keys are sorted, values are escaped (`& " < >`), and a literal `</channel` in the content is neutralized. The message is stored with source `channel {server}` (shown as "Channel" in the TUI). It is never run as a slash command or expanded as a skill.

The server's `instructions` reach the model as the context block `channels` (see `rness.context.ensure`) while it is connected.

## Delivery

The target is the session the host shows (hook `session_focus`; follows TUI session switches). Events that arrive before any session is focused are buffered.

- Idle session: the event starts a turn.
- Running session, `delivery = "queue"` (default): events are held and delivered together as **one** message when the session goes idle.
- Running session, `delivery = "steer"`: the event joins the running turn at its next step boundary.
- A busy session (compaction, command, reload) is retried on the next tick.

```lua
rness.channels = { delivery = "queue", max_buffer = 100, tick_seconds = 2 } -- above plugins.setup
```

The buffer holds at most `max_buffer` events (oldest dropped with a warning).

`/channels` lists channel servers, their capability state (including whether the permission relay is on), buffered events and the store path.

## Buffer persistence

Buffered events (not yet delivered) are durable:

- Every change is written through to `~/.rness/channels/buffer.json` (temp file + rename). An empty buffer removes the file.
- When the plugin starts it loads the file; the events are delivered to the session shown after a restart or crash, in one message, and then removed from the file. Nothing is delivered twice by design; a crash between the send and the file update can repeat one batch (at-least-once).
- Entries older than `ttl_seconds` (default 24 h, `0` = never) are dropped on load and on every tick. `max_buffer` is enforced on load too (newest kept).
- An unreadable or malformed file is moved to `buffer.json.corrupt` and the buffer starts empty; malformed entries inside a good file are skipped. A write failure is logged and never blocks delivery.
- Events steered straight into a running turn are never buffered, so they are not stored.
- Plugin hot reload keeps the live buffer; the file is read once per process.
- Use one rness process per store directory: two processes would overwrite each other's file.

```lua
rness.channels = {
  persist = true,                       -- false: memory only
  ttl_seconds = 86400,
  dir = "/home/me/.rness/channels",     -- store directory
}
```

## Permission relay

When a tool call needs approval and a connected channel server declared `capabilities.experimental["claude/channel/permission"]`, the server also receives the prompt so you can answer from your phone or chat:

1. rness sends `notifications/claude/channel/permission_request` with `{ request_id, tool_name, description, input_preview }`.
   - `request_id`: five lowercase letters (a–z without `l`), unique per prompt for the life of the process.
   - `description`: the model's `description` argument when present (Bash), else `Run shell command` for Bash or `Use the <tool> tool`.
   - `input_preview`: the arguments as JSON-shaped text. Each top-level field is capped at 3,500 code points (`⋯ N code points elided ⋯`), unserializable values show `(value unserializable)`. Text is sanitized for a remote approver: bidi overrides, zero-width and control characters are removed or folded, quote/angle-bracket lookalikes become ASCII, and recognizable credentials (`sk-…`, `ghp_…`, `AKIA…`, …) become `[REDACTED]`. The local prompt is not altered.
2. The server answers with `notifications/claude/channel/permission` `{ request_id, behavior = "allow" | "deny" }`.
3. The local prompt (TUI, ACP, HTTP) stays open. **The first answer wins**; the other is closed: a remote verdict closes the local prompt (the TUI overlay disappears), a local answer withdraws the remote request.

Rules:

- Only servers connected with `channel = true` that declared the capability are asked; others get nothing, and their verdicts are ignored.
- A verdict applies to that one call. An unknown, stale, duplicate or malformed verdict (or one from a server that was not asked) is ignored. It never affects later prompts.
- A server that reconnects mid-request is sent the open requests again (same id).
- Only tool-approval prompts relay; project-trust and MCP-consent dialogs do not.
- Opt out with `rness.channels = { permission_relay = false }` (nothing is sent, verdicts are ignored).
- Anyone who can reply through the channel can approve tool use in your session. Servers must authenticate senders before declaring the capability.

How it works: the engine's approval seam (`Approvals::set_relay`) races an optional relay future against the local answerer. `api/approval.rs` mounts a relay that fires the `approval_open`/`approval_close` hooks (only while a handler is registered) and exposes `rness.approval.resolve(ticket, "allow"|"deny")`; `channels.lua` does the rest.

## Lua surface

| API | Purpose |
|---|---|
| `rness.mcp.connect{..., channel = true}` | Opt a server in |
| hook `channel_ready {server, channel, permission, instructions?}` | Every (re)initialize of an opted-in server |
| hook `channel {server, content, meta}` | A validated event |
| hook `channel_permission {server, request_id, behavior}` | A validated permission verdict from a server that declared the capability |
| hook `approval_open {ticket, session, call, tool, args, reason?}` | A tool approval question opened (`args` bounded to 16 KiB per field) |
| hook `approval_close {ticket, session, call}` | That question ended, however it was answered |
| `rness.approval.resolve(ticket, "allow"\|"deny")` | Answer an open question; `false` if it already ended |
| hook `session_focus {session}` | The session this host shows (startup, TUI switch) |
| `rness.session.channel(id, server, text, {steer=bool})` | Deliver text as a channel event: `"started"`, `"queued"`, … |
| `rness.mcp.notify(name, method, params?)` | Send a client notification to a server |
| `rness.mcp.status()` rows | Gain `channel` |

## Notes

- Sender gating is the server's job, as in Claude Code: an ungated channel is a prompt-injection path.
