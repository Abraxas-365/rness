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

- Declares `capabilities.experimental["claude/channel"] = {}` in its `initialize` result. A server without it is listed (`channel_ready` with `channel = false`) and its events are dropped. `claude/channel/permission` and `instructions` are read too.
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

The buffer holds at most `max_buffer` events (oldest dropped with a warning) and lives in memory only.

`/channels` lists channel servers, their capability state and buffered events.

## Lua surface

| API | Purpose |
|---|---|
| `rness.mcp.connect{..., channel = true}` | Opt a server in |
| hook `channel_ready {server, channel, permission, instructions?}` | Every (re)initialize of an opted-in server |
| hook `channel {server, content, meta}` | A validated event |
| hook `session_focus {session}` | The session this host shows (startup, TUI switch) |
| `rness.session.channel(id, server, text, {steer=bool})` | Deliver text as a channel event: `"started"`, `"queued"`, … |
| `rness.mcp.notify(name, method, params?)` | Send a client notification to a server |
| `rness.mcp.status()` rows | Gain `channel` |

## Not supported yet

- Permission relay (`claude/channel/permission`): the capability is reported (`permission = true`) but no tool-approval prompt is forwarded to the server.
- Sender gating is the server's job, as in Claude Code: an ungated channel is a prompt-injection path.
