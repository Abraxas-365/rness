//! Startup-only declarations. Evaluated before any provider is constructed.
use crate::json_guard::LuaJsonExt;
use mlua::{Lua, Table};
use rness_engine::config::{ModelDeclaration, ModelRegistry, Profile};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QuestionOverlayConfig {
    pub enabled: bool,
    pub priority: i32,
    pub height: u16,
    pub title: String,
    pub ui: rness_engine::questions::QuestionUiConfig,
}
impl QuestionOverlayConfig {
    pub fn validate(&mut self) -> Result<(), String> {
        if self.height < 10
            || self.title.trim().is_empty()
            || self.title.chars().any(char::is_control)
        {
            return Err(
                "questions height must be >= 10 and title nonempty single-line text".into(),
            );
        }
        self.ui.normalize();
        self.ui.validate()
    }
}
impl Default for QuestionOverlayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            priority: 99,
            height: 20,
            title: "AskUser".into(),
            ui: Default::default(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserMapping {
    pub scope: String,
    pub key: String,
    pub action: String,
}

#[derive(Clone, Default)]
pub struct StartupConfig {
    pub lsp: Option<rness_tools::lsp::Config>,
    pub web: Option<serde_json::Value>,
    pub tool_exposure: rness_engine::tools::exposure::Exposure,
    pub compaction: BTreeMap<String, rness_engine::turn::compaction::Policy>,
    pub mappings: Vec<UserMapping>,
    pub images: rness_engine::images::ImagePolicy,
    pub image_reader: crate::runtime::ImageReaderConfig,
    pub promptbox: serde_json::Value,
    pub messagebox: serde_json::Value,
    pub permissions: BTreeMap<String, rness_engine::approval::ToolPolicy>,
    pub plugins: Vec<String>,
    pub plugin_specs: Vec<crate::loader::PluginSpec>,
    pub colorschemes: BTreeMap<String, serde_json::Value>,
    pub colorscheme: Option<String>,
    pub models: ModelRegistry,
    pub providers: BTreeMap<String, ProviderDeclaration>,
    /// Built-in sign-ins plus those declared by `providers`.
    pub login_flows: rness_providers::auth::flow::LoginFlows,
    pub stream_idle_timeouts: BTreeMap<String, u64>,
    /// Per-provider cache TTL override ("5m" or "1h"). Absent = auto.
    pub cache_ttls: BTreeMap<String, String>,
    /// Per-provider request compression ("auto", "gzip" or "off"). Absent = auto.
    pub request_compression: BTreeMap<String, String>,
    pub default_profile: Option<String>,
    pub agents: BTreeMap<String, rness_engine::config::AgentDefinition>,
    /// Generic children are disabled unless explicitly enabled at startup.
    pub allow_generic_subagents: bool,
    pub question_overlay: QuestionOverlayConfig,
    pub ask_user: bool,
    pub default_agent: Option<String>,
    pub sandbox: rness_engine::sandbox::SandboxConfig,
    pub job_retention: rness_tools::jobs::Retention,
    pub sandbox_configured: bool,
    /// Custom skill directories from `rness.skills.roots`.
    pub skill_roots: Vec<std::path::PathBuf>,
    /// `rness.workflow` — the workflow tool is registered only when this is
    /// set (opt-in; `{}` enables it with default limits).
    pub workflow: Option<rness_tools::workflow::WorkflowConfig>,
    /// `rness.terminal` — persistent terminal defaults and limits.
    pub terminal: rness_tools::terminal::TerminalConfig,
    /// `rness.system_prompt.base` — sent first in every request, before the
    /// active role's instructions. Empty (unset) sends no base text.
    pub system_prompt: String,
    /// `rness.system_prompt.section{...}` declarations, in declaration order.
    pub sections: Vec<rness_engine::prompt::PromptSection>,
    /// `rness.terminal_title` — set the terminal window title (None = on).
    pub terminal_title: Option<bool>,
    /// `rness.record_stream` — also store the timed stream of committed
    /// model outputs in the session log (default false). The recording is
    /// coalesced into chunks of at most 50 ms / 16 KiB (text byte-identical).
    pub record_stream: bool,
}

#[cfg(test)]
mod permission_tests {
    #[test]
    fn job_retention_is_bounded_by_default_and_matches_the_flavor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        for script in ["", "rness.jobs.setup {}", "rness.jobs.setup {retention={}}"] {
            std::fs::write(&path, script).unwrap();
            let policy = super::load(&path).unwrap().job_retention;
            assert_eq!(policy.max_job_bytes, 256 * 1024 * 1024);
            assert_eq!(policy.max_total_bytes, 2 * 1024 * 1024 * 1024);
            assert_eq!(policy.max_age_secs, 7 * 24 * 60 * 60);
            assert_eq!(policy.max_bash_captures, 200);
            assert_eq!(policy.cleanup_interval_secs, 60);
        }
        // Zero still opts out of each limit.
        std::fs::write(
            &path,
            "rness.jobs.setup{retention={max_job_bytes=0, max_total_bytes=0, max_age_secs=0, max_bash_captures=0}}",
        )
        .unwrap();
        let policy = super::load(&path).unwrap().job_retention;
        assert_eq!(
            (
                policy.max_job_bytes,
                policy.max_total_bytes,
                policy.max_age_secs,
                policy.max_bash_captures
            ),
            (0, 0, 0, 0)
        );
        let flavor =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../flavors/default/init.lua");
        let policy = super::load(&flavor).unwrap().job_retention;
        assert_eq!(policy.max_job_bytes, 256 * 1024 * 1024);
        assert_eq!(policy.max_total_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(policy.max_age_secs, 7 * 24 * 60 * 60);
        assert_eq!(policy.cleanup_interval_secs, 60);
    }

    #[test]
    fn job_retention_is_configurable_from_lua() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "rness.jobs.setup{retention={max_job_bytes=123, max_total_bytes=456, max_age_secs=0, cleanup_interval_secs=5}}").unwrap();
        let config = super::load(&path).unwrap();
        assert_eq!(config.job_retention.max_job_bytes, 123);
        assert_eq!(config.job_retention.max_total_bytes, 456);
        assert_eq!(config.job_retention.max_age_secs, 0);
        assert_eq!(config.job_retention.cleanup_interval_secs, 5);
        for retention in [
            "{cleanup_interval_secs=0}",
            "{max_job_bytes=-1}",
            "{typo=true}",
        ] {
            std::fs::write(&path, format!("rness.jobs.setup{{retention={retention}}}")).unwrap();
            assert!(super::load(&path).is_err());
        }
    }

    #[test]
    fn provider_headers_are_optional_and_require_string_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        let source = |extra: &str| {
            format!("rness.providers.register('test', {{protocol='openai-chat', base_url='http://localhost', auth=false, {extra}}})")
        };
        std::fs::write(&path, source("")).unwrap();
        assert!(super::load(&path).unwrap().providers["test"]
            .headers
            .is_empty());
        std::fs::write(
            &path,
            source("headers={['X-Title']='My App', ['HTTP-Referer']='https://example.com'}"),
        )
        .unwrap();
        let config = super::load(&path).unwrap();
        assert_eq!(config.providers["test"].headers["X-Title"], "My App");
        for extra in [
            "headers='secret-value'",
            "headers={['x-test']=false}",
            "headers={['x-test']={}}",
            "headers={['x-test']=123}",
            "headers={[123]='secret-value'}",
        ] {
            std::fs::write(&path, source(extra)).unwrap();
            let error = super::load(&path)
                .err()
                .expect("malformed headers must fail")
                .to_string();
            assert!(!error.contains("secret-value"), "{error}");
        }
    }

    #[test]
    fn web_configuration_registers_selected_backends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        for provider in ["exa", "perplexity", "deepseek"] {
            std::fs::write(&path, format!("rness.web = {{ fetch = {{timeout_ms=30000}}, search = {{provider='{provider}'}} }}")).unwrap();
            let startup = super::load(&path).unwrap();
            let config = serde_json::from_value(startup.web.unwrap()).unwrap();
            let registry = rness_engine::tools::ToolRegistry::default();
            rness_tools::web::register(&registry, config).unwrap();
            assert!(registry.get("web_search").is_some());
            assert!(registry.get("web_fetch").is_some());
        }
        std::fs::write(&path, "rness.web = {search={provider='brave'}}").unwrap();
        let startup = super::load(&path).unwrap();
        assert!(serde_json::from_value::<rness_tools::web::Config>(startup.web.unwrap()).is_err());
        for (proxy, ok) in [
            ("http://slot:token@proxy.internal:8741", true),
            ("socks5://proxy:1080", false),
            ("http://proxy:8741/path", false),
            ("not a url", false),
        ] {
            std::fs::write(
                &path,
                format!("rness.web = {{ search = {{provider='duckduckgo'}}, proxy = '{proxy}' }}"),
            )
            .unwrap();
            let startup = super::load(&path).unwrap();
            let config = serde_json::from_value(startup.web.unwrap()).unwrap();
            let registry = rness_engine::tools::ToolRegistry::default();
            assert_eq!(
                rness_tools::web::register(&registry, config).is_ok(),
                ok,
                "{proxy}"
            );
        }
    }
    #[test]
    fn deep_or_cyclic_config_tables_error_without_abort() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        for (src, needle) in [
            (
                "local t = {} local c = t for i = 1, 100000 do c.n = {} c = c.n end rness.web = t",
                "nesting exceeds 128",
            ),
            ("local t = {} t.self = t rness.web = t", "recursive table"),
        ] {
            std::fs::write(&path, src).unwrap();
            let error = super::load(&path).err().expect("must fail").to_string();
            assert!(error.contains(needle), "{error}");
        }
    }
    #[test]
    fn boundary_compaction_requires_explicit_valid_route_budgets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        let valid = "system_prompt='Summarize the conversation.', prompt='Preserve essential context.', threshold_tokens=1000, retain_tokens=160, summary_tokens=100, max_overflow_retries=1, max_compactions=2, prune_threshold=8192, prune_head=4096, prune_tail=1024";
        std::fs::write(
            &path,
            format!("rness.compaction = {{['test/model']={{{valid}}}}}"),
        )
        .unwrap();
        assert_eq!(
            super::load(&path).unwrap().compaction["test/model"].retain_tokens,
            160
        );
        for bad in [
            valid.replace("retain_tokens=160", "retain_tokens=1000"),
            valid.replace("summary_tokens=100", "summary_tokens=0"),
            format!("{valid}, typo=1"),
        ] {
            std::fs::write(
                &path,
                format!("rness.compaction = {{['test/model']={{{bad}}}}}"),
            )
            .unwrap();
            assert!(super::load(&path).is_err());
        }
    }

    #[test]
    fn image_reader_config_validates_limits_and_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        for script in [
            "rness.image_reader = { processing_concurrency = 0 }",
            "rness.image_reader = { processing_concurrency = 65 }",
            "rness.image_reader = { typo = 1 }",
            "rness.images = { processing_concurrency = 2 }",
        ] {
            std::fs::write(&path, script).unwrap();
            assert!(super::load(&path).is_err());
        }
    }

    #[test]
    fn compaction_profile_validates_names_and_removed_selector() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        let policy = "system_prompt='Summary',prompt='Summarize',threshold_tokens=1000,retain_tokens=100,summary_tokens=100,max_overflow_retries=1,max_compactions=1,prune_threshold=8192,prune_head=4096,prune_tail=1024";
        for declaration in [
            "{provider='test',model='summary'}",
            "{by_provider={test={model='summary'}}}",
        ] {
            std::fs::write(&path, format!("rness.profiles.declare('compact', {declaration}); rness.compaction={{default={{{policy},summary_profile='compact'}}}}")).unwrap();
            assert_eq!(
                super::load(&path).unwrap().compaction["default"]
                    .summary_profile
                    .as_deref(),
                Some("compact")
            );
        }
        for (field, expected) in [
            ("summary_profile='missing'", "unknown profile"),
            ("summary_profile=' '", "nonempty"),
            (
                "summary_selection={route='test',model='summary'}",
                "summary_selection was removed",
            ),
            ("summary_selection=false", "summary_selection was removed"),
        ] {
            std::fs::write(
                &path,
                format!("rness.compaction={{default={{{policy},{field}}}}}"),
            )
            .unwrap();
            let error = super::load(&path)
                .err()
                .expect("invalid config")
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn stream_timeouts_are_opt_in_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        assert!(super::load(&path).unwrap().stream_idle_timeouts.is_empty());
        for source in [
            "rness.providers.set_stream_idle_timeout('anthropic', -1)",
            "rness.providers.set_stream_idle_timeout('anthropic', 2147483648)",
            "rness.providers.set_stream_idle_timeout('', 500)",
        ] {
            std::fs::write(&path, source).unwrap();
            assert!(super::load(&path).is_err());
        }
        std::fs::write(
            &path,
            "rness.providers.set_stream_idle_timeout('anthropic', 500)",
        )
        .unwrap();
        assert_eq!(
            super::load(&path).unwrap().stream_idle_timeouts["anthropic"],
            500
        );
        std::fs::write(
            &path,
            "rness.providers.set_stream_idle_timeout('anthropic', 0)",
        )
        .unwrap();
        assert_eq!(
            super::load(&path).unwrap().stream_idle_timeouts["anthropic"],
            0
        );
    }

    #[test]
    fn cache_ttls_are_opt_in_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        assert!(super::load(&path).unwrap().cache_ttls.is_empty());
        for source in [
            "rness.providers.set_cache_ttl('anthropic', '30m')",
            "rness.providers.set_cache_ttl('', '1h')",
        ] {
            std::fs::write(&path, source).unwrap();
            assert!(super::load(&path).is_err());
        }
        std::fs::write(&path, "rness.providers.set_cache_ttl('anthropic', '1h')").unwrap();
        assert_eq!(super::load(&path).unwrap().cache_ttls["anthropic"], "1h");
    }

    #[test]
    fn request_compression_is_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        assert!(super::load(&path).unwrap().request_compression.is_empty());
        for source in [
            "rness.providers.set_request_compression('anthropic', 'zstd')",
            "rness.providers.set_request_compression('', 'off')",
        ] {
            std::fs::write(&path, source).unwrap();
            assert!(super::load(&path).is_err());
        }
        std::fs::write(
            &path,
            "rness.providers.set_request_compression('anthropic', 'off')",
        )
        .unwrap();
        assert_eq!(
            super::load(&path).unwrap().request_compression["anthropic"],
            "off"
        );
    }

    #[test]
    fn messagebox_all_sections_accept_supported_options() {
        use serde_json::json;
        let style = json!({"fg":"#abcdef","bg":"#123456","bold":true,"italic":false,"underline":true,"reverse":false});
        let padding = json!({"left":1,"right":2,"top":1,"bottom":2});
        let border = json!({"kind":"rounded","style":style});
        let message = json!({"visible":true,"display":"preview","preview_lines":2,"style":style,"padding":padding,"border":border,"marker":{"text":">","mode":"bar","style":"dim"},"label":{"text":"Label","style":"title"},"markdown":{"heading":style,"link":style,"quote":style,"inline_code":style,"code_block":{"style":style,"padding":padding,"show_language":true,"syntax_highlight":false}}});
        let tool = json!({"visible":false,"display":"expanded","preview_lines":3,"style":style,"padding":padding,"border":border,"spacing":1,"label":false,"header":{"visible":true,"show_name":true,"show_status":true,"show_duration":true,"style":"tool_name"},"arguments":{"visible":true,"wrap":false,"style":"dim"},"output":{"visible":true,"wrap":true,"style":"tool_output"}});
        let mut config = json!({"style":style,"padding":padding,"border":border,"spacing":1,"tool":tool,"compaction":tool,"tools":{"Read":tool},"keys":{"next_tool":false,"previous_tool":false,"toggle_tool":false,"toggle_thinking":false,"next_thinking":false,"previous_thinking":false}});
        for role in [
            "message",
            "user",
            "assistant",
            "thinking",
            "notice",
            "error",
        ] {
            config[role] = message.clone();
        }
        for state in ["running", "success", "error", "cancelled"] {
            config["tool"]["states"][state] = tool.clone();
        }
        config["keys"]["select_message"] = json!("alt+m");
        config["keys"]["toggle_hidden"] = json!("alt+i");
        config["user"]["sources"] = json!({
            "hook": {"display":"collapsed","label":{"text":"Hook"},"tags":{"time":{"visible":false},"lint":{"label":{"text":"Lint"}}}},
            "instructions": {"display":"collapsed"},
            "job": {"label":{"text":"Job","style":"tool_name"}},
            "agent": {"label":{"text":"Agent","style":"tool_name"}},
            "external": {"visible": false},
            "channel": {"label":{"text":"Channel"}}
        });
        super::validate_messagebox(&config, "messagebox", "root").unwrap();
        for bad in [
            json!({"assistant":{"sources":{"hook":{}}}}), // only under user
            json!({"user":{"sources":{"bogus":{}}}}),     // unknown kind
            json!({"user":{"sources":{"job":{"tags":{}}}}}), // tags only under hook
            json!({"user":{"sources":{"hook":{"sources":{}}}}}), // no nesting
            json!({"user":{"sources":{"hook":{"tags":{"x":{"visible":"no"}}}}}}),
        ] {
            assert!(
                super::validate_messagebox(&bad, "messagebox", "root").is_err(),
                "{bad}"
            );
        }
        for action in [
            "selection_previous",
            "selection_next",
            "selection_scroll_up",
            "selection_scroll_down",
            "selection_copy",
            "selection_editor",
            "selection_toggle",
            "selection_stop",
            "selection_close",
        ] {
            for value in [json!("ctrl+f"), json!(false)] {
                config["keys"][action] = value;
                super::validate_messagebox(&config, "messagebox", "root").unwrap();
            }
            config["keys"][action] = json!(42);
            assert!(super::validate_messagebox(&config, "messagebox", "root").is_err());
            config["keys"][action] = json!(false);
        }
        config["selection"] = json!({"style":{"bg":"#504945"},"marker":{"text":"▎","style":{"fg":"#83a598","bold":true}}});
        super::validate_messagebox(&config, "messagebox", "root").unwrap();
        config["selection"]["marker"]["text"] = json!("\n");
        assert!(super::validate_messagebox(&config, "messagebox", "root").is_err());
        config["selection"]["marker"] = json!(false);
        config["editor"] = json!(["nvim", "-n"]);
        super::validate_messagebox(&config, "messagebox", "root").unwrap();
        for budget in [0, 8 * 1024 * 1024, 1024 * 1024 * 1024] {
            config["cache_bytes"] = json!(budget);
            super::validate_messagebox(&config, "messagebox", "root").unwrap();
        }
        for invalid in [json!(-1), json!(1.5), json!("1024"), json!(1073741825u64)] {
            let mut bad = config.clone();
            bad["cache_bytes"] = invalid;
            assert!(super::validate_messagebox(&bad, "messagebox", "root").is_err());
        }
        for section in ["tool", "message", "user"] {
            let mut bad = config.clone();
            bad[section]["visible"] = json!("false");
            assert!(super::validate_messagebox(&bad, "messagebox", "root").is_err());
        }
    }

    #[test]
    fn messagebox_configuration_separates_functions_and_validates_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(
            &path,
            r##"
            rness.ui.messagebox = {
                padding={left=1}, user={style={fg='#ebdbb2',bg='#3c3836'},marker=false},
                tool={display='preview',preview_lines=8},
                tools={Read={render=function() return nil end,style='tool_output'}},
            }
        "##,
        )
        .unwrap();
        let config = super::load(&path).unwrap();
        assert_eq!(config.messagebox["user"]["style"]["bg"], "#3c3836");
        assert!(config.messagebox["tools"]["Read"].get("render").is_none());
        for source in [
            "rness.ui.messagebox={padding={left=-1}}",
            "rness.ui.messagebox={tool={collapsed=true}}",
            "rness.ui.messagebox={compaction={collapsed=true}}",
            "rness.ui.messagebox={tools={Read={render=3}}}",
            "rness.ui.messagebox={user={style={unknown=true}}}",
            "rness.ui.messagebox={keys={surprise='ctrl+x'}}",
        ] {
            std::fs::write(&path, source).unwrap();
            assert!(super::load(&path).is_err(), "{source}");
        }
    }

    #[test]
    fn agents_monitor_options_load_and_reject_invalid_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(
            &path,
            r#"rness.ui.messagebox = { agents = {
            keys = { back = "q", list_up = { "k", "ctrl+p" }, toggle_tool = false, show_all = false, filter = "F" },
            layout = { metadata_rows = 0, list_rows = 12, page_lines = 7 },
            list = { filter = "all", order = "oldest", group = false, recent = { secs = 600, min = 1, max = 5 } },
            text = { incoming_label = "Assignment" }, styles = { border = { fg = "red" } }
        } }"#,
        )
        .unwrap();
        let config = super::load(&path).unwrap();
        assert_eq!(config.messagebox["agents"]["keys"]["list_up"][1], "ctrl+p");
        rness_tui::theme::Theme::default()
            .validate_messagebox(&config.messagebox)
            .unwrap();
        let default_flavor =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../flavors/default/init.lua");
        let flavor = super::load(&default_flavor).unwrap();
        rness_tui::theme::Theme::default()
            .validate_messagebox(&flavor.messagebox)
            .unwrap();
        for body in [
            "keys={surprise='q'}",
            "keys={back='hyper+q'}",
            "keys={back=true}",
            "keys={back={'q', 4}}",
            "layout={page_lines=0}",
            "layout={metadata_rows=-1}",
            "layout={list_rows=1001}",
            "layout={page_lines=1.5}",
            "list={filter='bogus'}",
            "list={order='random'}",
            "list={group='yes'}",
            "list={recent={secs=-1}}",
            "list={recent={window=5}}",
            "list={surprise=true}",
            "styles={border={unknown=true}}",
            "text={title=false}",
            "text={title='bad\\nline'}",
            "unknown={}",
        ] {
            std::fs::write(&path, format!("rness.ui.messagebox={{agents={{{body}}}}}")).unwrap();
            assert!(super::load(&path).is_err(), "accepted {body}");
        }
    }

    #[test]
    fn rules_are_explicit_validated_and_replace_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(
            &path,
            "rness.permissions.set { Read = 'ask', Bash = 'deny' }",
        )
        .unwrap();
        let config = super::load(&path).unwrap();
        assert_eq!(
            config.permissions["Read"],
            rness_engine::approval::ToolPolicy::Ask
        );
        assert_eq!(
            config.permissions["Bash"],
            rness_engine::approval::ToolPolicy::Deny
        );
        for source in [
            "rness.permissions.set { Read = 'alow' }",
            "rness.permissions.set { ['*'] = 'deny' }",
        ] {
            std::fs::write(&path, source).unwrap();
            assert!(super::load(&path).is_err());
        }
        std::fs::write(
            &path,
            "rness.permissions.set { Bash = 'deny' }; rness.permissions.set {}",
        )
        .unwrap();
        assert!(super::load(&path).unwrap().permissions.is_empty());
        std::fs::write(&path, "").unwrap();
        assert!(super::load(&path).unwrap().permissions.is_empty());
    }
}

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderDeclaration {
    pub protocol: String,
    pub base_url: String,
    pub auth: ProviderAuth,
    #[serde(default, deserialize_with = "deserialize_provider_headers")]
    pub headers: BTreeMap<String, String>,
    /// Named account to use by default (e.g. "work"). When absent, the
    /// unnamed default credential is used; `--account` overrides this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_account: Option<String>,
}

