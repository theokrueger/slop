//! Provider registry, credentials, and cached endpoint catalogs.

mod abliteration;
mod bifrost;
mod llamacpp;
mod openai;
mod openai_plan;
mod opencode_go;
mod openrouter;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::images::{ImageBlock, inferred_input_modalities, normalize_input_modalities};

use abliteration::Abliteration;
use bifrost::Bifrost;
use llamacpp::LlamaCpp;
use openai::OpenAI;
use openai_plan::OpenAIPlan;
use opencode_go::OpenCodeGo;
use openrouter::OpenRouter;

static ABLITERATION: Abliteration = Abliteration;
static BIFROST: Bifrost = Bifrost;
static LLAMACPP: LlamaCpp = LlamaCpp;
static OPENCODE_GO: OpenCodeGo = OpenCodeGo;
static OPENAI: OpenAI = OpenAI;
static OPENAI_PLAN: OpenAIPlan = OpenAIPlan;
static OPENROUTER: OpenRouter = OpenRouter;

pub const DEFAULT_THINKING_LEVELS: [&str; 4] = ["off", "low", "medium", "high"];

/// Boundary between qw and a model provider. Providers supply their auth
/// environment, model-list endpoint, and parsing for the cached endpoint data.
pub trait Provider: std::fmt::Debug + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    fn auth_env(&self) -> &'static [&'static str];
    fn models_endpoint(&self, data_dir: &Path) -> String;
    fn parse_models(&self, body: &str, models_endpoint: &str) -> Result<Vec<ModelEndpoint>>;

    /// A configurable provider can ask for its base URL during login.
    fn has_custom_base_url(&self) -> bool {
        false
    }

    fn base_url(&self, _data_dir: &Path) -> Option<String> {
        None
    }

    fn normalize_base_url(&self, _value: &str) -> Result<String> {
        anyhow::bail!("{} does not support a custom base URL", self.name())
    }

    /// Gateway resolved from the stored credential, for providers whose
    /// requests and catalog must target the same server.
    fn configured_base_url(&self, _stored_base_url: Option<&str>) -> Option<String> {
        None
    }

    /// Local gateways may accept an arbitrary placeholder credential.
    fn anonymous_api_key(&self) -> Option<&'static str> {
        None
    }

    /// Extra headers required for inference requests.
    fn request_headers(&self, _data_dir: &Path, _session_id: &str) -> Vec<(&'static str, String)> {
        Vec::new()
    }
}

pub fn all() -> Vec<&'static dyn Provider> {
    vec![
        &ABLITERATION,
        &BIFROST,
        &LLAMACPP,
        &OPENAI,
        &OPENAI_PLAN,
        &OPENCODE_GO,
        &OPENROUTER,
    ]
}

