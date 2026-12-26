//! rness.session — the engine's SessionService surfaced to Lua.
//!
//! Injected AFTER the kernel mounts (the VM boots first), and
//! re-injected into every fresh VM after a hot reload — see
//! [`crate::plugin_host`]. Calls run on the VM actor thread; `send`
//! spawns the turn burst, so the tokio runtime handle captured at
//! install time is entered around it.
//!
//!   rness.session.list()            -> { id, ... }
//!   rness.session.recent([{workspace=}]) -> { {id=, workspace=, parent=,
//!     updated_ms=}, ... } (top-level, most recently active first)
//!   rness.session.workspace(id)     -> string|nil
//!   rness.session.phase(id)         -> "idle" | "running"
//!   rness.session.title(id)         -> string|nil (get current title)
//!   rness.session.title(id, text[, source]) -> string (set; "user" pins,
//!     "model" unpins)
//!   rness.session.title_info(id)    -> { title=, source= } | nil
//!   rness.session.offer_title(id, text, "model"|"fallback"[, max_bytes])
//!     -> bool (automatic title under pin rules; normalized)
//!   rness.session.prompts(id)       -> { text, ... } (human prompts)
//!   rness.session.notify(id, text)  -> nil (ephemeral notice to viewers;
//!     works from tasks, hooks and timers; not logged)
//!   rness.session.send(id, text)    -> "started"|"queued"|"logged"
//!   rness.session.steer(id, text)   -> "started"|"queued" (joins the running
//!     turn at its next step boundary; starts a turn when idle)
//!   rness.session.fork(id)          -> child id
//!   rness.session.transcript(id)    -> { {role=, text=}, ... }
//!   rness.session.usage(id)         -> { input=, output= } (context tokens)
//!   rness.session.config(id[, cfg]) -> { reasoning=? } (get; with cfg: set —
//!     durable request/config event, resume remembers it)
//!   rness.session.compact(id, keep) -> { shadowed=, summary= } (blocks)
//!   rness.session.prune(id, opts)   -> pruned count (deterministic, instant)
//!     opts = { threshold=, head=, tail=, keep_turns= } (all required — no
//!     hidden defaults; dsh reference: 8192/4096/1024/2)

use mlua::LuaSerdeExt;
use std::sync::Arc;

use crate::json_guard::LuaJsonExt;
use mlua::{Lua, Table};
use rness_engine::inbox::{Disposition, Phase};
use rness_engine::service::SessionService;
use rness_protocol::events::{ContentPart, UserIntent};

/// Private, single-use handoff; no Lua values cross onto the binding runtime.
pub(crate) type CommandFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send>>;
pub(crate) struct CommandYield(pub(crate) CommandFuture);
impl mlua::UserData for CommandYield {}

pub(crate) struct SearchRequest(
    pub(crate)  std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send>,
    >,
);
impl mlua::UserData for SearchRequest {}

/// Yield from Lua rather than through a non-yieldable Rust callback frame.
pub(crate) fn command_yield_wrapper(
    lua: &Lua,
    prepare: mlua::Function,
) -> mlua::Result<mlua::Function> {
    lua.load(
        r#"
        local prepare = ...
        local yield, raise = coroutine.yield, error
        return function(...)
            local ok, result = yield(prepare(...))
            if not ok then raise(result, 0) end
            return result
        end
    "#,
    )
    .call(prepare)
}

fn err(e: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(e.to_string())
}

