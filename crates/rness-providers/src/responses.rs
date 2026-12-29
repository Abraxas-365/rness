//! Responses API adapter: the ChatGPT backend (a ChatGPT Plus/Pro
//! subscription, "Sign in with ChatGPT") and plain `/responses` endpoints
//! with an API key or a declared OAuth sign-in.
//!
//! ChatGPT wire notes (matching Codex CLI's client, verified against pi
//! and opencode):
//! - endpoint `POST {base}/codex/responses`, SSE stream mandatory
//! - `store: false` is required (the backend rejects stored responses)
//! - system prompt goes in top-level `instructions`, not an input item
//! - assistant history replays as `function_call` / output `message`
//!   items; tool results as `function_call_output`
//! - `response.completed` may carry an EMPTY output array — accumulate
//!   `response.output_item.done` items as the source of truth
//! - 401 → refresh token once and retry

use std::time::Instant;

use async_trait::async_trait;
use rness_engine::session::projection::{ModelContext, ModelTurn};
use rness_engine::turn::provider::{Provider, ProviderError, StepOutcome, StepRequest};
use rness_protocol::events::{AssistantMessage, ContentPart, Reasoning, StopReason, Usage};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::auth::openai::{account_id, ChatGptFlow};
use crate::auth::{AuthError, CredentialStore, OAuthSource, Tokens};
use crate::sse::{SsePull, SseReader};

pub const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api";
const ORIGINATOR: &str = "rness";

pub struct ResponsesProvider {
    images: Option<(
        std::sync::Arc<rness_engine::images::ImageStore>,
        rness_engine::images::ImagePolicy,
    )>,
    idle_timeout: Option<std::time::Duration>,
    client: reqwest::Client,
    headers: crate::headers::ProviderHeaders,
    base_url: String,
    /// Path appended to `base_url`: `/codex/responses` for ChatGPT,
    /// `/responses` for a plain Responses endpoint.
    path: &'static str,
    auth: ResponsesAuth,
    model: String,
    /// Ask for reasoning summaries and encrypted reasoning items. Off for
    /// models that reject the `reasoning` parameter.
    reasoning: bool,
}

enum ResponsesAuth {
    /// ChatGPT subscription OAuth, with the ChatGPT backend's headers.
    ChatGpt(OAuthSource),
    /// The access token of a declared sign-in as a plain bearer.
    OAuth(OAuthSource),
    ApiKey(String),
    /// Authentication supplied by a composite transport (GitHub Copilot).
    Signed(crate::RequestSigner),
}

impl ResponsesAuth {
    /// Tokens are refreshed near expiry, and once after a 401.
    fn source(&self) -> Option<&OAuthSource> {
        match self {
            Self::ChatGpt(source) | Self::OAuth(source) => Some(source),
            Self::ApiKey(_) | Self::Signed(_) => None,
        }
    }
}

impl ResponsesProvider {
    /// The ChatGPT backend with the subscription tokens in `store`.
    pub fn chatgpt(store: CredentialStore, model: impl Into<String>) -> Self {
        let source = OAuthSource::new(store, std::sync::Arc::new(ChatGptFlow::default()));
        Self::chatgpt_with(source, model)
    }

    /// The ChatGPT backend with the tokens of `source`.
    pub fn chatgpt_with(source: OAuthSource, model: impl Into<String>) -> Self {
        Self {
            path: "/codex/responses",
            ..Self::plain(ResponsesAuth::ChatGpt(source), DEFAULT_BASE_URL, model)
        }
    }

    /// `POST {base_url}/responses` with an API key.
    pub fn with_api_key(
        key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self::plain(ResponsesAuth::ApiKey(key.into()), base_url, model)
    }

    /// `POST {base_url}/responses` with the tokens of a declared sign-in.
    pub fn with_oauth(
        source: OAuthSource,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self::plain(ResponsesAuth::OAuth(source), base_url, model)
    }