fn deserialize_provider_headers<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    // serde's normal type errors can echo secret values from malformed input.
    serde::Deserialize::deserialize(deserializer).map_err(|_| {
        serde::de::Error::custom(
            "provider headers must be a table of string names and string values",
        )
    })
}

#[derive(Clone)]
pub enum ProviderAuth {
    Disabled(bool),
    Store {
        credential: String,
    },
    Env {
        env: String,
    },
    /// The credential-store entry of an OAuth sign-in. `declared` when the
    /// sign-in is described right here instead of being a built-in one.
    OAuth {
        oauth: String,
        declared: Option<Box<rness_providers::auth::declared::OAuthDeclaration>>,
    },
}

impl<'de> serde::Deserialize<'de> for ProviderAuth {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use rness_providers::auth::declared::OAuthDeclaration;
        use serde::de::Error;
        use serde_json::Value;
        let value = Value::deserialize(deserializer)?;
        if let Value::Bool(enabled) = value {
            return Ok(Self::Disabled(enabled));
        }
        let name = |key: &str| value[key].as_str().map(String::from);
        if let Some(credential) = name("credential") {
            return Ok(Self::Store { credential });
        }
        if let Some(env) = name("env") {
            return Ok(Self::Env { env });
        }
        if let Some(oauth) = name("oauth") {
            return Ok(Self::OAuth {
                oauth,
                declared: None,
            });
        }
        if value["oauth"].is_object() {
            let spec = OAuthDeclaration::deserialize(&value["oauth"])
                .map_err(|e| D::Error::custom(format!("auth.oauth: {e}")))?;
            return Ok(Self::OAuth {
                oauth: spec.id.clone(),
                declared: Some(Box::new(spec)),
            });
        }
        Err(D::Error::custom(
            "auth must be false or a table with env or credential (a string) \
             or oauth (a string or a table)",
        ))
    }
}