fn find(id: &str) -> Option<&'static dyn Provider> {
    all().into_iter().find(|provider| provider.id() == id)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelEndpoint {
    pub id: String,
    pub name: String,
    /// API family to base URL, for example `messages` or `chat-completions`.
    pub apis: BTreeMap<String, String>,
    pub context_window: Option<u64>,
    #[serde(default)]
    pub max_context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub input_cost: f64,
    #[serde(default)]
    pub output_cost: f64,
    #[serde(default)]
    pub cache_read_cost: f64,
    #[serde(default)]
    pub cache_write_cost: f64,
    #[serde(default)]
    pub thinking_levels: Vec<String>,
    #[serde(default)]
    pub default_thinking_level: String,
    /// Input modalities, pi-style: `["text"]` or `["text", "image"]`.
    #[serde(default)]
    pub input: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedCatalog {
    pub provider: String,
    pub endpoint: String,
    pub fetched_at: u64,
    pub models: Vec<ModelEndpoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub provider: String,
    pub provider_name: String,
    pub id: String,
    pub name: String,
    pub context_window: Option<u64>,
    #[serde(default)]
    pub max_context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    pub input_cost: f64,
    pub output_cost: f64,
    pub cache_read_cost: f64,
    pub cache_write_cost: f64,
    pub thinking_levels: Vec<String>,
    pub default_thinking_level: String,
    pub apis: BTreeMap<String, String>,
    pub input: Vec<String>,
}

impl ModelChoice {
    /// Codex-style active window: the model's normal input budget, clamped to
    /// any maximum the catalog exposes.
    pub fn active_context_window(&self) -> Option<u64> {
        let window = self.context_window.filter(|limit| *limit > 0);
        let max = self.max_context_window.filter(|limit| *limit > 0);
        match (window, max) {
            (Some(window), Some(max)) => Some(window.min(max)),
            (window, max) => window.or(max),
        }
    }

    /// Hard ceiling for context use and compaction retention. Falls back to
    /// the active window when the provider does not expose a maximum.
    pub fn context_ceiling(&self) -> Option<u64> {
        self.max_context_window
            .filter(|limit| *limit > 0)
            .or(self.active_context_window())
    }

    pub fn supports_images(&self) -> bool {
        let supports = |modalities: &[String]| {
            modalities.iter().any(|modality| {
                let lower = modality.to_ascii_lowercase();
                lower == "image" || lower.starts_with("image/")
            })
        };
        if self.input.is_empty() {
            supports(&inferred_input_modalities(&self.provider, &self.id))
        } else {
            supports(&self.input)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderStatus {
    pub id: String,
    pub name: String,
    pub logged_in: bool,
    pub env_source: Option<String>,
    pub model_count: usize,
    pub fetched_at: Option<u64>,
    pub models_hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshReport {
    pub endpoint: String,
    pub model_count: usize,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AuthFile {
    #[serde(default)]
    providers: BTreeMap<String, StoredCredential>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ModelVisibility {
    /// Model remembered as the default for new sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<DefaultModel>,
    #[serde(default)]
    pub hidden_providers: BTreeSet<String>,
    #[serde(default)]
    pub hidden_models: BTreeSet<String>,
    /// Individual models explicitly shown while their provider is hidden.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub visible_models: BTreeSet<String>,
    /// Providers that cannot currently authenticate, computed at runtime.
    #[serde(skip)]
    pub unavailable_providers: BTreeSet<String>,
}

/// Default model selection persisted in `provider-settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultModel {
    pub provider: String,
    pub id: String,
}

impl ModelVisibility {
    /// A model is hidden when it is individually hidden, or when its whole
    /// provider is hidden and the model has no individual-visible override.
    pub fn model_hidden(&self, provider: &str, id: &str) -> bool {
        let key = model_key(provider, id);
        !self.visible_models.contains(&key)
            && (self.hidden_providers.contains(provider) || self.hidden_models.contains(&key))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCredential {
    api_key: String,
    updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
}

pub fn default_data_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map(|directories| directories.data_dir().join("qw"))
        .unwrap_or_else(|| PathBuf::from(".qw"))
}

pub fn statuses(data_dir: &Path) -> Vec<ProviderStatus> {
    let auth = load_auth(data_dir);
    let settings = load_settings(data_dir).unwrap_or_default();
    let mut statuses = all()
        .into_iter()
        .map(|provider| {
            let cached = load_cache(data_dir, provider.id());
            ProviderStatus {
                id: provider.id().to_owned(),
                name: provider.name().to_owned(),
                logged_in: auth.providers.contains_key(provider.id()),
                env_source: provider
                    .auth_env()
                    .iter()
                    .find(|name| env_value(name).is_some())
                    .map(|name| (*name).to_owned()),
                model_count: cached.as_ref().map_or(0, |catalog| catalog.models.len()),
                fetched_at: cached.map(|catalog| catalog.fetched_at),
                models_hidden: settings.hidden_providers.contains(provider.id()),
            }
        })
        .collect::<Vec<_>>();
    sort_statuses(&mut statuses);
    statuses
}

fn sort_statuses(statuses: &mut [ProviderStatus]) {
    statuses.sort_by(|left, right| {
        right
            .logged_in
            .cmp(&left.logged_in)
            .then_with(|| left.name.cmp(&right.name))
    });
}

/// All cached models, grouped by provider with logged-in providers first.
pub fn models(data_dir: &Path) -> Vec<ModelChoice> {
    let mut models = Vec::new();
    for status in statuses(data_dir) {
        let Some(cached) = load_cache(data_dir, &status.id) else {
            continue;
        };
        let mut provider_models = cached
            .models
            .into_iter()
            .map(|model| {
                let input = if model.input.is_empty() {
                    inferred_input_modalities(&status.id, &model.id)
                } else {
                    normalize_input_modalities(&model.input)
                };
                let context_window =
                    model.context_window.filter(|limit| *limit > 0).or_else(|| {
                        match status.id.as_str() {
                            "openai-plan" => Some(openai_plan::DEFAULT_CONTEXT_WINDOW),
                            "openai" => Some(openai::context_window(&model.id)),
                            _ => None,
                        }
                    });
                let max_context_window = model.max_context_window.filter(|limit| *limit > 0);
                let context_window = match (context_window, max_context_window) {
                    (Some(window), Some(max)) => Some(window.min(max)),
                    (window, max) => window.or(max),
                };
                ModelChoice {
                    provider: status.id.clone(),
                    provider_name: status.name.clone(),
                    id: model.id,
                    name: model.name,
                    context_window,
                    max_context_window,
                    max_tokens: model.max_tokens,
                    input_cost: model.input_cost,
                    output_cost: model.output_cost,
                    cache_read_cost: model.cache_read_cost,
                    cache_write_cost: model.cache_write_cost,
                    thinking_levels: model.thinking_levels,
                    default_thinking_level: model.default_thinking_level,
                    apis: model.apis,
                    input,
                }
            })
            .collect::<Vec<_>>();
        provider_models.sort_by(|left, right| left.name.cmp(&right.name));
        models.extend(provider_models);
    }
    models
}

/// Models shown in the picker. Hidden providers remain available to an active
/// session or configured default; hiding only changes discovery in `/models`.
pub fn visible_models(data_dir: &Path) -> Vec<ModelChoice> {
    let visibility = model_visibility(data_dir);
    models(data_dir)
        .into_iter()
        .filter(|model| {
            !visibility.unavailable_providers.contains(&model.provider)
                && !visibility.model_hidden(&model.provider, &model.id)
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// Uncached prompt tokens.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Some gateways give a total without an input/output breakdown. Do not
    /// turn it into billable input tokens or a cache baseline.
    pub unclassified_tokens: u64,
}

impl Usage {
    /// Catalog prices are per million tokens. Unclassified totals are not billable.
    pub(crate) fn cost_usd(self, model: &ModelChoice) -> f64 {
        (self.input_tokens as f64 * model.input_cost
            + self.output_tokens as f64 * model.output_cost
            + self.cache_read_tokens as f64 * model.cache_read_cost
            + self.cache_write_tokens as f64 * model.cache_write_cost)
            / 1_000_000.0
    }

    pub(crate) fn has_context(self) -> bool {
        self.prompt_tokens() > 0 || self.unclassified_tokens > 0
    }

    pub fn prompt_tokens(self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    pub fn context_tokens(self) -> u64 {
        self.prompt_tokens()
            .saturating_add(self.output_tokens)
            .saturating_add(self.unclassified_tokens)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON arguments as returned by the provider.
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub text: String,
    pub thinking: String,
    /// Provider-specific replay metadata for `thinking`, analogous to
    /// `thinkingSignature`. Anthropic returns an opaque signature, Chat
    /// Completions returns the reasoning field name, Responses returns the
    /// reasoning item JSON, and Gemini returns a thought signature.
    pub thinking_signature: Option<String>,
    pub usage: Usage,
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RequestOptions<'a> {
    pub system_prompt: Option<&'a str>,
    pub thinking_level: &'a str,
}

impl<'a> RequestOptions<'a> {
    pub const fn new(system_prompt: Option<&'a str>, thinking_level: &'a str) -> Self {
        Self {
            system_prompt,
            thinking_level,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    Text(String),
    Thinking(String),
    /// A tool call whose arguments are still streaming from the provider.
    ToolCallProgress(ToolCallProgress),
    /// A tool call whose arguments form a complete JSON value, so the call can
    /// be dispatched before the response ends. Streamed arguments are prefixes
    /// of the final value, and a complete JSON value (other than a number)
    /// cannot be a strict prefix of another, so these arguments cannot grow.
    ToolCallComplete(ToolCallProgress),
}

/// Everything received so far for a tool call that is still streaming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallProgress {
    /// Provider-assigned position of the call within the current response.
    pub index: usize,
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Default)]
struct ToolCallBuilder {
    id: String,
    // Responses output item IDs are not call IDs. Only use one as a fallback
    // if the entire response ends without supplying the real call_id.
    item_id: String,
    name: String,
    arguments: String,
    complete_reported: bool,
}

/// Snapshot a tool call once its name is known; nameless call fragments
/// cannot be rendered. Endpoints that omit IDs still share one synthetic ID
/// between the stream and the completed call.
fn tool_snapshot(index: usize, builder: &ToolCallBuilder) -> Option<ToolCallProgress> {
    (!builder.name.is_empty()).then(|| ToolCallProgress {
        index,
        id: if builder.id.is_empty() {
            format!("qw_call_{index}")
        } else {
            builder.id.clone()
        },
        name: builder.name.clone(),
        arguments: builder.arguments.clone(),
    })
}

/// Report the latest snapshot, upgrading to a completion once the arguments
/// can no longer change.
fn tool_event(index: usize, builder: &mut ToolCallBuilder) -> Option<StreamEvent> {
    let snapshot = tool_snapshot(index, builder)?;
    if builder.complete_reported {
        return None;
    }
    // Never dispatch against a provisional ID: a later delta can supply the
    // real one and make the same call look like a new request at turn end.
    if !builder.id.is_empty() && arguments_complete(&builder.arguments) {
        builder.complete_reported = true;
        Some(StreamEvent::ToolCallComplete(snapshot))
    } else {
        Some(StreamEvent::ToolCallProgress(snapshot))
    }
}

/// A streamed JSON prefix whose value is already complete. Numbers are
/// excluded because a shorter digit string is a prefix of a longer one.
fn arguments_complete(arguments: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(arguments.trim()) {
        Ok(serde_json::Value::Number(_)) => false,
        Ok(_) => true,
        Err(_) => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// Image content blocks attached to user messages or tool results.
    #[serde(default)]
    pub images: Vec<ImageBlock>,
    #[serde(default)]
    pub is_error: bool,
    /// Reasoning text emitted by the assistant. It is replayed to the provider
    /// along with `thinking_signature` when the same model continues a turn.
    #[serde(default)]
    pub thinking: String,
    #[serde(default)]
    pub thinking_signature: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self::with_parts("user", content, Vec::new(), false)
    }

    pub fn user_with_images(content: impl Into<String>, images: Vec<ImageBlock>) -> Self {
        Self::with_parts("user", content, images, false)
    }

    fn with_parts(
        role: &str,
        content: impl Into<String>,
        images: Vec<ImageBlock>,
        is_error: bool,
    ) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            images,
            is_error,
            thinking: String::new(),
            thinking_signature: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::with_parts("assistant", content, Vec::new(), false)
    }

    pub fn assistant_tools(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        let mut message = Self::with_parts("assistant", content, Vec::new(), false);
        message.tool_calls = tool_calls;
        message
    }

    /// Build an assistant message that carries tool calls and the reasoning
    /// block emitted just before them.
    pub fn assistant_tools_with_thinking(
        content: impl Into<String>,
        thinking: impl Into<String>,
        thinking_signature: Option<String>,
        tool_calls: Vec<ToolCall>,
    ) -> Self {
        let mut message = Self::with_parts("assistant", content, Vec::new(), false);
        message.thinking = thinking.into();
        message.thinking_signature = thinking_signature;
        message.tool_calls = tool_calls;
        message
    }

    /// Build an assistant message that carries a reasoning block.
    pub fn assistant_with_thinking(
        content: impl Into<String>,
        thinking: impl Into<String>,
        thinking_signature: Option<String>,
    ) -> Self {
        let mut message = Self::with_parts("assistant", content, Vec::new(), false);
        message.thinking = thinking.into();
        message.thinking_signature = thinking_signature;
        message
    }

    pub fn tool(content: impl Into<String>, tool_call_id: impl Into<String>) -> Self {
        Self::tool_with_images(content, tool_call_id, Vec::new(), false)
    }

    pub fn tool_with_images(
        content: impl Into<String>,
        tool_call_id: impl Into<String>,
        images: Vec<ImageBlock>,
        is_error: bool,
    ) -> Self {
        let mut message = Self::with_parts("tool", content, images, is_error);
        message.tool_call_id = Some(tool_call_id.into());
        message
    }
}

/// Send one chat request and return the completed response.
pub fn complete(
    data_dir: &Path,
    model: &ModelChoice,
    session_id: &str,
    messages: &[ChatMessage],
    tools: &[ToolSpec],
    system_prompt: Option<&str>,
) -> Result<Completion> {
    complete_with_options(
        data_dir,
        model,
        session_id,
        messages,
        tools,
        RequestOptions::new(system_prompt, &model.default_thinking_level),
    )
}

/// Return a complete response without exposing deltas to the caller.
pub fn complete_with_options(
    data_dir: &Path,
    model: &ModelChoice,
    session_id: &str,
    messages: &[ChatMessage],
    tools: &[ToolSpec],
    options: RequestOptions<'_>,
) -> Result<Completion> {
    // The subscription endpoint expects streaming even for consumers such
    // as goal evaluation, compaction and asides that only need the result.
    if model.provider == "openai-plan" {
        return complete_streaming_with_options(
            data_dir,
            model,
            session_id,
            messages,
            tools,
            options,
            |_| {},
        );
    }
    let (api, response) =
        prepare_request(data_dir, model, session_id, messages, tools, options, false)?;
    let text = response
        .into_string()
        .context("failed to read provider response")?;
    let value: serde_json::Value =
        serde_json::from_str(&text).context("provider returned invalid JSON")?;
    parse_completion(&api, &value)
}

fn parse_completion(api: &str, value: &serde_json::Value) -> Result<Completion> {
    check_stream_error(value)?;
    let mut tool_calls = parse_tool_calls(api, value);
    let incomplete = match api {
        "chat-completions" => {
            chat_finish_reason(&value["choices"][0])?.filter(|reason| *reason == "length")
        }
        "messages" => message_stop_reason(value)?,
        "generate-content" => gemini_finish_reason(value)?,
        "responses" => {
            if let Some(status) = value["status"]
                .as_str()
                .filter(|status| *status != "completed")
            {
                let reason = value["incomplete_details"]["reason"]
                    .as_str()
                    .unwrap_or(status);
                anyhow::bail!("provider response {status}: {reason}");
            }
            None
        }
        _ => None,
    };
    if let Some(reason) = incomplete {
        anyhow::ensure!(
            tool_calls.is_empty(),
            "provider stopped with {reason} during tool calls"
        );
    }
    for (index, call) in tool_calls.iter_mut().enumerate() {
        if call.id.is_empty() {
            call.id = format!("qw_call_{index}");
        }
    }
    validate_tool_calls(&tool_calls)?;
    let mut text = parse_response_value(api, value)?;
    let thinking = parse_thinking(api, value);
    let thinking_signature = parse_thinking_signature(api, value);
    if text.trim().is_empty() && tool_calls.is_empty() && !thinking.trim().is_empty() {
        text = thinking.clone();
    }
    anyhow::ensure!(
        !text.trim().is_empty() || !tool_calls.is_empty(),
        "provider returned an empty response"
    );
    let usage = parse_usage(api, value);
    Ok(Completion {
        text,
        thinking,
        thinking_signature,
        usage,
        tool_calls,
    })
}

fn prepare_request(
    data_dir: &Path,
    model: &ModelChoice,
    session_id: &str,
    messages: &[ChatMessage],
    tools: &[ToolSpec],
    options: RequestOptions<'_>,
    stream: bool,
) -> Result<(String, ureq::Response)> {
    let provider =
        find(&model.provider).with_context(|| format!("unknown provider {}", model.provider))?;
    let (key, configured_base) = resolved_credentials(data_dir, provider);
    let key =
        key.context("provider is not logged in and no API key environment variable is set")?;
    let (api, base_url) = select_api(model)?;
    // A cached catalog or active session can outlive a gateway change. Never
    // send the new credentials or conversation to the previous gateway.
    if let Some(configured_base) = configured_base {
        anyhow::ensure!(
            base_url.trim_end_matches('/') == configured_base,
            "provider gateway changed; refresh the model catalog and reselect the model"
        );
    }
    let endpoint = format!(
        "{}{}",
        base_url.trim_end_matches('/'),
        api_suffix(api, &model.id, stream)
    );
    let mut body = request_body(
        api,
        model,
        messages,
        tools,
        options.system_prompt,
        options.thinking_level,
    )?;
    if stream && api == "chat-completions" {
        body["stream"] = serde_json::json!(true);
        body["stream_options"] = serde_json::json!({ "include_usage": true });
    } else if stream && matches!(api, "messages" | "responses") {
        body["stream"] = serde_json::json!(true);
    }
    if api == "responses" && !model.thinking_levels.is_empty() {
        body["include"] = serde_json::json!(["reasoning.encrypted_content"]);
    }
    if model.provider == "openai-plan" && api == "responses" {
        body["store"] = serde_json::json!(false);
        body["include"] = serde_json::json!(["reasoning.encrypted_content"]);
        body["parallel_tool_calls"] = serde_json::json!(true);
        body["tool_choice"] = serde_json::json!("auto");
    }
    // Streaming responses can legitimately run for longer than any fixed total
    // budget, so only bound connection setup and idle socket reads there.
    let agent = if stream {
        ureq::builder()
            .timeout_connect(Duration::from_secs(120))
            .timeout_read(Duration::from_secs(120))
            .build()
    } else {
        ureq::builder().timeout(Duration::from_secs(120)).build()
    };
    let mut request = agent
        .post(&endpoint)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Content-Type", "application/json")
        .set("User-Agent", "qw/0.1");
    for (name, value) in provider.request_headers(data_dir, session_id) {
        if !value.is_empty() {
            request = request.set(name, &value);
        }
    }
    Ok((api.to_owned(), request.send_json(body).map_err(http_error)?))
}

/// Stream a completion using the provider's native event protocol.
pub fn complete_streaming(
    data_dir: &Path,
    model: &ModelChoice,
    session_id: &str,
    messages: &[ChatMessage],
    tools: &[ToolSpec],
    system_prompt: Option<&str>,
    on_event: impl FnMut(StreamEvent),
) -> Result<Completion> {
    complete_streaming_with_options(
        data_dir,
        model,
        session_id,
        messages,
        tools,
        RequestOptions::new(system_prompt, &model.default_thinking_level),
        on_event,
    )
}

/// Stream a chat completion with an explicit thinking level.
pub fn complete_streaming_with_options(
    data_dir: &Path,
    model: &ModelChoice,
    session_id: &str,
    messages: &[ChatMessage],
    tools: &[ToolSpec],
    options: RequestOptions<'_>,
    on_event: impl FnMut(StreamEvent),
) -> Result<Completion> {
    let (api, response) =
        prepare_request(data_dir, model, session_id, messages, tools, options, true)?;
    let reader = response.into_reader();
    match api.as_str() {
        "messages" => stream_messages(reader, on_event),
        "responses" => stream_responses(reader, on_event),
        "generate-content" => stream_generate_content(reader, on_event),
        "chat-completions" => stream_chat_completions(reader, on_event),
        _ => unreachable!("known API family"),
    }
}

// Some gateways ignore stream=true or return a JSON error with HTTP 200.
// Peek before starting SSE parsing so those errors aren't lost as empty streams.
fn json_stream_fallback(
    reader: &mut impl BufRead,
    api: &str,
    on_event: &mut impl FnMut(StreamEvent),
) -> Result<Option<Completion>> {
    loop {
        let bytes = reader.fill_buf().context("failed to read stream")?;
        let spaces = bytes.iter().take_while(|b| b.is_ascii_whitespace()).count();
        if spaces == 0 {
            if bytes.first() != Some(&b'{') {
                return Ok(None);
            }
            break;
        }
        reader.consume(spaces);
    }
    let value = serde_json::from_reader(reader).context("provider returned invalid JSON")?;
    let completion = parse_completion(api, &value)?;
    if !completion.thinking.is_empty() {
        on_event(StreamEvent::Thinking(completion.thinking.clone()));
    }
    if !completion.text.is_empty() {
        on_event(StreamEvent::Text(completion.text.clone()));
    }
    Ok(Some(completion))
}

// A malformed delta can change the meaning of a tool call even if the remaining
// arguments are valid JSON. Never skip it and return a successful completion.
// SSE allows JSON to span multiple data lines separated by newlines.
fn stream_json(reader: &mut impl BufRead, data: &str) -> Result<serde_json::Value> {
    let mut payload = std::borrow::Cow::Borrowed(data);
    let mut line = String::new();
    loop {
        match serde_json::from_str(&payload) {
            Ok(value) => return Ok(value),
            Err(error) if error.is_eof() => loop {
                line.clear();
                reader
                    .read_line(&mut line)
                    .context("failed to read stream")?;
                let line = line.trim_end();
                if line.is_empty() {
                    return Err(error).context("incomplete JSON in provider stream");
                }
                if let Some(next) = line.strip_prefix("data:") {
                    payload.to_mut().push('\n');
                    payload.to_mut().push_str(next);
                    break;
                }
            },
            Err(error) => return Err(error).context("invalid JSON in provider stream"),
        }
    }
}

fn stream_chat_completions(
    reader: impl std::io::Read,
    mut on_event: impl FnMut(StreamEvent),
) -> Result<Completion> {
    let mut reader = BufReader::new(reader);
    if let Some(completion) = json_stream_fallback(&mut reader, "chat-completions", &mut on_event)?
    {
        return Ok(completion);
    }
    let mut line = String::new();
    let mut saw_terminal = false;
    let mut hit_length_limit = false;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut thinking_signature = None;
    let mut reasoning_details = Vec::new();
    let mut has_reasoning_field = false;
    let mut tools = BTreeMap::<usize, ToolCallBuilder>::new();
    let mut usage = Usage::default();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .context("failed to read stream")?;
        if read == 0 {
            break;
        }
        let trimmed = line.trim_end();
        let Some(data) = trimmed.strip_prefix("data:").map(str::trim_start) else {
            continue;
        };
        if data == "[DONE]" {
            saw_terminal = true;
            break;
        }
        if data.is_empty() {
            continue;
        }
        let chunk = stream_json(&mut reader, data)?;
        check_stream_error(&chunk)?;
        if chunk["usage"].is_object() {
            usage = parse_usage("chat-completions", &chunk);
        }
        let choice = &chunk["choices"][0];
        // Some compatible endpoints close after finish_reason without sending [DONE].
        // Keep reading after finish_reason for usage chunks and any streamed error.
        if let Some(reason) = chat_finish_reason(choice)? {
            saw_terminal = true;
            hit_length_limit |= reason == "length";
        }
        let delta = &choice["delta"];
        let piece = extract_text(&delta["content"]);
        if !piece.is_empty() {
            text.push_str(&piece);
            on_event(StreamEvent::Text(piece));
        }
        let mut reasoning = extract_text(&delta["reasoning_content"]);
        let mut field = "reasoning_content";
        if reasoning.is_empty() {
            reasoning = extract_text(&delta["reasoning"]);
            field = "reasoning";
        }
        if reasoning.is_empty() {
            reasoning = extract_text(&delta["reasoning_text"]);
            field = "reasoning_text";
        }
        if !reasoning.is_empty() {
            has_reasoning_field = true;
            thinking_signature.get_or_insert_with(|| field.to_owned());
            thinking.push_str(&reasoning);
            on_event(StreamEvent::Thinking(reasoning));
        }
        if let Some(details) = delta["reasoning_details"].as_array() {
            for detail in details {
                if !has_reasoning_field && let Some(piece) = reasoning_detail_text(detail) {
                    thinking.push_str(piece);
                    on_event(StreamEvent::Thinking(piece.to_owned()));
                }
                append_reasoning_detail(&mut reasoning_details, detail);
            }
            if !reasoning_details.is_empty() {
                thinking_signature = Some(
                    serde_json::to_string(&reasoning_details)
                        .unwrap_or_else(|_| "reasoning_details".into()),
                );
            }
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            let mut progressed = Vec::new();
            for (position, call) in calls.iter().enumerate() {
                let index = call["index"].as_u64().unwrap_or(position as u64) as usize;
                let builder = tools.entry(index).or_default();
                let mut changed = false;
                if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                    builder.id = id.to_owned();
                    changed = true;
                }
                if let Some(name) = call["function"]["name"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                {
                    builder.name.push_str(name);
                    changed = true;
                }
                if let Some(arguments) = call["function"]["arguments"]
                    .as_str()
                    .filter(|args| !args.is_empty())
                {
                    builder.arguments.push_str(arguments);
                    changed = true;
                }
                if changed && !progressed.contains(&index) {
                    progressed.push(index);
                }
            }
            for index in progressed {
                let event = tools
                    .get_mut(&index)
                    .and_then(|builder| tool_event(index, builder));
                if let Some(event) = event {
                    on_event(event);
                }
            }
        }
    }
    anyhow::ensure!(
        saw_terminal,
        "provider stream ended without [DONE] or finish_reason"
    );
    anyhow::ensure!(
        !hit_length_limit || tools.is_empty(),
        "provider stream stopped with finish_reason: length during tool calls"
    );
    finish_stream_completion(text, thinking, thinking_signature, usage, tools)
}

// Incomplete text can still be displayed. A call whose arguments were already
// complete may have been dispatched while the response streamed, but an
// incomplete turn still ends in an error instead of a tool result.
fn message_stop_reason(delta: &serde_json::Value) -> Result<Option<&str>> {
    match delta["stop_reason"].as_str() {
        None | Some("" | "end_turn" | "stop_sequence" | "tool_use") => Ok(None),
        reason @ Some("max_tokens" | "model_context_window_exceeded" | "pause_turn") => Ok(reason),
        Some(reason) => anyhow::bail!("provider stopped with stop_reason: {reason}"),
    }
}

fn gemini_finish_reason(event: &serde_json::Value) -> Result<Option<&str>> {
    if let Some(reason) = event["promptFeedback"]["blockReason"].as_str()
        && !matches!(reason, "" | "BLOCK_REASON_UNSPECIFIED")
    {
        anyhow::bail!("provider blocked the prompt: {reason}");
    }
    match event["candidates"][0]["finishReason"].as_str() {
        None | Some("" | "STOP") => Ok(None),
        reason @ Some("MAX_TOKENS" | "CONTINUATION") => Ok(reason),
        Some(reason) => anyhow::bail!("provider stopped with finishReason: {reason}"),
    }
}

fn chat_finish_reason(choice: &serde_json::Value) -> Result<Option<&str>> {
    match choice["finish_reason"].as_str() {
        None | Some("") => Ok(None),
        reason @ Some("stop" | "end" | "tool_calls" | "function_call" | "length") => Ok(reason),
        Some(reason) => anyhow::bail!("provider stream stopped with finish_reason: {reason}"),
    }
}

fn select_api(model: &ModelChoice) -> Result<(&str, &str)> {
    for api in [
        "messages",
        "chat-completions",
        "responses",
        "generate-content",
    ] {
        if let Some(base) = model.apis.get(api) {
            return Ok((api, base));
        }
    }
    anyhow::bail!(
        "model {} has no usable endpoint in the cached provider catalog",
        model.id
    )
}

fn api_suffix(api: &str, model: &str, stream: bool) -> String {
    match api {
        "messages" => "/messages".to_owned(),
        "chat-completions" => "/chat/completions".to_owned(),
        "responses" => "/responses".to_owned(),
        "generate-content" if stream => {
            format!("/models/{model}:streamGenerateContent?alt=sse")
        }
        "generate-content" => format!("/models/{model}:generateContent"),
        _ => unreachable!("known api family"),
    }
}

fn request_body(
    api: &str,
    model: &ModelChoice,
    messages: &[ChatMessage],
    tools: &[ToolSpec],
    system_prompt: Option<&str>,
    thinking_level: &str,
) -> Result<serde_json::Value> {
    let max_tokens = model.max_tokens.unwrap_or(8192).min(32_768);
    let mut body = match api {
        "messages" => {
            let mut body = serde_json::json!({
                "model": model.id,
                "max_tokens": max_tokens,
                "messages": messages_json(messages, model),
            });
            if let Some(system) = system_prompt {
                body["system"] = serde_json::json!(system);
            }
            body
        }
        "chat-completions" => {
            let mut all_messages = Vec::new();
            if let Some(system) = system_prompt {
                all_messages.push(serde_json::json!({ "role": "system", "content": system }));
            }
            let mut trailing_images = Vec::new();
            for message in messages {
                if message.role == "tool" {
                    let (result, image_message) = chat_completions_tool_json(message, model);
                    all_messages.push(result);
                    trailing_images.extend(image_message);
                } else {
                    // Tool results must be contiguous before any synthetic user messages.
                    all_messages.append(&mut trailing_images);
                    all_messages.extend(message_json(api, message, model));
                }
            }
            all_messages.append(&mut trailing_images);
            let mut body = serde_json::json!({
                "model": model.id,
                "messages": all_messages,
            });
            if model.provider == "openai" {
                body["max_completion_tokens"] = serde_json::json!(max_tokens);
            } else {
                body["max_tokens"] = serde_json::json!(max_tokens);
            }
            body
        }
        "responses" => {
            let mut body = serde_json::json!({
                "model": model.id,
                "max_output_tokens": max_tokens,
                "input": messages.iter().flat_map(|message| message_json(api, message, model)).collect::<Vec<_>>(),
            });
            if let Some(system) = system_prompt {
                body["instructions"] = serde_json::json!(system);
            }
            body
        }
        "generate-content" => {
            let mut body = serde_json::json!({
                "contents": generate_content_messages_json(messages, model),
                "generationConfig": { "maxOutputTokens": max_tokens },
            });
            if let Some(system) = system_prompt {
                body["systemInstruction"] = serde_json::json!({ "parts": [{ "text": system }] });
            }
            body
        }
        _ => anyhow::bail!("unsupported provider API family {api}"),
    };
    let thinking_enabled = !thinking_level.is_empty() && thinking_level != "off";
    match api {
        "chat-completions"
            if matches!(
                model.provider.as_str(),
                "abliteration" | "llamacpp" | "openrouter"
            ) && !thinking_level.is_empty() =>
        {
            body["reasoning_effort"] = serde_json::json!(if thinking_level == "off" {
                "none"
            } else {
                thinking_level
            });
        }
        "chat-completions" if thinking_enabled => {
            body["reasoning_effort"] = serde_json::json!(thinking_level);
        }
        "responses" if !thinking_level.is_empty() => {
            body["reasoning"] = serde_json::json!({
                "effort": if thinking_level == "off" { "none" } else { thinking_level },
            });
        }
        "messages" if thinking_enabled => {
            body["output_config"] = serde_json::json!({ "effort": thinking_level });
        }
        "generate-content" if thinking_enabled => {
            body["generationConfig"]["thinkingConfig"] = serde_json::json!({
                "thinkingLevel": thinking_level.to_uppercase(),
            });
        }
        _ => {}
    }
    if !tools.is_empty() {
        let value = match api {
            "messages" => serde_json::json!(
                tools
                    .iter()
                    .map(|tool| serde_json::json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                    }))
                    .collect::<Vec<_>>()
            ),
            "chat-completions" => serde_json::json!(
                tools
                    .iter()
                    .map(|tool| serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        },
                    }))
                    .collect::<Vec<_>>()
            ),
            "responses" => serde_json::json!(
                tools
                    .iter()
                    .map(|tool| serde_json::json!({
                        "type": "function",
                        // Responses can otherwise make optional tool parameters required.
                        "strict": false,
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }))
                    .collect::<Vec<_>>()
            ),
            "generate-content" => serde_json::json!([{
                "functionDeclarations": tools.iter().map(|tool| serde_json::json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                })).collect::<Vec<_>>(),
            }]),
            _ => serde_json::Value::Null,
        };
        body["tools"] = value;
    }
    Ok(body)
}

// Gemini signs individual parts, including calls with no visible thought text.
// Keep the legacy plain thought signature format for existing conversations.
#[derive(Default, Serialize, Deserialize)]
struct GeminiSignatures {
    thought: Option<String>,
    text: Option<String>,
    calls: BTreeMap<usize, String>,
}

impl GeminiSignatures {
    fn capture(&mut self, part: &serde_json::Value, call_index: usize) {
        let Some(signature) = part["thoughtSignature"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        if part["functionCall"].is_object() {
            self.calls.insert(call_index, signature.to_owned());
        } else if part["thought"] == true {
            self.thought = Some(signature.to_owned());
        } else {
            self.text = Some(signature.to_owned());
        }
    }

    fn encode(self) -> Option<String> {
        if self.calls.is_empty() && self.text.is_none() {
            return self.thought;
        }
        Some(format!("gemini:{}", serde_json::to_string(&self).ok()?))
    }

    fn decode(signature: Option<&str>) -> Self {
        if let Some(json) = signature.and_then(|s| s.strip_prefix("gemini:")) {
            return serde_json::from_str(json).unwrap_or_default();
        }
        Self {
            thought: signature.filter(|s| !s.is_empty()).map(str::to_owned),
            ..Self::default()
        }
    }
}

fn generate_content_messages_json(
    messages: &[ChatMessage],
    model: &ModelChoice,
) -> Vec<serde_json::Value> {
    let mut output = Vec::new();
    let mut tool_names = BTreeMap::<String, VecDeque<String>>::new();
    let mut index = 0;
    let multimodal_function_response =
        gemini_major_version(&model.id).is_none_or(|major| major >= 3);
    while index < messages.len() {
        let message = &messages[index];
        if message.role == "tool" {
            let mut parts = Vec::new();
            let mut extra_image_parts = Vec::new();
            while index < messages.len() && messages[index].role == "tool" {
                let message = &messages[index];
                let id = message.tool_call_id.as_deref().unwrap_or_default();
                let name = tool_names
                    .get_mut(id)
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_else(|| id.to_owned());
                let (text, images) = tool_content(message, model);
                let response_value = if !text.trim().is_empty() {
                    text.clone()
                } else if !images.is_empty() {
                    "(see attached image)".to_owned()
                } else {
                    String::new()
                };
                let image_parts = images
                    .iter()
                    .map(|image| inline_data_part(image))
                    .collect::<Vec<_>>();
                let mut function_response = serde_json::json!({
                    "name": name,
                    "response": { "output": response_value },
                });
                if !id.is_empty() {
                    function_response["id"] = serde_json::json!(id);
                }
                if !image_parts.is_empty() && multimodal_function_response {
                    function_response["parts"] = serde_json::Value::Array(image_parts.clone());
                }
                if !image_parts.is_empty() && !multimodal_function_response {
                    extra_image_parts.extend(image_parts);
                }
                parts.push(serde_json::json!({ "functionResponse": function_response }));
                index += 1;
            }
            output.push(serde_json::json!({ "role": "user", "parts": parts }));
            if !extra_image_parts.is_empty() {
                let mut image_parts = vec![serde_json::json!({ "text": "Tool result image:" })];
                image_parts.extend(extra_image_parts);
                output.push(serde_json::json!({ "role": "user", "parts": image_parts }));
            }
            continue;
        }

        let mut parts = Vec::new();
        let signatures = GeminiSignatures::decode(message.thinking_signature.as_deref());
        if message.role == "assistant" && !message.thinking.trim().is_empty() {
            let mut part = serde_json::json!({
                "thought": true,
                "text": message.thinking,
            });
            if let Some(signature) = signatures.thought {
                part["thoughtSignature"] = serde_json::json!(signature);
            }
            parts.push(part);
        }
        if message.role == "user" && !message.images.is_empty() {
            let (text, images) = user_content(message, model);
            if !text.is_empty() || images.is_empty() {
                parts.push(serde_json::json!({ "text": text }));
            }
            for image in images {
                parts.push(inline_data_part(image));
            }
        } else if !message.content.is_empty() || message.tool_calls.is_empty() {
            let mut part = serde_json::json!({ "text": message.content });
            if let Some(signature) = signatures.text {
                part["thoughtSignature"] = serde_json::json!(signature);
            }
            parts.push(part);
        }
        for (call_index, call) in message.tool_calls.iter().enumerate() {
            tool_names
                .entry(call.id.clone())
                .or_default()
                .push_back(call.name.clone());
            let arguments: serde_json::Value =
                serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({}));
            let mut function_call = serde_json::json!({
                "name": call.name,
                "args": arguments,
            });
            if !call.id.is_empty() {
                function_call["id"] = serde_json::json!(call.id);
            }
            let mut part = serde_json::json!({ "functionCall": function_call });
            if let Some(signature) = signatures.calls.get(&call_index) {
                part["thoughtSignature"] = serde_json::json!(signature);
            }
            parts.push(part);
        }
        output.push(serde_json::json!({
            "role": if message.role == "assistant" { "model" } else { "user" },
            "parts": parts,
        }));
        index += 1;
    }
    output
}

fn gemini_major_version(id: &str) -> Option<u32> {
    let id = id.to_ascii_lowercase();
    let rest = id
        .split("gemini-")
        .nth(1)
        .or_else(|| id.split("gemma-").nth(1))?;
    rest.chars()
        .take_while(|character| character.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()
}

fn inline_data_part(image: &ImageBlock) -> serde_json::Value {
    serde_json::json!({
        "inlineData": {
            "mimeType": image.mime_type,
            "data": image.data,
        }
    })
}

fn messages_json(messages: &[ChatMessage], model: &ModelChoice) -> Vec<serde_json::Value> {
    let mut output = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        if messages[index].role == "tool" {
            let mut results = Vec::new();
            let mut trailing_images = Vec::new();
            while index < messages.len() && messages[index].role == "tool" {
                let message = &messages[index];
                let (text, images) = tool_content(message, model);
                if message.is_error && model.supports_images() && !images.is_empty() {
                    let content_text = if text.trim().is_empty() {
                        "(image attached after the tool results)".to_owned()
                    } else {
                        format!("{text}\n\n(image attached after the tool results)")
                    };
                    results.push(serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": message.tool_call_id,
                        "is_error": true,
                        "content": [{ "type": "text", "text": content_text }],
                    }));
                    trailing_images.push(serde_json::json!({
                        "type": "text",
                        "text": format!(
                            "Images from the error result of tool call {}:",
                            message.tool_call_id.as_deref().unwrap_or_default()
                        ),
                    }));
                    for image in images {
                        trailing_images.push(anthropic_image_block(image));
                    }
                } else {
                    let mut content = Vec::new();
                    if !text.is_empty() || images.is_empty() {
                        content.push(serde_json::json!({ "type": "text", "text": text }));
                    }
                    if !images.is_empty() {
                        if text.trim().is_empty() {
                            content.push(serde_json::json!({ "type": "text", "text": "(see attached image)" }));
                        }
                        for image in images {
                            content.push(anthropic_image_block(image));
                        }
                    }
                    let mut result = serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": message.tool_call_id,
                        "content": content,
                    });
                    if message.is_error {
                        result["is_error"] = serde_json::json!(true);
                    }
                    results.push(result);
                }
                index += 1;
            }
            results.extend(trailing_images);
            output.push(serde_json::json!({ "role": "user", "content": results }));
        } else {
            output.extend(message_json("messages", &messages[index], model));
            index += 1;
        }
    }
    output
}