    /// `POST {base_url}/responses` whose authentication headers `signer`
    /// attaches (no ChatGPT account headers, no refresh).
    pub(crate) fn signed(
        signer: crate::RequestSigner,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self::plain(ResponsesAuth::Signed(signer), base_url, model)
    }

    fn plain(auth: ResponsesAuth, base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            images: None,
            idle_timeout: crate::sse::DEFAULT_IDLE_TIMEOUT,
            client: crate::http_client(crate::connect_timeout(crate::sse::DEFAULT_IDLE_TIMEOUT)),
            headers: Default::default(),
            base_url: base_url.into(),
            path: "/responses",
            auth,
            model: model.into(),
            reasoning: true,
        }
    }

    /// Any server and any model may be behind a plain endpoint.
    fn is_generic(&self) -> bool {
        matches!(
            self.auth,
            ResponsesAuth::OAuth(_) | ResponsesAuth::ApiKey(_)
        )
    }

    /// Whether to request reasoning summaries (default on).
    pub(crate) fn with_reasoning(mut self, reasoning: bool) -> Self {
        self.reasoning = reasoning;
        self
    }

    pub fn with_images(
        mut self,
        store: std::sync::Arc<rness_engine::images::ImageStore>,
        policy: rness_engine::images::ImagePolicy,
    ) -> Self {
        self.images = Some((store, policy));
        self
    }

    /// Apply validated headers to inference and file requests, never OAuth.
    pub fn with_headers(
        mut self,
        headers: crate::headers::ProviderHeaders,
    ) -> Result<Self, reqwest::Error> {
        self.client = headers.client(crate::connect_timeout(self.idle_timeout))?;
        self.headers = headers;
        Ok(self)
    }

    pub fn with_stream_idle_timeout(mut self, timeout: Option<std::time::Duration>) -> Self {
        self.idle_timeout = timeout;
        // The connect bound follows the idle timeout (see `connect_timeout`).
        if let Ok(client) = self.headers.client(crate::connect_timeout(timeout)) {
            self.client = client;
        }
        self
    }

    /// Point at a mock server (tests).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    fn build_body(&self, request: &StepRequest<'_>) -> Result<Value, ProviderError> {
        crate::validate_image_roles(request.context, self.images.is_some())?;
        let images = self
            .images
            .as_ref()
            .map(|(store, policy)| (store.clone(), store.effective_request_policy(policy)));
        let projected = images
            .as_ref()
            .map(|(store, policy)| store.project_request_cow(request.context, policy))
            .transpose()
            .map_err(crate::image_error)?;
        let request = StepRequest {
            context: projected.as_deref().unwrap_or(request.context),
            system: request.system,
            tools: request.tools,
            on_delta: request.on_delta,
        };
        if matches!(
            request.context.config.reasoning,
            Some(Reasoning::BudgetTokens { .. })
        ) {
            return Err(ProviderError {
                code: "PROVIDER",
                retry_after: None,
                message: "reasoning budget tokens are unsupported by OpenAI Responses; use effort"
                    .into(),
                retryable: false,
            });
        }
        let mut body = json!({
            "model": self.model,
            "instructions": request.system,
            "input": input_items(request.context, images.as_ref())?,
            "store": false,
            "stream": true,
            "parallel_tool_calls": true,
        });
        let effort_set = matches!(
            request.context.config.reasoning,
            Some(Reasoning::Effort { .. })
        );
        // Models without reasoning reject the field, so a generic endpoint
        // gets it only when an effort was chosen.
        if self.reasoning && (effort_set || !self.is_generic()) {
            body["include"] = json!(["reasoning.encrypted_content"]);
            body["reasoning"] = json!({ "summary": "auto" });
        }
        if let Some(Reasoning::Effort { effort }) = &request.context.config.reasoning {
            // A model without reasoning efforts rejects the field.
            if self.reasoning {
                body["reasoning"]["effort"] = json!(effort);
            }
        }
        if let Some(max_output_tokens) = request.context.config.max_output_tokens {
            body["max_output_tokens"] = json!(max_output_tokens);
        }
        if let Some(temperature) = request.context.config.temperature {
            body["temperature"] = json!(temperature);
        }
        if !request.tools.is_empty() {
            body["tools"] = Value::Array(
                request
                    .tools
                    .iter()
                    .map(|t| {
                        json!({
                            "type": "function",
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                            "strict": false,
                        })
                    })
                    .collect(),
            );
            body["tool_choice"] = json!("auto");
        }
        Ok(body)
    }

    fn request_for(&self, tokens: Option<&Tokens>, body: &Value) -> reqwest::RequestBuilder {
        let req = self
            .client
            .post(format!("{}{}", self.base_url, self.path))
            .header("accept", "text/event-stream");
        let mut req = crate::json_body(req, body);
        if let Some(tokens) = tokens {
            req = req.bearer_auth(&tokens.access_token);
        }
        match &self.auth {
            ResponsesAuth::Signed(signer) => signer(req, body),
            ResponsesAuth::ApiKey(key) => req.bearer_auth(key),
            ResponsesAuth::OAuth(_) => req,
            ResponsesAuth::ChatGpt(_) => {
                req = req
                    .header("openai-beta", "responses=experimental")
                    .header("originator", ORIGINATOR);
                match tokens.and_then(account_id) {
                    Some(account) => req.header("chatgpt-account-id", account),
                    None => req,
                }
            }
        }
    }
}