/// Monitor-only options ride the existing messagebox configuration broadcast.
fn validate_agents_monitor(value: &serde_json::Value, path: &str) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{path} must be a table"))?;
    for (section, values) in object {
        if !matches!(
            section.as_str(),
            "keys" | "layout" | "text" | "styles" | "list"
        ) {
            return Err(format!("invalid agents option: {path}.{section}"));
        }
        let values = values
            .as_object()
            .ok_or_else(|| format!("{path}.{section} must be a table"))?;
        for (key, value) in values {
            let field = format!("{path}.{section}.{key}");
            let valid = match section.as_str() {
                "keys" => {
                    let known = matches!(
                        key.as_str(),
                        "back"
                            | "previous_agent"
                            | "next_agent"
                            | "list_up"
                            | "list_down"
                            | "open_detail"
                            | "filter"
                            | "show_all"
                            | "metadata_up"
                            | "metadata_down"
                            | "page_up"
                            | "page_down"
                            | "follow"
                            | "scroll_up"
                            | "scroll_down"
                            | "toggle_tool"
                    );
                    let chord = |v: &serde_json::Value| {
                        v.as_str()
                            .is_some_and(|s| rness_kernel::presentation::canonical_chord(s).is_ok())
                    };
                    known
                        && (value == false
                            || chord(value)
                            || value
                                .as_array()
                                .is_some_and(|keys| !keys.is_empty() && keys.iter().all(chord)))
                }
                "layout" => {
                    let min = if key == "metadata_rows" { 0 } else { 1 };
                    matches!(
                        key.as_str(),
                        "list_rows"
                            | "metadata_rows"
                            | "wheel_lines"
                            | "page_lines"
                            | "metadata_scroll_lines"
                    ) && value.as_u64().is_some_and(|n| (min..=1000).contains(&n))
                }
                "text" => {
                    matches!(
                        key.as_str(),
                        "title"
                            | "empty"
                            | "waiting"
                            | "incoming_label"
                            | "following"
                            | "paused"
                            | "paused_new"
                            | "section_running"
                            | "section_recent"
                            | "section_finished"
                            | "empty_active"
                            | "empty_recent"
                            | "older_hidden"
                            | "finished_hidden"
                            | "ago"
                            | "status_finished"
                    ) && value
                        .as_str()
                        .is_some_and(|s| s.len() <= 256 && !s.chars().any(char::is_control))
                }
                "styles" => {
                    matches!(
                        key.as_str(),
                        "frame" | "border" | "heading" | "hint" | "section" | "task" | "selected"
                    ) && validate_messagebox(
                        &serde_json::json!({"style": value}),
                        &field,
                        "message",
                    )
                    .is_ok()
                }
                "list" => match key.as_str() {
                    "filter" => value
                        .as_str()
                        .is_some_and(|s| matches!(s, "active" | "recent" | "all")),
                    "order" => value
                        .as_str()
                        .is_some_and(|s| matches!(s, "newest" | "oldest")),
                    "group" => value.is_boolean(),
                    "recent" => value.as_object().is_some_and(|recent| {
                        recent.iter().all(|(name, n)| {
                            let max = if name == "secs" { 365 * 86_400 } else { 1000 };
                            matches!(name.as_str(), "secs" | "min" | "max")
                                && n.as_u64().is_some_and(|n| n <= max)
                        })
                    }),
                    _ => false,
                },
                _ => false,
            };
            if !valid {
                return Err(format!("invalid agents option: {field}"));
            }
        }
    }
    Ok(())
}

fn validate_messagebox(value: &serde_json::Value, path: &str, section: &str) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{path} must be a table"))?;
    for (key, value) in object {
        let field = format!("{path}.{key}");
        if section == "root" && key == "agents" {
            validate_agents_monitor(value, &field)?;
            continue;
        }
        let child = match (section, key.as_str()) {
            ("root", "message" | "user" | "assistant" | "thinking" | "notice" | "error") => {
                Some("message")
            }
            ("root", "tool" | "compaction") => Some("tool"),
            ("root", "tools") => Some("tools"),
            ("root", "selection") => Some("selection"),
            ("selection", "marker") if value != false => Some("selection_marker"),
            ("root", "keys") => Some("keys"),
            ("tools", _) => Some("tool"),
            ("root" | "message" | "tool" | "code", "padding") => Some("padding"),
            ("root" | "message" | "tool", "border") => Some("border"),
            ("message", "marker" | "label") | ("tool", "label") if value != false => {
                Some(if key == "marker" { "marker" } else { "label" })
            }
            ("message", "markdown") => Some("markdown"),
            // Per-source overrides for injected user-role messages:
            // `user.sources.<kind>`, `user.sources.hook.tags.<tag>` and
            // `user.sources.context.names.<name>` only.
            ("message", "sources") if path.ends_with(".user") && !path.contains(".sources.") => {
                Some("sources")
            }
            (
                "sources",
                "hook" | "instructions" | "context" | "job" | "agent" | "external" | "channel",
            ) => Some("message"),
            ("message", "tags") if path.ends_with(".sources.hook") => Some("tags"),
            ("message", "names") if path.ends_with(".sources.context") => Some("tags"),
            ("tags", _) => Some("message"),
            ("markdown", "code_block") => Some("code"),
            ("tool", "header") => Some("header"),
            ("tool", "arguments" | "output") => Some("output"),
            ("tool", "states") => Some("states"),
            ("states", "running" | "success" | "error" | "cancelled") => Some("tool"),
            _ => None,
        };
        if let Some(child) = child {
            validate_messagebox(value, &field, child)?;
            continue;
        }
        let valid = match (section, key.as_str()) {
            (
                "root" | "selection" | "selection_marker" | "message" | "tool" | "border"
                | "marker" | "label" | "header" | "output" | "code",
                "style",
            )
            | ("markdown", "heading" | "link" | "quote" | "inline_code") => {
                if let Some(name) = value.as_str() {
                    !name.is_empty()
                } else if let Some(style) = value.as_object() {
                    style.iter().all(|(k, v)| match k.as_str() {
                        "fg" | "bg" => v.as_str().is_some_and(|s| !s.is_empty()),
                        "bold" | "italic" | "underline" | "reverse" => v.is_boolean(),
                        _ => false,
                    })
                } else {
                    false
                }
            }
            ("padding", "left" | "right" | "top" | "bottom") | ("root" | "tool", "spacing") => {
                value.as_u64().is_some_and(|n| n <= 64)
            }
            ("root", "cache_bytes") => value.as_u64().is_some_and(|n| n <= 1024 * 1024 * 1024),
            ("message" | "tool", "preview_lines") => {
                value.as_u64().is_some_and(|n| (1..=10000).contains(&n))
            }
            ("message" | "tool", "display") => value
                .as_str()
                .is_some_and(|s| matches!(s, "collapsed" | "preview" | "expanded")),
            ("border", "kind") => value
                .as_str()
                .is_some_and(|s| matches!(s, "none" | "plain" | "rounded" | "double")),
            ("marker", "mode") => value
                .as_str()
                .is_some_and(|s| matches!(s, "first_line" | "bar")),
            ("selection", "marker") => value == false,
            ("selection_marker", "text") => value.as_str().is_some_and(|s| {
                !s.is_empty() && s.len() <= 16 && !s.chars().any(char::is_control)
            }),
            ("marker" | "label", "text") => value
                .as_str()
                .is_some_and(|s| s.len() <= 256 && !s.chars().any(char::is_control)),
            ("message", "marker" | "label") | ("tool", "label") => value == false,
            ("message" | "tool" | "header" | "output", "visible")
            | ("header", "show_name" | "show_status" | "show_duration")
            | ("output", "wrap")
            | ("code", "show_language" | "syntax_highlight") => value.is_boolean(),
            ("root", "editor") => value.as_array().is_some_and(|args| {
                !args.is_empty()
                    && args
                        .iter()
                        .all(|arg| arg.as_str().is_some_and(|s| !s.is_empty()))
            }),
            (
                "keys",
                "selection_previous"
                | "selection_next"
                | "selection_scroll_up"
                | "selection_scroll_down"
                | "selection_copy"
                | "selection_editor"
                | "selection_toggle"
                | "selection_stop"
                | "selection_close"
                | "select_message"
                | "next_tool"
                | "previous_tool"
                | "toggle_tool"
                | "toggle_hidden"
                | "toggle_thinking"
                | "next_thinking"
                | "previous_thinking",
            ) => value == false || value.as_str().is_some_and(|s| !s.is_empty()),
            _ => false,
        };
        if !valid {
            return Err(format!("invalid messagebox option: {field}"));
        }
    }
    Ok(())
}

pub fn load(
    path: &std::path::Path,
) -> Result<StartupConfig, Box<dyn std::error::Error + Send + Sync>> {
    if !path.is_file() {
        return Ok(StartupConfig::default());
    }
    let lua = Lua::new();
    lua.globals().set("rness", lua.create_table()?)?;
    super::jobs::install_unmounted(&lua, &lua.globals().get::<Table>("rness")?)?;
    evaluate(&lua, path)
}