fn anthropic_image_block(image: &ImageBlock) -> serde_json::Value {
    serde_json::json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": image.mime_type,
            "data": image.data,
        }
    })
}

fn openai_image_url_block(image: &ImageBlock) -> serde_json::Value {
    serde_json::json!({
        "type": "image_url",
        "image_url": { "url": image.data_url() },
    })
}

fn responses_image_block(image: &ImageBlock) -> serde_json::Value {
    serde_json::json!({
        "type": "input_image",
        "detail": "auto",
        "image_url": image.data_url(),
    })
}

fn user_content<'a>(
    message: &'a ChatMessage,
    model: &ModelChoice,
) -> (String, Vec<&'a ImageBlock>) {
    if message.images.is_empty() {
        return (message.content.clone(), Vec::new());
    }
    if !model.supports_images() {
        let placeholder = "(image omitted: model does not support images)";
        let text = if message.content.trim().is_empty() {
            placeholder.to_owned()
        } else if message.content.contains(placeholder) {
            message.content.clone()
        } else {
            format!("{}\n\n{placeholder}", message.content)
        };
        return (text, Vec::new());
    }
    (message.content.clone(), message.images.iter().collect())
}

fn tool_content<'a>(
    message: &'a ChatMessage,
    model: &ModelChoice,
) -> (String, Vec<&'a ImageBlock>) {
    if message.images.is_empty() {
        return (message.content.clone(), Vec::new());
    }
    if !model.supports_images() {
        let placeholder = "(tool image omitted: model does not support images)";
        let text = if message.content.trim().is_empty() {
            placeholder.to_owned()
        } else if message.content.contains(placeholder) {
            message.content.clone()
        } else {
            format!("{}\n\n{placeholder}", message.content)
        };
        return (text, Vec::new());
    }
    (message.content.clone(), message.images.iter().collect())
}

fn chat_completions_tool_json(
    message: &ChatMessage,
    model: &ModelChoice,
) -> (serde_json::Value, Option<serde_json::Value>) {
    let (text, images) = tool_content(message, model);
    let content = if !text.trim().is_empty() {
        text
    } else if !images.is_empty() {
        "(see attached image)".to_owned()
    } else {
        "(no tool output)".to_owned()
    };
    let result = serde_json::json!({
        "role": "tool",
        "tool_call_id": message.tool_call_id,
        "content": content,
    });
    let image_message = (!images.is_empty()).then(|| {
        let mut content = vec![serde_json::json!({
            "type": "text",
            "text": "Attached image(s) from tool result:",
        })];
        for image in images {
            content.push(openai_image_url_block(image));
        }
        serde_json::json!({"role": "user", "content": content})
    });
    (result, image_message)
}

fn message_json(api: &str, message: &ChatMessage, model: &ModelChoice) -> Vec<serde_json::Value> {
    match api {
        "messages" => {
            if message.role == "tool" {
                let (text, images) = tool_content(message, model);
                let mut content = Vec::new();
                if !text.is_empty() || images.is_empty() {
                    content.push(serde_json::json!({ "type": "text", "text": text }));
                }
                if !images.is_empty() {
                    if text.trim().is_empty() {
                        content.push(
                            serde_json::json!({ "type": "text", "text": "(see attached image)" }),
                        );
                    }
                    for image in images {
                        content.push(anthropic_image_block(image));
                    }
                }
                let mut result = serde_json::json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": message.tool_call_id,
                        "content": content,
                    }],
                });
                if message.is_error {
                    result["content"][0]["is_error"] = serde_json::json!(true);
                }
                return vec![result];
            }
            let mut content = Vec::new();
            if message.role == "assistant" && !message.thinking.trim().is_empty() {
                if let Some(signature) = message
                    .thinking_signature
                    .as_deref()
                    .filter(|signature| !signature.trim().is_empty())
                {
                    content.push(serde_json::json!({
                        "type": "thinking",
                        "thinking": message.thinking,
                        "signature": signature,
                    }));
                } else {
                    // The Anthropic converter falls back to a text block when a
                    // thinking block has no signature; Anthropic rejects unsigned
                    // thinking blocks.
                    content.push(serde_json::json!({
                        "type": "text",
                        "text": message.thinking,
                    }));
                }
            }
            if message.role == "user" && !message.images.is_empty() {
                let (text, images) = user_content(message, model);
                if !text.is_empty() || images.is_empty() {
                    content.push(serde_json::json!({ "type": "text", "text": text }));
                }
                if !images.is_empty() && text.trim().is_empty() {
                    content.push(
                        serde_json::json!({ "type": "text", "text": "(see attached image)" }),
                    );
                }
                for image in images {
                    content.push(anthropic_image_block(image));
                }
            } else if !message.content.is_empty() {
                content.push(serde_json::json!({ "type": "text", "text": message.content }));
            }
            for call in &message.tool_calls {
                let input: serde_json::Value =
                    serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({}));
                content.push(serde_json::json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": input,
                }));
            }
            vec![serde_json::json!({ "role": message.role, "content": content })]
        }
        "chat-completions" => {
            let mut value;
            if message.role == "user" && !message.images.is_empty() {
                let (text, images) = user_content(message, model);
                if !images.is_empty() {
                    let mut content = Vec::new();
                    if !text.is_empty() {
                        content.push(serde_json::json!({ "type": "text", "text": text }));
                    }
                    for image in images {
                        content.push(openai_image_url_block(image));
                    }
                    value = serde_json::json!({ "role": message.role, "content": content });
                } else {
                    value = serde_json::json!({ "role": message.role, "content": text });
                }
            } else if message.tool_calls.is_empty() {
                let mut value = serde_json::json!({
                    "role": message.role,
                    "content": message.content,
                });
                apply_chat_reasoning(&mut value, message);
                return vec![value];
            } else {
                value = serde_json::json!({
                    "role": message.role,
                    "content": if message.content.is_empty() { serde_json::Value::Null } else { serde_json::json!(message.content) },
                    "tool_calls": message.tool_calls.iter().map(|call| serde_json::json!({
                        "id": call.id,
                        "type": "function",
                        "function": { "name": call.name, "arguments": call.arguments },
                    })).collect::<Vec<_>>(),
                });
            }
            apply_chat_reasoning(&mut value, message);
            vec![value]
        }
        "responses" => {
            if message.role == "tool" {
                let (text, images) = tool_content(message, model);
                let output = if images.is_empty() {
                    serde_json::json!(if !text.trim().is_empty() {
                        text
                    } else {
                        "(no tool output)".to_owned()
                    })
                } else {
                    let mut content = Vec::new();
                    if !text.trim().is_empty() {
                        content.push(serde_json::json!({ "type": "input_text", "text": text }));
                    }
                    for image in images {
                        content.push(responses_image_block(image));
                    }
                    serde_json::Value::Array(content)
                };
                return vec![serde_json::json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id,
                    "output": output,
                })];
            }
            let mut items = Vec::new();
            if message.role == "assistant"
                && let Some(signature) = message.thinking_signature.as_deref()
                && let Ok(reasoning @ serde_json::Value::Object(_)) =
                    serde_json::from_str::<serde_json::Value>(signature)
            {
                items.push(reasoning);
            }
            if message.role == "user" && !message.images.is_empty() {
                let (text, images) = user_content(message, model);
                if !images.is_empty() {
                    let mut content = Vec::new();
                    if !text.is_empty() {
                        content.push(serde_json::json!({ "type": "input_text", "text": text }));
                    }
                    for image in images {
                        content.push(responses_image_block(image));
                    }
                    items.push(serde_json::json!({ "role": "user", "content": content }));
                } else {
                    items.push(serde_json::json!({ "role": "user", "content": text }));
                }
                return items;
            }
            if message.tool_calls.is_empty() {
                items.push(serde_json::json!({ "role": message.role, "content": message.content }));
                return items;
            }
            if !message.content.is_empty() {
                items.push(serde_json::json!({ "role": "assistant", "content": message.content }));
            }
            for call in &message.tool_calls {
                items.push(serde_json::json!({
                    "type": "function_call",
                    "call_id": call.id,
                    "name": call.name,
                    "arguments": call.arguments,
                }));
            }
            items
        }
        _ => vec![serde_json::json!({ "role": message.role, "content": message.content })],
    }
}

fn reasoning_detail_text(detail: &serde_json::Value) -> Option<&str> {
    let text = match detail["type"].as_str()? {
        "reasoning.text" => detail["text"].as_str(),
        "reasoning.summary" => detail["summary"].as_str(),
        _ => None,
    }?;
    (!text.is_empty()).then_some(text)
}

/// Merge streamed reasoning details: consecutive text or summary deltas for
/// the same index grow one entry, while encrypted entries and entries with a
/// different index stay discrete.
fn append_reasoning_detail(details: &mut Vec<serde_json::Value>, detail: &serde_json::Value) {
    let Some(object) = detail.as_object() else {
        return;
    };
    let kind = object.get("type").and_then(serde_json::Value::as_str);
    let index = object.get("index").and_then(serde_json::Value::as_i64);
    let field = match kind {
        Some("reasoning.text") => "text",
        Some("reasoning.summary") => "summary",
        _ => {
            details.push(detail.clone());
            return;
        }
    };
    let same_index = details
        .last()
        .and_then(serde_json::Value::as_object)
        .is_none_or(|last| {
            index.is_none()
                || last
                    .get("index")
                    .and_then(serde_json::Value::as_i64)
                    .is_none()
                || index == last.get("index").and_then(serde_json::Value::as_i64)
        });
    let same_kind = details
        .last()
        .and_then(serde_json::Value::as_object)
        .and_then(|last| last.get("type").and_then(serde_json::Value::as_str))
        == kind;
    if same_index
        && same_kind
        && let Some(last) = details
            .last_mut()
            .and_then(serde_json::Value::as_object_mut)
    {
        let addition = object
            .get(field)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let existing = last
            .get(field)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        last.insert(
            field.to_owned(),
            serde_json::Value::String(format!("{existing}{addition}")),
        );
        for key in ["id", "format", "index"] {
            if last.get(key).is_none()
                && let Some(value) = object.get(key)
            {
                last.insert(key.to_owned(), value.clone());
            }
        }
        return;
    }
    details.push(detail.clone());
}

