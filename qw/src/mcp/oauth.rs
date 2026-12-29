//! OAuth sign-in and credential storage for streamable HTTP MCP servers.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::config::{
    OAuthConfig, ServerConfig, TransportConfig, is_https_or_loopback, resolve_config_value,
};
use super::naming::mcp_namespace;

const OAUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REFRESH_SKEW_MS: u64 = 30_000;
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_POLL_SLEEP: Duration = Duration::from_millis(50);
const DEFAULT_REDIRECT_URL: &str = "http://127.0.0.1/callback";
const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OAuthChallenge {
    pub resource_metadata_url: Option<String>,
    pub scope: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

#[derive(Debug)]
pub struct OAuthRequiredError {
    pub challenge: OAuthChallenge,
    pub detail: Option<String>,
}

impl fmt::Display for OAuthRequiredError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(description) = &self.challenge.error_description {
            write!(
                formatter,
                "MCP server requires OAuth sign-in ({description})"
            )
        } else if let Some(detail) = &self.detail {
            write!(formatter, "MCP server requires OAuth sign-in: {detail}")
        } else {
            write!(formatter, "MCP server requires OAuth sign-in")
        }
    }
}

impl std::error::Error for OAuthRequiredError {}

#[derive(Debug, Default)]
pub struct SignInControl {
    pub pasted_redirect: Option<String>,
    pub cancelled: bool,
}

#[derive(Debug, Clone)]
pub enum SignInEvent {
    AuthorizationUrl(String),
    Finished(Result<String, String>),
}

#[derive(Debug, Clone, Copy)]
pub struct SignInOptions {
    pub open_browser: bool,
}