pub fn evaluate(
    lua: &Lua,
    path: &std::path::Path,
) -> Result<StartupConfig, Box<dyn std::error::Error + Send + Sync>> {
    let state = Arc::new(Mutex::new(StartupConfig::default()));
    let ui = match lua
        .globals()
        .get::<Table>("rness")?
        .get::<Option<Table>>("ui")?
    {
        Some(ui) => ui,
        None => lua.create_table()?,
    };
    let schemes = lua.create_table()?;
    let registered = state.clone();
    schemes.set(
        "register",
        lua.create_function(move |lua, (name, spec): (String, Table)| {
            crate::loader::validate_name(&name).map_err(mlua::Error::runtime)?;
            let value = lua.from_value_guarded(mlua::Value::Table(spec))?;
            let mut config = registered.lock().unwrap();
            if name == "default" || config.colorschemes.contains_key(&name) {
                return Err(mlua::Error::runtime("duplicate colorscheme"));
            }
            config.colorschemes.insert(name, value);
            Ok(())
        })?,
    )?;
    let selected = state.clone();
    schemes.set(
        "set",
        lua.create_function(move |_, name: String| {
            let mut config = selected.lock().unwrap();
            if name != "default" && !config.colorschemes.contains_key(&name) {
                return Err(mlua::Error::runtime("unknown colorscheme"));
            }
            config.colorscheme = Some(name);
            Ok(())
        })?,
    )?;
    ui.set("colorscheme", schemes)?;
    lua.globals().get::<Table>("rness")?.set("ui", ui)?;
    let rness: Table = lua.globals().get("rness")?;
    let questions = lua.create_table()?;
    let s = state.clone();
    questions.set(
        "enable",
        lua.create_function(move |lua, options: Option<Table>| {
            let mut config: QuestionOverlayConfig = match options {
                Some(table) => lua.from_value_guarded(mlua::Value::Table(table))?,
                None => Default::default(),
            };
            config.validate().map_err(mlua::Error::runtime)?;
            let mut state = s.lock().unwrap();
            state.ask_user = true;
            state.question_overlay = config;
            Ok(())
        })?,
    )?;
    rness.set("questions", questions)?;
    let permissions = lua.create_table()?;
    let s = state.clone();
    permissions.set(
        "set",
        lua.create_function(move |lua, value: Table| {
            let rules: BTreeMap<String, rness_engine::approval::ToolPolicy> =
                lua.from_value_guarded(mlua::Value::Table(value))?;
            if rules
                .keys()
                .any(|name| name.is_empty() || name.trim() != name || name.contains('*'))
            {
                return Err(mlua::Error::runtime(
                    "permissions require exact, nonempty tool names (no wildcards)",
                ));
            }
            s.lock().unwrap().permissions = rules;
            Ok(())
        })?,
    )?;
    rness.set("permissions", permissions)?;
    let plugins = lua.create_table()?;
    let s = state.clone();
    let callbacks = lua.create_table()?;
    lua.globals()
        .set("__rness_plugin_callbacks", callbacks.clone())?;
    let configured = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let setup_configured = configured.clone();
    plugins.set(
        "setup",
        lua.create_function(move |lua, specs: Table| {
            use crate::loader::{PluginLocation, PluginSpec};
            if setup_configured.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(mlua::Error::runtime(
                    "plugins.setup may only be called once",
                ));
            }
            let mut selected = Vec::new();
            let mut functions = Vec::new();
            let mut names = std::collections::HashSet::new();
            let count = specs.raw_len();
            for pair in specs.clone().pairs::<mlua::Value, mlua::Value>() {
                let (key, _) = pair?;
                if !matches!(key, mlua::Value::Integer(i) if i > 0 && (i as usize) <= count) {
                    return Err(mlua::Error::runtime("plugins.setup expects a dense list"));
                }
            }
            for index in 1..=count {
                let spec: Table = specs.raw_get(index)?;
                for pair in spec.clone().pairs::<String, mlua::Value>() {
                    let (key, _) = pair?;
                    if !matches!(
                        key.as_str(),
                        "name"
                            | "file"
                            | "package"
                            | "config"
                            | "enabled"
                            | "watch"
                            | "opts"
                            | "keys"
                            | "dependencies"
                    ) {
                        return Err(mlua::Error::runtime(format!("unknown plugin field: {key}")));
                    }
                }
                let file: Option<String> = spec.get("file")?;
                let package: Option<String> = spec.get("package")?;
                let callback: Option<mlua::Function> = spec.get("config")?;
                if usize::from(file.is_some())
                    + usize::from(package.is_some())
                    + usize::from(callback.is_some())
                    != 1
                {
                    return Err(mlua::Error::runtime(
                        "plugin requires exactly one of file, package, config",
                    ));
                }
                let explicit_name: Option<String> = spec.get("name")?;
                if package.is_some() && explicit_name.is_some() {
                    return Err(mlua::Error::runtime(
                        "package plugins use their manifest name; omit name",
                    ));
                }
                let name = package
                    .clone()
                    .or(explicit_name)
                    .ok_or_else(|| mlua::Error::runtime("file and inline plugins require name"))?;
                crate::loader::validate_name(&name).map_err(mlua::Error::runtime)?;
                if !names.insert(name.clone()) {
                    return Err(mlua::Error::runtime(format!("duplicate plugin: {name}")));
                }
                let dependencies = match spec.raw_get::<mlua::Value>("dependencies")? {
                    mlua::Value::Nil => Vec::new(),
                    mlua::Value::Table(table) => {
                        let count = table.raw_len();
                        for pair in table.clone().pairs::<mlua::Value, mlua::Value>() {
                            let (key, _) = pair?;
                            if !matches!(key, mlua::Value::Integer(i) if i > 0 && (i as usize) <= count) {
                                return Err(mlua::Error::runtime("plugin dependencies must be a dense list of strings"));
                            }
                        }
                        let mut dependencies = Vec::new();
                        for index in 1..=count {
                            let mlua::Value::String(name) = table.raw_get::<mlua::Value>(index)? else {
                                return Err(mlua::Error::runtime("plugin dependencies must be a dense list of strings"));
                            };
                            dependencies.push(name.to_str()?.to_owned());
                        }
                        dependencies
                    }
                    _ => return Err(mlua::Error::runtime("plugin dependencies must be a dense list of strings")),
                };
                let enabled = spec.get::<Option<bool>>("enabled")?.unwrap_or(true);
                let watch = spec.get::<Option<bool>>("watch")?.unwrap_or(false);
                if callback.is_some() && watch {
                    return Err(mlua::Error::runtime(
                        "inline plugins cannot be watched; restart after editing init.lua",
                    ));
                }
                let opts = match spec.get::<mlua::Value>("opts")? {
                    mlua::Value::Nil => serde_json::json!({}),
                    mlua::Value::Table(table) => lua.from_value_guarded(mlua::Value::Table(table))?,
                    _ => return Err(mlua::Error::runtime("plugin opts must be a table")),
                };
                let keys = match spec.get::<mlua::Value>("keys")? {
                    mlua::Value::Nil => serde_json::json!({}),
                    mlua::Value::Boolean(false) => serde_json::Value::Bool(false),
                    mlua::Value::Table(table) => lua.from_value_guarded(mlua::Value::Table(table))?,
                    _ => return Err(mlua::Error::runtime("plugin keys must be a table or false")),
                };
                let source = if let Some(file) = file {
                    if file.is_empty() || file.starts_with('~') {
                        return Err(mlua::Error::runtime(
                            "plugin file must be an explicit nonempty path; expand HOME yourself",
                        ));
                    }
                    PluginLocation::File(file.into())
                } else if let Some(package) = package {
                    PluginLocation::Package(package)
                } else {
                    PluginLocation::Inline
                };
                if let Some(callback) = callback {
                    functions.push((name.clone(), callback));
                }
                selected.push(PluginSpec {
                    name,
                    source,
                    enabled,
                    dependencies,
                    watch,
                    opts,
                    keys,
                });
            }
            crate::loader::dependency_order(&selected).map_err(mlua::Error::runtime)?;
            let mut state = s.lock().unwrap();
            if !state.plugins.is_empty() {
                return Err(mlua::Error::runtime(
                    "do not mix plugins.setup and plugins.load",
                ));
            }
            for (name, callback) in functions {
                callbacks.set(name, callback)?;
            }
            state.plugin_specs = selected;
            setup_configured.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        })?,
    )?;
    let s = state.clone();
    plugins.set(
        "load",
        lua.create_function(move |_, name: String| {
            if configured.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(mlua::Error::runtime(
                    "do not mix plugins.setup and plugins.load",
                ));
            }
            crate::loader::validate_name(&name).map_err(mlua::Error::runtime)?;
            let mut state = s.lock().unwrap();
            if state.plugins.contains(&name) {
                return Err(mlua::Error::runtime(format!("duplicate plugin: {name}")));
            }
            state.plugins.push(name);
            Ok(())
        })?,
    )?;
    rness.set("plugins", plugins)?;
    let models = lua.create_table()?;
    let s = state.clone();
    models.set(
        "declare",
        lua.create_function(move |lua, value: Table| {
            let declaration: ModelDeclaration =
                lua.from_value_guarded(mlua::Value::Table(value))?;
            s.lock()
                .unwrap()
                .models
                .declare_model(declaration)
                .map_err(mlua::Error::runtime)
        })?,
    )?;
    rness.set("models", models)?;
    let profiles = lua.create_table()?;
    let s = state.clone();
    profiles.set(
        "declare",
        lua.create_function(move |lua, (name, value): (String, Table)| {
            let profile: Profile = lua.from_value_guarded(mlua::Value::Table(value))?;
            s.lock()
                .unwrap()
                .models
                .declare_profile(name, profile)
                .map_err(mlua::Error::runtime)
        })?,
    )?;
    rness.set("profiles", profiles)?;
    let sandbox = lua.create_table()?;
    let s = state.clone();
    sandbox.set(
        "setup",
        lua.create_function(move |lua, value: Table| {
            let config: rness_engine::sandbox::SandboxConfig =
                lua.from_value_guarded(mlua::Value::Table(value))?;
            config.process.validate().map_err(mlua::Error::runtime)?;
            let mut state = s.lock().unwrap();
            if state.sandbox_configured {
                return Err(mlua::Error::runtime(
                    "sandbox.setup may only be called once",
                ));
            }
            state.sandbox = config;
            state.sandbox_configured = true;
            Ok(())
        })?,
    )?;
    rness.set("sandbox", sandbox)?;
    let providers = lua.create_table()?;
    let s = state.clone();
    providers.set(
        "set_stream_idle_timeout",
        lua.create_function(move |_, (name, milliseconds): (String, u64)| {
            if name.trim().is_empty() || milliseconds > 2_147_483_647 {
                return Err(mlua::Error::runtime(
                    "provider name must be nonempty and timeout must be 0..2147483647 milliseconds",
                ));
            }
            s.lock()
                .unwrap()
                .stream_idle_timeouts
                .insert(name, milliseconds);
            Ok(())
        })?,
    )?;
    let s = state.clone();
    providers.set(
        "set_cache_ttl",
        lua.create_function(move |_, (name, ttl): (String, String)| {
            if name.trim().is_empty() {
                return Err(mlua::Error::runtime("provider name must be nonempty"));
            }
            match ttl.as_str() {
                "5m" | "1h" => {}
                _ => return Err(mlua::Error::runtime("cache_ttl must be '5m' or '1h'")),
            }
            s.lock().unwrap().cache_ttls.insert(name, ttl);
            Ok(())
        })?,
    )?;
    let s = state.clone();
    providers.set(
        "set_request_compression",
        lua.create_function(move |_, (name, mode): (String, String)| {
            if name.trim().is_empty() {
                return Err(mlua::Error::runtime("provider name must be nonempty"));
            }
            match mode.as_str() {
                "auto" | "gzip" | "off" => {}
                _ => {
                    return Err(mlua::Error::runtime(
                        "request_compression must be 'auto', 'gzip' or 'off'",
                    ))
                }
            }
            s.lock().unwrap().request_compression.insert(name, mode);
            Ok(())
        })?,
    )?;
    let s = state.clone();
    providers.set(
        "set_default_account",
        lua.create_function(move |_, (name, account): (String, String)| {
            if name.trim().is_empty() {
                return Err(mlua::Error::runtime("provider name must be nonempty"));
            }
            if account.trim().is_empty() || account.contains('/') {
                return Err(mlua::Error::runtime(
                    "account name must be nonempty and must not contain '/'",
                ));
            }
            let mut state = s.lock().unwrap();
            if let Some(p) = state.providers.get_mut(&name) {
                p.default_account = Some(account);
            } else {
                return Err(mlua::Error::runtime(format!(
                    "provider '{name}' is not registered (call rness.providers.register first)"
                )));
            }
            Ok(())
        })?,
    )?;
    let s = state.clone();
    providers.set(
        "register",
        lua.create_function(move |lua, (name, value): (String, Table)| {
            let mut declaration: ProviderDeclaration =
                lua.from_value_guarded(mlua::Value::Table(value))?;
            if name.is_empty() || name.contains('/') {
                return Err(mlua::Error::runtime("invalid provider name"));
            }
            if matches!(declaration.auth, ProviderAuth::Disabled(true)) {
                return Err(mlua::Error::runtime(
                    "auth must be false or {credential = name}",
                ));
            }
            let mut s = s.lock().unwrap();
            if s.providers.contains_key(&name) {
                return Err(mlua::Error::runtime("duplicate provider"));
            }
            if let ProviderAuth::OAuth {
                oauth,
                declared: Some(spec),
            } = &mut declaration.auth
            {
                if spec.id.is_empty() {
                    spec.id.clone_from(&name);
                    oauth.clone_from(&name);
                }
                s.login_flows
                    .declare(spec.as_ref().clone())
                    .map_err(|e| mlua::Error::runtime(format!("provider '{name}': {e}")))?;
            }
            s.providers.insert(name, declaration);
            Ok(())
        })?,
    )?;
    let agents = lua.create_table()?;
    let s = state.clone();
    agents.set(
        "declare",
        lua.create_function(move |lua, (name, value): (String, Table)| {
            let definition: rness_engine::config::AgentDefinition =
                lua.from_value_guarded(mlua::Value::Table(value))?;
            if name.trim().is_empty()
                || definition.description.trim().is_empty()
                || definition.instructions.trim().is_empty()
            {
                return Err(mlua::Error::runtime(
                    "agent name, description and instructions must not be empty",
                ));
            }
            let mut state = s.lock().unwrap();
            if state.agents.contains_key(&name) {
                return Err(mlua::Error::runtime("duplicate agent"));
            }
            state.agents.insert(name, definition);
            Ok(())
        })?,
    )?;
    let keymap = lua.create_table()?;
    let mapping_state = state.clone();
    let configured = std::sync::atomic::AtomicBool::new(false);
    keymap.set(
        "setup",
        lua.create_function(move |lua, entries: Table| {
            if configured.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(mlua::Error::runtime("keymap.setup may only be called once"));
            }
            let mut mappings = Vec::new();
            for entry in entries.clone().sequence_values::<Table>() {
                let mut mapping: UserMapping =
                    lua.from_value_guarded(mlua::Value::Table(entry?))?;
                if !matches!(
                    mapping.scope.as_str(),
                    "global" | "promptbox" | "messagebox"
                ) && !mapping
                    .scope
                    .strip_prefix("app:")
                    .is_some_and(|name| !name.is_empty())
                {
                    return Err(mlua::Error::runtime("invalid mapping scope"));
                }
                if mapping.action.is_empty() {
                    return Err(mlua::Error::runtime("mapping action is required"));
                }
                mapping.key = rness_kernel::presentation::canonical_chord(&mapping.key)
                    .map_err(mlua::Error::runtime)?;
                mappings.push(mapping);
            }
            if entries.pairs::<mlua::Value, mlua::Value>().count() != mappings.len() {
                return Err(mlua::Error::runtime("keymap.setup expects a dense list"));
            }
            mapping_state.lock().unwrap().mappings = mappings;
            configured.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        })?,
    )?;
    rness.set("keymap", keymap.clone())?;
    rness.set("agents", agents)?;
    rness.set("providers", providers)?;
    let system_prompt = lua.create_table()?;
    let s = state.clone();
    system_prompt.set(
        "section",
        lua.create_function(move |lua, value: Table| {
            let section: rness_engine::prompt::PromptSection =
                lua.from_value_guarded(mlua::Value::Table(value))?;
            let text = section.text.trim();
            if section.name.trim().is_empty() || text.is_empty() {
                return Err(mlua::Error::runtime(
                    "system_prompt.section name and text must not be empty",
                ));
            }
            if text.len() > 4096 {
                return Err(mlua::Error::runtime(
                    "system_prompt.section text exceeds 4096 bytes",
                ));
            }
            if section.tools.iter().any(|tool| tool.trim().is_empty()) {
                return Err(mlua::Error::runtime(
                    "system_prompt.section tools entries must not be empty",
                ));
            }
            let mut state = s.lock().unwrap();
            if state.sections.iter().any(|s| s.name == section.name) {
                return Err(mlua::Error::runtime(format!(
                    "duplicate system_prompt.section {:?}",
                    section.name
                )));
            }
            state.sections.push(rness_engine::prompt::PromptSection {
                text: text.to_owned(),
                ..section
            });
            Ok(())
        })?,
    )?;
    rness.set("system_prompt", system_prompt)?;
    lua.globals().set("rness", rness.clone())?;
    if let Some(root) = path.parent() {
        let package: Table = lua.globals().get("package")?;
        let existing: String = package.get("path")?;
        package.set(
            "path",
            format!(
                "{}/lua/?.lua;{}/lua/?/init.lua;{existing}",
                root.display(),
                root.display()
            ),
        )?;
    }
    if path.is_file() {
        lua.load(std::fs::read_to_string(path)?)
            .set_name(path.to_string_lossy())
            .exec()?;
    }
    keymap.set(
        "setup",
        lua.create_function(|_, _: mlua::Value| -> mlua::Result<()> {
            Err(mlua::Error::runtime(
                "keymap.setup is startup-only; restart to change mappings",
            ))
        })?,
    )?;
    if let Some(lsp) = rness.get::<Option<Table>>("lsp")? {
        state.lock().unwrap().lsp = Some(lua.from_value_guarded(mlua::Value::Table(lsp))?);
    }
    if let Some(web) = rness.get::<Option<Table>>("web")? {
        let data = lua.create_table()?;
        for entry in web.pairs::<String, mlua::Value>() {
            let (key, value) = entry?;
            if matches!(key.as_str(), "search" | "fetch") {
                let mlua::Value::Table(section) = value else {
                    return Err("web sections must be tables".into());
                };
                let cleaned = lua.create_table()?;
                for entry in section.pairs::<String, mlua::Value>() {
                    let (field, value) = entry?;
                    if matches!(field.as_str(), "before" | "after") {
                        if !matches!(value, mlua::Value::Function(_)) {
                            return Err("web hooks must be functions".into());
                        }
                    } else {
                        cleaned.set(field, value)?;
                    }
                }
                data.set(key, cleaned)?;
            } else {
                data.set(key, value)?;
            }
        }
        state.lock().unwrap().web = Some(lua.from_value_guarded(mlua::Value::Table(data))?);
    }
    if let Some(exposure) = rness.get::<Option<Table>>("tool_exposure")? {
        state.lock().unwrap().tool_exposure =
            lua.from_value_guarded(mlua::Value::Table(exposure))?;
    }
    if let Some(policies) = rness.get::<Option<Table>>("compaction")? {
        let policies: BTreeMap<String, rness_engine::turn::compaction::Policy> =
            lua.from_value_guarded(mlua::Value::Table(policies))?;
        for (route, policy) in &policies {
            if route != "default"
                && !route
                    .split_once('/')
                    .is_some_and(|(provider, model)| !provider.is_empty() && !model.is_empty())
            {
                return Err("compaction keys must be provider/model or default".into());
            }
            policy.validate().map_err(std::io::Error::other)?;
        }
        state.lock().unwrap().compaction = policies;
    }
    if let Some(images) = rness.get::<Option<Table>>("images")? {
        let policy: rness_engine::images::ImagePolicy =
            lua.from_value_guarded(mlua::Value::Table(images))?;
        policy.validate().map_err(std::io::Error::other)?;
        state.lock().unwrap().images = policy;
    }
    if let Some(image_reader) = rness.get::<Option<Table>>("image_reader")? {
        let cleaned = lua.create_table()?;
        for entry in image_reader.pairs::<String, mlua::Value>() {
            let (key, value) = entry?;
            if key == "enable" && matches!(value, mlua::Value::Function(_)) {
                continue; // Runtime API installed before startup evaluation.
            }
            if key != "processing_concurrency" {
                return Err(format!("unknown image_reader option: {key}").into());
            }
            cleaned.set(key, value)?;
        }
        let config: crate::runtime::ImageReaderConfig =
            lua.from_value_guarded(mlua::Value::Table(cleaned))?;
        config.validate().map_err(std::io::Error::other)?;
        state.lock().unwrap().image_reader = config;
    }
    if let Some(messagebox) = rness
        .get::<Table>("ui")?
        .get::<Option<Table>>("messagebox")?
    {
        let data = lua.create_table()?;
        for entry in messagebox.pairs::<String, mlua::Value>() {
            let (key, value) = entry?;
            if key == "tools" {
                let mlua::Value::Table(tools) = value else {
                    return Err("ui.messagebox.tools must be a table".into());
                };
                let declarations = lua.create_table()?;
                for entry in tools.pairs::<String, mlua::Value>() {
                    let (name, spec) = entry?;
                    if name.trim().is_empty() {
                        return Err("ui.messagebox tool name must not be empty".into());
                    }
                    let options = lua.create_table()?;
                    match spec {
                        mlua::Value::Function(_) => {}
                        mlua::Value::Table(spec) => {
                            for entry in spec.pairs::<String, mlua::Value>() {
                                let (field, value) = entry?;
                                if field == "render" {
                                    if !matches!(value, mlua::Value::Function(_)) {
                                        return Err(
                                            "ui.messagebox tool render must be a function".into()
                                        );
                                    }
                                } else {
                                    options.set(field, value)?;
                                }
                            }
                        }
                        _ => return Err("ui.messagebox tools must be functions or tables".into()),
                    }
                    declarations.set(name, options)?;
                }
                data.set(key, declarations)?;
            } else {
                data.set(key, value)?;
            }
        }
        let value: serde_json::Value = lua.from_value_guarded(mlua::Value::Table(data))?;
        validate_messagebox(&value, "ui.messagebox", "root")?;
        state.lock().unwrap().messagebox = value;
    }
    if let Some(promptbox) = rness
        .get::<Table>("ui")?
        .get::<Option<Table>>("promptbox")?
    {
        let value: serde_json::Value = lua.from_value_guarded(mlua::Value::Table(promptbox))?;
        let valid_keys = |field: &serde_json::Value, names: &[&str]| {
            field.as_object().is_some_and(|keys| {
                keys.iter().all(|(key, chord)| {
                    names.contains(&key.as_str())
                        && (chord == &serde_json::Value::Bool(false)
                            || chord.as_str().is_some_and(|s| !s.is_empty()))
                })
            })
        };
        for (key, field) in value.as_object().ok_or("ui.promptbox must be a table")? {
            match key.as_str() {
                "editor"
                    if field.as_array().is_some_and(|a| {
                        !a.is_empty() && a.iter().all(|s| s.as_str().is_some_and(|s| !s.is_empty()))
                    }) => {}
                "images" => {
                    for (key, field) in field
                        .as_object()
                        .ok_or("ui.promptbox.images must be a table")?
                    {
                        if key != "keys"
                            || !field.as_object().is_some_and(|keys| {
                                keys.iter().all(|(name, chord)| {
                                    matches!(
                                        name.as_str(),
                                        "remove" | "next" | "preview" | "close" | "history"
                                    ) && (chord == &serde_json::Value::Bool(false)
                                        || chord.as_str().is_some_and(|s| !s.is_empty()))
                                })
                            })
                        {
                            return Err(format!("invalid ui.promptbox.images option: {key}").into());
                        }
                    }
                }
                "keys" if valid_keys(field, &["edit", "paste"]) => {}
                "paste" => {
                    for (key, field) in field
                        .as_object()
                        .ok_or("ui.promptbox.paste must be a table")?
                    {
                        match key.as_str() {
                            "lines" | "chars" if field.as_u64().is_some() => {}
                            "keys" if valid_keys(field, &["preview"]) => {}
                            _ => {
                                return Err(
                                    format!("invalid ui.promptbox.paste option: {key}").into()
                                );
                            }
                        }
                    }
                }
                _ => return Err(format!("invalid ui.promptbox option: {key}").into()),
            }
        }
        state.lock().unwrap().promptbox = value;
    }
    for (table, method) in [
        ("plugins", "setup"),
        ("providers", "set_stream_idle_timeout"),
        ("providers", "set_cache_ttl"),
        ("providers", "set_request_compression"),
        ("providers", "set_default_account"),
        ("plugins", "load"),
        ("agents", "declare"),
        ("system_prompt", "section"),
        ("sandbox", "setup"),
        ("providers", "register"),
        ("profiles", "declare"),
        ("models", "declare"),
    ] {
        let table: Table = rness.get(table)?;
        table.set(
            method,
            lua.create_function(|_, _: mlua::MultiValue| -> mlua::Result<()> {
                Err(mlua::Error::runtime(
                    "startup declarations are closed; edit init.lua and restart",
                ))
            })?,
        )?;
    }
    lua.set_named_registry_value("rness.jobs.startup_closed", true)?;
    let mut config = state.lock().unwrap().clone();
    if let Some(jobs) = rness.get::<Table>("jobs")?.get::<Option<Table>>("config")? {
        if let Some(retention) = jobs.get::<Option<Table>>("retention")? {
            config.job_retention = lua.from_value_guarded(mlua::Value::Table(retention))?;
            config.job_retention.validate()?;
        }
    }
    config.allow_generic_subagents = match rness
        .get::<Table>("agents")?
        .get::<mlua::Value>("allow_generic")?
    {
        mlua::Value::Nil => false,
        mlua::Value::Boolean(allow) => allow,
        _ => return Err("agents.allow_generic must be a boolean".into()),
    };
    config.default_agent = rness.get("default_agent")?;
    if config
        .default_agent
        .as_ref()
        .is_some_and(|name| !config.agents.contains_key(name))
    {
        return Err(std::io::Error::other("unknown default_agent").into());
    }
    for agent in config.agents.values() {
        if let Some(profile) = &agent.profile {
            config
                .models
                .validate_profile(profile)
                .map_err(std::io::Error::other)?;
        }
        if let Some(mode) = agent.sandbox {
            if !mode.is_at_most(config.sandbox.default) {
                return Err(std::io::Error::other(format!(
                    "agent sandbox {mode:?} broadens global sandbox {:?}",
                    config.sandbox.default
                ))
                .into());
            }
        }
    }
    for policy in config.compaction.values() {
        if let Some(name) = &policy.summary_profile {
            config
                .models
                .validate_profile(name)
                .map_err(std::io::Error::other)?;
        }
    }
    config.default_profile = rness.get("default_profile")?;
    if let Some(name) = &config.default_profile {
        config
            .models
            .resolve_profile(name)
            .map_err(std::io::Error::other)?;
    }
    // Custom skill roots: rness.skills = { roots = { "/path/one", "/path/two" } }
    if let Some(skills) = rness.get::<Option<Table>>("skills")? {
        if let Some(roots) = skills.get::<Option<Table>>("roots")? {
            let mut dirs = Vec::new();
            for entry in roots.sequence_values::<String>() {
                let dir = entry.map_err(|_| {
                    std::io::Error::other("rness.skills.roots entries must be strings")
                })?;
                dirs.push(std::path::PathBuf::from(dir));
            }
            config.skill_roots = dirs;
        }
    }
    if let Some(workflow) = rness.get::<Option<Table>>("workflow")? {
        config.workflow = Some(workflow_config(workflow)?);
    }
    // `rness.terminal = { … }`: serde rejects unknown keys and bad types.
    match rness.get::<mlua::Value>("terminal")? {
        mlua::Value::Nil => {}
        mlua::Value::Table(table) => {
            config.terminal = lua
                .from_value_guarded(mlua::Value::Table(table))
                .map_err(|e| format!("rness.terminal: {e}"))?;
            config.terminal.validate()?;
        }
        _ => return Err("rness.terminal must be a table".into()),
    }
    config.terminal_title = match rness.get::<mlua::Value>("terminal_title")? {
        mlua::Value::Nil => None,
        mlua::Value::Boolean(b) => Some(b),
        _ => return Err("rness.terminal_title must be a boolean".into()),
    };
    config.record_stream = match rness.get::<mlua::Value>("record_stream")? {
        mlua::Value::Nil => false,
        mlua::Value::Boolean(b) => b,
        _ => return Err("rness.record_stream must be a boolean".into()),
    };
    config.system_prompt = system_prompt_config(rness.get("system_prompt")?)?;
    Ok(config)
}