// -- context → input items -------------------------------------------------

fn input_items(
    context: &ModelContext,
    images: Option<&(
        std::sync::Arc<rness_engine::images::ImageStore>,
        rness_engine::images::ImagePolicy,
    )>,
) -> Result<Vec<Value>, ProviderError> {
    let mut items = Vec::new();
    for turn in &context.turns {
        match turn {
            ModelTurn::User { content } => {
                let mut parts = Vec::new();
                for part in content {
                    match part {
                        ContentPart::Text { text } if !text.is_empty() => {
                            parts.push(json!({"type":"input_text", "text":text}))
                        }
                        ContentPart::Image { attachment } => {
                            let (store, policy) = images.ok_or_else(|| {
                                crate::image_error("image store not configured".into())
                            })?;
                            let (mime, data) = store
                                .request_image(attachment, policy)
                                .map_err(crate::image_error)?;
                            use base64::Engine;
                            parts.push(json!({"type":"input_image", "image_url":format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(data))}));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    items.push(json!({"type": "message", "role": "user", "content": parts}));
                }
            }
            ModelTurn::Assistant { content } => {
                let text: Vec<Value> = content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text { text } if !text.is_empty() => {
                            Some(json!({"type": "output_text", "text": text}))
                        }
                        _ => None,
                    })
                    .collect();
                if !text.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": text,
                    }));
                }
                for p in content {
                    if let ContentPart::ToolUse { call, name, args } = p {
                        let arguments = if args.is_null() {
                            "{}".to_string()
                        } else {
                            args.to_string()
                        };
                        items.push(json!({
                            "type": "function_call",
                            "call_id": call,
                            "name": name,
                            "arguments": arguments,
                        }));
                    }
                }
            }
            ModelTurn::ToolResults { results } => {
                for r in results {
                    let output = if r.output.is_empty() && r.is_error {
                        "(tool reported an error)"
                    } else {
                        &r.output
                    };
                    let output = if r.content.iter().any(|p| {
                        matches!(
                            p,
                            rness_protocol::events::ToolResultContentPart::Image { .. }
                        )
                    }) {
                        let mut parts = Vec::new();
                        for part in r.effective_content() {
                            match part {
                                rness_protocol::events::ToolResultContentPart::Text { text } => {
                                    parts.push(json!({"type":"input_text", "text":text}))
                                }
                                rness_protocol::events::ToolResultContentPart::Image {
                                    attachment,
                                } => {
                                    let (store, policy) = images.ok_or_else(|| {
                                        crate::image_error("image store not configured".into())
                                    })?;
                                    let (mime, data) = store
                                        .request_image(&attachment, policy)
                                        .map_err(crate::image_error)?;
                                    use base64::Engine;
                                    parts.push(json!({"type":"input_image", "image_url":format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(data))}));
                                }
                            }
                        }
                        json!(parts)
                    } else {
                        json!(output)
                    };
                    items.push(json!({
                        "type": "function_call_output",
                        "call_id": r.call,
                        "output": output,
                    }));
                }
            }
        }
    }
    Ok(items)
}