/// Attach replayed reasoning to a Chat Completions assistant message using
/// the field name or replay payload captured from the provider stream.
fn apply_chat_reasoning(value: &mut serde_json::Value, message: &ChatMessage) {
    if message.role != "assistant" {
        return;
    }
    if let Some(signature) = message
        .thinking_signature
        .as_deref()
        .filter(|signature| !signature.trim().is_empty())
    {
        if matches!(
            signature,
            "reasoning_content" | "reasoning" | "reasoning_text"
        ) {
            if !message.thinking.trim().is_empty() {
                value[signature] = serde_json::json!(message.thinking);
            }
            return;
        }
        if let Ok(serde_json::Value::Array(details)) =
            serde_json::from_str::<serde_json::Value>(signature)
        {
            value["reasoning_details"] = serde_json::Value::Array(details);
            return;
        }
        if let Ok(serde_json::Value::Object(opaque)) =
            serde_json::from_str::<serde_json::Value>(signature)
            && let Some(reasoning_opaque) = opaque["reasoning_opaque"].as_str()
        {
            value["reasoning_opaque"] = serde_json::json!(reasoning_opaque);
            if let Some(field) = opaque["field"].as_str() {
                value[field] = serde_json::json!(message.thinking);
            }
            return;
        }
    }
    if !message.thinking.trim().is_empty() {
        // Older histories predate replay signatures. Keep their reasoning by
        // defaulting to the field DeepSeek and most OpenAI-compatible endpoints use.
        value["reasoning_content"] = serde_json::json!(message.thinking);
    }
}

fn check_stream_error(event: &serde_json::Value) -> Result<()> {
    let error = event
        .get("error")
        .filter(|error| !error.is_null())
        .unwrap_or(&event["response"]["error"]);
    if !error.is_null() || event["type"] == "error" {
        let message = error["message"]
            .as_str()
            .or_else(|| error.as_str())
            .or_else(|| event["message"].as_str())
            .or_else(|| error["code"].as_str())
            .or_else(|| event["code"].as_str())
            .unwrap_or("stream error");
        anyhow::bail!("provider stream error: {message}");
    }
    Ok(())
}

fn stream_messages(
    reader: impl std::io::Read,
    mut on_event: impl FnMut(StreamEvent),
) -> Result<Completion> {
    let mut reader = BufReader::new(reader);
    if let Some(completion) = json_stream_fallback(&mut reader, "messages", &mut on_event)? {
        return Ok(completion);
    }
    let mut line = String::new();
    let mut saw_message_stop = false;
    let mut incomplete_reason = None;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut thinking_signature: Option<String> = None;
    let mut usage = Usage::default();
    let mut tools = BTreeMap::<usize, ToolCallBuilder>::new();
    loop {
        line.clear();
        let read = reader
            .read_line(&mut line)
            .context("failed to read stream")?;
        if read == 0 {
            break;
        }
        let Some(data) = line.trim_end().strip_prefix("data:").map(str::trim_start) else {
            continue;
        };
        if data == "[DONE]" {
            break;
        }
        if data.is_empty() {
            continue;
        }
        let event = stream_json(&mut reader, data)?;
        check_stream_error(&event)?;
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let usage_value = &event["message"]["usage"];
                usage.input_tokens = usage_value["input_tokens"].as_u64().unwrap_or(0);
                usage.output_tokens = usage_value["output_tokens"].as_u64().unwrap_or(0);
                usage.cache_read_tokens =
                    usage_value["cache_read_input_tokens"].as_u64().unwrap_or(0);
                usage.cache_write_tokens = usage_value["cache_creation_input_tokens"]
                    .as_u64()
                    .unwrap_or(0);
            }
            "content_block_start" => {
                let index = event["index"].as_u64().unwrap_or(0) as usize;
                let block = &event["content_block"];
                match block["type"].as_str().unwrap_or_default() {
                    "tool_use" => {
                        // The native API starts with an empty placeholder and
                        // streams partial_json. Gateways may instead send the
                        // entire input object here without any deltas.
                        let arguments = match block["input"].as_object() {
                            Some(input) if !input.is_empty() => block["input"].to_string(),
                            _ => String::new(),
                        };
                        let mut builder = ToolCallBuilder {
                            id: block["id"].as_str().unwrap_or_default().to_owned(),
                            name: block["name"].as_str().unwrap_or_default().to_owned(),
                            arguments,
                            ..ToolCallBuilder::default()
                        };
                        let event = tool_event(index, &mut builder);
                        tools.insert(index, builder);
                        if let Some(event) = event {
                            on_event(event);
                        }
                    }
                    "text" => {
                        let piece = block["text"].as_str().unwrap_or_default();
                        if !piece.is_empty() {
                            text.push_str(piece);
                            on_event(StreamEvent::Text(piece.to_owned()));
                        }
                    }
                    "thinking" => {
                        let piece = block["thinking"].as_str().unwrap_or_default();
                        if let Some(signature) = block["signature"].as_str()
                            && !signature.trim().is_empty()
                        {
                            thinking_signature = Some(signature.to_owned());
                        }
                        thinking.push_str(piece);
                        if !piece.is_empty() {
                            on_event(StreamEvent::Thinking(piece.to_owned()));
                        }
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let index = event["index"].as_u64().unwrap_or(0) as usize;
                let delta = &event["delta"];
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        let piece = delta["text"].as_str().unwrap_or_default();
                        if !piece.is_empty() {
                            text.push_str(piece);
                            on_event(StreamEvent::Text(piece.to_owned()));
                        }
                    }
                    "thinking_delta" => {
                        let piece = delta["thinking"].as_str().unwrap_or_default();
                        thinking.push_str(piece);
                        if !piece.is_empty() {
                            on_event(StreamEvent::Thinking(piece.to_owned()));
                        }
                    }
                    "signature_delta" => {
                        if let Some(signature) = delta["signature"].as_str()
                            && !signature.is_empty()
                        {
                            thinking_signature
                                .get_or_insert_with(String::new)
                                .push_str(signature);
                        }
                    }
                    "input_json_delta" => {
                        let piece = delta["partial_json"].as_str().unwrap_or_default();
                        let event = match tools.get_mut(&index) {
                            Some(builder) if !piece.is_empty() => {
                                builder.arguments.push_str(piece);
                                tool_event(index, builder)
                            }
                            _ => None,
                        };
                        if let Some(event) = event {
                            on_event(event);
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(output_tokens) = event["usage"]["output_tokens"].as_u64() {
                    usage.output_tokens = output_tokens;
                }
                if let Some(reason) = message_stop_reason(&event["delta"])? {
                    incomplete_reason = Some(reason.to_owned());
                }
            }
            "message_stop" => saw_message_stop = true,
            _ => {}
        }
    }
    anyhow::ensure!(
        saw_message_stop,
        "provider stream ended before message_stop"
    );
    if let Some(reason) = incomplete_reason {
        anyhow::ensure!(
            tools.is_empty(),
            "provider stream stopped with stop_reason: {reason} during tool calls"
        );
    }
    finish_stream_completion(text, thinking, thinking_signature, usage, tools)
}

fn merge_response_call(builder: &mut ToolCallBuilder, item: &serde_json::Value) {
    // call_id links the tool result; id only identifies the output item.
    if let Some(id) = item["call_id"].as_str().filter(|id| !id.is_empty()) {
        builder.id = id.to_owned();
    } else if let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) {
        builder.item_id = id.to_owned();
    }
    if let Some(name) = item["name"].as_str().filter(|name| !name.is_empty()) {
        builder.name = name.to_owned();
    }
    if let Some(arguments) = item["arguments"].as_str().filter(|args| !args.is_empty()) {
        builder.arguments = arguments.to_owned();
    }
}