/// `rness.system_prompt = { base = "…" }`: the base must be a string;
/// unknown keys are rejected so typos do not silently drop the prompt.
fn system_prompt_config(
    value: mlua::Value,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let table = match value {
        mlua::Value::Nil => return Ok(String::new()),
        mlua::Value::Table(table) => table,
        _ => return Err("rness.system_prompt must be a table".into()),
    };
    let mut base = String::new();
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        match pair? {
            (mlua::Value::String(key), value) if key.to_str()?.as_ref() == "base" => {
                base = match value {
                    mlua::Value::String(text) => text.to_str()?.trim().to_owned(),
                    _ => return Err("rness.system_prompt.base must be a string".into()),
                };
            }
            (mlua::Value::String(key), mlua::Value::Function(_))
                if key.to_str()?.as_ref() == "section" => {}
            (key, _) => {
                return Err(format!(
                    "rness.system_prompt.{} is not recognized (base, section)",
                    key.to_string().unwrap_or_else(|_| "?".into())
                )
                .into())
            }
        }
    }
    Ok(base)
}

/// `rness.workflow = { … }`: positive integer limits, unknown keys rejected.
fn workflow_config(
    table: Table,
) -> Result<rness_tools::workflow::WorkflowConfig, Box<dyn std::error::Error + Send + Sync>> {
    let mut config = rness_tools::workflow::WorkflowConfig::default();
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        let (key, value) = pair?;
        let key = match key {
            mlua::Value::String(key) => key.to_str()?.to_owned(),
            _ => return Err("rness.workflow keys must be strings".into()),
        };
        let number = match value {
            mlua::Value::Integer(n) if n > 0 => n as u64,
            mlua::Value::Number(n) if n.fract() == 0.0 && n >= 1.0 && n <= u64::MAX as f64 => {
                n as u64
            }
            _ => return Err(format!("rness.workflow.{key} must be a positive integer").into()),
        };
        let limits = &mut config.limits;
        match key.as_str() {
            "max_concurrent_agents" => limits.max_concurrent_agents = number as usize,
            "max_total_agents" => limits.max_total_agents = number as usize,
            "max_items_per_call" => limits.max_items_per_call = number as usize,
            "script_budget_ms" => limits.script_budget = std::time::Duration::from_millis(number),
            "memory_mb" => limits.memory_bytes = (number as usize).saturating_mul(1024 * 1024),
            "max_script_bytes" => limits.max_script_bytes = number as usize,
            "dispose_grace_ms" => limits.dispose_grace = std::time::Duration::from_millis(number),
            "max_result_chars" => config.max_result_chars = number as usize,
            _ => {
                return Err(format!(
                    "rness.workflow.{key} is not recognized (max_concurrent_agents, max_total_agents, max_items_per_call, script_budget_ms, memory_mb, max_script_bytes, dispose_grace_ms, max_result_chars)"
                )
                .into())
            }
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn central_mappings_validate_targets_conflicts_and_unload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, r#"
            rness.keymap.setup({{scope='promptbox', key='<F8>', action='review.insert'}})
            assert(not pcall(rness.keymap.setup, {}))
            rness.plugins.setup({{name='review', config=function(opts, plugin)
                plugin.action('insert', {scope='promptbox', description='Insert', run=function() end})
                plugin.keys({insert={action='insert', key='<F6>'}})
            end}})
        "#).unwrap();
        let (host, config) = crate::plugin_host::LuaHost::spawn_from_init(path).unwrap();
        assert!(host.validate_bindings().await.is_err());
        let sources = crate::loader::discover_specs(dir.path(), &config.plugin_specs).unwrap();
        assert!(crate::loader::load_all(&host, &sources).await.is_empty());
        host.validate_bindings().await.unwrap();
        assert!(host
            .binding_specs()
            .await
            .iter()
            .any(|binding| binding.user && binding.keys == ["f8"]));
        host.load("check", "assert(not pcall(rness.keymap.setup, {}))")
            .await
            .unwrap();
        assert!(host.unload("review").await.unwrap());
        assert!(host.binding_specs().await.is_empty());
    }

    #[tokio::test]
    async fn explicit_specs_preserve_inline_closures_and_file_options() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("custom.lua"), "return function(opts) assert(opts.message == 'configured'); order = order .. 'file' end").unwrap();
        std::fs::write(dir.path().join("init.lua"), r#"
            local captured = 'inline'
            rness.plugins.setup({
                {name='inline', config=function(opts, plugin)
                    order = captured
                    assert(plugin.name == 'inline')
                    plugin.action('invoke', {scope='global', description='Invoke', run=function(ctx) invoked = ctx.value end})
                end},
                {name='custom', file='./custom.lua', opts={message='configured'}},
                {name='missing', file='./missing.lua', enabled=false},
            })
            assert(order == nil)
            assert(not pcall(rness.plugins.setup, {}))
        "#).unwrap();
        let (host, config) =
            crate::plugin_host::LuaHost::spawn_from_init(dir.path().join("init.lua")).unwrap();
        assert_eq!(config.plugin_specs.len(), 3);
        let sources = crate::loader::discover_specs(dir.path(), &config.plugin_specs).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(crate::loader::load_all(&host, &sources).await.is_empty());
        assert_eq!(host.action_specs().await[0].name, "inline.invoke");
        host.call_action(
            "inline.invoke",
            "global",
            serde_json::json!({"value":"called"}),
        )
        .await
        .unwrap();
        host.load("verify", "assert(invoked == 'called'); assert(order == 'inlinefile'); assert(not pcall(rness.plugins.setup, {}))").await.unwrap();
    }

    #[test]
    fn question_style_validation_matches_terminal_style_resolution() {
        for color in [
            "red",
            "bright-black",
            "grey",
            "silver",
            "lightwhite",
            "default",
            "reset",
            "#abcdef",
            "255",
            "256",
            "Default",
            "#ggffff",
            "invalid",
        ] {
            let style = serde_json::json!({"fg": color});
            let mut config = QuestionOverlayConfig::default();
            config.ui.styles.insert("panel".into(), style.clone());
            assert_eq!(
                config.validate().is_ok(),
                rness_tui::theme::Theme::default()
                    .resolve_style(&style, Default::default())
                    .is_ok(),
                "{color}"
            );
        }
    }

    #[test]
    fn question_ui_startup_matches_runtime_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "rness.questions.enable {ui={width=90, keys={down='j'}, styles={border='overlay_border'}}}").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.question_overlay.ui.width, Some(90));
        assert_eq!(config.question_overlay.ui.keys["down"], "j");
        assert_eq!(config.question_overlay.ui.keys["submit"], "enter");
        for ui in [
            "{width=5}",
            "{keys={submit='tab'}}",
            "{styles={border={fg='invalid'}}}",
        ] {
            std::fs::write(&path, format!("rness.questions.enable {{ui={ui}}}")).unwrap();
            assert!(load(&path).is_err(), "accepted {ui}");
        }
    }

    #[test]
    fn plugin_dependencies_parse_strict_dense_string_lists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        for dependencies in [
            "false",
            "'base'",
            "42",
            "{1}",
            "{true}",
            "{{}}",
            "{function() end}",
            "{[2]='base'}",
            "{[1]='base',[3]='other'}",
            "{[0]='base'}",
            "{[-1]='base'}",
            "{[1.5]='base'}",
            "{base=true}",
            "{['1']='base'}",
            "{'base', extra='other'}",
            "{'bad.lua'}",
            "{'base','base'}",
            "{'app'}",
        ] {
            std::fs::write(&path, format!("rness.plugins.setup({{{{name='app',config=function() end,dependencies={dependencies}}},{{name='base',config=function() end}},{{name='other',config=function() end}}}})")).unwrap();
            assert!(load(&path).is_err(), "accepted {dependencies}");
        }
        std::fs::write(
            &path,
            r#"
            rness.plugins.setup({
                {name='app',config=function() end,dependencies={'base','other'}},
                {name='other',file='other.lua',dependencies={}},
                {package='base'},
            })
        "#,
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.plugin_specs[0].dependencies, ["base", "other"]);
        assert!(config.plugin_specs[1].dependencies.is_empty());
        assert!(config.plugin_specs[2].dependencies.is_empty());
        assert_eq!(
            crate::loader::dependency_order(&config.plugin_specs).unwrap(),
            [2, 1, 0]
        );
    }

    #[test]
    fn plugin_dependencies_validate_at_startup_without_running_callbacks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        for (declarations, expected) in [
            (
                "{name='app',file='missing.lua',dependencies={'base'}}",
                "missing plugin: base",
            ),
            (
                "{name='app',file='missing.lua',dependencies={'base'}},{name='base',file='base.lua',enabled=false}",
                "disabled plugin: base",
            ),
            (
                "{name='app',file='missing.lua',dependencies={'base'}},{name='base',file='base.lua',dependencies={'app'}}",
                "app -> base -> app",
            ),
        ] {
            std::fs::write(&path, format!("rness.plugins.setup({{{declarations}}})")).unwrap();
            let error = load(&path)
                .err()
                .expect("invalid dependency graph accepted")
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
        std::fs::write(
            &path,
            r#"
            assert(not pcall(rness.plugins.setup, {
                {name='bad',config=function() error('must not run') end,dependencies={'missing'}}
            }))
            assert(__rness_plugin_callbacks.bad == nil)
            rness.plugins.setup({
                {name='app',config=function() error('deferred') end,dependencies={'base'}},
                {name='base',config=function() error('deferred') end},
            })
        "#,
        )
        .unwrap();
        assert_eq!(load(&path).unwrap().plugin_specs.len(), 2);
    }

    #[test]
    fn explicit_specs_reject_ambiguous_or_invalid_declarations() {
        for declaration in [
            "{{name='x', file='x.lua', package='x'}}",
            "{{file='x.lua'}}",
            "{{name='x', file='x.lua'}, {name='x', file='y.lua'}}",
            "{{name='x', config=function() end, watch=true}}",
            "{{name='x', file='x.lua', typo=true}}",
            "{{name='x', file='x.lua', opts=false}}",
            "{[2]={name='x', file='x.lua'}}",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("init.lua");
            std::fs::write(&path, format!("rness.plugins.setup({declaration})")).unwrap();
            assert!(load(&path).is_err(), "accepted {declaration}");
        }
    }

    #[tokio::test]
    async fn startup_registry_reaches_plugins_and_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.lua");
        std::fs::write(&path, r#"
            rness.providers.register('local', {
                protocol = 'openai-chat', base_url = 'http://localhost:11434/v1', auth = false,
            })
            rness.models.declare {provider='local', model='qwen', capabilities={max_output_tokens=8000}}
            rness.profiles.declare('work', {provider='local', model='qwen', options={max_output_tokens=4000}})
            rness.default_profile = 'work'
        "#).unwrap();
        let config = load(&path).unwrap();
        let host = crate::plugin_host::LuaHost::spawn_with_config(config).unwrap();
        let check = r#"
            assert(rness.default_profile == 'work')
            local c = rness.models.capabilities('local', 'qwen')
            assert(c.max_output_tokens == 8000)
            c.max_output_tokens = 1
            assert(rness.models.capabilities('local', 'qwen').max_output_tokens == 8000)
            assert(rness.profiles.resolve('work').max_output_tokens == 4000)
        "#;
        host.load("check", check).await.unwrap();
        assert!(host
            .reload(vec![crate::loader::PluginSource {
                name: "check".into(),
                source: check.into(),
                dependencies: Vec::new(),
            }])
            .await
            .unwrap()
            .is_empty());
    }

    #[test]
    fn shipped_startup_example_loads_without_credentials() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/init.lua");
        let config = load(&path).unwrap();
        assert_eq!(config.providers.len(), 4);
        assert_eq!(
            config
                .models
                .resolve_profile("local-qwen")
                .unwrap()
                .selection
                .unwrap()
                .route,
            "ollama"
        );
        assert!(config.models.resolve_profile("router-sonnet").is_ok());
        assert!(config.default_profile.is_none());
    }

    #[test]
    fn image_policy_is_validated_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(
            &path,
            "rness.images = { lossless=false, quality=75, max_pixels=1000000 }",
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert!(!config.images.lossless);
        assert_eq!(config.images.quality, 75);
        for source in [
            "rness.images = {quality=0}",
            "rness.images = {max_pixels=0}",
            "rness.images = {typo=1}",
        ] {
            std::fs::write(&path, source).unwrap();
            assert!(load(&path).is_err());
        }
    }

    #[test]
    fn paste_configuration_is_validated_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "rness.ui.promptbox = { paste={lines=5, chars=500, keys={preview=false}}, keys={edit='ctrl+x'}, editor={'nvim','--clean'} }").unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.promptbox["editor"][0], "nvim");
        for source in [
            "rness.ui.promptbox = { paste={lines=-1} }",
            "rness.ui.promptbox = { editor='nvim' }",
            "rness.ui.promptbox = { keys={preview='ctrl+g'} }",
            "rness.ui.promptbox = { paste={keys={edit='ctrl+e'}} }",
        ] {
            std::fs::write(&path, source).unwrap();
            assert!(load(&path).is_err());
        }
    }

    #[test]
    fn providers_can_declare_their_own_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        let source = |oauth: &str| {
            format!(
                r#"for _, name in ipairs {{ "acme", "acme-fast" }} do
                  rness.providers.register(name, {{
                    protocol = "openai-chat", base_url = "https://api.acme.test/v1",
                    auth = {{ oauth = {{ flow = "device", client_id = "c",
                      device_url = "https://acme.test/device",
                      token_url = "https://acme.test/token", {oauth} }} }},
                  }})
                end"#
            )
        };
        let entry = |config: &StartupConfig, name: &str| match &config.providers[name].auth {
            ProviderAuth::OAuth { oauth, .. } => oauth.clone(),
            _ => panic!("not oauth"),
        };
        // Without an id each provider has a sign-in of its own name.
        std::fs::write(&path, source("")).unwrap();
        let config = load(&path).unwrap();
        assert_eq!(entry(&config, "acme-fast"), "acme-fast");
        assert!(config.login_flows.declared("acme").is_some());
        // The same id and settings: one sign-in for both.
        std::fs::write(&path, source(r#"id = "acme", label = "Acme""#)).unwrap();
        let config = load(&path).unwrap();
        assert_eq!(entry(&config, "acme-fast"), "acme");
        assert_eq!(config.login_flows.get("acme").unwrap().label(), "Acme");
        assert!(config.login_flows.get("acme-fast").is_none());

        for (oauth, why) in [
            (r#"id = "acme", scope = name"#, "declared twice"),
            (r#"id = "chatgpt""#, "built-in"),
            (r#"client_secret = "s""#, "unknown field `client_secret`"),
            ("login = function() end", "function"),
        ] {
            std::fs::write(&path, source(oauth)).unwrap();
            let error = load(&path).err().expect(oauth).to_string();
            assert!(error.contains(why), "{oauth}: {error}");
        }
    }

    #[test]
    fn providers_module_loads_without_credentials() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lua")).unwrap();
        std::fs::write(
            dir.path().join("lua/providers.lua"),
            include_str!("../../../../examples/lua/providers.lua"),
        )
        .unwrap();
        let init = dir.path().join("init.lua");
        std::fs::write(&init, "require('providers')").unwrap();
        let config = load(&init).unwrap();
        assert_eq!(config.providers.len(), 9);
        assert_eq!(config.providers["chatgpt"].protocol, "chatgpt-responses");
        assert!(matches!(&config.providers["chatgpt"].auth,
            ProviderAuth::OAuth { oauth, .. } if oauth == "openai-chatgpt"));
        assert!(config.default_profile.is_none());
    }

    #[tokio::test]
    async fn init_runs_once_preserves_callbacks_and_loads_modules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lua")).unwrap();
        std::fs::write(
            dir.path().join("lua/preferences.lua"),
            "rness.profiles.declare('local', {provider='ollama', model='qwen'})",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("init.lua"),
            r#"
            require('preferences')
            executions = (executions or 0) + 1
            rness.hook.on('ready', function() ready = true end)
            rness.ui.statusline(function() return ready and 'ready' or 'booting' end)
        "#,
        )
        .unwrap();
        let (host, config) =
            crate::plugin_host::LuaHost::spawn_from_init(dir.path().join("init.lua")).unwrap();
        assert!(config.models.resolve_profile("local").is_ok());
        assert_eq!(host.statusline().await.as_deref(), Some("booting"));
        host.fire_hook("ready", serde_json::json!({}));
        assert_eq!(host.statusline().await.as_deref(), Some("ready"));
        assert!(host.reload(vec![]).await.unwrap().is_empty());
        assert_eq!(host.statusline().await.as_deref(), Some("ready"));
        host.load("check", "assert(executions == 1); assert(ready)")
            .await
            .unwrap();
    }

    #[test]
    fn generic_subagent_policy_requires_a_boolean() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "").unwrap();
        assert!(!StartupConfig::default().allow_generic_subagents);
        assert!(!load(&path).unwrap().allow_generic_subagents);
        for allow in [true, false] {
            std::fs::write(&path, format!("rness.agents.allow_generic = {allow}")).unwrap();
            assert_eq!(load(&path).unwrap().allow_generic_subagents, allow);
        }
        for invalid in ["'false'", "0", "{}"] {
            std::fs::write(&path, format!("rness.agents.allow_generic = {invalid}")).unwrap();
            assert!(load(&path).is_err());
        }
    }

    #[test]
    fn terminal_title_is_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "").unwrap();
        assert_eq!(load(&path).unwrap().terminal_title, None);
        std::fs::write(&path, "rness.terminal_title = false").unwrap();
        assert_eq!(load(&path).unwrap().terminal_title, Some(false));
        std::fs::write(&path, "rness.terminal_title = 'no'").unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn record_stream_defaults_off_and_is_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "").unwrap();
        assert!(!load(&path).unwrap().record_stream);
        std::fs::write(&path, "rness.record_stream = true").unwrap();
        assert!(load(&path).unwrap().record_stream);
        std::fs::write(&path, "rness.record_stream = 1").unwrap();
        assert!(load(&path).is_err());
    }

    #[test]
    fn system_prompt_base_is_configurable_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "").unwrap();
        assert_eq!(load(&path).unwrap().system_prompt, "", "no hardcoded base");
        std::fs::write(&path, "rness.system_prompt.base = '  Be terse.\\n'").unwrap();
        assert_eq!(load(&path).unwrap().system_prompt, "Be terse.");
        std::fs::write(&path, "rness.system_prompt = { base = 'Whole table' }").unwrap();
        assert_eq!(load(&path).unwrap().system_prompt, "Whole table");
        for invalid in [
            "rness.system_prompt = 'x'",
            "rness.system_prompt.base = 5",
            "rness.system_prompt.bse = 'typo'",
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(load(&path).is_err(), "{invalid} should be rejected");
        }
    }

    #[test]
    fn system_prompt_sections_are_declared_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(
            &path,
            "rness.system_prompt.base = 'B'
             rness.system_prompt.section({ name = 'tool:bash', order = 1000, tools = { 'Bash' }, text = ' Check exit codes. ' })
             rness.system_prompt.section({ name = 'house', text = 'Small commits.' })",
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.system_prompt, "B");
        assert_eq!(
            config.sections,
            vec![
                rness_engine::prompt::PromptSection {
                    name: "tool:bash".into(),
                    order: 1000,
                    tools: vec!["Bash".into()],
                    text: "Check exit codes.".into(),
                },
                rness_engine::prompt::PromptSection {
                    name: "house".into(),
                    order: 0,
                    tools: vec![],
                    text: "Small commits.".into(),
                },
            ]
        );
        let long = "x".repeat(4097);
        for (invalid, needle) in [
            ("rness.system_prompt.section({ name = 'a', text = '' })", "must not be empty"),
            ("rness.system_prompt.section({ name = '', text = 't' })", "must not be empty"),
            ("rness.system_prompt.section({ name = 'a', text = 't', tool = 'Bash' })", "unknown field"),
            ("rness.system_prompt.section({ name = 'a', text = 't', tools = { '' } })", "tools entries"),
            ("rness.system_prompt.section({ name = 'a', text = 't' }) rness.system_prompt.section({ name = 'a', text = 'u' })", "duplicate"),
            (&format!("rness.system_prompt.section({{ name = 'a', text = '{long}' }})"), "4096"),
        ] {
            std::fs::write(&path, invalid).unwrap();
            let error = load(&path).err().expect(invalid).to_string();
            assert!(error.contains(needle), "{invalid}: {error}");
        }
    }

    #[test]
    fn terminal_config_is_validated_and_rejects_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "").unwrap();
        let defaults = load(&path).unwrap().terminal;
        assert_eq!(defaults, rness_tools::terminal::TerminalConfig::default());
        assert_eq!(defaults.shell, "controlled");
        assert_eq!(defaults.max_sessions, 8);
        assert!(defaults.confirm_quit);
        std::fs::write(
            &path,
            "rness.terminal = { shell = 'login', env_deny = { '*_TOKEN', 'AWS_*', 'GH_PAT' }, \
             max_sessions = 3, confirm_quit = false, idle_close_secs = 600 }",
        )
        .unwrap();
        let config = load(&path).unwrap().terminal;
        assert_eq!(config.shell, "login");
        assert_eq!(config.env_deny, ["*_TOKEN", "AWS_*", "GH_PAT"]);
        assert_eq!(config.max_sessions, 3);
        assert!(!config.confirm_quit);
        assert_eq!(config.idle_close_secs, 600);
        for invalid in [
            "{ typo = 1 }",
            "{ shell = 'fish' }",
            "{ idle_close_secs = 10 }",
            "{ idle_close_secs = -1 }",
            "{ max_sessions = 0 }",
            "{ max_sessions = 1000 }",
            "{ max_sessions = 'many' }",
            "{ confirm_quit = 'yes' }",
            "{ env_deny = { '*' } }",
            "{ env_deny = { 'A*B' } }",
            "{ env_deny = { '*MID*' } }",
            "true",
        ] {
            std::fs::write(&path, format!("rness.terminal = {invalid}")).unwrap();
            assert!(load(&path).is_err(), "{invalid} should be rejected");
        }
    }

    #[test]
    fn workflow_limits_are_configurable_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, "").unwrap();
        let defaults = load(&path).unwrap().workflow;
        assert!(defaults.is_none(), "workflow is opt-in");
        std::fs::write(&path, "rness.workflow = {}").unwrap();
        let defaults = load(&path).unwrap().workflow.expect("{} enables it");
        assert_eq!(defaults.limits.max_total_agents, 1000);
        assert_eq!(defaults.max_result_chars, 50_000);
        std::fs::write(
            &path,
            "rness.workflow = { max_concurrent_agents = 3, max_total_agents = 20, max_items_per_call = 7, \
             script_budget_ms = 250, memory_mb = 8, max_script_bytes = 1000, dispose_grace_ms = 10, max_result_chars = 99 }",
        )
        .unwrap();
        let config = load(&path).unwrap().workflow.unwrap();
        assert_eq!(config.limits.max_concurrent_agents, 3);
        assert_eq!(config.limits.max_total_agents, 20);
        assert_eq!(config.limits.max_items_per_call, 7);
        assert_eq!(
            config.limits.script_budget,
            std::time::Duration::from_millis(250)
        );
        assert_eq!(config.limits.memory_bytes, 8 * 1024 * 1024);
        assert_eq!(config.limits.max_script_bytes, 1000);
        assert_eq!(
            config.limits.dispose_grace,
            std::time::Duration::from_millis(10)
        );
        assert_eq!(config.max_result_chars, 99);
        for invalid in [
            "{ max_total_agents = 0 }",
            "{ max_total_agents = -1 }",
            "{ max_total_agents = 1.5 }",
            "{ max_total_agents = '5' }",
            "{ typo = 1 }",
            "{ 5 }",
        ] {
            std::fs::write(&path, format!("rness.workflow = {invalid}")).unwrap();
            assert!(load(&path).is_err(), "{invalid} should be rejected");
        }
    }

    #[test]
    fn agent_delegation_is_explicit_and_profile_optional() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("init.lua");
        std::fs::write(&path, r#"
            rness.agents.declare('principal', {description='Main', instructions='Plan'})
            rness.agents.declare('worker', {description='Work', instructions='Implement', subagent=true})
            rness.default_agent = 'principal'
        "#).unwrap();
        let config = load(&path).unwrap();
        assert!(!config.agents["principal"].subagent);
        assert!(config.agents["worker"].subagent);
        assert!(config.agents["worker"].profile.is_none());
        assert_eq!(config.default_agent.as_deref(), Some("principal"));
    }

    #[tokio::test]
    async fn plugins_are_explicit_deferred_ordered_and_frozen() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("plugins")).unwrap();
        std::fs::write(
            dir.path().join("plugins/b.lua"),
            "assert(mounted); order = 'b'",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("plugins/a.lua"),
            "assert(order == 'b'); order = order .. 'a'",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("plugins/unselected.lua"),
            "error('must not run')",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("init.lua"),
            "rness.plugins.load('b'); rness.plugins.load('a'); assert(order == nil)",
        )
        .unwrap();
        let (host, config) =
            crate::plugin_host::LuaHost::spawn_from_init(dir.path().join("init.lua")).unwrap();
        assert_eq!(config.plugins, vec!["b", "a"]);
        host.load(
            "mount-check",
            "assert(order == nil); mounted = true; assert(not pcall(rness.plugins.load, 'late'))",
        )
        .await
        .unwrap();
        let sources = crate::loader::discover(dir.path(), &config.plugins).unwrap();
        assert!(crate::loader::load_all(&host, &sources).await.is_empty());
        host.load("check", "assert(order == 'ba')").await.unwrap();
        for script in [
            "rness.plugins.load('../bad')",
            "rness.plugins.load('a'); rness.plugins.load('a')",
        ] {
            std::fs::write(dir.path().join("init.lua"), script).unwrap();
            assert!(load(&dir.path().join("init.lua")).is_err());
        }
    }

    #[test]
    fn sandbox_setup_is_startup_only_and_roles_cannot_broaden_it() {
        let root = tempfile::tempdir().unwrap();
        let init = root.path().join("init.lua");
        std::fs::write(
            &init,
            r#"
            rness.sandbox.setup({ default = "workspace-write" })
            rness.agents.declare("reader", {
              description = "Read files", instructions = "Do not modify files",
              sandbox = "read-only",
            })
            "#,
        )
        .unwrap();
        let config = load(&init).unwrap();
        assert_eq!(
            config.sandbox.default,
            rness_engine::sandbox::SandboxMode::WorkspaceWrite
        );
        assert_eq!(
            config.agents["reader"].sandbox,
            Some(rness_engine::sandbox::SandboxMode::ReadOnly)
        );

        std::fs::write(
            &init,
            r#"
            rness.sandbox.setup({ default = "read-only" })
            rness.agents.declare("writer", {
              description = "Write files", instructions = "Write files",
              sandbox = "workspace-write",
            })
            "#,
        )
        .unwrap();
        let error = match load(&init) {
            Ok(_) => panic!("broadening agent sandbox must be rejected"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("broadens global sandbox"));
    }

    #[test]
    fn repeated_sandbox_setup_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        std::fs::write(
            &init,
            r#"
            rness.sandbox.setup({ default = "workspace-write" })
            rness.sandbox.setup({ default = "read-only" })
            "#,
        )
        .unwrap();
        let error = match load(&init) {
            Ok(_) => panic!("duplicate sandbox setup must be rejected"),
            Err(error) => error,
        };
        assert!(error
            .to_string()
            .contains("sandbox.setup may only be called once"));
    }

    #[tokio::test]
    async fn sandbox_is_opt_in_and_startup_only() {
        use rness_engine::sandbox::SandboxMode;
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        for script in [
            "",
            "rness.agents.declare('worker', {description='Work', instructions='Work'})",
        ] {
            std::fs::write(&init, script).unwrap();
            let config = load(&init).unwrap();
            assert!(!config.sandbox_configured);
            assert_eq!(config.sandbox.default, SandboxMode::DangerFullAccess);
            assert!(config.agents.values().all(|agent| agent.sandbox.is_none()));
        }
        std::fs::write(&init, "rness.sandbox.setup({default='read-only'})").unwrap();
        let (host, config) = crate::plugin_host::LuaHost::spawn_from_init(init).unwrap();
        assert_eq!(config.sandbox.default, SandboxMode::ReadOnly);
        assert!(host
            .load(
                "late",
                "rness.sandbox.setup({default='danger-full-access'})"
            )
            .await
            .is_err());
    }

    #[test]
    fn sandbox_rejects_invalid_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        for value in [
            "{default='invalid'}",
            "{unknown=true}",
            "{unavailable='allow'}",
            "{agent_overrides='allow'}",
            "{process={unix_shell=''}}",
            "{process={windows_container_pids=0}}",
            "{process={windows_container_image='--privileged'}}",
        ] {
            std::fs::write(&init, format!("rness.sandbox.setup({value})")).unwrap();
            assert!(load(&init).is_err(), "{value}");
        }
    }

    #[test]
    fn missing_file_is_empty() {
        let config = load(std::path::Path::new("/nonexistent/rness/config.lua")).unwrap();
        assert!(config.default_profile.is_none());
        assert!(config.providers.is_empty());
    }
}