impl Default for SignInOptions {
    fn default() -> Self {
        Self { open_browser: true }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct StoredState {
    #[serde(rename = "serverUrl", skip_serializing_if = "Option::is_none")]
    server_url: Option<String>,
    #[serde(
        rename = "authServerMetadataUrl",
        skip_serializing_if = "Option::is_none"
    )]
    auth_server_metadata_url: Option<String>,
    #[serde(rename = "configuredClientId", skip_serializing_if = "Option::is_none")]
    configured_client_id: Option<String>,
    #[serde(rename = "clientInformation", skip_serializing_if = "Option::is_none")]
    client_information: Option<ClientInformation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens: Option<Tokens>,
    #[serde(rename = "tokensExpireAt", skip_serializing_if = "Option::is_none")]
    tokens_expire_at: Option<u64>,
    #[serde(rename = "codeVerifier", skip_serializing_if = "Option::is_none")]
    code_verifier: Option<String>,
    #[serde(rename = "oauthState", skip_serializing_if = "Option::is_none")]
    oauth_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery: Option<Value>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct ClientInformation {
    #[serde(default)]
    client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
    #[serde(default)]
    redirect_uris: Vec<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl ClientInformation {
    fn from_value(value: &Value) -> Result<Self, String> {
        let Some(object) = value.as_object() else {
            return Err("Invalid OAuth client registration response".into());
        };
        let client_id = object
            .get("client_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "Invalid OAuth client registration response: missing client_id".to_owned()
            })?
            .to_owned();
        let client_secret = match object.get("client_secret") {
            Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
            Some(Value::Null) | None => None,
            Some(_) => {
                return Err("Invalid OAuth client registration response: client_secret".into());
            }
        };
        let mut redirect_uris = Vec::new();
        if let Some(value) = object.get("redirect_uris") {
            let Some(array) = value.as_array() else {
                return Err("Invalid OAuth client registration response: redirect_uris".into());
            };
            for item in array {
                let Some(item) = item.as_str() else {
                    return Err("Invalid OAuth client registration response: redirect_uris".into());
                };
                redirect_uris.push(item.to_owned());
            }
        }
        let mut extra = Map::new();
        for (key, value) in object {
            if !matches!(
                key.as_str(),
                "client_id" | "client_secret" | "redirect_uris"
            ) {
                extra.insert(key.clone(), value.clone());
            }
        }
        Ok(Self {
            client_id,
            client_secret,
            redirect_uris,
            extra,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Tokens {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    token_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_in: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Tokens {
    fn from_value(value: &Value) -> Result<Self, String> {
        let Some(object) = value.as_object() else {
            return Err("Invalid OAuth token response".into());
        };
        let access_token = object
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Invalid OAuth token response: missing access_token".to_owned())?
            .to_owned();
        let token_type = object
            .get("token_type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "Invalid OAuth token response: missing token_type".to_owned())?
            .to_owned();
        let expires_in = match object.get("expires_in") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if text.is_empty() => None,
            Some(value) => {
                let number = value
                    .as_f64()
                    .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
                    .filter(|number| number.is_finite())
                    .ok_or_else(|| "Invalid OAuth token response: expires_in".to_owned())?;
                Some(number)
            }
        };
        let optional_string = |key: &str| -> Result<Option<String>, String> {
            match object.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) if text.is_empty() => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.clone())),
                Some(_) => Err(format!("Invalid OAuth token response: {key}")),
            }
        };
        let mut extra = Map::new();
        for (key, value) in object {
            if !matches!(
                key.as_str(),
                "access_token"
                    | "token_type"
                    | "expires_in"
                    | "scope"
                    | "refresh_token"
                    | "id_token"
            ) {
                extra.insert(key.clone(), value.clone());
            }
        }
        Ok(Self {
            access_token,
            token_type,
            expires_in,
            scope: optional_string("scope")?,
            refresh_token: optional_string("refresh_token")?,
            id_token: optional_string("id_token")?,
            extra,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ProtectedResourceMetadata {
    resource: Option<String>,
    authorization_servers: Vec<String>,
    scopes_supported: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AuthServerMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    scopes_supported: Vec<String>,
    response_types_supported: Vec<String>,
    token_endpoint_auth_methods_supported: Vec<String>,
    code_challenge_methods_supported: Option<Vec<String>>,
    authorization_response_iss_parameter_supported: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Discovery {
    authorization_server_url: String,
    #[serde(rename = "authorizationServerMetadata")]
    metadata: AuthServerMetadata,
    #[serde(default)]
    resource_metadata: Option<ProtectedResourceMetadata>,
}

#[derive(Debug, Clone)]
struct OAuthErrorInfo {
    code: Option<String>,
    message: String,
}

impl OAuthErrorInfo {
    fn new(code: Option<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn store_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn refresh_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn auth_file(data_dir: &Path) -> PathBuf {
    data_dir.join("mcp-auth.json")
}

fn normalized_url(value: &str) -> String {
    Url::parse(value)
        .map(|url| url.to_string())
        .unwrap_or_else(|_| value.to_owned())
}

fn store_key(name: &str, server_url: &str) -> (String, String) {
    let legacy = normalized_url(server_url);
    (format!("{}|{legacy}", mcp_namespace(name)), legacy)
}

fn read_states(path: &Path) -> Result<BTreeMap<String, StoredState>> {
    crate::storage::read_json_or_default(path)
}

fn write_states(path: &Path, states: &BTreeMap<String, StoredState>) -> Result<()> {
    let parent = path.parent().context("auth path must have a parent")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;
    let mut buffer = serde_json::to_vec_pretty(states)?;
    buffer.push(b'\n');
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create temporary file in {}", parent.display()))?;
    temporary
        .write_all(&buffer)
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

fn load_state(data_dir: &Path, name: &str, server_url: &str) -> StoredState {
    let _guard = store_lock();
    let states = read_states(&auth_file(data_dir)).unwrap_or_default();
    let (key, legacy) = store_key(name, server_url);
    states
        .get(&key)
        .or_else(|| states.get(&legacy))
        .cloned()
        .unwrap_or_default()
}

fn modify_state(
    data_dir: &Path,
    name: &str,
    server_url: &str,
    expected: &StoredState,
    edit: impl FnOnce(&mut StoredState),
) -> Result<()> {
    let _guard = store_lock();
    let path = auth_file(data_dir);
    let mut states = read_states(&path)?;
    let (key, legacy) = store_key(name, server_url);
    let mut state = states
        .remove(&key)
        .or_else(|| states.remove(&legacy))
        .unwrap_or_default();
    // Never resurrect a logged-out account or overwrite a newer sign-in
    // when an earlier network request finally completes.
    anyhow::ensure!(
        &state == expected,
        "OAuth credentials changed during the request"
    );
    state.server_url = Some(normalized_url(server_url));
    edit(&mut state);
    states.insert(key, state);
    write_states(&path, &states)
}

pub fn remove_credentials(data_dir: &Path, name: &str, server_url: &str) -> Result<bool> {
    let _guard = store_lock();
    let path = auth_file(data_dir);
    let mut states = read_states(&path)?;
    let (key, legacy) = store_key(name, server_url);
    let removed = states.remove(&key).is_some() | states.remove(&legacy).is_some();
    if removed {
        write_states(&path, &states)?;
    }
    Ok(removed)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn configured_client(settings: &OAuthConfig) -> Result<Option<ClientInformation>, String> {
    let Some(client_id) = settings.client_id.clone() else {
        return Ok(None);
    };
    let client_secret = match &settings.client_secret {
        Some(value) => Some(resolve_config_value(value, &BTreeMap::new())?),
        None => None,
    };
    Ok(Some(ClientInformation {
        client_id,
        client_secret,
        redirect_uris: Vec::new(),
        extra: Map::new(),
    }))
}

impl StoredState {
    fn matches_client(&self, settings: &OAuthConfig) -> bool {
        self.auth_server_metadata_url == settings.auth_server_metadata_url
            && self.configured_client_id == settings.client_id
    }
}

/// Access token for a request, refreshing it first when it is close to expiry.
pub fn access_token(
    data_dir: &Path,
    name: &str,
    server_url: &str,
    settings: Option<&OAuthConfig>,
) -> Option<String> {
    let state = load_state(data_dir, name, server_url);
    if !is_https_or_loopback(server_url)
        || !state.matches_client(settings.unwrap_or(&OAuthConfig::default()))
    {
        return None;
    }
    let tokens = state.tokens.as_ref()?;
    let token = tokens.access_token.clone();
    if token.is_empty() {
        return None;
    }
    let expiring = state
        .tokens_expire_at
        .is_some_and(|expires_at| expires_at.saturating_sub(REFRESH_SKEW_MS) <= now_ms());
    if expiring && tokens.refresh_token.is_some() {
        match refresh_tokens(data_dir, name, server_url, settings, Some(&token), None) {
            Ok(replacement) => return replacement,
            Err(_) if load_state(data_dir, name, server_url) != state => return None,
            Err(_) => {} // A transient failure need not invalidate a still-live token.
        }
    }
    state
        .tokens_expire_at
        .is_none_or(|expiry| expiry > now_ms())
        .then_some(token)
}

/// Refresh stored tokens, returning the new access token. `Ok(None)` means
/// there is nothing to refresh with or the grant must be re-authorized.
pub fn refresh_tokens(
    data_dir: &Path,
    name: &str,
    server_url: &str,
    settings: Option<&OAuthConfig>,
    stale_token: Option<&str>,
    _challenge: Option<&OAuthChallenge>,
) -> std::result::Result<Option<String>, String> {
    let _refresh_guard = refresh_lock();
    let default_settings = OAuthConfig::default();
    let settings = settings.unwrap_or(&default_settings);
    let state = load_state(data_dir, name, server_url);
    if !is_https_or_loopback(server_url) || !state.matches_client(settings) {
        return Ok(None);
    }
    if let Some(stale) = stale_token
        && let Some(current) = state
            .tokens
            .as_ref()
            .map(|tokens| tokens.access_token.as_str())
        && current != stale
    {
        return Ok(Some(current.to_owned()));
    }
    let Some(existing) = state.tokens.clone() else {
        return Ok(None);
    };
    let Some(refresh_token) = existing.refresh_token.clone() else {
        return Ok(None);
    };
    let client = match configured_client(settings)? {
        Some(client) => Some(client),
        None => state.client_information.clone(),
    };
    let Some(client) = client else {
        return Ok(None);
    };
    // A new challenge or changed config must never redirect an existing
    // refresh token to a different authorization server. Use only the
    // discovery recorded with the grant, or require a fresh sign-in.
    let Some(discovered) = state
        .discovery
        .clone()
        .and_then(|value| serde_json::from_value::<Discovery>(value).ok())
        .filter(|discovery| !discovery.metadata.token_endpoint.is_empty())
    else {
        return Ok(None);
    };
    let resource = select_resource(server_url, discovered.resource_metadata.as_ref())?;
    let tokens = match token_request(
        &discovered.authorization_server_url,
        &discovered.metadata,
        &client,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh_token),
        ],
        resource.as_deref(),
    ) {
        Ok(tokens) => tokens,
        Err(error) => match error.code.as_deref() {
            Some("invalid_grant") => {
                let _ = modify_state(data_dir, name, server_url, &state, |state| {
                    state.tokens = None;
                    state.tokens_expire_at = None;
                });
                return Ok(None);
            }
            Some("invalid_client") | Some("unauthorized_client") => {
                let _ = modify_state(data_dir, name, server_url, &state, |state| {
                    if settings.client_id.is_none() {
                        state.client_information = None;
                    }
                    state.tokens = None;
                    state.tokens_expire_at = None;
                });
                return Ok(None);
            }
            _ => return Err(error.message),
        },
    };
    let mut tokens = tokens;
    if tokens.refresh_token.is_none() {
        tokens.refresh_token = Some(refresh_token);
    }
    if tokens.scope.is_none() {
        tokens.scope = existing.scope.clone();
    }
    let access_token = tokens.access_token.clone();
    let expires_at = tokens
        .expires_in
        .map(|seconds| now_ms().saturating_add((seconds.max(0.0) * 1000.0) as u64));
    modify_state(data_dir, name, server_url, &state, |state| {
        state.tokens = Some(tokens);
        state.tokens_expire_at = expires_at;
    })
    .map_err(|error| format!("{error:#}"))?;
    Ok(Some(access_token))
}

fn http_get_status(
    url: &str,
    headers: &[(&str, &str)],
) -> std::result::Result<(u16, String), String> {
    if !is_https_or_loopback(url) {
        return Err("OAuth discovery requires HTTPS or a loopback address".into());
    }
    let mut request = super::http_agent().get(url).timeout(OAUTH_REQUEST_TIMEOUT);
    for (name, value) in headers {
        request = request.set(name, value);
    }
    match request.call() {
        Ok(response) => {
            let status = response.status();
            Ok((status, response.into_string().unwrap_or_default()))
        }
        Err(ureq::Error::Status(status, response)) => {
            Ok((status, response.into_string().unwrap_or_default()))
        }
        Err(ureq::Error::Transport(error)) => {
            Err(format!("OAuth request failed: {:?}", error.kind()))
        }
    }
}

fn discovery_miss(status: u16) -> bool {
    (400..500).contains(&status) || status == 502
}

fn valid_http_url(value: &str) -> bool {
    Url::parse(value)
        .map(|url| matches!(url.scheme(), "http" | "https"))
        .unwrap_or(false)
}

fn parse_protected_resource_metadata(
    value: &Value,
) -> std::result::Result<ProtectedResourceMetadata, String> {
    let Some(object) = value.as_object() else {
        return Err("Invalid OAuth protected resource metadata".into());
    };
    let resource = match object.get("resource") {
        Some(Value::String(resource)) if valid_http_url(resource) => Some(resource.clone()),
        Some(Value::String(_)) => {
            return Err("Invalid OAuth protected resource metadata resource".into());
        }
        Some(Value::Null) | None => None,
        Some(_) => return Err("Invalid OAuth protected resource metadata resource".into()),
    };
    let authorization_servers = optional_url_list(
        &object.get("authorization_servers"),
        "authorization_servers",
    )?;
    let scopes_supported =
        optional_string_list(&object.get("scopes_supported"), "scopes_supported")?;
    Ok(ProtectedResourceMetadata {
        resource,
        authorization_servers,
        scopes_supported,
    })
}

fn parse_auth_server_metadata(value: &Value) -> std::result::Result<AuthServerMetadata, String> {
    let Some(object) = value.as_object() else {
        return Err("Invalid OAuth authorization server metadata".into());
    };
    let required_url = |key: &str| -> std::result::Result<String, String> {
        match object.get(key) {
            Some(Value::String(url)) if is_https_or_loopback(url) => Ok(url.clone()),
            _ => Err(format!("Invalid OAuth authorization server metadata {key}")),
        }
    };
    let issuer = required_url("issuer")?;
    let authorization_endpoint = required_url("authorization_endpoint")?;
    let token_endpoint = required_url("token_endpoint")?;
    let registration_endpoint = match object.get("registration_endpoint") {
        Some(Value::String(url)) if is_https_or_loopback(url) => Some(url.clone()),
        Some(Value::String(_)) => return Err("Invalid OAuth registration endpoint".into()),
        Some(Value::Null) | None => None,
        Some(_) => return Err("Invalid OAuth registration endpoint".into()),
    };
    let response_types_supported = optional_string_list(
        &object.get("response_types_supported"),
        "response_types_supported",
    )?;
    if !object.contains_key("response_types_supported") {
        return Err(
            "Invalid OAuth authorization server metadata: missing response_types_supported".into(),
        );
    }
    Ok(AuthServerMetadata {
        issuer,
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        scopes_supported: optional_string_list(
            &object.get("scopes_supported"),
            "scopes_supported",
        )?,
        response_types_supported,
        token_endpoint_auth_methods_supported: optional_string_list(
            &object.get("token_endpoint_auth_methods_supported"),
            "token_endpoint_auth_methods_supported",
        )?,
        code_challenge_methods_supported: match object.get("code_challenge_methods_supported") {
            Some(Value::Null) | None => None,
            Some(_) => Some(optional_string_list(
                &object.get("code_challenge_methods_supported"),
                "code_challenge_methods_supported",
            )?),
        },
        authorization_response_iss_parameter_supported: object
            .get("authorization_response_iss_parameter_supported")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn optional_string_list(
    value: &Option<&Value>,
    name: &str,
) -> std::result::Result<Vec<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut strings = Vec::with_capacity(items.len());
            for item in items {
                let Some(item) = item.as_str() else {
                    return Err(format!("Invalid OAuth {name}"));
                };
                strings.push(item.to_owned());
            }
            Ok(strings)
        }
        Some(_) => Err(format!("Invalid OAuth {name}")),
    }
}

fn optional_url_list(
    value: &Option<&Value>,
    name: &str,
) -> std::result::Result<Vec<String>, String> {
    let strings = optional_string_list(value, name)?;
    for value in &strings {
        if !valid_http_url(value) {
            return Err(format!("Invalid OAuth {name} URL"));
        }
    }
    Ok(strings)
}

fn path_suffix(path: &str) -> String {
    path.strip_suffix('/').unwrap_or(path).to_owned()
}

fn discover_protected_resource_metadata(
    server_url: &str,
    resource_metadata_url: Option<&str>,
) -> std::result::Result<ProtectedResourceMetadata, String> {
    let server = Url::parse(server_url).map_err(|_| "Invalid MCP server URL".to_owned())?;
    let mut candidates = Vec::new();
    if let Some(explicit) = resource_metadata_url {
        if !valid_http_url(explicit) {
            return Err("Invalid OAuth protected resource metadata URL".into());
        }
        candidates.push(explicit.to_owned());
    } else {
        let suffix = path_suffix(server.path());
        let mut url = server.clone();
        url.set_path(&format!("/.well-known/oauth-protected-resource{suffix}"));
        url.set_query(None);
        url.set_fragment(None);
        candidates.push(url.to_string());
        if server.path() != "/" {
            let mut root = server.clone();
            root.set_path("/.well-known/oauth-protected-resource");
            root.set_query(None);
            root.set_fragment(None);
            candidates.push(root.to_string());
        }
    }
    for (index, candidate) in candidates.iter().enumerate() {
        let (status, body) = http_get_status(
            candidate,
            &[
                ("Accept", "application/json"),
                ("MCP-Protocol-Version", LATEST_PROTOCOL_VERSION),
            ],
        )?;
        if !(200..300).contains(&status) {
            if resource_metadata_url.is_none()
                && index + 1 < candidates.len()
                && discovery_miss(status)
            {
                continue;
            }
            return Err(format!(
                "HTTP {status} loading OAuth protected resource metadata"
            ));
        }
        let value: Value = serde_json::from_str(&body)
            .map_err(|error| format!("Invalid OAuth protected resource metadata: {error}"))?;
        return parse_protected_resource_metadata(&value);
    }
    Err("OAuth protected resource metadata not found".into())
}

fn authorization_server_discovery_urls(
    auth_server_url: &str,
) -> std::result::Result<Vec<String>, String> {
    let issuer = Url::parse(auth_server_url)
        .map_err(|_| "Invalid OAuth authorization server URL".to_owned())?;
    let suffix = path_suffix(issuer.path());
    let mut urls = Vec::new();
    let mut oauth = issuer.clone();
    oauth.set_path(&format!("/.well-known/oauth-authorization-server{suffix}"));
    oauth.set_query(None);
    oauth.set_fragment(None);
    urls.push(oauth.to_string());
    let mut oidc = issuer.clone();
    oidc.set_path(&format!("/.well-known/openid-configuration{suffix}"));
    oidc.set_query(None);
    oidc.set_fragment(None);
    urls.push(oidc.to_string());
    if !suffix.is_empty() {
        let mut extra = issuer.clone();
        extra.set_path(&format!("{suffix}/.well-known/openid-configuration"));
        extra.set_query(None);
        extra.set_fragment(None);
        urls.push(extra.to_string());
    }
    Ok(urls)
}

fn fetch_metadata_url(url: &str) -> std::result::Result<AuthServerMetadata, String> {
    let (status, body) = http_get_status(
        url,
        &[
            ("Accept", "application/json"),
            ("MCP-Protocol-Version", LATEST_PROTOCOL_VERSION),
        ],
    )?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "HTTP {status} loading authorization server metadata"
        ));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("Invalid OAuth authorization server metadata: {error}"))?;
    parse_auth_server_metadata(&value)
}

fn discover_authorization_server_metadata(
    auth_server_url: &str,
    skip_issuer_validation: bool,
) -> std::result::Result<Option<AuthServerMetadata>, String> {
    for url in authorization_server_discovery_urls(auth_server_url)? {
        let (status, body) = http_get_status(
            &url,
            &[
                ("Accept", "application/json"),
                ("MCP-Protocol-Version", LATEST_PROTOCOL_VERSION),
            ],
        )?;
        if !(200..300).contains(&status) {
            if discovery_miss(status) {
                continue;
            }
            return Err(format!(
                "HTTP {status} loading authorization server metadata"
            ));
        }
        let value: Value = serde_json::from_str(&body)
            .map_err(|error| format!("Invalid OAuth authorization server metadata: {error}"))?;
        let metadata = parse_auth_server_metadata(&value)?;
        if !skip_issuer_validation
            && metadata.issuer.trim_end_matches('/') != auth_server_url.trim_end_matches('/')
        {
            return Err(format!(
                "OAuth issuer mismatch: expected {}, received {}",
                auth_server_url, metadata.issuer
            ));
        }
        return Ok(Some(metadata));
    }
    Ok(None)
}

fn discover_server(
    server_url: &str,
    settings: &OAuthConfig,
    resource_metadata_url: Option<&str>,
) -> std::result::Result<Discovery, String> {
    let resource_metadata =
        discover_protected_resource_metadata(server_url, resource_metadata_url).ok();
    if let Some(metadata_url) = &settings.auth_server_metadata_url {
        let metadata = fetch_metadata_url(metadata_url)?;
        let authorization_server_url = metadata.issuer.clone();
        return Ok(Discovery {
            authorization_server_url,
            metadata,
            resource_metadata,
        });
    }
    let authorization_server_url = resource_metadata
        .as_ref()
        .and_then(|metadata| metadata.authorization_servers.first().cloned())
        .unwrap_or_else(|| {
            Url::parse(server_url)
                .map(|mut url| {
                    url.set_path("/");
                    url.set_query(None);
                    url.set_fragment(None);
                    url.to_string()
                })
                .unwrap_or_else(|_| server_url.to_owned())
        });
    let metadata = discover_authorization_server_metadata(&authorization_server_url, false)?
        .ok_or_else(|| {
            format!("Could not discover OAuth authorization server metadata for {authorization_server_url}")
        })?;
    Ok(Discovery {
        authorization_server_url,
        metadata,
        resource_metadata,
    })
}

fn select_resource(
    server_url: &str,
    metadata: Option<&ProtectedResourceMetadata>,
) -> std::result::Result<Option<String>, String> {
    let Some(metadata) = metadata else {
        return Ok(None);
    };
    let Some(resource) = metadata.resource.as_deref() else {
        return Ok(None);
    };
    let requested = Url::parse(server_url).map_err(|_| "Invalid MCP server URL".to_owned())?;
    let configured =
        Url::parse(resource).map_err(|_| "Invalid protected resource URL".to_owned())?;
    if requested.origin() != configured.origin() {
        return Err("Protected resource does not match MCP server".into());
    }
    let requested_path = if requested.path().ends_with('/') {
        requested.path().to_owned()
    } else {
        format!("{}/", requested.path())
    };
    let configured_path = if configured.path().ends_with('/') {
        configured.path().to_owned()
    } else {
        format!("{}/", configured.path())
    };
    if !requested_path.starts_with(&configured_path) {
        return Err("Protected resource does not match MCP server".into());
    }
    Ok(Some(resource.to_owned()))
}

fn token_request(
    authorization_server_url: &str,
    metadata: &AuthServerMetadata,
    client: &ClientInformation,
    params: &[(&str, &str)],
    resource: Option<&str>,
) -> std::result::Result<Tokens, OAuthErrorInfo> {
    let token_url = if metadata.token_endpoint.is_empty() {
        let mut url = Url::parse(authorization_server_url).map_err(|_| {
            OAuthErrorInfo::new(Some("server_error".into()), "invalid token endpoint")
        })?;
        url.set_path("/token");
        url.to_string()
    } else {
        metadata.token_endpoint.clone()
    };
    if !is_https_or_loopback(&token_url) {
        return Err(OAuthErrorInfo::new(
            Some("server_error".into()),
            "Refusing to send OAuth credentials to an insecure endpoint",
        ));
    }
    let supported = &metadata.token_endpoint_auth_methods_supported;
    let method = if !supported.is_empty() {
        if client.client_secret.is_some()
            && supported
                .iter()
                .any(|method| method == "client_secret_basic")
        {
            "client_secret_basic"
        } else if client.client_secret.is_some()
            && supported
                .iter()
                .any(|method| method == "client_secret_post")
        {
            "client_secret_post"
        } else if supported.iter().any(|method| method == "none") {
            "none"
        } else if client.client_secret.is_some() {
            "client_secret_post"
        } else {
            "none"
        }
    } else if client.client_secret.is_some() {
        "client_secret_basic"
    } else {
        "none"
    };
    let mut pairs = params
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<Vec<_>>();
    if let Some(resource) = resource {
        pairs.push(("resource".into(), resource.to_owned()));
    }
    let mut authorization = None;
    match method {
        "client_secret_basic" => {
            let Some(secret) = &client.client_secret else {
                return Err(OAuthErrorInfo::new(
                    Some("server_error".into()),
                    "client_secret_basic requires a client secret",
                ));
            };
            let encoded = BASE64.encode(format!("{}:{}", client.client_id, secret));
            authorization = Some(format!("Basic {encoded}"));
        }
        "client_secret_post" => {
            pairs.push(("client_id".into(), client.client_id.clone()));
            if let Some(secret) = &client.client_secret {
                pairs.push(("client_secret".into(), secret.clone()));
            }
        }
        _ => pairs.push(("client_id".into(), client.client_id.clone())),
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in &pairs {
        serializer.append_pair(key, value);
    }
    let form = serializer.finish();
    let mut request = super::http_agent()
        .post(&token_url)
        .timeout(OAUTH_REQUEST_TIMEOUT)
        .set("Accept", "application/json")
        .set("Content-Type", "application/x-www-form-urlencoded");
    if let Some(authorization) = authorization {
        request = request.set("Authorization", &authorization);
    }
    let response = match request.send_string(&form) {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(ureq::Error::Transport(error)) => {
            return Err(OAuthErrorInfo::new(
                None,
                format!("OAuth token request failed: {:?}", error.kind()),
            ));
        }
    };
    let status = response.status();
    let body = response.into_string().unwrap_or_default();
    let value: Option<Value> = serde_json::from_str(&body).ok();
    if let Some(Value::Object(object)) = &value
        && let Some(error) = object.get("error").and_then(Value::as_str)
    {
        let message = object
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or(error);
        return Err(OAuthErrorInfo::new(
            Some(error.to_owned()),
            message.to_owned(),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(OAuthErrorInfo::new(
            None,
            format!("OAuth token request failed with status {status}"),
        ));
    }
    let value = value.ok_or_else(|| OAuthErrorInfo::new(None, "Invalid OAuth token response"))?;
    Tokens::from_value(&value).map_err(|message| OAuthErrorInfo::new(None, message))
}

fn register_client(
    discovery: &Discovery,
    settings: &OAuthConfig,
    redirect_uri: &str,
    scope: Option<&str>,
) -> std::result::Result<ClientInformation, String> {
    let Some(endpoint) = discovery.metadata.registration_endpoint.clone() else {
        return Err("Authorization server does not support dynamic client registration".into());
    };
    if !is_https_or_loopback(&endpoint) {
        return Err("Refusing to register OAuth client at an insecure endpoint".into());
    }
    let client_name = settings.client_name.clone().unwrap_or_else(|| "qw".into());
    let token_endpoint_auth_method = if settings.client_secret.is_some() {
        "client_secret_post"
    } else {
        "none"
    };
    let mut body = json!({
        "client_name": client_name,
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": token_endpoint_auth_method,
        "application_type": "native",
    });
    if let Some(scope) = scope.filter(|scope| !scope.is_empty()) {
        body["scope"] = Value::String(scope.to_owned());
    }
    let request = super::http_agent()
        .post(&endpoint)
        .timeout(OAUTH_REQUEST_TIMEOUT)
        .set("Accept", "application/json")
        .set("Content-Type", "application/json");
    let response = match request.send_string(&body.to_string()) {
        Ok(response) if (200..300).contains(&response.status()) => Ok(response),
        Ok(response) | Err(ureq::Error::Status(_, response)) => {
            return Err(format!(
                "OAuth dynamic client registration failed with status {}",
                response.status()
            ));
        }
        Err(ureq::Error::Transport(error)) => Err(format!(
            "OAuth dynamic client registration failed: {:?}",
            error.kind()
        )),
    };
    let response = response?;
    let text = response.into_string().unwrap_or_default();
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("Invalid OAuth client registration response: {error}"))?;
    ClientInformation::from_value(&value)
}

fn pkce() -> std::result::Result<(String, String), String> {
    let mut bytes = [0_u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("failed to generate PKCE: {error}"))?;
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);
    Ok((verifier, challenge))
}

fn state_token() -> std::result::Result<String, String> {
    let mut bytes = [0_u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("failed to generate state: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn parse_www_authenticate(header: &str) -> OAuthChallenge {
    let trimmed = header.trim_start();
    let (scheme, rest) = match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim_start()),
        None => (trimmed, ""),
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "bearer" && scheme != "dpop" {
        return OAuthChallenge::default();
    }
    let mut params = BTreeMap::<String, String>::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut segments = Vec::new();
    for character in rest.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        if in_quotes && character == '\\' {
            current.push(character);
            escaped = true;
            continue;
        }
        if character == '"' {
            in_quotes = !in_quotes;
            current.push(character);
            continue;
        }
        if character == ',' && !in_quotes {
            segments.push(std::mem::take(&mut current));
            continue;
        }
        current.push(character);
    }
    segments.push(current);
    for segment in segments {
        let Some((key, value)) = segment.trim().split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        let value = if let Some(stripped) = value.strip_prefix('"') {
            let mut parsed = String::new();
            let mut chars = stripped.chars();
            while let Some(character) = chars.next() {
                if character == '\\' {
                    if let Some(next) = chars.next() {
                        parsed.push(next);
                    }
                } else if character == '"' {
                    break;
                } else {
                    parsed.push(character);
                }
            }
            parsed
        } else {
            value.to_owned()
        };
        if !value.is_empty() {
            params.insert(key, value);
        }
    }
    let resource_metadata_url = params
        .remove("resource_metadata")
        .filter(|value| valid_http_url(value));
    OAuthChallenge {
        resource_metadata_url,
        scope: params.remove("scope"),
        error: params.remove("error"),
        error_description: params.remove("error_description"),
    }
}

fn encoding_chunk_width(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_owned()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut count = 0;
    for character in text.chars() {
        current.push(character);
        count += 1;
        if count >= width {
            lines.push(std::mem::take(&mut current));
            count = 0;
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

struct Loopback {
    listener: TcpListener,
    redirect_url: String,
    path: String,
}

fn bind_loopback(
    settings: &OAuthConfig,
    stored_redirect: Option<&str>,
) -> std::result::Result<Loopback, String> {
    let configured = settings
        .callback_url
        .as_deref()
        .unwrap_or(DEFAULT_REDIRECT_URL);
    let url = Url::parse(configured).map_err(|_| "Invalid oauth.callbackUrl".to_owned())?;
    if url.scheme() != "http" {
        return Err("oauth.callbackUrl must use http".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "oauth.callbackUrl has no host".to_owned())?
        .to_owned();
    if !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "::1") {
        return Err("oauth.callbackUrl must use localhost, 127.0.0.1, or [::1]".into());
    }
    let bind_host = if host == "localhost" {
        "127.0.0.1".to_owned()
    } else {
        host.trim_matches(['[', ']']).to_owned()
    };
    let path = url.path().to_owned();
    let explicit_port = url.port();
    let stored_port = stored_redirect
        .and_then(|redirect| Url::parse(redirect).ok())
        .and_then(|url| url.port());
    let preferred_port = explicit_port.or(settings.callback_port).or(stored_port);
    let configured_port = explicit_port.is_some() || settings.callback_port.is_some();
    let bind = |port: u16| -> std::result::Result<TcpListener, String> {
        let address = if bind_host.contains(':') {
            format!("[{bind_host}]:{port}")
        } else {
            format!("{bind_host}:{port}")
        };
        TcpListener::bind(address)
            .map_err(|error| format!("failed to bind OAuth callback listener: {error}"))
    };
    let listener = match preferred_port {
        Some(port) => match bind(port) {
            Ok(listener) => listener,
            Err(error) if configured_port => return Err(error),
            Err(_) => bind(0)?,
        },
        None => bind(0)?,
    };
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("failed to configure OAuth callback listener: {error}"))?;
    let actual_port = listener
        .local_addr()
        .map_err(|error| format!("failed to read OAuth callback port: {error}"))?
        .port();
    let redirect_url = if explicit_port.is_some() {
        configured.to_owned()
    } else {
        let mut redirect =
            Url::parse(configured).map_err(|_| "Invalid oauth.callbackUrl".to_owned())?;
        redirect
            .set_port(Some(actual_port))
            .map_err(|_| "Invalid oauth.callbackUrl port".to_owned())?;
        redirect.set_query(None);
        redirect.set_fragment(None);
        redirect.to_string()
    };
    Ok(Loopback {
        listener,
        redirect_url,
        path,
    })
}

struct AuthResponse {
    code: String,
    state: String,
    iss: Option<String>,
}

enum CallbackOutcome {
    Continue,
    Success(AuthResponse),
    Failure(String),
}

fn handle_callback_connection(
    mut stream: TcpStream,
    path: &str,
    expected_state: &str,
) -> CallbackOutcome {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buffer = [0_u8; 4096];
    let mut request = Vec::new();
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") || request.len() > 8192 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&request);
    let first_line = text.lines().next().unwrap_or_default();
    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
    let Ok(url) = Url::parse(&format!("http://127.0.0.1{target}")) else {
        respond(&mut stream, 400, "Bad request");
        return CallbackOutcome::Continue;
    };
    if url.path() != path {
        respond(&mut stream, 404, "Not found");
        return CallbackOutcome::Continue;
    }
    let mut query = BTreeMap::new();
    for (key, value) in url.query_pairs() {
        query.insert(key.into_owned(), value.into_owned());
    }
    let state = query.get("state").cloned().unwrap_or_default();
    if state.is_empty() || state != expected_state {
        respond(&mut stream, 400, "Invalid or expired OAuth state");
        return CallbackOutcome::Continue;
    }
    if let Some(error) = query.get("error") {
        let description = query
            .get("error_description")
            .cloned()
            .unwrap_or_else(|| error.clone());
        respond(
            &mut stream,
            200,
            &format!("Authorization failed. You may close this window.\n\n{description}"),
        );
        return CallbackOutcome::Failure(description);
    }
    let Some(code) = query.get("code").filter(|code| !code.is_empty()) else {
        respond(&mut stream, 400, "Missing authorization code");
        return CallbackOutcome::Continue;
    };
    respond(
        &mut stream,
        200,
        "Authorization complete. You may close this window.",
    );
    CallbackOutcome::Success(AuthResponse {
        code: code.clone(),
        state,
        iss: query.get("iss").cloned(),
    })
}

fn respond(stream: &mut TcpStream, status: u16, message: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>qw MCP sign-in</title></head><body><p>{}</p></body></html>",
        html_escape(message)
    );
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn response_from_redirect_url(
    input: &str,
    expected_redirect_url: &str,
    expected_state: &str,
) -> std::result::Result<AuthResponse, String> {
    let url = Url::parse(input.trim())
        .map_err(|_| "Expected the full redirect URL from the browser address bar".to_owned())?;
    let redirect =
        Url::parse(expected_redirect_url).map_err(|_| "Invalid sign-in redirect URL".to_owned())?;
    if url.origin() != redirect.origin() || url.path() != redirect.path() {
        return Err("The redirect URL does not match this sign-in's redirect URI".into());
    }
    let mut query = BTreeMap::new();
    for (key, value) in url.query_pairs() {
        query.insert(key.into_owned(), value.into_owned());
    }
    if let Some(error) = query.get("error") {
        let description = query
            .get("error_description")
            .cloned()
            .unwrap_or_else(|| error.clone());
        return Err(description);
    }
    let state = query.get("state").cloned().unwrap_or_default();
    if state != expected_state {
        return Err("The redirect URL belongs to a different sign-in".into());
    }
    let code = query
        .get("code")
        .filter(|code| !code.is_empty())
        .ok_or_else(|| "The redirect URL does not contain an authorization code".to_owned())?;
    Ok(AuthResponse {
        code: code.clone(),
        state,
        iss: query.get("iss").cloned(),
    })
}

fn merge_scopes(scopes: &[Option<&str>]) -> Option<String> {
    let mut seen = Vec::<String>::new();
    for scope in scopes.iter().flatten() {
        for item in scope.split_whitespace() {
            if !seen.iter().any(|existing| existing == item) {
                seen.push(item.to_owned());
            }
        }
    }
    (!seen.is_empty()).then(|| seen.join(" "))
}

fn open_browser(url: &str) {
    crate::open::url(url);
}

/// Run a complete OAuth sign-in. Progress is reported through `events`; a
/// pasted redirect URL or cancellation arrives through `control`.
pub fn run_sign_in(
    data_dir: &Path,
    server: &ServerConfig,
    challenge: Option<OAuthChallenge>,
    options: SignInOptions,
    control: Arc<Mutex<SignInControl>>,
    events: Sender<SignInEvent>,
) {
    let result = run_sign_in_inner(data_dir, server, challenge, options, control, &events);
    let _ = events.send(SignInEvent::Finished(result));
}

fn run_sign_in_inner(
    data_dir: &Path,
    server: &ServerConfig,
    challenge: Option<OAuthChallenge>,
    options: SignInOptions,
    control: Arc<Mutex<SignInControl>>,
    events: &Sender<SignInEvent>,
) -> std::result::Result<String, String> {
    let TransportConfig::Http { .. } = &server.transport else {
        return Err(format!("MCP server \"{}\" does not use OAuth", server.name));
    };
    let Some(settings) = server.transport.oauth_settings() else {
        return Err(format!("MCP server \"{}\" does not use OAuth", server.name));
    };
    let server_url = match &server.transport {
        TransportConfig::Http { url, .. } => url.clone(),
        _ => unreachable!(),
    };
    let step_up = challenge
        .as_ref()
        .and_then(|challenge| challenge.error.as_deref())
        == Some("insufficient_scope");
    if !step_up
        && let Ok(Some(_)) = refresh_tokens(
            data_dir,
            &server.name,
            &server_url,
            Some(&settings),
            None,
            challenge.as_ref(),
        )
    {
        return Ok(format!("Signed in to {}", server.name));
    }
    if !is_https_or_loopback(&server_url) {
        return Err("MCP OAuth requires HTTPS or a loopback address".into());
    }
    let stored = load_state(data_dir, &server.name, &server_url);
    let discovered = discover_server(
        &server_url,
        &settings,
        challenge
            .as_ref()
            .and_then(|challenge| challenge.resource_metadata_url.as_deref()),
    )?;
    let metadata = &discovered.metadata;
    if !metadata
        .response_types_supported
        .iter()
        .any(|value| value == "code")
    {
        return Err("Authorization server does not support authorization codes".into());
    }
    if let Some(methods) = &metadata.code_challenge_methods_supported
        && !methods.iter().any(|method| method == "S256")
    {
        return Err("Authorization server does not support PKCE S256".into());
    }
    let resource = select_resource(&server_url, discovered.resource_metadata.as_ref())?;

    let discovery = serde_json::to_value(&discovered).map_err(|error| error.to_string())?;
    // Client registrations are scoped to their issuer. Never reuse one with
    // different discovery metadata, even when the resource URL is unchanged.
    let stored_client = stored.client_information.as_ref().filter(|_| {
        stored.matches_client(&settings) && stored.discovery.as_ref() == Some(&discovery)
    });
    let stored_redirect = stored_client.and_then(|client| client.redirect_uris.first());
    let loopback = bind_loopback(&settings, stored_redirect.map(String::as_str))?;
    let redirect_url = loopback.redirect_url.clone();
    let stored_tokens_scope = stored
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.scope.clone());
    let browser_scope = if step_up {
        merge_scopes(&[
            settings.scope.as_deref(),
            stored_tokens_scope.as_deref(),
            challenge
                .as_ref()
                .and_then(|challenge| challenge.scope.as_deref()),
        ])
    } else {
        merge_scopes(&[
            settings.scope.as_deref(),
            challenge
                .as_ref()
                .and_then(|challenge| challenge.scope.as_deref()),
        ])
    };
    let scope = browser_scope.or_else(|| {
        let supported = &discovered.metadata.scopes_supported;
        if supported.is_empty() {
            discovered
                .resource_metadata
                .as_ref()
                .map(|metadata| metadata.scopes_supported.join(" "))
                .filter(|scope| !scope.is_empty())
        } else {
            Some(supported.join(" "))
        }
    });

    let client = match configured_client(&settings)? {
        Some(client) => client,
        None => match stored_client {
            Some(client)
                if client.redirect_uris.is_empty()
                    || client.redirect_uris.contains(&redirect_url) =>
            {
                client.clone()
            }
            _ => register_client(&discovered, &settings, &redirect_url, scope.as_deref())?,
        },
    };
    let (verifier, challenge_value) = pkce()?;
    let state_value = state_token()?;
    modify_state(data_dir, &server.name, &server_url, &stored, |state| {
        state.code_verifier = None;
        state.oauth_state = Some(state_value.clone());
    })
    .map_err(|error| format!("{error:#}"))?;

    let mut authorization_url = Url::parse(&metadata.authorization_endpoint)
        .map_err(|_| "Invalid OAuth authorization endpoint".to_owned())?;
    {
        let mut query = authorization_url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", &client.client_id);
        query.append_pair("code_challenge", &challenge_value);
        query.append_pair("code_challenge_method", "S256");
        query.append_pair("redirect_uri", &redirect_url);
        query.append_pair("state", &state_value);
        if let Some(scope) = scope.as_deref().filter(|scope| !scope.is_empty()) {
            query.append_pair("scope", scope);
            if scope
                .split_whitespace()
                .any(|item| item == "offline_access")
            {
                query.append_pair("prompt", "consent");
            }
        }
        if let Some(resource) = resource.as_deref() {
            query.append_pair("resource", resource);
        }
    }
    let authorization_url = authorization_url.to_string();
    let _ = events.send(SignInEvent::AuthorizationUrl(authorization_url.clone()));
    if options.open_browser {
        open_browser(&authorization_url);
    }

    let response = wait_for_authorization(&loopback, &state_value, &control, &redirect_url)?;
    if response.state != state_value {
        return Err("The authorization response belongs to a different sign-in".into());
    }
    let current = load_state(data_dir, &server.name, &server_url);
    if current.oauth_state.as_deref() != Some(state_value.as_str()) {
        return Err("Another sign-in to this MCP server started since; sign in again".into());
    }
    if (response.iss.is_some() || metadata.authorization_response_iss_parameter_supported)
        && response.iss.as_deref() != Some(metadata.issuer.as_str())
    {
        return Err(format!(
            "OAuth issuer mismatch: expected {}, received {}",
            metadata.issuer,
            response.iss.as_deref().unwrap_or("none")
        ));
    }
    let mut tokens = token_request(
        &discovered.authorization_server_url,
        metadata,
        &client,
        &[
            ("grant_type", "authorization_code"),
            ("code", &response.code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect_url),
        ],
        resource.as_deref(),
    )
    .map_err(|error| error.message)?;
    if tokens.scope.is_none() {
        tokens.scope = scope.clone();
    }
    // A new authorization grant may belong to a different account. Only a
    // refresh response can inherit a previous refresh token.
    let expires_at = tokens
        .expires_in
        .map(|seconds| now_ms().saturating_add((seconds.max(0.0) * 1000.0) as u64));
    if control
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .cancelled
    {
        return Err("Sign-in cancelled".into());
    }
    modify_state(data_dir, &server.name, &server_url, &current, |state| {
        state.discovery = Some(discovery);
        state.auth_server_metadata_url = settings.auth_server_metadata_url;
        state.configured_client_id = settings.client_id;
        state.client_information = state.configured_client_id.is_none().then_some(client);
        state.tokens = Some(tokens);
        state.tokens_expire_at = expires_at;
        state.code_verifier = None;
        state.oauth_state = None;
    })
    .map_err(|error| format!("{error:#}"))?;
    Ok(format!("Signed in to {}", server.name))
}

fn wait_for_authorization(
    loopback: &Loopback,
    expected_state: &str,
    control: &Arc<Mutex<SignInControl>>,
    redirect_url: &str,
) -> std::result::Result<AuthResponse, String> {
    let deadline = Instant::now() + CALLBACK_TIMEOUT;
    loop {
        {
            let control = control.lock().unwrap_or_else(|error| error.into_inner());
            if control.cancelled {
                return Err("Sign-in cancelled".into());
            }
        }
        let pasted = {
            let mut control = control.lock().unwrap_or_else(|error| error.into_inner());
            control.pasted_redirect.take()
        };
        if let Some(input) = pasted {
            return response_from_redirect_url(&input, redirect_url, expected_state);
        }
        match loopback.listener.accept() {
            Ok((stream, _)) => {
                match handle_callback_connection(stream, &loopback.path, expected_state) {
                    CallbackOutcome::Continue => {}
                    CallbackOutcome::Success(response) => return Ok(response),
                    CallbackOutcome::Failure(error) => return Err(error),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {}
        }
        if Instant::now() >= deadline {
            return Err("OAuth callback timed out".into());
        }
        std::thread::sleep(MAX_POLL_SLEEP);
    }
}

/// Split text into chunks for the sign-in screen.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    encoding_chunk_width(text, width)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_refresh_cannot_restore_logged_out_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let url = "https://example.com/mcp";
        modify_state(data, "test", url, &StoredState::default(), |state| {
            state.tokens = Some(Tokens {
                access_token: "old".into(),
                ..Tokens::default()
            });
        })
        .unwrap();
        let old = load_state(data, "test", url);
        assert!(remove_credentials(data, "test", url).unwrap());
        assert!(
            modify_state(data, "test", url, &old, |state| {
                state.tokens = old.tokens.clone();
            })
            .is_err()
        );
        assert_eq!(access_token(data, "test", url, None), None);
    }

    #[test]
    fn tokens_are_not_reused_after_expiry_or_a_change_of_client_or_metadata_source() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let url = "https://example.com/mcp";
        modify_state(data, "test", url, &StoredState::default(), |state| {
            state.tokens = Some(Tokens {
                access_token: "access".into(),
                ..Tokens::default()
            });
        })
        .unwrap();
        assert_eq!(
            access_token(data, "test", url, None).as_deref(),
            Some("access")
        );
        for settings in [
            OAuthConfig {
                client_id: Some("other".into()),
                ..OAuthConfig::default()
            },
            OAuthConfig {
                auth_server_metadata_url: Some("https://other.example.com/metadata".into()),
                ..OAuthConfig::default()
            },
        ] {
            assert_eq!(access_token(data, "test", url, Some(&settings)), None);
        }
        let old = load_state(data, "test", url);
        modify_state(data, "test", url, &old, |state| {
            state.tokens_expire_at = Some(0)
        })
        .unwrap();
        assert_eq!(access_token(data, "test", url, None), None);
    }

    #[test]
    fn insecure_oauth_endpoints_are_rejected_except_on_loopback() {
        let mut metadata = json!({
            "issuer": "https://example.com",
            "authorization_endpoint": "http://example.com/auth",
            "token_endpoint": "https://example.com/token",
            "response_types_supported": ["code"]
        });
        assert!(parse_auth_server_metadata(&metadata).is_err());
        metadata["authorization_endpoint"] = json!("http://127.0.0.1:9000/auth");
        assert!(parse_auth_server_metadata(&metadata).is_ok());
        metadata["token_endpoint"] = json!("http://example.com/token");
        assert!(parse_auth_server_metadata(&metadata).is_err());
    }

    #[test]
    fn malformed_oauth_state_is_not_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = auth_file(directory.path());
        std::fs::write(&path, "{broken").unwrap();
        assert!(
            modify_state(
                directory.path(),
                "test",
                "https://example.com",
                &StoredState::default(),
                |_| {}
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "{broken");
    }

    #[test]
    fn parses_www_authenticate_challenge() {
        let challenge = parse_www_authenticate(
            r#"Bearer realm="mcp", resource_metadata="https://example.com/.well-known/oauth-protected-resource", scope="read write", error="insufficient_scope""#,
        );
        assert_eq!(
            challenge.resource_metadata_url.as_deref(),
            Some("https://example.com/.well-known/oauth-protected-resource")
        );
        assert_eq!(challenge.scope.as_deref(), Some("read write"));
        assert_eq!(challenge.error.as_deref(), Some("insufficient_scope"));
        assert!(
            parse_www_authenticate("Basic abc")
                .resource_metadata_url
                .is_none()
        );
    }

    #[test]
    fn redirect_url_validation_checks_state_and_redirect() {
        let redirect = "http://127.0.0.1:1234/callback";
        let response = response_from_redirect_url(
            "http://127.0.0.1:1234/callback?code=abc&state=s1",
            redirect,
            "s1",
        )
        .unwrap();
        assert_eq!(response.code, "abc");
        assert!(
            response_from_redirect_url(
                "http://127.0.0.1:1234/other?code=abc&state=s1",
                redirect,
                "s1"
            )
            .is_err()
        );
        assert!(
            response_from_redirect_url(
                "http://127.0.0.1:1234/callback?code=abc&state=wrong",
                redirect,
                "s1"
            )
            .is_err()
        );
        assert!(
            response_from_redirect_url(
                "http://127.0.0.1:1234/callback?error=access_denied&state=s1",
                redirect,
                "s1"
            )
            .is_err()
        );
    }

    #[test]
    fn tokens_and_metadata_parse_wire_shapes() {
        let tokens = Tokens::from_value(&json!({
            "access_token": "a",
            "token_type": "Bearer",
            "expires_in": 60,
            "refresh_token": "r",
            "scope": "read"
        }))
        .unwrap();
        assert_eq!(tokens.access_token, "a");
        assert_eq!(tokens.expires_in, Some(60.0));

        let metadata = parse_auth_server_metadata(&json!({
            "issuer": "https://example.com/",
            "authorization_endpoint": "https://example.com/authorize",
            "token_endpoint": "https://example.com/token",
            "response_types_supported": ["code"]
        }))
        .unwrap();
        assert_eq!(metadata.token_endpoint, "https://example.com/token");
    }

    #[test]
    fn pkce_and_state_are_random_url_safe_values() {
        let (verifier, challenge) = pkce().unwrap();
        assert!(verifier.len() >= 43);
        assert_ne!(verifier, challenge);
        let state = state_token().unwrap();
        assert_eq!(state.len(), 64);
        assert_ne!(state, state_token().unwrap());
    }
}