fn stream_responses(
    reader: impl std::io::Read,
    mut on_event: impl FnMut(StreamEvent),
) -> Result<Completion> {
    let mut reader = BufReader::new(reader);
    if let Some(completion) = json_stream_fallback(&mut reader, "responses", &mut on_event)? {
        return Ok(completion);
    }
    let mut line = String::new();
    let mut completed = false;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut thinking_signature: Option<String> = None;
    let mut usage = Usage::default();
    let mut tools = BTreeMap::<usize, ToolCallBuilder>::new();
    loop {
        line.clear();
        if reader
            .read_line(&mut line)
            .context("failed to read stream")?
            == 0
        {
            break;
        }
        let Some(data) = line.trim_end().strip_prefix("data:").map(str::trim_start) else {
            continue;
        };
        if data == "[DONE]" {
            break;
        }
        if data.is_empty() {
            continue;
        }
        let event = stream_json(&mut reader, data)?;
        check_stream_error(&event)?;
        // Some Responses gateways put usage on the event instead of the
        // nested response, or follow response.completed with a bare done.
        // Never erase a reported count with an empty terminal event.
        for source in [&event, &event["response"]] {
            if source["usage"].is_object() {
                let reported = parse_usage("responses", source);
                if reported.context_tokens() > 0 {
                    usage = reported;
                }
            }
        }
        let event_type = event["type"].as_str().unwrap_or_default();
        match event_type {
            "response.output_text.delta" => {
                let piece = event["delta"].as_str().unwrap_or_default();
                if !piece.is_empty() {
                    text.push_str(piece);
                    on_event(StreamEvent::Text(piece.to_owned()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let piece = event["delta"].as_str().unwrap_or_default();
                if !piece.is_empty() {
                    thinking.push_str(piece);
                    on_event(StreamEvent::Thinking(piece.to_owned()));
                }
            }
            "response.function_call_arguments.delta" => {
                let index = event["output_index"].as_u64().unwrap_or(0) as usize;
                let piece = event["delta"].as_str().unwrap_or_default();
                if !piece.is_empty() {
                    let builder = tools.entry(index).or_default();
                    builder.arguments.push_str(piece);
                    if let Some(event) = tool_event(index, builder) {
                        on_event(event);
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let index = event["output_index"].as_u64().unwrap_or(0) as usize;
                if let Some(arguments) = event["arguments"].as_str().filter(|args| !args.is_empty())
                {
                    let builder = tools.entry(index).or_default();
                    builder.arguments = arguments.to_owned();
                    if let Some(event) = tool_event(index, builder) {
                        on_event(event);
                    }
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                let item = &event["item"];
                if item["type"] == "reasoning" {
                    thinking_signature = Some(item.to_string());
                }
                if item["type"] == "function_call" {
                    let index = event["output_index"].as_u64().unwrap_or(0) as usize;
                    let builder = tools.entry(index).or_default();
                    merge_response_call(builder, item);
                    if let Some(event) = tool_event(index, builder) {
                        on_event(event);
                    }
                }
            }
            "response.completed"
            | "response.done"
            | "response.failed"
            | "response.incomplete"
            | "response.cancelled" => {
                let response = &event["response"];
                let status = match event_type {
                    "response.failed" => "failed",
                    "response.incomplete" => "incomplete",
                    "response.cancelled" => "cancelled",
                    _ => response["status"].as_str().unwrap_or("completed"),
                };
                if status != "completed" {
                    if let Some(reason) = response["incomplete_details"]["reason"].as_str() {
                        anyhow::bail!("provider response {status}: {reason}");
                    }
                    anyhow::bail!("provider response {status}");
                }
                anyhow::ensure!(
                    response.is_object(),
                    "provider stream omitted final response"
                );
                completed = true;
                // The final output is a snapshot, not another delta. A gateway
                // may stream only part of a call or omit parallel calls entirely.
                if let Some(output) = response["output"].as_array() {
                    let mut final_tools = BTreeMap::new();
                    for (index, item) in output.iter().enumerate() {
                        if item["type"] == "function_call" {
                            let mut builder = tools.remove(&index).unwrap_or_default();
                            merge_response_call(&mut builder, item);
                            final_tools.insert(index, builder);
                        }
                    }
                    if !final_tools.is_empty() {
                        tools = final_tools;
                    }
                }
                let final_text = parse_response_value("responses", response)?;
                if let Some(suffix) = final_text
                    .strip_prefix(text.as_str())
                    .filter(|s| !s.is_empty())
                {
                    text.push_str(suffix);
                    on_event(StreamEvent::Text(suffix.to_owned()));
                }
                if thinking.is_empty() {
                    let final_thinking = parse_thinking("responses", response);
                    if !final_thinking.is_empty() {
                        thinking.push_str(&final_thinking);
                        on_event(StreamEvent::Thinking(final_thinking));
                    }
                }
                // The added event often has only an ID. Prefer the final encrypted item.
                if let Some(item) = response_reasoning_item(response)
                    && (thinking_signature.is_none()
                        || item["encrypted_content"]
                            .as_str()
                            .is_some_and(|s| !s.is_empty()))
                {
                    thinking_signature = Some(item.to_string());
                }
            }
            _ => {}
        }
    }
    anyhow::ensure!(
        completed,
        "provider stream ended before response.completed or response.done"
    );
    finish_stream_completion(text, thinking, thinking_signature, usage, tools)
}

fn stream_generate_content(
    reader: impl std::io::Read,
    mut on_event: impl FnMut(StreamEvent),
) -> Result<Completion> {
    let mut reader = BufReader::new(reader);
    if let Some(completion) = json_stream_fallback(&mut reader, "generate-content", &mut on_event)?
    {
        return Ok(completion);
    }
    let mut line = String::new();
    let mut incomplete_reason = None;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut signatures = GeminiSignatures::default();
    let mut usage = Usage::default();
    let mut tools = BTreeMap::<usize, ToolCallBuilder>::new();
    loop {
        line.clear();
        if reader
            .read_line(&mut line)
            .context("failed to read stream")?
            == 0
        {
            break;
        }
        let Some(data) = line.trim_end().strip_prefix("data:").map(str::trim_start) else {
            continue;
        };
        if data == "[DONE]" {
            break;
        }
        if data.is_empty() {
            continue;
        }
        let event = stream_json(&mut reader, data)?;
        check_stream_error(&event)?;
        if let Some(reason) = gemini_finish_reason(&event)? {
            incomplete_reason = Some(reason.to_owned());
        }
        if event["usageMetadata"].is_object() {
            usage = parse_usage("generate-content", &event);
        }
        let candidate = &event["candidates"][0];
        if let Some(parts) = candidate["content"]["parts"].as_array() {
            for part in parts {
                signatures.capture(part, tools.len());
                if part["functionCall"].is_object() {
                    for call in parse_tool_calls(
                        "generate-content",
                        &serde_json::json!({ "candidates": [{ "content": { "parts": [part] } }] }),
                    ) {
                        let index = tools.len();
                        let mut builder = ToolCallBuilder {
                            // Gemini sends the whole call in one part: an omitted
                            // ID here is final, not a pending delta.
                            id: if call.id.is_empty() {
                                format!("qw_call_{index}")
                            } else {
                                call.id
                            },
                            name: call.name,
                            arguments: call.arguments,
                            ..ToolCallBuilder::default()
                        };
                        let event = tool_event(index, &mut builder);
                        tools.insert(index, builder);
                        if let Some(event) = event {
                            on_event(event);
                        }
                    }
                    continue;
                }
                let piece = part["text"].as_str().unwrap_or_default();
                if piece.is_empty() {
                    continue;
                }
                if part["thought"].as_bool().unwrap_or(false) {
                    thinking.push_str(piece);
                    on_event(StreamEvent::Thinking(piece.to_owned()));
                } else {
                    text.push_str(piece);
                    on_event(StreamEvent::Text(piece.to_owned()));
                }
            }
        }
    }
    // GenerateContent closes at EOF without requiring a separate SSE sentinel.
    if let Some(reason) = incomplete_reason {
        anyhow::ensure!(
            tools.is_empty(),
            "provider stream stopped with finishReason: {reason} during tool calls"
        );
    }
    finish_stream_completion(text, thinking, signatures.encode(), usage, tools)
}

// Results are matched and replayed by call ID. Ambiguous IDs would alias
// two different calls to one tool result.
fn validate_tool_calls(calls: &[ToolCall]) -> Result<()> {
    let mut ids = BTreeSet::new();
    for call in calls {
        anyhow::ensure!(!call.name.trim().is_empty(), "provider omitted tool name");
        anyhow::ensure!(
            ids.insert(&call.id),
            "provider repeated tool call ID {}",
            call.id
        );
    }
    Ok(())
}

fn finish_stream_completion(
    mut text: String,
    thinking: String,
    thinking_signature: Option<String>,
    usage: Usage,
    tools: BTreeMap<usize, ToolCallBuilder>,
) -> Result<Completion> {
    let tool_calls = tools
        .into_iter()
        .map(|(index, tool)| ToolCall {
            // Some endpoints omit IDs. A per-round key keeps parallel tool
            // output and completion events associated with the correct call.
            id: if !tool.id.is_empty() {
                tool.id
            } else if !tool.item_id.is_empty() {
                tool.item_id
            } else {
                format!("qw_call_{index}")
            },
            name: tool.name,
            arguments: if tool.arguments.is_empty() {
                "{}".to_owned()
            } else {
                tool.arguments
            },
        })
        .collect::<Vec<_>>();
    validate_tool_calls(&tool_calls)?;
    if text.trim().is_empty() && tool_calls.is_empty() && !thinking.trim().is_empty() {
        text = thinking.clone();
    }
    anyhow::ensure!(
        !text.trim().is_empty() || !tool_calls.is_empty(),
        "provider returned an empty response"
    );
    Ok(Completion {
        text,
        thinking,
        thinking_signature,
        usage,
        tool_calls,
    })
}

fn extract_text(value: &serde_json::Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    value
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|part| {
                    part["type"].as_str().is_none_or(|kind| {
                        kind == "text" || kind == "output_text" || kind == "text_delta"
                    })
                })
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn gemini_text(value: &serde_json::Value, thought: bool) -> String {
    value["candidates"][0]["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["thought"].as_bool().unwrap_or(false) == thought)
        .filter_map(|part| part["text"].as_str())
        .collect()
}

fn parse_thinking(api: &str, value: &serde_json::Value) -> String {
    match api {
        "generate-content" => gemini_text(value, true),
        "messages" => value["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|block| block["type"] == "thinking")
                    .filter_map(|block| block["thinking"].as_str())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default(),
        "chat-completions" => {
            let message = &value["choices"][0]["message"];
            let thinking = extract_text(&message["reasoning_content"]);
            if !thinking.is_empty() {
                return thinking;
            }
            let thinking = extract_text(&message["reasoning"]);
            if !thinking.is_empty() {
                return thinking;
            }
            let thinking = extract_text(&message["reasoning_text"]);
            if !thinking.is_empty() {
                return thinking;
            }
            message["reasoning_details"]
                .as_array()
                .map(|details| {
                    details
                        .iter()
                        .filter_map(reasoning_detail_text)
                        .collect::<String>()
                })
                .unwrap_or_default()
        }
        "responses" => value["output"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|item| item["type"] == "reasoning")
                    .filter_map(|item| item["summary"].as_array())
                    .flatten()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn response_reasoning_item(value: &serde_json::Value) -> Option<&serde_json::Value> {
    value["output"]
        .as_array()?
        .iter()
        .find(|item| item["type"] == "reasoning")
}

fn parse_thinking_signature(api: &str, value: &serde_json::Value) -> Option<String> {
    match api {
        "messages" => value["content"].as_array().and_then(|blocks| {
            blocks
                .iter()
                .filter(|block| block["type"] == "thinking")
                .find_map(|block| {
                    block["signature"]
                        .as_str()
                        .filter(|signature| !signature.trim().is_empty())
                        .map(str::to_owned)
                })
        }),
        "chat-completions" => {
            let message = &value["choices"][0]["message"];
            if let Some(details) = message["reasoning_details"].as_array()
                && !details.is_empty()
            {
                return serde_json::to_string(details).ok();
            }
            for field in ["reasoning_content", "reasoning", "reasoning_text"] {
                if !extract_text(&message[field]).is_empty() {
                    return Some(field.to_owned());
                }
            }
            None
        }
        "responses" => response_reasoning_item(value).map(serde_json::Value::to_string),
        "generate-content" => value["candidates"][0]["content"]["parts"]
            .as_array()
            .and_then(|parts| {
                let mut signatures = GeminiSignatures::default();
                let mut call_index = 0;
                for part in parts {
                    signatures.capture(part, call_index);
                    if part["functionCall"].is_object() {
                        call_index += 1;
                    }
                }
                signatures.encode()
            }),
        _ => None,
    }
}

fn parse_tool_calls(api: &str, value: &serde_json::Value) -> Vec<ToolCall> {
    match api {
        "messages" => value["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|block| block["type"] == "tool_use")
                    .map(|block| ToolCall {
                        id: block["id"].as_str().unwrap_or_default().to_owned(),
                        name: block["name"].as_str().unwrap_or_default().to_owned(),
                        arguments: block["input"].to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        "chat-completions" => value["choices"][0]["message"]["tool_calls"]
            .as_array()
            .map(|calls| {
                calls
                    .iter()
                    .map(|call| ToolCall {
                        id: call["id"].as_str().unwrap_or_default().to_owned(),
                        name: call["function"]["name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        arguments: call["function"]["arguments"]
                            .as_str()
                            .unwrap_or("{}")
                            .to_owned(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        "responses" => value["output"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter(|item| item["type"] == "function_call")
                    .map(|item| ToolCall {
                        id: item["call_id"]
                            .as_str()
                            .or_else(|| item["id"].as_str())
                            .unwrap_or_default()
                            .to_owned(),
                        name: item["name"].as_str().unwrap_or_default().to_owned(),
                        arguments: item["arguments"].as_str().unwrap_or("{}").to_owned(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        "generate-content" => value["candidates"][0]["content"]["parts"]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter(|part| part["functionCall"].is_object())
                    .map(|part| {
                        let call = &part["functionCall"];
                        let arguments = &call["args"];
                        ToolCall {
                            id: call["id"].as_str().unwrap_or_default().to_owned(),
                            name: call["name"].as_str().unwrap_or_default().to_owned(),
                            arguments: if arguments.is_null() {
                                "{}".to_owned()
                            } else {
                                arguments.to_string()
                            },
                        }
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
fn parse_response(api: &str, body: &str) -> Result<String> {
    let value: serde_json::Value =
        serde_json::from_str(body).context("provider returned invalid JSON")?;
    parse_response_value(api, &value)
}

fn parse_response_value(api: &str, value: &serde_json::Value) -> Result<String> {
    let text = match api {
        "messages" => {
            let text = extract_text(&value["content"]);
            if text.is_empty() {
                extract_text(&value["content"][0]["text"])
            } else {
                text
            }
        }
        "chat-completions" => {
            let text = extract_text(&value["choices"][0]["message"]["content"]);
            if text.is_empty() {
                extract_text(&value["choices"][0]["text"])
            } else {
                text
            }
        }
        "responses" => {
            let direct = value["output_text"].as_str().unwrap_or_default().to_owned();
            if !direct.is_empty() {
                direct
            } else {
                value["output"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item["content"].as_array())
                            .flatten()
                            .filter(|block| {
                                block["type"] == "output_text" || block["type"] == "text"
                            })
                            .filter_map(|block| block["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default()
            }
        }
        "generate-content" => gemini_text(value, false),
        _ => String::new(),
    };
    Ok(text)
}

fn parse_usage(api: &str, value: &serde_json::Value) -> Usage {
    let usage = &value["usage"];
    match api {
        "messages" => Usage {
            input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
            output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
            cache_read_tokens: usage["cache_read_input_tokens"].as_u64().unwrap_or(0),
            cache_write_tokens: usage["cache_creation_input_tokens"].as_u64().unwrap_or(0),
            ..Usage::default()
        },
        "chat-completions" | "responses" => {
            let total = usage["total_tokens"].as_u64();
            let input = usage["prompt_tokens"]
                .as_u64()
                .or_else(|| usage["input_tokens"].as_u64());
            let output = usage["completion_tokens"]
                .as_u64()
                .or_else(|| usage["output_tokens"].as_u64());
            let (prompt, output_tokens, unclassified_tokens) = match (input, output, total) {
                (None, None, Some(total)) => (0, 0, total),
                (None, Some(output), Some(total)) => (total.saturating_sub(output), output, 0),
                (Some(input), None, Some(total)) => (input, total.saturating_sub(input), 0),
                _ => (input.unwrap_or_default(), output.unwrap_or_default(), 0),
            };
            let cached = usage["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or_else(|| usage["input_tokens_details"]["cached_tokens"].as_u64())
                .unwrap_or(0)
                .min(prompt);
            Usage {
                input_tokens: prompt.saturating_sub(cached),
                output_tokens,
                unclassified_tokens,
                cache_read_tokens: cached,
                cache_write_tokens: 0,
            }
        }
        "generate-content" => {
            let prompt = value["usageMetadata"]["promptTokenCount"]
                .as_u64()
                .unwrap_or(0);
            let cached = value["usageMetadata"]["cachedContentTokenCount"]
                .as_u64()
                .unwrap_or(0)
                .min(prompt);
            Usage {
                input_tokens: prompt.saturating_sub(cached),
                output_tokens: value["usageMetadata"]["candidatesTokenCount"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(
                        value["usageMetadata"]["thoughtsTokenCount"]
                            .as_u64()
                            .unwrap_or(0),
                    ),
                cache_read_tokens: cached,
                cache_write_tokens: 0,
                ..Usage::default()
            }
        }
        _ => Usage::default(),
    }
}

pub fn login(data_dir: &Path, provider_id: &str, api_key: &str) -> Result<()> {
    login_with_base_url(data_dir, provider_id, api_key, None)
}

pub fn login_with_base_url(
    data_dir: &Path,
    provider_id: &str,
    api_key: &str,
    base_url: Option<&str>,
) -> Result<()> {
    let provider = find(provider_id).with_context(|| format!("unknown provider {provider_id}"))?;
    let api_key = api_key.trim();
    let api_key = if api_key.is_empty() {
        provider
            .anonymous_api_key()
            .context("API key must not be empty")?
    } else {
        api_key
    };
    anyhow::ensure!(provider_id != "openai-plan", "OpenAI Plan uses OAuth login");
    let base_url = base_url
        .map(|url| provider.normalize_base_url(url))
        .transpose()?;
    let mut auth: AuthFile = crate::storage::read_json_or_default(&auth_path(data_dir))?;
    auth.providers.insert(
        provider.id().to_owned(),
        StoredCredential {
            api_key: api_key.to_owned(),
            updated_at: now(),
            base_url,
            refresh_token: None,
            expires_at: None,
            account_id: None,
        },
    );
    save_auth(data_dir, &auth)
}

pub fn has_custom_base_url(provider_id: &str) -> bool {
    find(provider_id).is_some_and(|provider| provider.has_custom_base_url())
}

pub fn base_url(data_dir: &Path, provider_id: &str) -> Option<String> {
    find(provider_id).and_then(|provider| provider.base_url(data_dir))
}

pub fn normalize_base_url(provider_id: &str, value: &str) -> Result<String> {
    find(provider_id)
        .with_context(|| format!("unknown provider {provider_id}"))?
        .normalize_base_url(value)
}

pub fn logout(data_dir: &Path, provider_id: &str) -> Result<()> {
    let mut auth: AuthFile = crate::storage::read_json_or_default(&auth_path(data_dir))?;
    auth.providers.remove(provider_id);
    save_auth(data_dir, &auth)
}

pub fn refresh(data_dir: &Path, provider_id: &str) -> Result<RefreshReport> {
    let provider = find(provider_id).with_context(|| format!("unknown provider {provider_id}"))?;
    refresh_provider(data_dir, provider)
}

fn refresh_provider(data_dir: &Path, provider: &dyn Provider) -> Result<RefreshReport> {
    let (key, configured_base) = resolved_credentials(data_dir, provider);
    let endpoint = configured_base
        .map(|base| format!("{base}/models"))
        .unwrap_or_else(|| provider.models_endpoint(data_dir));
    let mut request = ureq::get(&endpoint).timeout(Duration::from_secs(20));
    if let Some(key) = key {
        request = request.set("Authorization", &format!("Bearer {key}"));
    }
    for (name, value) in provider.request_headers(data_dir, "") {
        if !value.is_empty() {
            request = request.set(name, &value);
        }
    }
    let response = request.call().map_err(http_error)?;
    let body = response
        .into_string()
        .context("failed to read provider response")?;
    let models = provider.parse_models(&body, &endpoint)?;
    let catalog = CachedCatalog {
        provider: provider.id().to_owned(),
        endpoint: endpoint.to_owned(),
        fetched_at: now(),
        models,
    };
    save_cache(data_dir, &catalog)?;
    Ok(RefreshReport {
        endpoint: catalog.endpoint,
        model_count: catalog.models.len(),
    })
}

#[derive(Debug)]
pub struct ProviderHttpError {
    pub status: u16,
    pub body: String,
}

impl std::fmt::Display for ProviderHttpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.body.trim().is_empty() {
            write!(formatter, "provider returned HTTP {}", self.status)
        } else {
            write!(
                formatter,
                "provider returned HTTP {}: {}",
                self.status,
                self.body.trim()
            )
        }
    }
}

impl std::error::Error for ProviderHttpError {}

fn http_error(error: ureq::Error) -> anyhow::Error {
    match error {
        ureq::Error::Status(code, response) => {
            let body = response.into_string().unwrap_or_default();
            anyhow::Error::new(ProviderHttpError { status: code, body })
        }
        ureq::Error::Transport(error) => anyhow::anyhow!("provider request failed: {error}"),
    }
}

/// Current credential token for a provider, for features such as MCP `auth`.
pub fn access_token(data_dir: &Path, provider_id: &str) -> Option<String> {
    find(provider_id).and_then(|provider| resolved_credentials(data_dir, provider).0)
}

// Resolve the gateway and key from one snapshot, even during concurrent login.
fn resolved_credentials(
    data_dir: &Path,
    provider: &dyn Provider,
) -> (Option<String>, Option<String>) {
    let mut auth = load_auth(data_dir);
    if provider.id() == "openai-plan" && auth.providers.contains_key(provider.id()) {
        let mut changed = false;
        {
            let credential = auth
                .providers
                .get_mut(provider.id())
                .expect("credential exists");
            if credential
                .expires_at
                .is_some_and(|expiry| expiry <= now().saturating_add(30))
                && let Some(refresh) = credential.refresh_token.clone()
                && let Ok((access, refresh, expiry, account)) = openai_plan::refresh(&refresh)
            {
                credential.api_key = access;
                credential.refresh_token = Some(refresh);
                credential.expires_at = Some(expiry);
                credential.account_id = Some(account);
                changed = true;
            }
        }
        if changed {
            let _ = save_auth(data_dir, &auth);
        }
        return (
            auth.providers
                .get(provider.id())
                .map(|credential| credential.api_key.clone()),
            None,
        );
    }
    let credential = auth.providers.get(provider.id());
    let configured_base = provider
        .configured_base_url(credential.and_then(|credential| credential.base_url.as_deref()));
    let key = credential
        .map(|credential| credential.api_key.clone())
        .or_else(|| provider.auth_env().iter().find_map(|name| env_value(name)))
        .or_else(|| provider.anonymous_api_key().map(str::to_owned));
    (key, configured_base)
}

fn openai_plan_account(data_dir: &Path) -> Option<String> {
    load_auth(data_dir)
        .providers
        .get("openai-plan")
        .and_then(|credential| credential.account_id.clone())
}

pub fn begin_openai_plan_login() -> Result<(String, String, String)> {
    openai_plan::begin()
}

pub fn complete_openai_plan_login(
    data_dir: &Path,
    callback: &str,
    verifier: &str,
    state: &str,
) -> Result<()> {
    let (access, refresh, expiry, account) = openai_plan::exchange(callback, verifier, state)?;
    let mut auth: AuthFile = crate::storage::read_json_or_default(&auth_path(data_dir))?;
    auth.providers.insert(
        "openai-plan".into(),
        StoredCredential {
            api_key: access,
            updated_at: now(),
            base_url: None,
            refresh_token: Some(refresh),
            expires_at: Some(expiry),
            account_id: Some(account),
        },
    );
    save_auth(data_dir, &auth)
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn auth_path(data_dir: &Path) -> PathBuf {
    data_dir.join("auth.json")
}

fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("provider-settings.json")
}

fn load_settings(data_dir: &Path) -> Result<ModelVisibility> {
    let mut settings: ModelVisibility =
        crate::storage::read_json_or_default(&settings_path(data_dir))?;
    // The first provider-level implementation stored provider IDs in
    // `hidden_models`. Model keys contain a colon, so migration is unambiguous.
    let (legacy_providers, models): (BTreeSet<_>, BTreeSet<_>) = settings
        .hidden_models
        .into_iter()
        .partition(|key| !key.contains(':'));
    settings.hidden_providers.extend(legacy_providers);
    settings.hidden_models = models;
    Ok(settings)
}

pub fn model_visibility(data_dir: &Path) -> ModelVisibility {
    let mut visibility = load_settings(data_dir).unwrap_or_default();
    visibility.unavailable_providers = statuses(data_dir)
        .into_iter()
        .filter(|status| {
            !status.logged_in
                && status.env_source.is_none()
                && find(&status.id).is_none_or(|provider| provider.anonymous_api_key().is_none())
        })
        .map(|status| status.id)
        .collect();
    visibility
}

pub fn default_model(data_dir: &Path) -> Option<DefaultModel> {
    load_settings(data_dir)
        .ok()
        .and_then(|settings| settings.default_model)
}

pub fn set_default_model(data_dir: &Path, provider: &str, id: &str) -> Result<()> {
    let mut settings = load_settings(data_dir)?;
    settings.default_model = Some(DefaultModel {
        provider: provider.to_owned(),
        id: id.to_owned(),
    });
    write_json(&settings_path(data_dir), &settings)
}

pub fn model_key(provider: &str, id: &str) -> String {
    format!("{provider}:{id}")
}

pub fn set_provider_hidden(data_dir: &Path, provider_id: &str, hidden: bool) -> Result<bool> {
    let provider = find(provider_id).with_context(|| format!("unknown provider {provider_id}"))?;
    let mut settings = load_settings(data_dir)?;
    if hidden {
        settings.hidden_providers.insert(provider.id().to_owned());
    } else {
        settings.hidden_providers.remove(provider.id());
    }
    let prefix = format!("{}:", provider.id());
    settings
        .visible_models
        .retain(|key| !key.starts_with(&prefix));
    write_json(&settings_path(data_dir), &settings)?;
    Ok(hidden)
}

pub fn set_model_hidden(
    data_dir: &Path,
    provider_id: &str,
    model_id: &str,
    hidden: bool,
) -> Result<bool> {
    find(provider_id).with_context(|| format!("unknown provider {provider_id}"))?;
    let mut settings = load_settings(data_dir)?;
    let key = model_key(provider_id, model_id);
    if hidden {
        settings.visible_models.remove(&key);
        settings.hidden_models.insert(key);
    } else {
        settings.hidden_models.remove(&key);
        if settings.hidden_providers.contains(provider_id) {
            settings.visible_models.insert(key);
        } else {
            settings.visible_models.remove(&key);
        }
    }
    write_json(&settings_path(data_dir), &settings)?;
    Ok(hidden)
}

fn cache_path(data_dir: &Path, provider_id: &str) -> PathBuf {
    data_dir.join("cache").join(format!("{provider_id}.json"))
}

fn load_auth(data_dir: &Path) -> AuthFile {
    crate::storage::read_json_or_default(&auth_path(data_dir)).unwrap_or_default()
}

fn save_auth(data_dir: &Path, auth: &AuthFile) -> Result<()> {
    write_json(&auth_path(data_dir), auth)
}

pub fn load_cache(data_dir: &Path, provider_id: &str) -> Option<CachedCatalog> {
    read_json(&cache_path(data_dir, provider_id))
}

pub(crate) fn save_cache(data_dir: &Path, catalog: &CachedCatalog) -> Result<()> {
    write_json(&cache_path(data_dir, &catalog.provider), catalog)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().context("data path must have a parent")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create data directory {}", parent.display()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create temporary file in {}", parent.display()))?;
    let text = serde_json::to_vec_pretty(value).context("failed to serialize provider data")?;
    temporary
        .write_all(&text)
        .and_then(|()| temporary.as_file().sync_all())
        .with_context(|| format!("failed to write {}", path.display()))?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("failed to replace {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(name: &str, logged_in: bool) -> ProviderStatus {
        ProviderStatus {
            id: name.to_lowercase(),
            name: name.to_owned(),
            logged_in,
            env_source: None,
            model_count: 0,
            fetched_at: None,
            models_hidden: false,
        }
    }

    fn test_model(api: &str) -> ModelChoice {
        ModelChoice {
            input: Vec::new(),
            provider: "opencode-go".into(),
            provider_name: "OpenCode Go".into(),
            id: "test".into(),
            name: "Test".into(),
            context_window: Some(1_000),
            max_context_window: None,
            max_tokens: Some(1_000),
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
            apis: BTreeMap::from([(api.into(), "https://example.test/v1".into())]),
        }
    }

    fn image_model(api: &str) -> ModelChoice {
        let mut model = test_model(api);
        model.input = vec!["text".into(), "image".into()];
        model
    }

    fn tiny_image() -> ImageBlock {
        ImageBlock::new("image/png", "QUJD")
    }

    #[test]
    fn serializes_user_and_tool_images_for_each_api_family() {
        let image = tiny_image();
        let call = ToolCall {
            id: "call_1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        };
        let messages = vec![
            ChatMessage::user_with_images("what is this?", vec![image.clone()]),
            ChatMessage::assistant_tools("", vec![call]),
            ChatMessage::tool_with_images("tool text", "call_1", vec![image.clone()], false),
        ];

        let model = image_model("messages");
        let body = request_body("messages", &model, &messages, &[], None, "off").unwrap();
        assert_eq!(body["messages"][0]["content"][0]["text"], "what is this?");
        assert_eq!(
            body["messages"][0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(body["messages"][0]["content"][1]["source"]["data"], "QUJD");
        let tool_result = &body["messages"][2]["content"][0];
        assert_eq!(tool_result["type"], "tool_result");
        assert_eq!(tool_result["content"][1]["type"], "image");

        let model = image_model("chat-completions");
        let body = request_body("chat-completions", &model, &messages, &[], None, "off").unwrap();
        assert_eq!(body["messages"][0]["content"][1]["type"], "image_url");
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,QUJD"
        );
        assert_eq!(body["messages"][2]["role"], "tool");
        assert_eq!(body["messages"][3]["role"], "user");
        assert_eq!(
            body["messages"][3]["content"][1]["image_url"]["url"],
            "data:image/png;base64,QUJD"
        );

        let model = image_model("responses");
        let body = request_body("responses", &model, &messages, &[], None, "off").unwrap();
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(body["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(
            body["input"][0]["content"][1]["image_url"],
            "data:image/png;base64,QUJD"
        );
        assert_eq!(body["input"][2]["type"], "function_call_output");
        assert_eq!(body["input"][2]["output"][0]["type"], "input_text");
        assert_eq!(body["input"][2]["output"][1]["type"], "input_image");

        let model = image_model("generate-content");
        let body = request_body("generate-content", &model, &messages, &[], None, "off").unwrap();
        assert_eq!(body["contents"][0]["parts"][0]["text"], "what is this?");
        assert_eq!(
            body["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            "image/png"
        );
        let function_response = &body["contents"][2]["parts"][0]["functionResponse"];
        assert_eq!(function_response["parts"][0]["inlineData"]["data"], "QUJD");
    }

    #[test]
    fn view_image_tool_results_are_forwarded_to_vision_models() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shot.png");
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2,
            2,
            image::Rgba([255, 0, 0, 255]),
        ))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
        std::fs::write(&path, png).unwrap();
        let call = ToolCall {
            id: "call_1".into(),
            name: "view_image".into(),
            arguments: serde_json::json!({"path": "shot.png"}).to_string(),
        };
        let environment = crate::tools::ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            config_dir: directory.path(),
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let result = crate::tools::execute(&call, &environment);
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(result.images.len(), 1);
        let data = result.images[0].data.clone();
        let messages = vec![
            ChatMessage::user("look"),
            ChatMessage::assistant_tools("", vec![call]),
            ChatMessage::tool_with_images(result.output, "call_1", result.images, false),
        ];
        for api in [
            "messages",
            "chat-completions",
            "responses",
            "generate-content",
        ] {
            let body = request_body(api, &image_model(api), &messages, &[], None, "off").unwrap();
            assert!(
                body.to_string().contains(&data),
                "{api} dropped the view_image image"
            );
        }
    }

    #[test]
    fn chat_completions_replays_all_tool_results_before_their_images() {
        let calls = ["call_1", "call_2", "call_3"]
            .map(|id| ToolCall {
                id: id.into(),
                name: "read".into(),
                arguments: "{}".into(),
            })
            .to_vec();
        let messages = [
            ChatMessage::user("look"),
            ChatMessage::assistant_tools("", calls),
            ChatMessage::tool_with_images("", "call_1", vec![tiny_image()], false),
            ChatMessage::tool("text result", "call_2"),
            ChatMessage::tool_with_images(
                "image result",
                "call_3",
                vec![ImageBlock::new("image/png", "REVG")],
                false,
            ),
            ChatMessage::assistant("answer"),
            ChatMessage::user("next question"),
        ];
        let api = "chat-completions";
        let body = request_body(api, &image_model(api), &messages, &[], None, "off").unwrap();
        let messages = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            [
                "user",
                "assistant",
                "tool",
                "tool",
                "tool",
                "user",
                "user",
                "assistant",
                "user"
            ]
        );
        assert_eq!(messages[2]["tool_call_id"], "call_1");
        assert_eq!(messages[2]["content"], "(see attached image)");
        assert_eq!(messages[3]["tool_call_id"], "call_2");
        assert_eq!(messages[3]["content"], "text result");
        assert_eq!(messages[4]["tool_call_id"], "call_3");
        assert_eq!(
            messages[5]["content"][1]["image_url"]["url"],
            "data:image/png;base64,QUJD"
        );
        assert_eq!(
            messages[6]["content"][1]["image_url"]["url"],
            "data:image/png;base64,REVG"
        );
        assert_eq!(messages[7]["content"], "answer");
        assert_eq!(messages[8]["content"], "next question");
    }

    #[test]
    fn downgrades_images_for_non_vision_models() {
        let image = tiny_image();
        let call = ToolCall {
            id: "call_1".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        };
        let messages = vec![
            ChatMessage::user_with_images("look", vec![image.clone()]),
            ChatMessage::assistant_tools("", vec![call]),
            ChatMessage::tool_with_images("out", "call_1", vec![image], false),
        ];
        for api in [
            "messages",
            "chat-completions",
            "responses",
            "generate-content",
        ] {
            let model = test_model(api);
            assert!(!model.supports_images());
            let body = request_body(api, &model, &messages, &[], None, "off").unwrap();
            let text = body.to_string();
            assert!(
                text.contains("(image omitted: model does not support images)"),
                "{api}: {text}"
            );
            assert!(
                text.contains("(tool image omitted: model does not support images)"),
                "{api}: {text}"
            );
            assert!(!text.contains("QUJD"), "{api} leaked image data");
        }
    }

    #[test]
    fn parses_provider_response_shapes() {
        assert_eq!(
            parse_response(
                "messages",
                r#"{"content":[{"type":"text","text":"hello "},{"type":"text","text":"world"}]}"#
            )
            .unwrap(),
            "hello world"
        );
        assert_eq!(
            parse_response(
                "chat-completions",
                r#"{"choices":[{"message":{"content":"hi"}}]}"#
            )
            .unwrap(),
            "hi"
        );
        assert_eq!(
            parse_response(
                "responses",
                r#"{"output":[{"content":[{"type":"output_text","text":"hey"}]}]}"#
            )
            .unwrap(),
            "hey"
        );
        assert_eq!(
            parse_response(
                "generate-content",
                r#"{"candidates":[{"content":{"parts":[{"text":"yo"}]}}]}"#
            )
            .unwrap(),
            "yo"
        );
    }

    #[test]
    fn parses_tool_calls_and_builds_tool_requests() {
        let messages: serde_json::Value = serde_json::from_str(
            r#"{"content":[{"type":"tool_use","id":"tool_1","name":"bash","input":{"command":"ls"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            parse_tool_calls("messages", &messages),
            vec![ToolCall {
                id: "tool_1".into(),
                name: "bash".into(),
                arguments: "{\"command\":\"ls\"}".into(),
            }]
        );

        let completions: serde_json::Value = serde_json::from_str(
            r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"call_1","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}]}}]}"#,
        )
        .unwrap();
        assert_eq!(
            parse_tool_calls("chat-completions", &completions)[0].name,
            "bash"
        );

        let tools = vec![ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];
        let model = test_model("chat-completions");
        let body = request_body(
            "chat-completions",
            &model,
            &[ChatMessage::assistant_tools(
                "running",
                vec![ToolCall {
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            )],
            &tools,
            Some("system prompt"),
            "off",
        )
        .unwrap();
        assert_eq!(body["tools"][0]["function"]["name"], "bash");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "call_1");
    }

    #[test]
    fn responses_keeps_action_specific_tool_arguments_optional() {
        let body = request_body(
            "responses",
            &test_model("responses"),
            &[],
            &[
                crate::processes::SPEC.clone(),
                crate::subagents::SPEC.clone(),
            ],
            None,
            "off",
        )
        .unwrap();
        for tool in body["tools"].as_array().unwrap() {
            assert_eq!(tool["strict"], false);
            assert_eq!(
                tool["parameters"]["required"],
                serde_json::json!(["action"])
            );
        }
    }

    #[test]
    fn parallel_tool_calls_are_parsed_and_replayed_together() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"choices":[{"message":{"content":null,"tool_calls":[
                {"id":"call_0","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}},
                {"id":"call_1","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}
            ]}}]}"#,
        )
        .unwrap();
        let calls = parse_tool_calls("chat-completions", &value);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_0");
        assert_eq!(calls[1].id, "call_1");

        let tools = vec![ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];
        let model = test_model("chat-completions");
        let body = request_body(
            "chat-completions",
            &model,
            &[
                ChatMessage::assistant_tools("", calls.clone()),
                ChatMessage::tool("one", "call_0"),
                ChatMessage::tool("two", "call_1"),
            ],
            &tools,
            Some("system prompt"),
            "off",
        )
        .unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[1]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "call_0");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call_1");
    }

    #[test]
    fn tool_only_nonstream_response_is_not_rejected_before_tool_parsing() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"call_1","function":{"name":"bash","arguments":"{}"}}]}}]}"#,
        )
        .unwrap();

        assert_eq!(
            parse_response_value("chat-completions", &value).unwrap(),
            ""
        );
        assert_eq!(parse_tool_calls("chat-completions", &value).len(), 1);
    }

    #[test]
    fn gemini_tool_calls_round_trip_through_request_serialization() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"id":"call_1","name":"bash","args":{"command":"ls"}}}]}}]}"#,
        )
        .unwrap();
        assert_eq!(
            parse_response_value("generate-content", &value).unwrap(),
            ""
        );
        let calls = parse_tool_calls("generate-content", &value);
        assert_eq!(
            calls,
            vec![ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: "{\"command\":\"ls\"}".into(),
            }]
        );

        let model = test_model("generate-content");
        let tools = vec![ToolSpec {
            name: "bash".into(),
            description: "run".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];
        let body = request_body(
            "generate-content",
            &model,
            &[
                ChatMessage::user("list files"),
                ChatMessage::assistant_tools("", calls),
                ChatMessage::tool("file.txt", "call_1"),
            ],
            &tools,
            None,
            "off",
        )
        .unwrap();

        assert_eq!(body["contents"][0]["parts"][0]["text"], "list files");
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            "bash"
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["args"]["command"],
            "ls"
        );
        assert_eq!(body["contents"][2]["role"], "user");
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "bash"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
            "file.txt"
        );
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "bash");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 1_000);
    }

    #[test]
    fn gemini_tool_results_recover_names_for_calls_without_ids() {
        let model = test_model("generate-content");
        let body = request_body(
            "generate-content",
            &model,
            &[
                ChatMessage::assistant_tools(
                    "",
                    vec![
                        ToolCall {
                            id: String::new(),
                            name: "bash".into(),
                            arguments: "{}".into(),
                        },
                        ToolCall {
                            id: String::new(),
                            name: "read".into(),
                            arguments: "{}".into(),
                        },
                    ],
                ),
                ChatMessage::tool("first", ""),
                ChatMessage::tool("second", ""),
            ],
            &[],
            None,
            "off",
        )
        .unwrap();

        assert_eq!(
            body["contents"][1]["parts"][0]["functionResponse"]["name"],
            "bash"
        );
        assert_eq!(
            body["contents"][1]["parts"][1]["functionResponse"]["name"],
            "read"
        );
    }

    #[test]
    fn request_bodies_include_the_selected_reasoning_level() {
        for (api, level) in [
            ("chat-completions", "high"),
            ("responses", "high"),
            ("messages", "high"),
            ("generate-content", "high"),
        ] {
            let model = test_model(api);
            let body = request_body(api, &model, &[], &[], None, level).unwrap();
            match api {
                "chat-completions" => assert_eq!(body["reasoning_effort"], "high"),
                "responses" => assert_eq!(body["reasoning"]["effort"], "high"),
                "messages" => assert_eq!(body["output_config"]["effort"], "high"),
                "generate-content" => {
                    assert_eq!(
                        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                        "HIGH"
                    );
                    assert_eq!(body["generationConfig"]["maxOutputTokens"], 1_000);
                }
                _ => unreachable!(),
            }
        }

        for api in [
            "chat-completions",
            "responses",
            "messages",
            "generate-content",
        ] {
            let model = test_model(api);
            let body = request_body(api, &model, &[], &[], None, "off").unwrap();
            match api {
                "chat-completions" => assert!(body.get("reasoning_effort").is_none()),
                "responses" => assert_eq!(body["reasoning"]["effort"], "none"),
                "messages" => assert!(body.get("output_config").is_none()),
                "generate-content" => {
                    assert!(body["generationConfig"].get("thinkingConfig").is_none());
                    assert_eq!(body["generationConfig"]["maxOutputTokens"], 1_000);
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn assistant_thinking_is_sent_back_per_api_family() {
        let messages = ChatMessage::assistant_with_thinking(
            "answer",
            "plan",
            Some("anthropic-signature".into()),
        );
        let body = request_body(
            "messages",
            &test_model("messages"),
            &[messages],
            &[],
            None,
            "high",
        )
        .unwrap();
        assert_eq!(
            body["messages"][0]["content"][0],
            serde_json::json!({
                "type": "thinking",
                "thinking": "plan",
                "signature": "anthropic-signature",
            })
        );
        assert_eq!(body["messages"][0]["content"][1]["text"], "answer");

        // Thinking without a signature falls back to a text block.
        let messages = ChatMessage::assistant_with_thinking("answer", "plan", None);
        let body = request_body(
            "messages",
            &test_model("messages"),
            &[messages],
            &[],
            None,
            "high",
        )
        .unwrap();
        assert_eq!(
            body["messages"][0]["content"][0],
            serde_json::json!({ "type": "text", "text": "plan" })
        );

        let messages = ChatMessage::assistant_with_thinking(
            "answer",
            "plan",
            Some("reasoning_content".into()),
        );
        let body = request_body(
            "chat-completions",
            &test_model("chat-completions"),
            &[messages],
            &[],
            None,
            "high",
        )
        .unwrap();
        assert_eq!(body["messages"][0]["reasoning_content"], "plan");

        let reasoning = serde_json::json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [],
            "encrypted_content": "opaque",
        });
        let messages =
            ChatMessage::assistant_with_thinking("answer", "plan", Some(reasoning.to_string()));
        let body = request_body(
            "responses",
            &test_model("responses"),
            &[messages],
            &[],
            None,
            "high",
        )
        .unwrap();
        assert_eq!(body["input"][0], reasoning);
        assert_eq!(body["input"][1]["role"], "assistant");

        let messages = ChatMessage::assistant_with_thinking(
            "answer",
            "plan",
            Some("gemini-thought-signature".into()),
        );
        let body = request_body(
            "generate-content",
            &test_model("generate-content"),
            &[messages],
            &[],
            None,
            "high",
        )
        .unwrap();
        assert_eq!(
            body["contents"][0]["parts"][0],
            serde_json::json!({
                "thought": true,
                "text": "plan",
                "thoughtSignature": "gemini-thought-signature",
            })
        );
    }

    #[test]
    fn streamed_thinking_captures_replay_signatures() {
        let stream = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"plan\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"answer\"}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let completion = stream_messages(stream.as_bytes(), |_| {}).unwrap();
        assert_eq!(completion.thinking, "plan");
        assert_eq!(completion.thinking_signature.as_deref(), Some("sig"));

        let value = serde_json::json!({
            "choices": [{ "message": { "reasoning_content": "plan" } }],
        });
        assert_eq!(
            parse_thinking_signature("chat-completions", &value).as_deref(),
            Some("reasoning_content")
        );
    }

    #[test]
    fn reasoning_details_merge_and_replay_for_chat_completions() {
        let mut details = Vec::new();
        append_reasoning_detail(
            &mut details,
            &serde_json::json!({"type": "reasoning.text", "index": 0, "text": "pl"}),
        );
        append_reasoning_detail(
            &mut details,
            &serde_json::json!({"type": "reasoning.text", "index": 0, "text": "an"}),
        );
        assert_eq!(details.len(), 1);
        assert_eq!(details[0]["text"], "plan");

        let value = serde_json::json!({
            "choices": [{ "message": {
                "content": "answer",
                "reasoning_details": details,
            } }],
        });
        assert_eq!(parse_thinking("chat-completions", &value), "plan");
        let signature = parse_thinking_signature("chat-completions", &value).unwrap();
        let message = ChatMessage::assistant_with_thinking("answer", "plan", Some(signature));
        let body = request_body(
            "chat-completions",
            &test_model("chat-completions"),
            &[message],
            &[],
            None,
            "high",
        )
        .unwrap();
        assert_eq!(body["messages"][0]["reasoning_details"][0]["text"], "plan");
    }

    #[test]
    fn openai_chat_requests_use_completion_token_limit_field() {
        let mut model = test_model("chat-completions");
        model.provider = "openai".into();
        let body = request_body("chat-completions", &model, &[], &[], None, "off").unwrap();
        assert_eq!(body["max_completion_tokens"], 1_000);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn openrouter_reasoning_effort_includes_explicit_none() {
        let mut model = test_model("chat-completions");
        model.provider = "openrouter".into();
        for (level, expected) in [("high", "high"), ("off", "none")] {
            let body = request_body("chat-completions", &model, &[], &[], None, level).unwrap();
            assert_eq!(body["reasoning_effort"], expected);
        }
    }

    #[test]
    fn abliteration_reasoning_effort_includes_explicit_none() {
        let mut model = test_model("chat-completions");
        model.provider = "abliteration".into();
        for (level, expected) in [("max", "max"), ("high", "high"), ("off", "none")] {
            let body = request_body("chat-completions", &model, &[], &[], None, level).unwrap();
            assert_eq!(body["reasoning_effort"], expected);
        }
    }

    #[test]
    fn llamacpp_reasoning_effort_includes_explicit_none() {
        let mut model = test_model("chat-completions");
        model.provider = "llamacpp".into();
        for (level, expected) in [("high", "high"), ("low", "low"), ("off", "none")] {
            let body = request_body("chat-completions", &model, &[], &[], None, level).unwrap();
            assert_eq!(body["reasoning_effort"], expected);
            assert_eq!(body["max_tokens"], 1_000);
        }
    }

    fn sse_data(payloads: &[&str]) -> String {
        payloads
            .iter()
            .map(|payload| format!("data: {payload}\n\n"))
            .collect()
    }

    #[test]
    fn malformed_stream_events_do_not_silently_change_tool_calls() {
        let stream = sse_data(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"name":"read"}}]}}]}"#,
            r#"{"choices": "#,
            "[DONE]",
        ]);
        let error = stream_chat_completions(stream.as_bytes(), |_| {}).unwrap_err();
        assert!(error.to_string().contains("incomplete JSON"));
        let multiline = "data: {\"choices\":\r\ndata: [{\"delta\":{\"content\":\"ok\"}}]}\r\n\r\ndata: [DONE]\r\n\r\n";
        assert_eq!(
            stream_chat_completions(multiline.as_bytes(), |_| {})
                .unwrap()
                .text,
            "ok"
        );
    }

    #[test]
    fn nonstream_rejects_failed_or_truncated_tool_turns() {
        for (api, payload, expected) in [
            (
                "chat-completions",
                r#"{"choices":[{"finish_reason":"length","message":{"tool_calls":[{"function":{"name":"read"}}]}}]}"#,
                "length",
            ),
            (
                "messages",
                r#"{"content":[{"type":"tool_use","name":"read"}],"stop_reason":"max_tokens"}"#,
                "max_tokens",
            ),
            (
                "responses",
                r#"{"output":[{"type":"function_call","name":"read"}],"status":"incomplete"}"#,
                "incomplete",
            ),
            (
                "generate-content",
                r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read"}}]},"finishReason":"MAX_TOKENS"}]}"#,
                "MAX_TOKENS",
            ),
            (
                "messages",
                r#"{"error":{"message":"overloaded"}}"#,
                "overloaded",
            ),
        ] {
            let error = parse_completion(api, &serde_json::from_str(payload).unwrap()).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn gemini_replays_signatures_on_the_correct_parallel_calls_without_thought_text() {
        let payload = r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read"},"thoughtSignature":"one"},{"functionCall":{"name":"list"}},{"functionCall":{"name":"read"},"thoughtSignature":"three"}]}}]}"#;
        let stream = sse_data(&[payload]);
        for completion in [
            stream_generate_content(stream.as_bytes(), |_| {}).unwrap(),
            parse_completion("generate-content", &serde_json::from_str(payload).unwrap()).unwrap(),
        ] {
            let message = ChatMessage::assistant_tools_with_thinking(
                completion.text,
                completion.thinking,
                completion.thinking_signature,
                completion.tool_calls,
            );
            let output =
                generate_content_messages_json(&[message], &test_model("generate-content"));
            let parts = &output[0]["parts"];
            assert_eq!(parts[0]["thoughtSignature"], "one");
            assert!(parts[1].get("thoughtSignature").is_none());
            assert_eq!(parts[2]["thoughtSignature"], "three");
        }
    }

    #[test]
    fn responses_snapshot_completes_text_and_preserves_encrypted_reasoning_without_summary() {
        let snapshot = serde_json::json!({"output_text":"hello", "output":[{"type":"reasoning","id":"rs_1","encrypted_content":"opaque","summary":[]}]});
        let stream = sse_data(&[
            r#"{"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.output_text.delta","delta":"hel"}"#,
            &serde_json::json!({"type":"response.completed","response":snapshot}).to_string(),
        ]);
        let mut events = Vec::new();
        let streamed = stream_responses(stream.as_bytes(), |event| events.push(event)).unwrap();
        assert_eq!(
            events,
            [
                StreamEvent::Text("hel".into()),
                StreamEvent::Text("lo".into())
            ]
        );
        for completion in [streamed, parse_completion("responses", &snapshot).unwrap()] {
            assert_eq!(completion.text, "hello");
            assert_eq!(
                completion.thinking_signature,
                Some(snapshot["output"][0].to_string())
            );
        }
    }

    #[test]
    fn chat_stream_accepts_done_or_finish_reason_and_collects_trailing_usage() {
        let delta = r#"{"choices":[{"delta":{"content":"hello"},"finish_reason":null}]}"#;
        let finish = r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#;
        let usage = r#"{"choices":[],"usage":{"completion_tokens":2}}"#;
        for payloads in [[delta, usage, "[DONE]"], [delta, finish, usage]] {
            let mut events = Vec::new();
            let stream = sse_data(&payloads);
            let completion =
                stream_chat_completions(stream.as_bytes(), |event| events.push(event)).unwrap();
            assert_eq!(completion.text, "hello");
            assert_eq!(completion.usage.output_tokens, 2);
            assert_eq!(events, [StreamEvent::Text("hello".into())]);
        }
    }

    #[test]
    fn chat_stream_rejects_errors_and_truncation_after_tool_deltas() {
        let delta = r#"{"choices":[{"delta":{"tool_calls":[{"id":"call_1","function":{"name":"read","arguments":"{}"}}]}}]}"#;
        let finish = r#"{"choices":[{"finish_reason":"tool_calls"}]}"#;
        let stream = sse_data(&[delta, finish, "[DONE]"]);
        let completion = stream_chat_completions(stream.as_bytes(), |_| {}).unwrap();
        assert_eq!(completion.tool_calls[0].id, "call_1");

        let payloads: &[(&[&str], &str)] = &[
            (&[delta], "without [DONE] or finish_reason"),
            (
                &[
                    delta,
                    finish,
                    r#"{"error":{"message":"upstream disconnected"}}"#,
                    "[DONE]",
                ],
                "upstream disconnected",
            ),
            (
                &[delta, r#"{"choices":[{"finish_reason":"error"}]}"#],
                "finish_reason: error",
            ),
            (
                &[
                    delta,
                    r#"{"choices":[{"finish_reason":"length"}]}"#,
                    "[DONE]",
                ],
                "finish_reason: length",
            ),
        ];
        for (payloads, expected) in payloads {
            let stream = sse_data(payloads);
            let error = stream_chat_completions(stream.as_bytes(), |_| {}).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn chat_and_messages_streams_forward_partial_tool_arguments() {
        let stream = sse_data(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"bash"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"command\":\"ec"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ho hi\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ]);
        let mut events = Vec::new();
        stream_chat_completions(stream.as_bytes(), |event| events.push(event)).unwrap();
        assert_eq!(
            events,
            [
                StreamEvent::ToolCallProgress(ToolCallProgress {
                    index: 0,
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: String::new(),
                }),
                StreamEvent::ToolCallProgress(ToolCallProgress {
                    index: 0,
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"ec"#.into(),
                }),
                StreamEvent::ToolCallComplete(ToolCallProgress {
                    index: 0,
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"echo hi"}"#.into(),
                }),
            ]
        );

        let stream = sse_data(&[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_2","name":"bash"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ec"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"ho hi\"}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ]);
        let mut events = Vec::new();
        let completion = stream_messages(stream.as_bytes(), |event| events.push(event)).unwrap();
        assert_eq!(
            events,
            [
                StreamEvent::ToolCallProgress(ToolCallProgress {
                    index: 0,
                    id: "call_2".into(),
                    name: "bash".into(),
                    arguments: String::new(),
                }),
                StreamEvent::ToolCallProgress(ToolCallProgress {
                    index: 0,
                    id: "call_2".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"ec"#.into(),
                }),
                StreamEvent::ToolCallComplete(ToolCallProgress {
                    index: 0,
                    id: "call_2".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"echo hi"}"#.into(),
                }),
            ]
        );
        assert_eq!(
            completion.tool_calls[0].arguments,
            r#"{"command":"echo hi"}"#
        );
    }

    #[test]
    fn native_streams_preserve_json_errors_and_non_sse_responses() {
        let error = b"\n  {\n\"error\": {\"message\": \"quota exceeded\"}}";
        for result in [
            stream_messages(&error[..], |_| {}),
            stream_generate_content(&error[..], |_| {}),
            stream_responses(&error[..], |_| {}),
        ] {
            assert!(result.unwrap_err().to_string().contains("quota exceeded"));
        }
        let response = r#"{"output_text":"hello","usage":{"output_tokens":2}}"#;
        let mut events = Vec::new();
        let completion = stream_responses(response.as_bytes(), |e| events.push(e)).unwrap();
        assert_eq!(events, [StreamEvent::Text("hello".into())]);
        assert_eq!(completion.usage.output_tokens, 2);
    }

    #[test]
    fn messages_stream_preserves_inline_input_and_usage_across_deltas() {
        let stream = sse_data(&[
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call","name":"read","input":{"path":"a"}}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"message_delta","usage":{"output_tokens":17}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ]);
        let completion = stream_messages(stream.as_bytes(), |_| {}).unwrap();
        assert_eq!(completion.tool_calls[0].arguments, r#"{"path":"a"}"#);
        assert_eq!(completion.usage.output_tokens, 17);
    }

    #[test]
    fn chat_stream_waits_for_late_call_id_before_dispatch() {
        let stream = sse_data(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1"}]}}]}"#,
            "[DONE]",
        ]);
        let mut dispatched = Vec::new();
        let completion = stream_chat_completions(stream.as_bytes(), |event| {
            if let StreamEvent::ToolCallComplete(call) = event {
                dispatched.push(call.id);
            }
        })
        .unwrap();
        assert_eq!(dispatched, ["call_1"]);
        assert_eq!(completion.tool_calls[0].id, "call_1");
    }

    #[test]
    fn tool_call_ids_are_unambiguous_even_on_json_fallback() {
        let response = r#"{"choices":[{"message":{"tool_calls":[{"function":{"name":"read"}},{"function":{"name":"list"}}]}}]}"#;
        let calls = stream_chat_completions(response.as_bytes(), |_| {})
            .unwrap()
            .tool_calls;
        assert_ne!(calls[0].id, calls[1].id);
        let stream = sse_data(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"dup","function":{"name":"read"}},{"id":"dup","function":{"name":"list"}}]}}]}"#,
            "[DONE]",
        ]);
        let error = stream_chat_completions(stream.as_bytes(), |_| {}).unwrap_err();
        assert!(error.to_string().contains("repeated tool call ID"));
    }

    #[test]
    fn chat_stream_preserves_the_non_sse_json_fallback() {
        let response = r#"{"choices":[{"message":{"content":"hello"}}]}"#;
        let completion = stream_chat_completions(response.as_bytes(), |_| {}).unwrap();
        assert_eq!(completion.text, "hello");
        let response = r#"{"error":{"message":"provider unavailable"}}"#;
        let error = stream_chat_completions(response.as_bytes(), |_| {}).unwrap_err();
        assert!(
            error.to_string().contains("provider unavailable"),
            "{error:#}"
        );
    }

    #[test]
    fn messages_stream_requires_message_stop_and_rejects_failed_tool_turns() {
        let tool = r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"read"}}"#;
        let tool_use = r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#;
        let message_stop = r#"{"type":"message_stop"}"#;
        let stream = sse_data(&[tool, tool_use, message_stop]);
        let completion = stream_messages(stream.as_bytes(), |_| {}).unwrap();
        assert_eq!(completion.tool_calls[0].id, "call_1");

        let payloads: &[(&[&str], &str)] = &[
            (&[tool, tool_use], "before message_stop"),
            (
                &[
                    tool,
                    r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
                    message_stop,
                ],
                "stop_reason: max_tokens",
            ),
            (
                &[tool, r#"{"type":"error","error":{"message":"overloaded"}}"#],
                "overloaded",
            ),
        ];
        for (payloads, expected) in payloads {
            let stream = sse_data(payloads);
            let error = stream_messages(stream.as_bytes(), |_| {}).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn responses_stream_forwards_native_deltas_and_tool_arguments() {
        let stream = concat!(
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"plan\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hel\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"lo world\"}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"command\\\":\"}\n\n",
            "data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":2}}}}\n\n",
        );
        let mut events = Vec::new();
        let completion = stream_responses(stream.as_bytes(), |event| events.push(event)).unwrap();

        assert_eq!(
            events,
            [
                StreamEvent::Thinking("plan".into()),
                StreamEvent::Text("hel".into()),
                StreamEvent::Text("lo world".into()),
                StreamEvent::ToolCallProgress(ToolCallProgress {
                    index: 0,
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: String::new(),
                }),
                StreamEvent::ToolCallProgress(ToolCallProgress {
                    index: 0,
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"#.into(),
                }),
                StreamEvent::ToolCallComplete(ToolCallProgress {
                    index: 0,
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"ls"}"#.into(),
                }),
            ]
        );
        assert_eq!(completion.text, "hello world");
        assert_eq!(completion.thinking, "plan");
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].id, "call_1");
        assert_eq!(completion.tool_calls[0].arguments, r#"{"command":"ls"}"#);
        assert_eq!(completion.usage.input_tokens, 8);
        assert_eq!(completion.usage.output_tokens, 5);
        assert_eq!(completion.usage.cache_read_tokens, 2);
    }

    #[test]
    fn responses_final_output_repairs_partial_calls_and_adds_missing_parallel_calls() {
        let stream = sse_data(&[
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_1","name":"read"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{"}"#,
            r#"{"type":"response.completed","response":{"output":[{"type":"reasoning"},{"type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a\"}"},{"type":"function_call","call_id":"call_2","name":"list","arguments":"{}"}]}}"#,
        ]);
        let calls = stream_responses(stream.as_bytes(), |_| {})
            .unwrap()
            .tool_calls;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].arguments, r#"{"path":"a"}"#);
        assert_eq!(calls[1].id, "call_2");
    }

    #[test]
    fn responses_empty_done_fields_do_not_erase_arguments() {
        let stream = sse_data(&[
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","name":"read"}}"#,
            r#"{"type":"response.function_call_arguments.delta","delta":"{\"path\":\"a\"}"}"#,
            r#"{"type":"response.function_call_arguments.done"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_1","arguments":""}}"#,
            r#"{"type":"response.completed","response":{}}"#,
        ]);
        let mut dispatched = Vec::new();
        let calls = stream_responses(stream.as_bytes(), |event| {
            if let StreamEvent::ToolCallComplete(call) = event {
                dispatched.push(call.id);
            }
        })
        .unwrap()
        .tool_calls;
        assert_eq!(dispatched, ["call_1"]);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].arguments, r#"{"path":"a"}"#);
    }

    #[test]
    fn responses_usage_survives_a_second_terminal_event() {
        let stream = sse_data(&[
            r#"{"type":"response.output_text.delta","delta":"done"}"#,
            r#"{"type":"response.completed","response":{},"usage":{"total_tokens":136000,"output_tokens":6000,"input_tokens_details":{"cached_tokens":120000}}}"#,
            r#"{"type":"response.done","response":{"status":"completed"}}"#,
        ]);
        let usage = stream_responses(stream.as_bytes(), |_| {}).unwrap().usage;
        assert_eq!(usage.context_tokens(), 136_000);
        assert_eq!(usage.input_tokens, 10_000);
        assert_eq!(usage.cache_read_tokens, 120_000);
        let total = parse_usage(
            "responses",
            &serde_json::json!({"usage":{"total_tokens":42000}}),
        );
        assert_eq!(total.context_tokens(), 42_000);
        assert_eq!(total.prompt_tokens(), 0);
    }

    #[test]
    fn responses_stream_accepts_codex_done_event() {
        let stream = sse_data(&[
            r#"{"type":"response.done","response":{"status":"completed","output":[{"type":"function_call","call_id":"call_1","name":"read","arguments":"{}"}]}}"#,
        ]);
        let completion = stream_responses(stream.as_bytes(), |_| {}).unwrap();
        assert_eq!(completion.tool_calls[0].id, "call_1");
    }

    #[test]
    fn responses_stream_rejects_errors_and_missing_terminal_response_after_tool_calls() {
        let tool = r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"read","arguments":"{}"}}"#;
        for (payload, expected) in [
            (None, "before response.completed"),
            (Some("[DONE]"), "before response.completed"),
            (
                Some(
                    r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
                ),
                "incomplete: max_output_tokens",
            ),
            (
                Some(
                    r#"{"type":"response.failed","response":{"error":{"message":"upstream failed"}}}"#,
                ),
                "upstream failed",
            ),
            (
                Some(r#"{"type":"response.done","response":{"status":"incomplete"}}"#),
                "response incomplete",
            ),
            (
                Some(r#"{"type":"error","code":"server_error","message":"service unavailable"}"#),
                "service unavailable",
            ),
        ] {
            let mut stream = sse_data(&[tool]);
            if let Some(payload) = payload {
                stream.push_str(&sse_data(&[payload]));
            }
            let error = stream_responses(stream.as_bytes(), |_| {}).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn gemini_separates_thoughts_from_visible_text_and_counts_both() {
        let value = serde_json::json!({
            "candidates": [{"content": {"parts": [
                {"text":"plan", "thought":true, "thoughtSignature":"signature"},
                {"text":"answer"}
            ]}}],
            "usageMetadata": {"candidatesTokenCount":3,"thoughtsTokenCount":7}
        });
        assert_eq!(
            parse_response_value("generate-content", &value).unwrap(),
            "answer"
        );
        assert_eq!(parse_thinking("generate-content", &value), "plan");
        assert_eq!(parse_usage("generate-content", &value).output_tokens, 10);
    }

    #[test]
    fn chat_stream_joins_detail_deltas_and_handles_sparse_tool_indices() {
        let stream = sse_data(&[
            r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","index":0,"text":"pl"}]}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","index":0,"text":"an"}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":42,"function":{"name":"b"}},{"index":1,"function":{"name":"a"}}]},"finish_reason":"tool_calls"}]}"#,
        ]);
        let completion = stream_chat_completions(stream.as_bytes(), |_| {}).unwrap();
        assert_eq!(completion.thinking, "plan");
        assert_eq!(completion.tool_calls[0].name, "a");
        assert_eq!(completion.tool_calls[1].name, "b");
        assert_ne!(completion.tool_calls[0].id, completion.tool_calls[1].id);
    }

    #[test]
    fn gemini_stream_forwards_text_thoughts_and_function_calls() {
        let stream = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hello \"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"plan\",\"thought\":true}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"world\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"call_1\",\"name\":\"bash\",\"args\":{\"command\":\"ls\"}}}]}}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":5,\"cachedContentTokenCount\":2}}\n\n",
        );
        let mut events = Vec::new();
        let completion =
            stream_generate_content(stream.as_bytes(), |event| events.push(event)).unwrap();

        assert_eq!(
            events,
            [
                StreamEvent::Text("hello ".into()),
                StreamEvent::Thinking("plan".into()),
                StreamEvent::Text("world".into()),
                StreamEvent::ToolCallComplete(ToolCallProgress {
                    index: 0,
                    id: "call_1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"ls"}"#.into(),
                }),
            ]
        );
        assert_eq!(completion.text, "hello world");
        assert_eq!(completion.thinking, "plan");
        assert_eq!(completion.tool_calls.len(), 1);
        assert_eq!(completion.tool_calls[0].arguments, r#"{"command":"ls"}"#);
        assert_eq!(completion.usage.input_tokens, 8);
        assert_eq!(completion.usage.cache_read_tokens, 2);
    }

    #[test]
    fn gemini_stream_rejects_explicit_failures_after_function_calls() {
        let call = r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{}}}]}}]}"#;
        for (payload, expected) in [
            (
                r#"{"error":{"message":"quota exceeded"}}"#,
                "quota exceeded",
            ),
            (
                r#"{"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}"#,
                "finishReason: MALFORMED_FUNCTION_CALL",
            ),
            (
                r#"{"candidates":[{"finishReason":"MAX_TOKENS"}]}"#,
                "finishReason: MAX_TOKENS",
            ),
            (
                r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#,
                "blocked the prompt: SAFETY",
            ),
        ] {
            let stream = sse_data(&[call, payload]);
            let error = stream_generate_content(stream.as_bytes(), |_| {}).unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[test]
    fn native_stream_endpoints_are_selected_without_final_chunk_fallbacks() {
        assert_eq!(api_suffix("responses", "test", true), "/responses");
        assert_eq!(
            api_suffix("generate-content", "gemini-test", true),
            "/models/gemini-test:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            api_suffix("generate-content", "gemini-test", false),
            "/models/gemini-test:generateContent"
        );
    }

    #[test]
    fn parses_usage_from_provider_responses() {
        let messages: serde_json::Value = serde_json::from_str(
            r#"{"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":3,"cache_creation_input_tokens":2}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_usage("messages", &messages),
            Usage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 3,
                cache_write_tokens: 2,
                ..Usage::default()
            }
        );
        let completions: serde_json::Value = serde_json::from_str(
            r#"{"usage":{"prompt_tokens":100,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":40}}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_usage("chat-completions", &completions),
            Usage {
                input_tokens: 60,
                output_tokens: 20,
                cache_read_tokens: 40,
                cache_write_tokens: 0,
                ..Usage::default()
            }
        );
    }

    #[test]
    fn logged_in_providers_sort_first() {
        let mut statuses = vec![
            status("Zen", false),
            status("Go", true),
            status("Other", false),
        ];
        sort_statuses(&mut statuses);
        assert_eq!(statuses[0].name, "Go");
        assert!(!statuses[1].logged_in);
        assert!(!statuses[2].logged_in);
    }

    #[test]
    fn edits_preserve_malformed_auth_and_visibility_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        std::fs::write(auth_path(data), "{broken").unwrap();
        std::fs::write(settings_path(data), "{broken").unwrap();
        assert!(login(data, "openai", "key").is_err());
        assert!(logout(data, "openai").is_err());
        assert!(set_provider_hidden(data, "openai", true).is_err());
        assert!(set_model_hidden(data, "openai", "model", true).is_err());
        assert_eq!(std::fs::read_to_string(auth_path(data)).unwrap(), "{broken");
        assert_eq!(
            std::fs::read_to_string(settings_path(data)).unwrap(),
            "{broken"
        );
    }

    #[test]
    fn auth_login_and_logout_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        login(directory.path(), "opencode-go", "oc_test").unwrap();
        assert!(statuses(directory.path())[0].logged_in);
        let auth: AuthFile = read_json(&auth_path(directory.path())).unwrap();
        assert_eq!(auth.providers["opencode-go"].api_key, "oc_test");

        logout(directory.path(), "opencode-go").unwrap();
        assert!(!statuses(directory.path())[0].logged_in);
    }

    #[test]
    fn cached_models_are_exposed_for_selection() {
        let directory = tempfile::tempdir().unwrap();
        save_cache(
            directory.path(),
            &CachedCatalog {
                provider: "opencode-go".into(),
                endpoint: "https://opencode.ai/inference/go/v1/models".into(),
                fetched_at: 1,
                models: vec![ModelEndpoint {
                    input: Vec::new(),
                    id: "kimi-k3".into(),
                    name: "Kimi K3".into(),
                    apis: BTreeMap::new(),
                    context_window: Some(256_000),
                    max_context_window: None,
                    max_tokens: None,
                    input_cost: 0.0,
                    output_cost: 0.0,
                    cache_read_cost: 0.0,
                    cache_write_cost: 0.0,
                    thinking_levels: Vec::new(),
                    default_thinking_level: String::new(),
                }],
            },
        )
        .unwrap();
        let models = models(directory.path());
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].provider, "opencode-go");
        assert_eq!(models[0].name, "Kimi K3");
        assert_eq!(models[0].context_window, Some(256_000));
    }

    #[test]
    fn provider_visibility_is_persistent_and_only_filters_the_picker() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = CachedCatalog {
            provider: "openrouter".into(),
            endpoint: "https://openrouter.ai/api/v1/models".into(),
            fetched_at: 42,
            models: vec![ModelEndpoint {
                input: Vec::new(),
                id: "openai/test".into(),
                name: "Test".into(),
                apis: BTreeMap::from([(
                    "chat-completions".into(),
                    "https://openrouter.ai/api/v1".into(),
                )]),
                context_window: Some(128_000),
                max_context_window: None,
                max_tokens: Some(8_192),
                input_cost: 0.0,
                output_cost: 0.0,
                cache_read_cost: 0.0,
                cache_write_cost: 0.0,
                thinking_levels: Vec::new(),
                default_thinking_level: String::new(),
            }],
        };
        save_cache(directory.path(), &catalog).unwrap();
        login(directory.path(), "openrouter", "test-key").unwrap();
        assert_eq!(visible_models(directory.path()).len(), 1);

        assert!(set_provider_hidden(directory.path(), "openrouter", true).unwrap());
        assert!(visible_models(directory.path()).is_empty());
        // Hiding is a picker preference, not a model/session disable switch.
        assert_eq!(models(directory.path()).len(), 1);
        assert!(
            statuses(directory.path())
                .iter()
                .find(|status| status.id == "openrouter")
                .unwrap()
                .models_hidden
        );

        assert!(!set_provider_hidden(directory.path(), "openrouter", false).unwrap());
        assert_eq!(visible_models(directory.path()).len(), 1);
        let settings = std::fs::read_to_string(settings_path(directory.path())).unwrap();
        assert!(!settings.contains("openrouter"));
    }

    #[test]
    fn logged_out_providers_are_not_visible_even_when_hidden_models_are_requested() {
        let directory = tempfile::tempdir().unwrap();
        save_cache(
            directory.path(),
            &CachedCatalog {
                provider: "openrouter".into(),
                endpoint: "https://openrouter.ai/api/v1/models".into(),
                fetched_at: 42,
                models: vec![ModelEndpoint {
                    input: Vec::new(),
                    id: "openai/test".into(),
                    name: "Test".into(),
                    apis: BTreeMap::new(),
                    context_window: None,
                    max_context_window: None,
                    max_tokens: None,
                    input_cost: 0.0,
                    output_cost: 0.0,
                    cache_read_cost: 0.0,
                    cache_write_cost: 0.0,
                    thinking_levels: Vec::new(),
                    default_thinking_level: String::new(),
                }],
            },
        )
        .unwrap();
        logout(directory.path(), "openrouter").unwrap();
        assert!(visible_models(directory.path()).is_empty());
        assert_eq!(models(directory.path()).len(), 1);
        let visibility = model_visibility(directory.path());
        assert!(visibility.unavailable_providers.contains("openrouter"));

        let menu = crate::menu::Menu::models_with_visibility(
            &models(directory.path()),
            "",
            None,
            &visibility,
            true,
        );
        assert!(menu.is_none());
    }

    #[test]
    fn legacy_provider_visibility_is_migrated() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            settings_path(directory.path()),
            r#"{"hidden_models":["openrouter"]}"#,
        )
        .unwrap();
        assert!(
            model_visibility(directory.path())
                .hidden_providers
                .contains("openrouter")
        );
        assert!(model_visibility(directory.path()).hidden_models.is_empty());
    }

    #[test]
    fn default_model_round_trips_in_provider_settings() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(default_model(directory.path()), None);

        set_default_model(directory.path(), "opencode-go", "kimi-k3").unwrap();
        assert_eq!(
            default_model(directory.path()),
            Some(DefaultModel {
                provider: "opencode-go".into(),
                id: "kimi-k3".into(),
            })
        );

        // The selection shares the settings file with visibility preferences.
        set_model_hidden(directory.path(), "openrouter", "openai/one", true).unwrap();
        assert_eq!(default_model(directory.path()).unwrap().id, "kimi-k3");
        let settings = std::fs::read_to_string(settings_path(directory.path())).unwrap();
        assert!(settings.contains("\"default_model\""));
        assert!(settings.contains("openrouter:openai/one"));

        set_default_model(directory.path(), "openrouter", "openai/two").unwrap();
        let visibility = model_visibility(directory.path());
        assert!(visibility.hidden_models.contains("openrouter:openai/one"));
        assert_eq!(
            default_model(directory.path()).unwrap().provider,
            "openrouter"
        );
    }

    #[test]
    fn default_model_ignores_malformed_settings() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(settings_path(directory.path()), "{broken").unwrap();
        assert_eq!(default_model(directory.path()), None);
        assert!(set_default_model(directory.path(), "provider", "model").is_err());
        assert_eq!(
            std::fs::read_to_string(settings_path(directory.path())).unwrap(),
            "{broken"
        );
    }

    #[test]
    fn individual_model_visibility_is_independent_and_persistent() {
        let directory = tempfile::tempdir().unwrap();
        let model = |id: &str, name: &str| ModelEndpoint {
            input: Vec::new(),
            id: id.into(),
            name: name.into(),
            apis: BTreeMap::new(),
            context_window: None,
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
        };
        save_cache(
            directory.path(),
            &CachedCatalog {
                provider: "openrouter".into(),
                endpoint: "https://openrouter.ai/api/v1/models".into(),
                fetched_at: 42,
                models: vec![model("openai/one", "One"), model("openai/two", "Two")],
            },
        )
        .unwrap();
        login(directory.path(), "openrouter", "test-key").unwrap();

        set_model_hidden(directory.path(), "openrouter", "openai/one", true).unwrap();
        let visible = visible_models(directory.path());
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, "openai/two");
        assert_eq!(models(directory.path()).len(), 2);
        assert!(
            model_visibility(directory.path())
                .hidden_models
                .contains("openrouter:openai/one")
        );

        set_model_hidden(directory.path(), "openrouter", "openai/one", false).unwrap();
        assert_eq!(visible_models(directory.path()).len(), 2);
    }

    #[test]
    fn hidden_providers_allow_individual_model_overrides() {
        let directory = tempfile::tempdir().unwrap();
        let model = |id: &str, name: &str| ModelEndpoint {
            input: Vec::new(),
            id: id.into(),
            name: name.into(),
            apis: BTreeMap::new(),
            context_window: None,
            max_context_window: None,
            max_tokens: None,
            input_cost: 0.0,
            output_cost: 0.0,
            cache_read_cost: 0.0,
            cache_write_cost: 0.0,
            thinking_levels: Vec::new(),
            default_thinking_level: String::new(),
        };
        save_cache(
            directory.path(),
            &CachedCatalog {
                provider: "openrouter".into(),
                endpoint: "https://openrouter.ai/api/v1/models".into(),
                fetched_at: 42,
                models: vec![model("openai/one", "One"), model("openai/two", "Two")],
            },
        )
        .unwrap();
        login(directory.path(), "openrouter", "test-key").unwrap();
        set_provider_hidden(directory.path(), "openrouter", true).unwrap();
        assert!(visible_models(directory.path()).is_empty());

        set_model_hidden(directory.path(), "openrouter", "openai/one", false).unwrap();
        let visibility = model_visibility(directory.path());
        assert!(!visibility.model_hidden("openrouter", "openai/one"));
        assert!(visibility.model_hidden("openrouter", "openai/two"));
        assert!(visibility.visible_models.contains("openrouter:openai/one"));
        let visible = visible_models(directory.path());
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, "openai/one");

        set_model_hidden(directory.path(), "openrouter", "openai/one", true).unwrap();
        let visibility = model_visibility(directory.path());
        assert!(visibility.model_hidden("openrouter", "openai/one"));
        assert!(visibility.visible_models.is_empty());
        assert!(visible_models(directory.path()).is_empty());

        set_provider_hidden(directory.path(), "openrouter", false).unwrap();
        let visible = visible_models(directory.path());
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, "openai/two");
    }

    #[test]
    fn bifrost_rejects_a_stale_gateway_before_sending_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let mut model = test_model("chat-completions");
        model.provider = "bifrost".into();
        model.apis.insert(
            "chat-completions".into(),
            "http://127.0.0.1:1/openai/v1".into(),
        );
        login_with_base_url(
            directory.path(),
            "bifrost",
            "new-key",
            Some("https://new.test"),
        )
        .unwrap();
        let error = complete(directory.path(), &model, "session", &[], &[], None).unwrap_err();
        assert!(error.to_string().contains("gateway changed"), "{error:#}");
    }

    #[test]
    fn bifrost_refresh_uses_stored_gateway_and_placeholder_auth() {
        let directory = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let read = std::io::Read::read(&mut stream, &mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            assert!(request.starts_with("GET /openai/v1/models HTTP/1.1"));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer none")
            );
            let body = r#"{"data":[{"id":"local/test","context_window":64000}]}"#;
            std::io::Write::write_all(
                &mut stream,
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        });
        login_with_base_url(
            directory.path(),
            "bifrost",
            "",
            Some(&format!("http://{address}")),
        )
        .unwrap();

        let report = refresh(directory.path(), "bifrost").unwrap();
        server.join().unwrap();
        assert_eq!(report.model_count, 1);
        let catalog = load_cache(directory.path(), "bifrost").unwrap();
        assert_eq!(
            catalog.models[0].apis["chat-completions"],
            format!("http://{address}/openai/v1")
        );
        let auth = load_auth(directory.path());
        assert_eq!(auth.providers["bifrost"].api_key, "none");
    }

    #[test]
    fn cache_round_trips_models_and_endpoints() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = CachedCatalog {
            provider: "opencode-go".into(),
            endpoint: "https://opencode.ai/inference/go/v1/models".into(),
            fetched_at: 42,
            models: vec![ModelEndpoint {
                input: Vec::new(),
                id: "kimi-k3".into(),
                name: "Kimi K3".into(),
                apis: BTreeMap::from([(
                    "chat-completions".into(),
                    "https://opencode.ai/inference/go/openai/v1".into(),
                )]),
                context_window: Some(256_000),
                max_context_window: None,
                max_tokens: Some(32_000),
                input_cost: 0.0,
                output_cost: 0.0,
                cache_read_cost: 0.0,
                cache_write_cost: 0.0,
                thinking_levels: Vec::new(),
                default_thinking_level: String::new(),
            }],
        };
        save_cache(directory.path(), &catalog).unwrap();
        let loaded = load_cache(directory.path(), "opencode-go").unwrap();
        assert_eq!(loaded, catalog);
        assert!(
            statuses(directory.path())
                .iter()
                .find(|status| status.id == "opencode-go")
                .unwrap()
                .model_count
                == 1
        );
    }
}