pub fn install(
    lua: &Lua,
    rness: &Table,
    sessions: Arc<SessionService>,
    rt: tokio::runtime::Handle,
) -> Result<(), mlua::Error> {
    let images = lua.create_table()?;
    let image_service = sessions.clone();
    images.set(
        "configure",
        lua.create_function(move |lua, options: Table| {
            let update: serde_json::Value = lua.from_value_guarded(mlua::Value::Table(options))?;
            let policy = image_service.image_policy(Some(update)).map_err(err)?;
            lua.to_value(&policy)
        })?,
    )?;
    let image_service = sessions.clone();
    images.set(
        "policy",
        lua.create_function(move |lua, ()| {
            lua.to_value(&image_service.image_policy(None).map_err(err)?)
        })?,
    )?;
    let image_service = sessions.clone();
    images.set(
        "processor",
        lua.create_function(move |_, (version, source): (String, Option<String>)| {
            let Some(source) = source else {
                return image_service.set_image_processor(None).map_err(err);
            };
            // A separate bounded VM avoids re-entering the retained plugin VM from
            // provider workers. Source evaluates to function(metadata, encoded_bytes).
            let vm = Lua::new();
            vm.set_memory_limit(128 * 1024 * 1024)?;
            vm.set_hook(mlua::HookTriggers::new().every_nth_instruction(10000), {
                let budget = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                move |_, _| {
                    if budget.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 1000 {
                        return Err(err("image processor instruction limit exceeded"));
                    }
                    Ok(mlua::VmState::Continue)
                }
            });
            let _: mlua::Function = vm.load(&source).eval()?;
            image_service
                .set_image_processor(Some((
                    version,
                    Arc::new(move |reference, bytes| {
                        let vm = Lua::new();
                        vm.set_memory_limit(128 * 1024 * 1024)
                            .map_err(|e| e.to_string())?;
                        let started = std::time::Instant::now();
                        vm.set_hook(
                            mlua::HookTriggers::new().every_nth_instruction(10000),
                            move |_, _| {
                                if started.elapsed() > std::time::Duration::from_secs(2) {
                                    return Err(err("image processor deadline exceeded"));
                                }
                                Ok(mlua::VmState::Continue)
                            },
                        );
                        let callback: mlua::Function =
                            vm.load(&source).eval().map_err(|e| e.to_string())?;
                        let metadata = vm.to_value(reference).map_err(|e| e.to_string())?;
                        let data = vm.create_string(bytes).map_err(|e| e.to_string())?;
                        let output: mlua::String =
                            callback.call((metadata, data)).map_err(|e| e.to_string())?;
                        Ok(output.as_bytes().to_vec())
                    }),
                )))
                .map_err(err)
        })?,
    )?;
    rness.set("images", images)?;
    let session = lua.create_table()?;

    // Trusted plugin API, not a model tool. Each plugin instance owns its
    // provider; dropping the returned function releases the SQLite connection.
    // Creating the function performs no filesystem operations.
    let search_service = Arc::clone(&sessions);
    let search_rt = rt.clone();
    session.set(
        "sqlite_search_provider",
        lua.create_function(move |lua, ()| {
            let sessions = Arc::clone(&search_service);
            // Separate versioned filename: earlier indexes are left alone.
            let path = sessions
                .store()
                .root()
                .join(rness_engine::session_search::INDEX_FILE_NAME);
            let provider = Arc::new(std::sync::Mutex::new(
                rness_engine::session_search::SqliteSessionSearch::new(path),
            ));
            let runtime = search_rt.clone();
            let prepare = lua.create_function(
                move |lua, (caller, operation, args): (String, String, Table)| {
                    let request: rness_engine::session_search::QueryRequest =
                        lua.from_value_guarded(mlua::Value::Table(args))?;
                    let sessions = sessions.clone();
                    let provider = provider.clone();
                    let runtime = runtime.clone();
                    // Present while a tool coroutine runs (set by resume_tool).
                    // A child token: the drop guard must never cancel the turn.
                    let cancel = lua
                        .app_data_ref::<tokio_util::sync::CancellationToken>()
                        .map(|cancel| cancel.child_token())
                        .unwrap_or_default();
                    Ok(SearchRequest(Box::pin(async move {
                        // Abandoning the wait (Ctrl-C) also stops the worker.
                        let _stop = cancel.clone().drop_guard();
                        runtime
                            .spawn_blocking(move || {
                                // Do not queue unbounded blocking workers behind one index.
                                let mut provider = provider.try_lock().map_err(|_| {
                                    "session search busy; retry shortly".to_string()
                                })?;
                                provider
                                    .execute_cancellable(
                                        sessions.store(),
                                        &caller,
                                        &operation,
                                        request,
                                        &cancel,
                                    )
                                    .map_err(|e| e.to_string())
                            })
                            .await
                            .map_err(|e| e.to_string())?
                    })))
                },
            )?;
            command_yield_wrapper(lua, prepare)
        })?,
    )?;

    // Owned registration with cleanup on unload or failed plugin load.
    session.set(
        "register_search_provider",
        lua.create_function(|lua, provider: mlua::Function| {
            let globals = lua.globals();
            let owner: Table = globals.get("__rness_load_owner")?;
            if globals
                .get::<Option<mlua::Function>>("__rness_search_provider")?
                .is_some()
            {
                return Err(err("session search provider already registered"));
            }
            globals.set("__rness_search_provider", provider.clone())?;
            let cleanup = lua.create_function(move |lua, ()| {
                let current = lua
                    .globals()
                    .get::<Option<mlua::Function>>("__rness_search_provider")?;
                if current.is_some_and(|current| current.to_pointer() == provider.to_pointer()) {
                    lua.globals()
                        .set("__rness_search_provider", mlua::Value::Nil)?;
                }
                Ok(true)
            })?;
            owner.push(cleanup.clone())?;
            globals
                .get::<Table>("__rness_loading_hooks")?
                .push(cleanup)?;
            Ok(())
        })?,
    )?;
    session.set(
        "search_provider",
        lua.create_function(|lua, ()| {
            lua.globals()
                .get::<Option<mlua::Function>>("__rness_search_provider")?
                .ok_or_else(|| err("enable a session search provider plugin first"))
        })?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "model_capabilities",
        lua.create_function(move |lua, selection: Table| {
            let selection = lua.from_value_guarded(mlua::Value::Table(selection))?;
            lua.to_value(&s.model_capabilities(&selection))
        })?,
    )?;
    let s = Arc::clone(&sessions);
    session.set(
        "model_names",
        lua.create_function(move |lua, ()| lua.to_value(&s.model_names()))?,
    )?;
    let s = Arc::clone(&sessions);
    session.set(
        "profiles",
        lua.create_function(move |lua, ()| lua.to_value(&s.profile_names()))?,
    )?;
    let s = Arc::clone(&sessions);
    session.set(
        "profile_config",
        lua.create_function(move |lua, (name, provider): (String, Option<String>)| {
            lua.to_value(&s.profile_config(&name, provider.as_deref()).map_err(err)?)
        })?,
    )?;
    let s = Arc::clone(&sessions);
    session.set(
        "plan",
        lua.create_function(move |lua, (id, active): (String, Option<bool>)| {
            if let Some(active) = active {
                s.select_plan(&id, active).map_err(err)?;
            }
            lua.to_value(&s.plan(&id).map_err(err)?)
        })?,
    )?;
    let s = Arc::clone(&sessions);
    session.set(
        "tasks",
        lua.create_function(move |lua, id: String| lua.to_value(&s.tasks(&id).map_err(err)?))?,
    )?;
    let s = Arc::clone(&sessions);
    session.set(
        "agent",
        lua.create_function(move |lua, (id, name): (String, Option<String>)| {
            if let Some(name) = name {
                s.select_agent(&id, &name).map_err(err)?;
            }
            lua.to_value(&s.config(&id).map_err(err)?.agent)
        })?,
    )?;

    // `rness.session.title(id, text[, source[, max_bytes]])` — source
    // defaults to "user" (pinned); "model" re-lets automatic titles replace
    // it (unpin). `max_bytes` caps the stored title (default 80, ≤ 200).
    let s = Arc::clone(&sessions);
    session.set(
        "title",
        lua.create_function(
            move |_,
                  (id, new_title, source, max_bytes): (
                String,
                Option<String>,
                Option<String>,
                Option<usize>,
            )| {
                if let Some(title) = new_title {
                    let source = match source.as_deref() {
                        None | Some("user") => rness_protocol::events::TitleSource::User,
                        Some("model") => rness_protocol::events::TitleSource::Model,
                        Some(other) => {
                            return Err(err(format!("unknown title source '{other}' (user|model)")))
                        }
                    };
                    let max_bytes = max_bytes.unwrap_or(rness_engine::titles::DEFAULT_MAX_BYTES);
                    s.set_title(&id, title, source, max_bytes).map_err(err)?;
                }
                s.title(&id).map_err(err)
            },
        )?,
    )?;

    // `rness.session.title_info(id)` → `{ title, source }` or nil.
    let s = Arc::clone(&sessions);
    session.set(
        "title_info",
        lua.create_function(move |lua, id: String| {
            let info = s.title_with_source(&id).map_err(err)?;
            lua.to_value(
                &info
                    .map(|(title, source)| serde_json::json!({ "title": title, "source": source })),
            )
        })?,
    )?;

    // `rness.session.prompts(id)` → { text, ... }: the human-typed prompts,
    // oldest first (own log; injected/hook/job messages excluded).
    let s = Arc::clone(&sessions);
    session.set(
        "prompts",
        lua.create_function(move |_, id: String| s.human_prompts(&id).map_err(err))?,
    )?;

    // `rness.session.notify(id, text)`: an ephemeral notice for whoever is
    // viewing the session (TUI notice, SSE `notice` frame). Not logged.
    let s = Arc::clone(&sessions);
    session.set(
        "notify",
        lua.create_function(move |_, (id, text): (String, String)| {
            s.notify(&id, &text).map_err(err)
        })?,
    )?;

    // `rness.session.offer_title(id, text, source[, max_bytes])` → accepted:
    // an automatic title under the pin rules ("model" never replaces a
    // user title; "fallback" only fills an untitled session).
    let s = Arc::clone(&sessions);
    session.set(
        "offer_title",
        lua.create_function(
            move |_, (id, title, source, max_bytes): (String, String, String, Option<usize>)| {
                let source = match source.as_str() {
                    "model" => rness_protocol::events::TitleSource::Model,
                    "fallback" => rness_protocol::events::TitleSource::Fallback,
                    other => {
                        return Err(err(format!(
                            "offer_title source must be model|fallback, got '{other}'"
                        )))
                    }
                };
                let max = max_bytes.unwrap_or(rness_engine::titles::DEFAULT_MAX_BYTES);
                s.offer_title(&id, title, source, max).map_err(err)
            },
        )?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "list",
        lua.create_function(move |_, ()| s.list().map_err(err))?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "list_roots",
        lua.create_function(move |_, ()| s.list_roots().map_err(err))?,
    )?;

    // `rness.session.recent([{ workspace = path }])` → user-created
    // sessions, most recently active first: `{ id, workspace, parent,
    // updated_ms }`. `workspace` limits it to one project; `workspace(id)`
    // gives a session's own.
    let s = Arc::clone(&sessions);
    session.set(
        "recent",
        lua.create_function(move |lua, opts: Option<Table>| {
            let workspace = match &opts {
                Some(opts) => opts.get::<Option<String>>("workspace")?,
                None => None,
            };
            let out = lua.create_table()?;
            for (i, entry) in s
                .recent_roots(workspace.as_deref())
                .map_err(err)?
                .into_iter()
                .enumerate()
            {
                let row = lua.create_table()?;
                row.set("id", entry.id)?;
                row.set("workspace", entry.workspace)?;
                row.set("parent", entry.parent)?;
                row.set("updated_ms", entry.updated_ms)?;
                out.set(i + 1, row)?;
            }
            Ok(out)
        })?,
    )?;

    // `rness.session.workspace(id)` → the session's workspace root or nil.
    let s = Arc::clone(&sessions);
    session.set(
        "workspace",
        lua.create_function(move |_, id: String| s.store().workspace(&id).map_err(err))?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "phase",
        lua.create_function(move |_, id: String| {
            Ok(match s.phase(&id) {
                Phase::Idle => "idle",
                Phase::Running => "running",
            })
        })?,
    )?;

    let s = Arc::clone(&sessions);
    let send_rt = rt.clone();
    session.set(
        "send",
        lua.create_function(move |_, (id, text): (String, String)| {
            // send() spawns the turn burst; enter the runtime for it.
            let _guard = send_rt.enter();
            let disposition = s
                .send(&id, UserIntent::Followup, vec![ContentPart::Text { text }])
                .map_err(err)?;
            Ok(match disposition {
                Disposition::Command(_) => "command",
                Disposition::StartTurn => "started",
                Disposition::Queued => "queued",
                Disposition::LogOnly => "logged",
            })
        })?,
    )?;

    // Steer a session: a running turn receives the text at its next model-step
    // boundary (without aborting in-flight work); an idle session starts a turn.
    let s = Arc::clone(&sessions);
    let steer_rt = rt.clone();
    session.set(
        "steer",
        lua.create_function(move |_, (id, text): (String, String)| {
            let _guard = steer_rt.enter();
            let disposition = s
                .send(&id, UserIntent::Steer, vec![ContentPart::Text { text }])
                .map_err(err)?;
            Ok(match disposition {
                Disposition::Command(_) => "command",
                Disposition::StartTurn => "started",
                Disposition::Queued => "queued",
                Disposition::LogOnly => "logged",
            })
        })?,
    )?;

    // Deliver an MCP channel event (plugins/channels.lua): never parsed as a
    // slash command or skill. opts.steer joins a running turn at its next
    // step; otherwise it queues behind it. Idle sessions start a turn.
    let s = Arc::clone(&sessions);
    let channel_rt = rt.clone();
    session.set(
        "channel",
        lua.create_function(
            move |_, (id, server, text, opts): (String, String, String, Option<Table>)| {
                let steer = match &opts {
                    Some(t) => t.get::<Option<bool>>("steer")?.unwrap_or(false),
                    None => false,
                };
                let intent = if steer {
                    UserIntent::Steer
                } else {
                    UserIntent::Followup
                };
                let _guard = channel_rt.enter();
                let disposition = s.send_channel(&id, intent, text, server).map_err(err)?;
                Ok(match disposition {
                    Disposition::Command(_) => "command",
                    Disposition::StartTurn => "started",
                    Disposition::Queued => "queued",
                    Disposition::LogOnly => "logged",
                })
            },
        )?,
    )?;

    // Inject context into a session without waking its idle state. The message
    // is visible to the model on the next step but does not start a turn.
    let s = Arc::clone(&sessions);
    let inject_rt = rt.clone();
    session.set(
        "inject",
        lua.create_function(move |_, (id, text): (String, String)| {
            let _guard = inject_rt.enter();
            let disposition = s
                .send(&id, UserIntent::Inject, vec![ContentPart::Text { text }])
                .map_err(err)?;
            Ok(match disposition {
                Disposition::Command(_) => "command",
                Disposition::StartTurn => "started",
                Disposition::Queued => "queued",
                Disposition::LogOnly => "logged",
            })
        })?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "fork",
        lua.create_function(move |_, id: String| s.fork(&id, None).map_err(err))?,
    )?;

    // Branch queries — the DAG view over the store.
    let s = Arc::clone(&sessions);
    session.set(
        "parent",
        lua.create_function(
            move |lua, id: String| match s.store().parent(&id).map_err(err)? {
                None => Ok(mlua::Value::Nil),
                Some(fork) => {
                    let t = lua.create_table()?;
                    t.set("session", fork.session)?;
                    t.set("at", fork.at)?;
                    Ok(mlua::Value::Table(t))
                }
            },
        )?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "children",
        lua.create_function(move |lua, id: String| {
            let kids = s.store().children(&id, None).map_err(err)?;
            let out = lua.create_table()?;
            for k in kids {
                let t = lua.create_table()?;
                t.set("session", k.session)?;
                t.set("at", k.at)?;
                out.push(t)?;
            }
            Ok(out)
        })?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "ancestry",
        lua.create_function(move |lua, id: String| {
            let hops = s.store().ancestry(&id).map_err(err)?;
            let out = lua.create_table()?;
            for h in hops {
                let t = lua.create_table()?;
                t.set("session", h.session)?;
                t.set("forked_at", h.forked_at)?;
                out.push(t)?;
            }
            Ok(out)
        })?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "transcript",
        lua.create_function(move |lua, id: String| {
            use rness_engine::session::projection::TranscriptItem;
            let transcript = s.transcript(&id).map_err(err)?;
            let items = lua.create_table()?;
            for item in &transcript.items {
                let (role, text) = match item {
                    TranscriptItem::User { content, .. } => ("user", text_of(content)),
                    TranscriptItem::Assistant { content, .. } => ("assistant", text_of(content)),
                    TranscriptItem::Tool { result, .. } => ("tool", result.output.clone()),
                    TranscriptItem::Compaction { summary, .. } => ("summary", summary.clone()),
                    TranscriptItem::Attempt { .. } => continue,
                };
                let entry = lua.create_table()?;
                entry.set("role", role)?;
                entry.set("text", text)?;
                items.push(entry)?;
            }
            Ok(items)
        })?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "usage",
        lua.create_function(move |lua, id: String| {
            // Incremental: folds only new log lines, never copies the history
            // (this runs after every step from the statusline).
            let usage = s.store().usage_summary(&id).map_err(err)?;
            let t = lua.create_table()?;
            let latest = usage.latest;
            t.set("input", latest.input_tokens)?;
            t.set("output", latest.output_tokens)?;
            t.set("cache_read", latest.cache_read_tokens)?;
            t.set("cache_write", latest.cache_write_tokens)?;
            t.set("turns", usage.turns)?;
            Ok(t)
        })?,
    )?;

    // rness.session.config(id)          -> { reasoning=? } (effective)
    // rness.session.config(id, {...})   -> set (durable request/config
    //   event; nil field = clear, back to the provider's default)
    let s = Arc::clone(&sessions);
    session.set(
        "config",
        lua.create_function(move |lua, (id, new): (String, Option<Table>)| {
            if let Some(new) = new {
                let config = crate::json_guard::LuaJsonExt::from_value_guarded::<
                    rness_protocol::events::CallConfig,
                >(lua, mlua::Value::Table(new))?;
                let permit = lua
                    .app_data_ref::<rness_engine::service::CommandPermit>()
                    .map(|permit| permit.clone());
                s.set_config_with_permit(&id, config, permit).map_err(err)?;
            }
            let config = s.config(&id).map_err(err)?;
            mlua::LuaSerdeExt::to_value(lua, &config)
        })?,
    )?;

    let s = Arc::clone(&sessions);
    let block_rt = rt.clone();
    session.set(
        "compact",
        lua.create_function(move |lua, (id, keep): (String, Option<usize>)| {
            // Blocks the VM thread through the summarizer request — meant
            // for explicit commands / idle hooks, same stance as
            // subagents.start.
            let report = block_rt
                .block_on(s.compact(&id, keep.unwrap_or(2)))
                .map_err(err)?;
            let t = lua.create_table()?;
            t.set("shadowed", report.shadowed)?;
            t.set("summary", report.summary)?;
            Ok(t)
        })?,
    )?;

    let s = Arc::clone(&sessions);
    session.set(
        "compaction_view",
        lua.create_function(move |lua, id: String| {
            let view = s.replay(&id).map_err(err)?.context;
            lua.to_value(&serde_json::json!({"messages": view.turns, "sources": view.sources}))
        })?,
    )?;
    let s = Arc::clone(&sessions);
    let block_rt = rt.clone();
    session.set(
        "compact_region",
        lua.create_function(move |lua, (id, opts): (String, Table)| {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Options {
                start: usize,
                end: usize,
                sources: Vec<rness_protocol::events::EventId>,
                policy: rness_engine::turn::compaction::Policy,
            }
            let opts: Options = lua.from_value_guarded(mlua::Value::Table(opts))?;
            if opts.start == 0 || opts.end < opts.start {
                return Err(err("region uses one-based inclusive message indices"));
            }
            let permit = lua
                .app_data_ref::<rness_engine::service::CommandPermit>()
                .map(|permit| permit.clone());
            let cancel = lua
                .app_data_ref::<tokio_util::sync::CancellationToken>()
                .map(|cancel| cancel.clone())
                .unwrap_or_default();
            block_rt
                .block_on(s.compact_region_with_permit(
                    &id,
                    opts.start - 1,
                    opts.end,
                    opts.sources,
                    opts.policy,
                    permit,
                    cancel,
                ))
                .map_err(err)
        })?,
    )?;

    let s = Arc::clone(&sessions);
    let prepare = lua.create_function(move |lua, (id, opts): (String, Table)| {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Options {
            start: usize,
            end: usize,
            sources: Vec<rness_protocol::events::EventId>,
            policy: rness_engine::turn::compaction::Policy,
        }
        let opts: Options = lua.from_value_guarded(mlua::Value::Table(opts))?;
        if opts.start == 0 || opts.end < opts.start {
            return Err(err("region uses one-based inclusive message indices"));
        }
        opts.policy.validate().map_err(err)?;
        let permit = lua
            .app_data_ref::<rness_engine::service::CommandPermit>()
            .map(|permit| permit.clone())
            .ok_or_else(|| err("compact_region_async requires a command"))?;
        let cancel = lua
            .app_data_ref::<tokio_util::sync::CancellationToken>()
            .map(|cancel| cancel.clone())
            .ok_or_else(|| err("compact_region_async requires command cancellation"))?;
        if cancel.is_cancelled() {
            return Err(err("command cancelled"));
        }
        let s = s.clone();
        Ok(CommandYield(Box::pin(async move {
            s.compact_region_with_permit(
                &id,
                opts.start - 1,
                opts.end,
                opts.sources,
                opts.policy,
                Some(permit),
                cancel,
            )
            .await
            .map(|v| serde_json::Value::Bool(v))
            .map_err(|e| e.to_string())
        })))
    })?;
    session.set("compact_region_async", command_yield_wrapper(lua, prepare)?)?;

    let s = Arc::clone(&sessions);
    session.set(
        "prune",
        lua.create_function(move |_, (id, opts): (String, Table)| {
            let opts = rness_engine::service::PruneOptions {
                threshold_chars: opts.get("threshold")?,
                head_chars: opts.get("head")?,
                tail_chars: opts.get("tail")?,
                keep_turns: opts.get("keep_turns")?,
            };
            s.prune_tool_results(&id, opts).map_err(err)
        })?,
    )?;

    rness.set("session", session)?;
    Ok(())
}

/// Concatenated text parts of a message (thinking/tool_use skipped).
fn text_of(content: &[ContentPart]) -> String {
    content
        .iter()
        .filter_map(|p| match p {
            ContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