// -- stream accumulation ---------------------------------------------------

#[derive(Default)]
struct Accumulator<'a> {
    /// Finished output items (`response.output_item.done`), model order.
    items: Vec<Value>,
    /// `output_index` → `call_id` of streamed function calls.
    call_ids: std::collections::HashMap<u64, String>,
    chunks: crate::chunks::ChunkLog<'a>,
    usage: Usage,
    status: Option<String>,
    error: Option<String>,
    done: bool,
}

impl Accumulator<'_> {
    /// Unknown event types are ignored; an empty payload is skipped; a
    /// non-JSON payload is an error (the stream is corrupt).
    fn apply(&mut self, event: &str, data: &str, at_ms: u64) -> Result<(), String> {
        if data.trim().is_empty() {
            return Ok(());
        }
        let mut v: Value =
            serde_json::from_str(data).map_err(|e| format!("responses: bad json: {e}"))?;
        match event {
            "response.output_text.delta" => {
                if let Some(t) = v["delta"].as_str() {
                    self.chunks.text(t, at_ms);
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(t) = v["delta"].as_str() {
                    self.chunks.thinking(t, at_ms);
                }
            }
            "response.output_item.added" => {
                // Copilot rotates item ids on every event; the output index
                // and the call id are the stable keys.
                if v["item"]["type"] == "function_call" {
                    if let (Some(index), Some(call)) =
                        (v["output_index"].as_u64(), v["item"]["call_id"].as_str())
                    {
                        self.call_ids.insert(index, call.to_string());
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(t) = v["delta"].as_str() {
                    let call = v["output_index"]
                        .as_u64()
                        .and_then(|index| self.call_ids.get(&index).cloned())
                        .unwrap_or_else(|| v["item_id"].as_str().unwrap_or_default().to_string());
                    self.chunks.tool_args(&call, t, at_ms);
                }
            }
            "response.output_item.done" => {
                // Moved, not cloned: the item can hold tens of MiB of args.
                if let Some(item) = v.get_mut("item").map(Value::take) {
                    if !item.is_null() {
                        self.items.push(item);
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                let response = &v["response"];
                self.status = response["status"].as_str().map(String::from).or_else(|| {
                    Some(
                        if event.ends_with("incomplete") {
                            "incomplete"
                        } else {
                            "completed"
                        }
                        .into(),
                    )
                });
                let usage = &response["usage"];
                if !usage.is_null() {
                    let input_tokens = usage["input_tokens"].as_u64().unwrap_or(0);
                    self.usage.output_tokens = usage["output_tokens"].as_u64().unwrap_or(0);
                    // Responses API: automatic caching reports cached/written
                    // tokens in usage.input_tokens_details. Unlike Anthropic,
                    // these are a *subset* of input_tokens, not additive, so
                    // input_tokens must be reduced to keep Usage semantics
                    // consistent across providers (input_tokens = newly
                    // processed tokens only).
                    self.usage.cache_read_tokens = usage["input_tokens_details"]["cached_tokens"]
                        .as_u64()
                        .unwrap_or(0);
                    self.usage.cache_write_tokens = usage["input_tokens_details"]
                        ["cache_write_tokens"]
                        .as_u64()
                        .unwrap_or(0);
                    self.usage.input_tokens = input_tokens
                        .saturating_sub(self.usage.cache_read_tokens)
                        .saturating_sub(self.usage.cache_write_tokens);
                }
                // The completed payload's output array can be empty; only
                // trust it when we accumulated nothing.
                if self.items.is_empty() {
                    if let Some(Value::Array(output)) =
                        v.pointer_mut("/response/output").map(Value::take)
                    {
                        self.items = output;
                    }
                }
                self.done = true;
            }
            "response.failed" => {
                let message = v["response"]["error"]["message"]
                    .as_str()
                    .unwrap_or("response failed")
                    .to_string();
                self.error = Some(message);
                self.done = true;
            }
            "error" => {
                self.error = Some(v["message"].as_str().unwrap_or("stream error").to_string());
                self.done = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self, model: &str) -> AssistantMessage {
        // First: a huge tool call's timed record (dropped from committed
        // messages) must not be alive while its arguments are parsed.
        let chunks = self.chunks.into_committed();
        let mut content = Vec::new();
        let mut saw_tool_use = false;
        for mut item in self.items {
            match item["type"].as_str().unwrap_or_default() {
                "message" => {
                    for c in item["content"].as_array().into_iter().flatten() {
                        match c["type"].as_str().unwrap_or_default() {
                            "output_text" => {
                                if let Some(t) = c["text"].as_str().filter(|t| !t.is_empty()) {
                                    content.push(ContentPart::Text { text: t.into() });
                                }
                            }
                            "refusal" => {
                                if let Some(r) = c["refusal"].as_str().filter(|r| !r.is_empty()) {
                                    content.push(ContentPart::Text {
                                        text: format!("[Refused] {r}"),
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "reasoning" => {
                    let text: String = item["summary"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.is_empty() {
                        content.push(ContentPart::Thinking {
                            text,
                            signature: None,
                        });
                    }
                }
                "function_call" => {
                    saw_tool_use = true;
                    let args = serde_json::from_str(item["arguments"].as_str().unwrap_or("{}"))
                        .unwrap_or(json!({}));
                    // Free the raw argument string before the next item.
                    item["arguments"].take();
                    content.push(ContentPart::ToolUse {
                        call: item["call_id"].as_str().unwrap_or_default().into(),
                        name: item["name"].as_str().unwrap_or_default().into(),
                        args,
                    });
                }
                _ => {}
            }
        }
        let stop = if saw_tool_use {
            StopReason::ToolUse
        } else if self.status.as_deref() == Some("incomplete") {
            StopReason::MaxTokens
        } else {
            StopReason::EndTurn
        };
        AssistantMessage {
            model: model.to_string(),
            content,
            stop,
            usage: self.usage,
            estimated_input: 0,
            chunks,
        }
    }
}

// -- the provider ----------------------------------------------------------

#[async_trait]
impl Provider for ResponsesProvider {
    fn configure_images(
        &mut self,
        store: std::sync::Arc<rness_engine::images::ImageStore>,
        policy: rness_engine::images::ImagePolicy,
    ) {
        self.images = Some((store, policy));
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn supports_max_output_tokens(&self) -> bool {
        self.is_generic()
    }

    async fn step(&self, request: StepRequest<'_>, cancel: &CancellationToken) -> StepOutcome {
        let started = Instant::now();
        let body = match self.build_body(&request) {
            Ok(body) => body,
            Err(error) => {
                return StepOutcome::Failed {
                    error,
                    partial: vec![],
                }
            }
        };

        let auth_failed = |source: &OAuthSource, e: AuthError| StepOutcome::Failed {
            error: crate::auth_error(source, e),
            partial: vec![],
        };
        let mut tokens = None;
        if let Some(source) = self.auth.source() {
            match source.resolve().await {
                Ok(t) => tokens = Some(t),
                Err(e) => return auth_failed(source, e),
            }
        }

        let mut refreshed = false;
        let response = loop {
            let sent = tokio::select! {
                biased;
                _ = cancel.cancelled() => return StepOutcome::Cancelled { partial: vec![] },
                _ = crate::sse::idle_deadline(self.idle_timeout) => return StepOutcome::Failed { error: ProviderError { code: "TIMEOUT", retry_after: None, message: "TIMEOUT: waiting for provider response".into(), retryable: true }, partial: vec![] },
                r = self.request_for(tokens.as_ref(), &body).send() => r,
            };
            let response = match sent {
                Ok(r) => r,
                Err(e) => {
                    return StepOutcome::Failed {
                        error: crate::transport_error(&e),
                        partial: vec![],
                    }
                }
            };

            let status = response.status();
            if let (Some(source), reqwest::StatusCode::UNAUTHORIZED, false) =
                (self.auth.source(), status, refreshed)
            {
                refreshed = true;
                match source.handle_unauthorized().await {
                    Ok(t) => {
                        tokens = Some(t);
                        continue;
                    }
                    Err(e) => return auth_failed(source, e),
                }
            }
            if !status.is_success() {
                let retry_after = crate::sse::retry_after(response.headers());
                let retryable = status.as_u16() == 429 || status.is_server_error();
                let text = response.text().await.unwrap_or_default();
                let message = crate::error_message(&text, &status.to_string());
                return StepOutcome::Failed {
                    error: ProviderError {
                        code: crate::request_error_code(status.as_u16(), &text),
                        retry_after,
                        message,
                        retryable,
                    },
                    partial: vec![],
                };
            }
            break response;
        };
        let response = match crate::reject_non_sse(response, self.idle_timeout, cancel).await {
            Ok(response) => response,
            Err(outcome) => return outcome,
        };

        let mut reader = SseReader::new(response.bytes_stream(), self.idle_timeout);
        let mut acc = Accumulator {
            chunks: crate::chunks::ChunkLog::new(request.on_delta),
            ..Default::default()
        };
        loop {
            match reader.pull(cancel).await {
                SsePull::Event { event, data } => {
                    if let Some(error) = crate::stream_overflow(&event, &data) {
                        return StepOutcome::Failed {
                            error,
                            partial: acc.chunks.into_partial(),
                        };
                    }
                    let at_ms = started.elapsed().as_millis() as u64;
                    if let Err(message) = acc.apply(&event, &data, at_ms) {
                        return StepOutcome::Failed {
                            error: ProviderError {
                                code: "PROVIDER",
                                retry_after: None,
                                message,
                                retryable: true,
                            },
                            partial: acc.chunks.into_partial(),
                        };
                    }
                    if acc.done {
                        if let Some(message) = acc.error {
                            return StepOutcome::Failed {
                                error: ProviderError {
                                    code: "PROVIDER",
                                    retry_after: None,
                                    message,
                                    retryable: true,
                                },
                                partial: acc.chunks.into_partial(),
                            };
                        }
                        return StepOutcome::Committed(acc.finish(&self.model));
                    }
                }
                SsePull::Timeout => {
                    return StepOutcome::Failed {
                        error: ProviderError {
                            code: "TIMEOUT",
                            retry_after: None,
                            message: "TIMEOUT: provider stream inactivity timeout".into(),
                            retryable: true,
                        },
                        partial: acc.chunks.into_partial(),
                    }
                }
                SsePull::Done => {
                    if let Some(message) = acc.error {
                        return StepOutcome::Failed {
                            error: ProviderError {
                                code: "PROVIDER",
                                retry_after: None,
                                message,
                                retryable: true,
                            },
                            partial: acc.chunks.into_partial(),
                        };
                    }
                    if !acc.done {
                        return crate::truncated(
                            "responses",
                            "response.completed",
                            acc.chunks.into_partial(),
                        );
                    }
                    return StepOutcome::Committed(acc.finish(&self.model));
                }
                SsePull::Cancelled => {
                    return StepOutcome::Cancelled {
                        partial: acc.chunks.into_partial(),
                    }
                }
                SsePull::Error(e) => {
                    return StepOutcome::Failed {
                        error: ProviderError {
                            code: "PROVIDER",
                            retry_after: None,
                            message: format!("stream: {e}"),
                            retryable: true,
                        },
                        partial: acc.chunks.into_partial(),
                    }
                }
            }
        }
    }
}
