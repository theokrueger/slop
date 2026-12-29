//! MCP server configuration and `mcp.json` persistence.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Map, Value};

use super::naming::mcp_namespace;

pub const DEFAULT_TIMEOUT_SECS: f64 = 60.0;
const PROJECT_DIR: &str = ".qw";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Exposure {
    #[default]
    Direct,
    Search,
    Hidden,
}

impl Exposure {
    pub const ALL: [Self; 3] = [Self::Direct, Self::Search, Self::Hidden];

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "direct" | "codemode" => Some(Self::Direct),
            "search" | "deferred" | "codemode-deferred" => Some(Self::Search),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Search => "search",
            Self::Hidden => "hidden",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Direct => Self::Search,
            Self::Search => Self::Hidden,
            Self::Hidden => Self::Direct,
        }
    }

    /// Whether the model can reach this tool directly or through search.
    pub fn is_reachable(self) -> bool {
        self != Self::Hidden
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProtocolMode {
    #[default]
    Auto,
    Stateless,
}

impl ProtocolMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "2026-07-28" => Some(Self::Stateless),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Stateless => "2026-07-28",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClientRegistration {
    #[default]
    Auto,
    Dcr,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OAuthConfig {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub callback_port: Option<u16>,
    pub callback_url: Option<String>,
    pub scope: Option<String>,
    pub client_name: Option<String>,
    pub client_registration: ClientRegistration,
    pub auth_server_metadata_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportConfig {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
        auth_provider: Option<String>,
        oauth: Option<OAuthConfig>,
    },
}

impl TransportConfig {
    pub fn describe(&self) -> String {
        match self {
            Self::Stdio { command, args, .. } => {
                if args.is_empty() {
                    command.clone()
                } else {
                    format!("{command} {}", args.join(" "))
                }
            }
            // Query parameters can carry API keys. Keep them out of the status UI.
            Self::Http { url, .. } => url.split('?').next().unwrap_or_default().to_owned(),
        }
    }

    pub fn is_http(&self) -> bool {
        matches!(self, Self::Http { .. })
    }

    /// HTTP servers authenticate with OAuth unless a header or provider auth
    /// supplies credentials instead.
    pub fn uses_oauth(&self) -> bool {
        match self {
            Self::Http {
                headers,
                auth_provider,
                ..
            } => {
                auth_provider.is_none()
                    && !headers
                        .keys()
                        .any(|name| name.eq_ignore_ascii_case("authorization"))
            }
            Self::Stdio { .. } => false,
        }
    }

    pub fn oauth_settings(&self) -> Option<OAuthConfig> {
        if !self.uses_oauth() {
            return None;
        }
        match self {
            Self::Http { oauth, .. } => Some(oauth.clone().unwrap_or_default()),
            Self::Stdio { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolOverride {
    /// Replacement base name for `<prefixes><tool>`.
    pub name: Option<String>,
    /// Replacement model-facing description.
    pub description: Option<String>,
    /// `Some(false)` removes the `mcp__` prefix; `None` keeps it.
    pub mcp_prefix: Option<bool>,
    /// `Some(false)` removes the `<server>__` prefix; `None` keeps it.
    pub provider_prefix: Option<bool>,
}

impl ToolOverride {
    pub fn mcp_prefix_enabled(&self) -> bool {
        self.mcp_prefix != Some(false)
    }

    pub fn provider_prefix_enabled(&self) -> bool {
        self.provider_prefix != Some(false)
    }
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub name: String,
    pub transport: TransportConfig,
    pub enabled: bool,
    pub description: Option<String>,
    pub timeout: Duration,
    pub protocol: ProtocolMode,
    pub exposure: Exposure,
    /// Per-tool exposure overrides in file order. Exact names win over
    /// patterns, and earlier patterns win over later ones.
    pub tool_exposure: Vec<(String, Exposure)>,
    /// Per-tool name and description overrides keyed by the server's raw tool name.
    pub tool_overrides: BTreeMap<String, ToolOverride>,
    /// The `mcp.json` that defines or overrides this server.
    pub source_path: PathBuf,
    /// Whether `source_path` is a project override entry that only sets
    /// `enabled`, `exposure`, per-tool exposure, and tool metadata overrides.
    pub override_only: bool,
}

impl ServerConfig {
    pub fn effective_exposure(&self, tool_name: &str) -> Exposure {
        if let Some((_, exposure)) = self.tool_exposure.iter().find(|(key, _)| key == tool_name) {
            return *exposure;
        }
        for (pattern, exposure) in &self.tool_exposure {
            if pattern.contains('*') && glob_match(pattern, tool_name) {
                return *exposure;
            }
        }
        self.exposure
    }

    pub fn uses_oauth(&self) -> bool {
        self.transport.uses_oauth()
    }

    pub fn tool_override(&self, tool_name: &str) -> Option<&ToolOverride> {
        self.tool_overrides.get(tool_name)
    }

    pub fn summary(&self, instructions: Option<&str>) -> String {
        let text = self
            .description
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .or_else(|| instructions.map(str::trim))
            .unwrap_or_default();
        text.lines().next().unwrap_or_default().trim().to_owned()
    }
}

#[derive(Debug, Default)]
pub struct LoadedConfig {
    pub servers: Vec<ServerConfig>,
    pub errors: Vec<String>,
}

pub fn user_config_path(config_dir: &Path) -> PathBuf {
    config_dir.join("mcp.json")
}

pub fn project_config_path(cwd: &Path) -> PathBuf {
    cwd.join(PROJECT_DIR).join("mcp.json")
}

pub fn load_config(config_dir: &Path, cwd: &Path) -> LoadedConfig {
    let mut loaded = LoadedConfig::default();
    read_file(&user_config_path(config_dir), false, &mut loaded);
    read_file(&project_config_path(cwd), true, &mut loaded);
    loaded
}

fn read_file(path: &Path, project: bool, loaded: &mut LoadedConfig) {
    let text = match crate::storage::read_optional(path) {
        Ok(Some(text)) => text,
        Ok(None) => return,
        Err(error) => {
            loaded.errors.push(format!("{error:#}"));
            return;
        }
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parsed: Value = match serde_json::from_str(text) {
        Ok(parsed) => parsed,
        Err(error) => {
            loaded.errors.push(format!("{}: {error}", path.display()));
            return;
        }
    };
    let Some(object) = parsed.as_object() else {
        loaded
            .errors
            .push(format!("{}: expected a JSON object", path.display()));
        return;
    };
    let Some(servers_value) = object.get("mcpServers") else {
        return;
    };
    let Some(servers) = servers_value.as_object() else {
        loaded.errors.push(format!(
            "{}: expected an \"mcpServers\" object",
            path.display()
        ));
        return;
    };

    for (name, raw) in servers {
        if project && is_override(raw) {
            match merge_override(path, name, raw, loaded) {
                Ok(()) => {}
                Err(error) => loaded.errors.push(format!("{}: {error}", path.display())),
            }
            continue;
        }
        match validate_server(name, raw, path, project) {
            Ok(server) => {
                if let Some(clash) = loaded.servers.iter().find(|other| {
                    other.name != *name && mcp_namespace(&other.name) == mcp_namespace(name)
                }) {
                    loaded.errors.push(format!(
                        "{}: server \"{name}\" conflicts with \"{}\"",
                        path.display(),
                        clash.name
                    ));
                    continue;
                }
                loaded.servers.retain(|server| server.name != *name);
                loaded.servers.push(server);
            }
            Err(error) => loaded.errors.push(format!("{}: {error}", path.display())),
        }
    }
}

fn is_override(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    !object.contains_key("command") && !object.contains_key("url") && !object.contains_key("type")
}

fn merge_override(
    path: &Path,
    name: &str,
    raw: &Value,
    loaded: &mut LoadedConfig,
) -> std::result::Result<(), String> {
    let Some(object) = raw.as_object() else {
        return Err(format!("server \"{name}\" must be an object"));
    };
    const ALLOWED: [&str; 6] = [
        "enabled",
        "exposure",
        "toolExposure",
        "toolOverrides",
        "toolNames",
        "toolDescriptions",
    ];
    if let Some(extra) = object.keys().find(|key| !ALLOWED.contains(&key.as_str())) {
        return Err(format!(
            "server \"{name}\": an override can only set enabled, exposure, toolExposure, toolOverrides, toolNames, and toolDescriptions (found \"{extra}\")"
        ));
    }
    let Some(base) = loaded.servers.iter().find(|server| server.name == name) else {
        return Err(format!(
            "server \"{name}\" needs \"command\" or \"url\", or a global server to override"
        ));
    };
    let mut merged = base.clone();
    if let Some(enabled) = object.get("enabled") {
        merged.enabled = parse_bool(enabled, name, "enabled")?;
    }
    if let Some(exposure) = object.get("exposure") {
        merged.exposure = parse_exposure(exposure, name, "exposure")?;
    }
    if let Some(tool_exposure) = object.get("toolExposure") {
        merged.tool_exposure = parse_tool_exposure(tool_exposure, name)?;
    }
    if let Some(value) = object.get("toolOverrides") {
        merged.tool_overrides = parse_tool_overrides(value, name)?;
    }
    if let Some(value) = object.get("toolNames") {
        merge_tool_names(&mut merged.tool_overrides, value, name)?;
    }
    if let Some(value) = object.get("toolDescriptions") {
        merge_tool_descriptions(&mut merged.tool_overrides, value, name)?;
    }
    merged.source_path = path.to_owned();
    merged.override_only = true;
    loaded.servers.retain(|server| server.name != name);
    loaded.servers.push(merged);
    Ok(())
}

fn validate_server(
    name: &str,
    raw: &Value,
    path: &Path,
    project: bool,
) -> std::result::Result<ServerConfig, String> {
    if !is_valid_server_name(name) {
        return Err(format!(
            "invalid server name \"{name}\" (use letters, digits, \"_\" and \"-\")"
        ));
    }
    let Some(object) = raw.as_object() else {
        return Err(format!("server \"{name}\" must be an object"));
    };

    let enabled = match object.get("enabled") {
        Some(value) => parse_bool(value, name, "enabled")?,
        None => true,
    };
    let description = match object.get("description") {
        Some(Value::String(description)) => Some(description.clone()),
        Some(_) => return Err(format!("server \"{name}\": description must be a string")),
        None => None,
    };
    let timeout = match object.get("timeout") {
        Some(value) => value
            .as_f64()
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .filter(|timeout| !timeout.is_zero() && Instant::now().checked_add(*timeout).is_some())
            .ok_or_else(|| {
                format!("server \"{name}\": timeout must be a positive number of seconds within the supported range")
            })?,
        None => Duration::from_secs_f64(DEFAULT_TIMEOUT_SECS),
    };
    let protocol = match object.get("protocol") {
        Some(Value::String(value)) => ProtocolMode::parse(value).ok_or_else(|| {
            format!("server \"{name}\": protocol must be \"auto\" or \"2026-07-28\"")
        })?,
        Some(_) => return Err(format!("server \"{name}\": protocol must be a string")),
        None => ProtocolMode::default(),
    };
    let exposure = match object.get("exposure") {
        Some(value) => parse_exposure(value, name, "exposure")?,
        None => Exposure::default(),
    };
    let tool_exposure = match object.get("toolExposure") {
        Some(value) => parse_tool_exposure(value, name)?,
        None => Vec::new(),
    };
    let mut tool_overrides = match object.get("toolOverrides") {
        Some(value) => parse_tool_overrides(value, name)?,
        None => BTreeMap::new(),
    };
    if let Some(value) = object.get("toolNames") {
        merge_tool_names(&mut tool_overrides, value, name)?;
    }
    if let Some(value) = object.get("toolDescriptions") {
        merge_tool_descriptions(&mut tool_overrides, value, name)?;
    }

    let kind = match object.get("type") {
        None => None,
        Some(Value::String(kind)) => Some(kind.as_str()),
        Some(_) => return Err(format!("server \"{name}\": type must be a string")),
    };
    if kind == Some("sse") {
        return Err(format!(
            "server \"{name}\": legacy SSE transport is not supported; use the streamable HTTP URL"
        ));
    }
    if let Some(kind) = kind
        && !matches!(kind, "stdio" | "http" | "streamable-http")
    {
        return Err(format!(
            "server \"{name}\": type must be \"stdio\", \"http\", or \"streamable-http\""
        ));
    }

    let url = object.get("url");
    let command = object.get("command");
    if url.is_some() && command.is_some() {
        return Err(format!(
            "server \"{name}\": specify only one of command or url"
        ));
    }
    let transport = if let Some(Value::String(url)) = url
        && matches!(kind, None | Some("http") | Some("streamable-http"))
    {
        if !valid_http_url(url) {
            return Err(format!(
                "server \"{name}\": url must be an http or https URL"
            ));
        }
        let headers = match object.get("headers") {
            Some(value) => parse_string_map(value, name, "headers")?,
            None => BTreeMap::new(),
        };
        let auth_provider = match object.get("auth") {
            Some(Value::Object(auth)) => {
                if project {
                    return Err(format!(
                        "server \"{name}\": auth is only allowed in the user-level mcp.json"
                    ));
                }
                match auth.get("provider").and_then(Value::as_str) {
                    Some(provider) if !provider.is_empty() => Some(provider.to_owned()),
                    _ => {
                        return Err(format!(
                            "server \"{name}\": auth.provider must be a provider name"
                        ));
                    }
                }
            }
            Some(_) => return Err(format!("server \"{name}\": auth must be an object")),
            None => None,
        };
        let oauth = match object.get("oauth") {
            Some(value) => Some(parse_oauth(value, name)?),
            None => None,
        };
        TransportConfig::Http {
            url: url.clone(),
            headers,
            auth_provider,
            oauth,
        }
    } else if let Some(Value::String(command)) = command
        && matches!(kind, None | Some("stdio"))
    {
        if command.trim().is_empty() {
            return Err(format!("server \"{name}\": command must not be empty"));
        }
        let args = match object.get("args") {
            Some(value) => {
                let Some(array) = value.as_array() else {
                    return Err(format!(
                        "server \"{name}\": args must be an array of strings"
                    ));
                };
                let mut args = Vec::with_capacity(array.len());
                for arg in array {
                    let Some(arg) = arg.as_str() else {
                        return Err(format!(
                            "server \"{name}\": args must be an array of strings"
                        ));
                    };
                    args.push(arg.to_owned());
                }
                args
            }
            None => Vec::new(),
        };
        let env = match object.get("env") {
            Some(value) => parse_string_map(value, name, "env")?,
            None => BTreeMap::new(),
        };
        let cwd = match object.get("cwd") {
            Some(Value::String(cwd)) => Some(cwd.clone()),
            Some(_) => return Err(format!("server \"{name}\": cwd must be a string")),
            None => None,
        };
        TransportConfig::Stdio {
            command: command.clone(),
            args,
            env,
            cwd,
        }
    } else {
        return Err(format!(
            "server \"{name}\" needs either \"command\" (stdio) or \"url\" (streamable HTTP)"
        ));
    };

    Ok(ServerConfig {
        name: name.to_owned(),
        transport,
        enabled,
        description,
        timeout,
        protocol,
        exposure,
        tool_exposure,
        tool_overrides,
        source_path: path.to_owned(),
        override_only: false,
    })
}

fn parse_oauth(value: &Value, name: &str) -> std::result::Result<OAuthConfig, String> {
    let Some(object) = value.as_object() else {
        return Err(format!("server \"{name}\": oauth must be an object"));
    };
    let optional_string = |field: &str| -> std::result::Result<Option<String>, String> {
        match object.get(field) {
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(format!("server \"{name}\": oauth.{field} must be a string")),
            None => Ok(None),
        }
    };
    let client_id = optional_string("clientId")?;
    let client_secret = optional_string("clientSecret")?;
    let callback_url = optional_string("callbackUrl")?;
    let scope = optional_string("scope")?;
    let client_name = optional_string("clientName")?;
    if client_name
        .as_ref()
        .is_some_and(|value| value.trim().is_empty())
    {
        return Err(format!(
            "server \"{name}\": oauth.clientName must be a non-empty string"
        ));
    }
    let auth_server_metadata_url = optional_string("authServerMetadataUrl")?;
    if let Some(url) = &auth_server_metadata_url
        && !is_https_or_loopback(url)
    {
        return Err(format!(
            "server \"{name}\": oauth.authServerMetadataUrl must be an https URL, or http on localhost, 127.0.0.1, or [::1]"
        ));
    }
    let client_registration = match object.get("clientRegistration") {
        Some(Value::String(value)) => match value.as_str() {
            "auto" => ClientRegistration::Auto,
            "dcr" => ClientRegistration::Dcr,
            "cimd" => {
                return Err(format!(
                    "server \"{name}\": oauth.clientRegistration \"cimd\" is not supported by qw; use \"auto\" or \"dcr\""
                ));
            }
            other => {
                return Err(format!(
                    "server \"{name}\": oauth.clientRegistration must be \"auto\", \"dcr\", or \"cimd\" (got \"{other}\")"
                ));
            }
        },
        Some(_) => {
            return Err(format!(
                "server \"{name}\": oauth.clientRegistration must be a string"
            ));
        }
        None => ClientRegistration::Auto,
    };
    let callback_port = match object.get("callbackPort") {
        Some(value) => {
            let Some(port) = value.as_u64().filter(|port| (1..=65535).contains(port)) else {
                return Err(format!(
                    "server \"{name}\": oauth.callbackPort must be a port number"
                ));
            };
            Some(port as u16)
        }
        None => None,
    };
    if let Some(url) = &callback_url {
        let Some((origin, path, port, query)) = parse_loopback_http_url(url) else {
            return Err(format!(
                "server \"{name}\": oauth.callbackUrl must be an http URI on localhost, 127.0.0.1, or [::1] without query or fragment"
            ));
        };
        let _ = (origin, path);
        if query {
            return Err(format!(
                "server \"{name}\": oauth.callbackUrl must not have a query or fragment"
            ));
        }
        if let (Some(url_port), Some(port)) = (port, callback_port)
            && url_port != port
        {
            return Err(format!(
                "server \"{name}\": oauth.callbackUrl and oauth.callbackPort name different ports"
            ));
        }
    }
    Ok(OAuthConfig {
        client_id,
        client_secret,
        callback_port,
        callback_url,
        scope,
        client_name,
        client_registration,
        auth_server_metadata_url,
    })
}

pub(super) fn is_https_or_loopback(value: &str) -> bool {
    if !valid_http_url(value) {
        return false;
    }
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    match url.scheme() {
        "https" => true,
        "http" => matches!(
            url.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
        ),
        _ => false,
    }
}

/// Validate a loopback HTTP redirect URI. Returns `(host, path, port, has_query_or_fragment)`.
fn parse_loopback_http_url(value: &str) -> Option<(String, String, Option<u16>, bool)> {
    let url = url::Url::parse(value).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?;
    if !matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1") {
        return None;
    }
    if url.username() != "" || url.password().is_some() {
        return None;
    }
    Some((
        host.to_owned(),
        url.path().to_owned(),
        url.port(),
        url.query().is_some() || url.fragment().is_some(),
    ))
}

fn parse_bool(value: &Value, name: &str, field: &str) -> std::result::Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| format!("server \"{name}\": {field} must be a boolean"))
}

fn parse_exposure(value: &Value, name: &str, field: &str) -> std::result::Result<Exposure, String> {
    let Some(text) = value.as_str() else {
        return Err(format!("server \"{name}\": {field} must be a string"));
    };
    Exposure::parse(text).ok_or_else(|| {
        format!("server \"{name}\": {field} must be one of \"direct\", \"search\", \"hidden\"")
    })
}

fn parse_tool_exposure(
    value: &Value,
    name: &str,
) -> std::result::Result<Vec<(String, Exposure)>, String> {
    let Some(object) = value.as_object() else {
        return Err(format!(
            "server \"{name}\": toolExposure must map tool names to exposures"
        ));
    };
    let mut overrides = Vec::with_capacity(object.len());
    for (tool, exposure) in object {
        overrides.push((
            tool.clone(),
            parse_exposure(exposure, name, &format!("toolExposure \"{tool}\""))?,
        ));
    }
    Ok(overrides)
}

fn parse_tool_overrides(
    value: &Value,
    server: &str,
) -> std::result::Result<BTreeMap<String, ToolOverride>, String> {
    let Some(object) = value.as_object() else {
        return Err(format!(
            "server \"{server}\": toolOverrides must map tool names to objects"
        ));
    };
    let mut overrides = BTreeMap::new();
    for (tool, raw) in object {
        let Some(entry) = raw.as_object() else {
            return Err(format!(
                "server \"{server}\": toolOverrides \"{tool}\" must be an object"
            ));
        };
        if let Some(extra) = entry.keys().find(|key| {
            !matches!(
                key.as_str(),
                "name"
                    | "description"
                    | "mcpPrefix"
                    | "providerPrefix"
                    | "includeMcpPrefix"
                    | "includeProviderPrefix"
            )
        }) {
            return Err(format!(
                "server \"{server}\": toolOverrides \"{tool}\" can only set name, description, mcpPrefix, and providerPrefix (found \"{extra}\")"
            ));
        }
        let mut tool_override = ToolOverride::default();
        if let Some(name) = entry.get("name") {
            let Some(name) = name.as_str() else {
                return Err(format!(
                    "server \"{server}\": toolOverrides \"{tool}\" name must be a string"
                ));
            };
            tool_override.name = nonempty_owned(name);
        }
        if let Some(description) = entry.get("description") {
            let Some(description) = description.as_str() else {
                return Err(format!(
                    "server \"{server}\": toolOverrides \"{tool}\" description must be a string"
                ));
            };
            tool_override.description = nonempty_owned(description);
        }
        tool_override.mcp_prefix =
            parse_optional_prefix(entry, "mcpPrefix", "includeMcpPrefix", server, tool)?;
        tool_override.provider_prefix = parse_optional_prefix(
            entry,
            "providerPrefix",
            "includeProviderPrefix",
            server,
            tool,
        )?;
        if tool_override.name.is_some()
            || tool_override.description.is_some()
            || tool_override.mcp_prefix.is_some()
            || tool_override.provider_prefix.is_some()
        {
            overrides.insert(tool.clone(), tool_override);
        }
    }
    Ok(overrides)
}

fn parse_optional_prefix(
    entry: &Map<String, Value>,
    field: &str,
    alias: &str,
    server: &str,
    tool: &str,
) -> std::result::Result<Option<bool>, String> {
    let value = entry.get(field).or_else(|| entry.get(alias));
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(value) = value.as_bool() else {
        return Err(format!(
            "server \"{server}\": toolOverrides \"{tool}\" {field} must be a boolean"
        ));
    };
    Ok((!value).then_some(false))
}

fn merge_tool_names(
    overrides: &mut BTreeMap<String, ToolOverride>,
    value: &Value,
    server: &str,
) -> std::result::Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err(format!(
            "server \"{server}\": toolNames must map tool names to strings"
        ));
    };
    for (tool, name) in object {
        let Some(name) = name.as_str() else {
            return Err(format!(
                "server \"{server}\": toolNames must map tool names to strings"
            ));
        };
        let entry = overrides.entry(tool.clone()).or_default();
        entry.name = nonempty_owned(name);
    }
    overrides.retain(|_, entry| {
        entry.name.is_some()
            || entry.description.is_some()
            || entry.mcp_prefix.is_some()
            || entry.provider_prefix.is_some()
    });
    Ok(())
}

fn merge_tool_descriptions(
    overrides: &mut BTreeMap<String, ToolOverride>,
    value: &Value,
    server: &str,
) -> std::result::Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err(format!(
            "server \"{server}\": toolDescriptions must map tool names to strings"
        ));
    };
    for (tool, description) in object {
        let Some(description) = description.as_str() else {
            return Err(format!(
                "server \"{server}\": toolDescriptions must map tool names to strings"
            ));
        };
        let entry = overrides.entry(tool.clone()).or_default();
        entry.description = nonempty_owned(description);
    }
    overrides.retain(|_, entry| {
        entry.name.is_some()
            || entry.description.is_some()
            || entry.mcp_prefix.is_some()
            || entry.provider_prefix.is_some()
    });
    Ok(())
}

fn nonempty_owned(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_string_map(
    value: &Value,
    name: &str,
    field: &str,
) -> std::result::Result<BTreeMap<String, String>, String> {
    let Some(object) = value.as_object() else {
        return Err(format!(
            "server \"{name}\": {field} must map names to strings"
        ));
    };
    let mut map = BTreeMap::new();
    for (key, value) in object {
        let Some(value) = value.as_str() else {
            return Err(format!(
                "server \"{name}\": {field} must map names to strings"
            ));
        };
        map.insert(key.clone(), value.to_owned());
    }
    Ok(map)
}

pub fn is_valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        })
}

fn valid_http_url(value: &str) -> bool {
    let Some((_, authority)) = value.split_once("://") else {
        return false;
    };
    !authority.starts_with('/')
        && !value.contains('\\')
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
        && url::Url::parse(value).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
        })
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let parts = pattern.split('*').collect::<Vec<_>>();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut remaining = text;
    if let Some(first) = parts.first()
        && !first.is_empty()
    {
        let Some(rest) = remaining.strip_prefix(first) else {
            return false;
        };
        remaining = rest;
    }
    for part in &parts[1..parts.len() - 1] {
        if part.is_empty() {
            continue;
        }
        let Some(index) = remaining.find(part) else {
            return false;
        };
        remaining = &remaining[index + part.len()..];
    }
    if let Some(last) = parts.last()
        && !last.is_empty()
    {
        return remaining.ends_with(last);
    }
    true
}

/// Change a server's enabled state in the `mcp.json` that defines or overrides
/// it, keeping unrelated content.
pub fn set_server_enabled(config_dir: &Path, cwd: &Path, name: &str, enabled: bool) -> Result<()> {
    let config = find_server(config_dir, cwd, name)?;
    edit_server(
        &config.source_path,
        name,
        config.override_only,
        |entry, keep_defaults| {
            if enabled && !keep_defaults {
                entry.remove("enabled");
            } else {
                entry.insert("enabled".into(), Value::Bool(enabled));
            }
            Ok(())
        },
    )
}

/// Change a server's exposure in the `mcp.json` that defines or overrides it.
pub fn set_server_exposure(
    config_dir: &Path,
    cwd: &Path,
    name: &str,
    exposure: Exposure,
) -> Result<()> {
    let config = find_server(config_dir, cwd, name)?;
    edit_server(
        &config.source_path,
        name,
        config.override_only,
        |entry, keep_defaults| {
            if exposure == Exposure::default() && !keep_defaults {
                entry.remove("exposure");
            } else {
                entry.insert("exposure".into(), Value::String(exposure.as_str().into()));
            }
            Ok(())
        },
    )
}

/// Set a per-tool exposure in the `mcp.json` that defines or overrides its server.
pub fn set_server_tool_exposure(
    config_dir: &Path,
    cwd: &Path,
    server: &str,
    tool: &str,
    exposure: Exposure,
) -> Result<()> {
    anyhow::ensure!(
        !tool.contains('*'),
        "cannot set an exact override for tool {tool:?}: '*' is reserved for patterns"
    );
    let config = find_server(config_dir, cwd, server)?;
    edit_server(
        &config.source_path,
        server,
        config.override_only,
        |entry, override_only| {
            let tool_exposure = entry
                .entry("toolExposure")
                .or_insert_with(|| {
                    // A project's map replaces the inherited map, so seed it on first edit.
                    let mut overrides = Map::new();
                    if override_only {
                        overrides.extend(config.tool_exposure.iter().map(|(key, exposure)| {
                            (key.clone(), Value::String(exposure.as_str().into()))
                        }));
                    }
                    Value::Object(overrides)
                })
                .as_object_mut()
                .with_context(|| {
                    format!("server \"{server}\": toolExposure must map tool names to exposures")
                })?;
            tool_exposure.insert(tool.into(), Value::String(exposure.as_str().into()));
            Ok(())
        },
    )
}

/// Set or clear a tool's name and description override in the `mcp.json` that
/// defines or overrides its server.
pub fn set_server_tool_override(
    config_dir: &Path,
    cwd: &Path,
    server: &str,
    tool: &str,
    name: Option<&str>,
    description: Option<&str>,
) -> Result<()> {
    set_server_tool_override_fields(config_dir, cwd, server, tool, name, description, None)
}

/// Set a tool's name, description, and optional `mcp__` / provider prefixes.
#[allow(clippy::too_many_arguments)]
pub fn set_server_tool_override_with_prefixes(
    config_dir: &Path,
    cwd: &Path,
    server: &str,
    tool: &str,
    name: Option<&str>,
    description: Option<&str>,
    mcp_prefix: bool,
    provider_prefix: bool,
) -> Result<()> {
    set_server_tool_override_fields(
        config_dir,
        cwd,
        server,
        tool,
        name,
        description,
        Some((mcp_prefix, provider_prefix)),
    )
}

#[allow(clippy::too_many_arguments)]
fn set_server_tool_override_fields(
    config_dir: &Path,
    cwd: &Path,
    server: &str,
    tool: &str,
    name: Option<&str>,
    description: Option<&str>,
    prefixes: Option<(bool, bool)>,
) -> Result<()> {
    let name = name.and_then(nonempty_owned);
    let description = description.and_then(nonempty_owned);
    let config = find_server(config_dir, cwd, server)?;
    edit_server(
        &config.source_path,
        server,
        config.override_only,
        |entry, override_only| {
            let overrides = tool_override_entry(entry, override_only, &config, server)?;
            let clearing = name.is_none() && description.is_none() && prefixes.is_none();
            if clearing {
                if let Some(Value::Object(tool_entry)) = overrides.get_mut(tool) {
                    tool_entry.remove("name");
                    tool_entry.remove("description");
                    if tool_entry.is_empty() {
                        overrides.remove(tool);
                    }
                }
            } else {
                let tool_entry = overrides
                    .entry(tool.to_owned())
                    .or_insert_with(|| Value::Object(Map::new()));
                let tool_entry = tool_entry.as_object_mut().with_context(|| {
                    format!("server \"{server}\": toolOverrides \"{tool}\" must be an object")
                })?;
                match &name {
                    Some(name) => {
                        tool_entry.insert("name".into(), Value::String(name.clone()));
                    }
                    None => {
                        tool_entry.remove("name");
                    }
                }
                match &description {
                    Some(description) => {
                        tool_entry.insert("description".into(), Value::String(description.clone()));
                    }
                    None => {
                        tool_entry.remove("description");
                    }
                }
                if let Some((mcp_prefix, provider_prefix)) = prefixes {
                    match mcp_prefix {
                        true => {
                            tool_entry.remove("mcpPrefix");
                            tool_entry.remove("includeMcpPrefix");
                        }
                        false => {
                            tool_entry.insert("mcpPrefix".into(), Value::Bool(false));
                            tool_entry.remove("includeMcpPrefix");
                        }
                    }
                    match provider_prefix {
                        true => {
                            tool_entry.remove("providerPrefix");
                            tool_entry.remove("includeProviderPrefix");
                        }
                        false => {
                            tool_entry.insert("providerPrefix".into(), Value::Bool(false));
                            tool_entry.remove("includeProviderPrefix");
                        }
                    }
                }
                if tool_entry.is_empty() {
                    overrides.remove(tool);
                }
            }
            // An empty project map suppresses inherited overrides. Removing it
            // would silently restore the global settings on the next load.
            if overrides.is_empty() && !override_only {
                entry.remove("toolOverrides");
            }
            Ok(())
        },
    )
}

/// Toggle only the `mcp__` and provider name prefixes for a tool override.
pub fn set_server_tool_prefixes(
    config_dir: &Path,
    cwd: &Path,
    server: &str,
    tool: &str,
    mcp_prefix: bool,
    provider_prefix: bool,
) -> Result<()> {
    let config = find_server(config_dir, cwd, server)?;
    let existing = config.tool_override(tool).cloned().unwrap_or_default();
    set_server_tool_override_fields(
        config_dir,
        cwd,
        server,
        tool,
        existing.name.as_deref(),
        existing.description.as_deref(),
        Some((mcp_prefix, provider_prefix)),
    )
}

pub fn set_server_tool_name(
    config_dir: &Path,
    cwd: &Path,
    server: &str,
    tool: &str,
    name: Option<&str>,
) -> Result<()> {
    let current = find_server(config_dir, cwd, server)?
        .tool_override(tool)
        .and_then(|entry| entry.description.clone());
    set_server_tool_override(config_dir, cwd, server, tool, name, current.as_deref())
}

pub fn set_server_tool_description(
    config_dir: &Path,
    cwd: &Path,
    server: &str,
    tool: &str,
    description: Option<&str>,
) -> Result<()> {
    let current = find_server(config_dir, cwd, server)?
        .tool_override(tool)
        .and_then(|entry| entry.name.clone());
    set_server_tool_override(
        config_dir,
        cwd,
        server,
        tool,
        current.as_deref(),
        description,
    )
}

fn tool_override_entry<'a>(
    entry: &'a mut Map<String, Value>,
    override_only: bool,
    config: &ServerConfig,
    server: &str,
) -> Result<&'a mut Map<String, Value>> {
    if !entry.contains_key("toolOverrides") {
        let mut overrides = Map::new();
        if override_only {
            for (tool, tool_override) in &config.tool_overrides {
                let mut value = Map::new();
                if let Some(name) = &tool_override.name {
                    value.insert("name".into(), Value::String(name.clone()));
                }
                if let Some(description) = &tool_override.description {
                    value.insert("description".into(), Value::String(description.clone()));
                }
                if tool_override.mcp_prefix == Some(false) {
                    value.insert("mcpPrefix".into(), Value::Bool(false));
                }
                if tool_override.provider_prefix == Some(false) {
                    value.insert("providerPrefix".into(), Value::Bool(false));
                }
                overrides.insert(tool.clone(), Value::Object(value));
            }
        }
        entry.insert("toolOverrides".into(), Value::Object(overrides));
    }
    let names = entry.remove("toolNames");
    let descriptions = entry.remove("toolDescriptions");
    let overrides = entry
        .get_mut("toolOverrides")
        .and_then(Value::as_object_mut)
        .with_context(|| {
            format!("server \"{server}\": toolOverrides must map tool names to objects")
        })?;
    if let Some(names) = names {
        let names = names.as_object().with_context(|| {
            format!("server \"{server}\": toolNames must map tool names to strings")
        })?;
        for (tool, name) in names {
            let name = name.as_str().with_context(|| {
                format!("server \"{server}\": toolNames must map tool names to strings")
            })?;
            set_tool_override_field(overrides, tool, "name", nonempty_owned(name), server)?;
        }
    }
    if let Some(descriptions) = descriptions {
        let descriptions = descriptions.as_object().with_context(|| {
            format!("server \"{server}\": toolDescriptions must map tool names to strings")
        })?;
        for (tool, description) in descriptions {
            let description = description.as_str().with_context(|| {
                format!("server \"{server}\": toolDescriptions must map tool names to strings")
            })?;
            set_tool_override_field(
                overrides,
                tool,
                "description",
                nonempty_owned(description),
                server,
            )?;
        }
    }
    Ok(overrides)
}

fn set_tool_override_field(
    overrides: &mut Map<String, Value>,
    tool: &str,
    field: &str,
    value: Option<String>,
    server: &str,
) -> Result<()> {
    let Some(value) = value else {
        if let Some(Value::Object(entry)) = overrides.get_mut(tool) {
            entry.remove(field);
            if entry.is_empty() {
                overrides.remove(tool);
            }
        }
        return Ok(());
    };
    let entry = overrides
        .entry(tool.to_owned())
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .with_context(|| {
            format!("server \"{server}\": toolOverrides \"{tool}\" must be an object")
        })?;
    entry.insert(field.into(), Value::String(value));
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddScope {
    User,
    Project,
}

#[derive(Debug, Clone)]
pub enum NewTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone)]
pub struct NewServer {
    pub name: String,
    pub scope: AddScope,
    pub transport: NewTransport,
    pub description: Option<String>,
}

/// Add a new server to the user or project `mcp.json`, preserving the rest
/// of the file. Refuses names that already exist or share a namespace.
pub fn add_server(config_dir: &Path, cwd: &Path, server: &NewServer) -> Result<PathBuf> {
    if !is_valid_server_name(&server.name) {
        bail!(
            "invalid server name \"{}\" (use letters, digits, \"_\" and \"-\")",
            server.name
        );
    }
    let namespace = mcp_namespace(&server.name);
    if let Some(other) = load_config(config_dir, cwd)
        .servers
        .iter()
        .find(|other| other.name == server.name || mcp_namespace(&other.name) == namespace)
    {
        if other.name == server.name {
            bail!("MCP server \"{}\" is already configured", server.name);
        }
        bail!(
            "server \"{}\" conflicts with \"{}\" (names differing only in - and _ share a namespace)",
            server.name,
            other.name
        );
    }
    let path = match server.scope {
        AddScope::User => user_config_path(config_dir),
        AddScope::Project => project_config_path(cwd),
    };
    let text = crate::storage::read_optional(&path)?.unwrap_or_default();
    let original = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut parsed = if original.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str::<Value>(original)
            .with_context(|| format!("failed to parse {}", path.display()))?
    };
    let object = parsed
        .as_object_mut()
        .with_context(|| format!("{}: expected a JSON object", path.display()))?;
    let servers = object
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .with_context(|| format!("{}: expected an \"mcpServers\" object", path.display()))?;
    if let Some(existing) = servers
        .keys()
        .find(|existing| *existing == &server.name || mcp_namespace(existing) == namespace)
    {
        if existing == &server.name {
            bail!(
                "{} already defines MCP server \"{}\"",
                path.display(),
                server.name
            );
        }
        bail!(
            "{} defines \"{}\", which conflicts with \"{}\"",
            path.display(),
            existing,
            server.name
        );
    }
    let mut entry = Map::new();
    match &server.transport {
        NewTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            if command.trim().is_empty() {
                bail!("command is required for a stdio server");
            }
            entry.insert("command".into(), Value::String(command.trim().to_owned()));
            if !args.is_empty() {
                entry.insert(
                    "args".into(),
                    Value::Array(args.iter().map(|arg| Value::String(arg.clone())).collect()),
                );
            }
            if !env.is_empty() {
                entry.insert(
                    "env".into(),
                    Value::Object(
                        env.iter()
                            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                            .collect(),
                    ),
                );
            }
            if let Some(cwd) = cwd.as_deref().map(str::trim).filter(|cwd| !cwd.is_empty()) {
                entry.insert("cwd".into(), Value::String(cwd.to_owned()));
            }
        }
        NewTransport::Http { url, headers } => {
            if !valid_http_url(url.trim()) {
                bail!("url must be an http or https URL");
            }
            entry.insert("url".into(), Value::String(url.trim().to_owned()));
            if !headers.is_empty() {
                entry.insert(
                    "headers".into(),
                    Value::Object(
                        headers
                            .iter()
                            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                            .collect(),
                    ),
                );
            }
        }
    }
    if let Some(description) = server
        .description
        .as_deref()
        .map(str::trim)
        .filter(|description| !description.is_empty())
    {
        entry.insert("description".into(), Value::String(description.to_owned()));
    }
    entry.insert(
        "exposure".into(),
        Value::String(Exposure::Direct.as_str().into()),
    );
    servers.insert(server.name.clone(), Value::Object(entry));
    let indent = detect_indent(original).unwrap_or_else(|| "  ".to_owned());
    write_json(&path, &parsed, &indent)?;
    Ok(path)
}

pub fn find_server(config_dir: &Path, cwd: &Path, name: &str) -> Result<ServerConfig> {
    load_config(config_dir, cwd)
        .servers
        .into_iter()
        .find(|server| server.name == name)
        .with_context(|| format!("{name} is not a configured MCP server"))
}

fn edit_server(
    path: &Path,
    name: &str,
    override_only: bool,
    edit: impl FnOnce(&mut Map<String, Value>, bool) -> Result<()>,
) -> Result<()> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let original = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut parsed = if original.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str::<Value>(original)
            .with_context(|| format!("failed to parse {}", path.display()))?
    };
    let object = parsed
        .as_object_mut()
        .with_context(|| format!("{}: expected a JSON object", path.display()))?;
    let servers = object
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .with_context(|| format!("{}: expected an \"mcpServers\" object", path.display()))?;
    let entry = servers
        .get_mut(name)
        .with_context(|| format!("{} does not define MCP server \"{name}\"", path.display()))?
        .as_object_mut()
        .with_context(|| format!("{}: server \"{name}\" must be an object", path.display()))?;
    edit(entry, override_only)?;
    let indent = detect_indent(original).unwrap_or_else(|| "  ".to_owned());
    write_json(path, &parsed, &indent)
}

fn detect_indent(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.len() == line.len() {
            return None;
        }
        let indent = &line[..line.len() - trimmed.len()];
        Some(indent.to_owned())
    })
}

fn write_json(path: &Path, value: &Value, indent: &str) -> Result<()> {
    let resolved;
    let path = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => {
            resolved = path.canonicalize().with_context(|| {
                format!("failed to resolve MCP config symlink {}", path.display())
            })?;
            resolved.as_path()
        }
        Ok(_) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => path,
        Err(error) => {
            return Err(error).with_context(|| format!("failed to inspect {}", path.display()));
        }
    };
    let parent = path
        .parent()
        .context("configuration path must have a parent directory")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;
    let mut buffer = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
    let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, formatter);
    value.serialize(&mut serializer)?;
    buffer.push(b'\n');
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to create temporary file in {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .context("failed to set MCP config permissions")?;
    }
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
        let directory = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        std::fs::File::open(directory)
            .and_then(|file| file.sync_all())
            .with_context(|| {
                format!(
                    "updated {} but could not sync its directory",
                    path.display()
                )
            })?;
    }
    Ok(())
}

/// A config value may reference environment variables (`${NAME}`, `$NAME`) or
/// run a shell command when it starts with `!`. `$$` and `$!` are literal.
pub fn resolve_config_value(
    value: &str,
    env: &BTreeMap<String, String>,
) -> std::result::Result<String, String> {
    if let Some(command) = value.strip_prefix('!') {
        return execute_config_command(command);
    }
    let mut resolved = String::new();
    let mut index = 0;
    let bytes = value.as_bytes();
    while index < bytes.len() {
        let Some(dollar_offset) = value[index..].find('$') else {
            resolved.push_str(&value[index..]);
            break;
        };
        let dollar = index + dollar_offset;
        resolved.push_str(&value[index..dollar]);
        let next = value.as_bytes().get(dollar + 1).copied().map(char::from);
        match next {
            Some('$') | Some('!') => {
                resolved.push(next.unwrap());
                index = dollar + 2;
            }
            Some('{') => {
                let Some(end_offset) = value[dollar + 2..].find('}') else {
                    resolved.push('$');
                    index = dollar + 1;
                    continue;
                };
                let name = &value[dollar + 2..dollar + 2 + end_offset];
                if !is_env_name(name) {
                    resolved.push_str(&value[dollar..dollar + 2 + end_offset + 1]);
                    index = dollar + 2 + end_offset + 1;
                    continue;
                }
                resolved.push_str(&lookup_env(name, env)?);
                index = dollar + 2 + end_offset + 1;
            }
            Some(character) if character.is_ascii_alphabetic() || character == '_' => {
                let rest = &value[dollar + 1..];
                let length = rest
                    .find(|character: char| {
                        !(character.is_ascii_alphanumeric() || character == '_')
                    })
                    .unwrap_or(rest.len());
                let name = &rest[..length];
                resolved.push_str(&lookup_env(name, env)?);
                index = dollar + 1 + length;
            }
            _ => {
                resolved.push('$');
                index = dollar + 1;
            }
        }
    }
    Ok(resolved)
}

fn lookup_env(name: &str, env: &BTreeMap<String, String>) -> std::result::Result<String, String> {
    if let Some(value) = env.get(name) {
        return Ok(value.clone());
    }
    std::env::var(name).map_err(|_| format!("environment variable {name} is not set"))
}

fn is_env_name(name: &str) -> bool {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn execute_config_command(command: &str) -> std::result::Result<String, String> {
    let shell = if Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else {
        "sh"
    };
    let output = std::process::Command::new(shell)
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("failed to run config command: {error}"))?;
    if !output.status.success() {
        return Err(format!("config command failed ({})", output.status));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if text.is_empty() {
        Err("config command produced no output".to_owned())
    } else {
        Ok(text)
    }
}

pub fn expand_home(value: &str) -> PathBuf {
    let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_owned());
    if value == "~" {
        return home.unwrap_or_else(|| PathBuf::from(value));
    }
    if let Some(rest) = value.strip_prefix("~/")
        && let Some(home) = home
    {
        return home.join(rest);
    }
    PathBuf::from(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn loads_user_and_project_configs_and_merges_overrides() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        write(
            &user_config_path(&data),
            r#"{
  "mcpServers": {
    "docs": { "url": "https://example.com/mcp", "description": "Docs" },
    "fs": { "command": "npx", "args": ["-y", "server"] }
  }
}"#,
        );
        write(
            &project_config_path(&cwd),
            r#"{
  "mcpServers": {
    "docs": { "enabled": false, "exposure": "direct" }
  }
}"#,
        );

        let loaded = load_config(&data, &cwd);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        let docs = loaded.servers.iter().find(|s| s.name == "docs").unwrap();
        assert!(!docs.enabled);
        assert_eq!(docs.exposure, Exposure::Direct);
        assert_eq!(docs.source_path, project_config_path(&cwd));
        assert!(docs.override_only);
        assert!(matches!(docs.transport, TransportConfig::Http { .. }));
        let fs = loaded.servers.iter().find(|s| s.name == "fs").unwrap();
        assert_eq!(fs.exposure, Exposure::Direct);
        assert_eq!(fs.source_path, user_config_path(&data));
        assert!(!fs.override_only);
    }

    #[test]
    fn rejects_invalid_entries_without_skipping_valid_ones() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        write(
            &user_config_path(&data),
            r#"{
  "mcpServers": {
    "bad name": { "command": "x" },
    "sse": { "type": "sse", "url": "https://example.com/sse" },
    "ok": { "command": "server", "args": [] }
  }
}"#,
        );
        let loaded = load_config(&data, &cwd);
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].name, "ok");
        assert_eq!(loaded.errors.len(), 2);
    }

    #[test]
    fn invalid_timeout_ranges_do_not_prevent_loading_other_servers() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        write(
            &user_config_path(&data),
            r#"{"mcpServers":{
                "overflow":{"command":"x","timeout":1e100},
                "subnano":{"command":"x","timeout":1e-20},
                "fractional":{"command":"x","timeout":0.25}
            }}"#,
        );
        let loaded = load_config(&data, &directory.path().join("project"));
        assert_eq!(loaded.errors.len(), 2);
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].timeout, Duration::from_millis(250));
    }

    #[test]
    fn rejects_names_that_share_a_namespace() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        write(
            &user_config_path(&data),
            r#"{"mcpServers":{"a-b":{"command":"x"},"a_b":{"command":"y"}}}"#,
        );
        let loaded = load_config(&data, &cwd);
        assert_eq!(loaded.servers.len(), 1);
        assert!(
            loaded
                .errors
                .iter()
                .any(|error| error.contains("conflicts"))
        );
    }

    #[test]
    fn exposure_uses_canonical_names_and_accepts_legacy_aliases() {
        assert_eq!(Exposure::default(), Exposure::Direct);
        assert_eq!(
            Exposure::ALL.map(Exposure::as_str),
            ["direct", "search", "hidden"]
        );
        assert_eq!(
            Exposure::ALL.map(Exposure::next),
            [Exposure::Search, Exposure::Hidden, Exposure::Direct]
        );
        for exposure in Exposure::ALL {
            assert_eq!(Exposure::parse(exposure.as_str()), Some(exposure));
        }
        assert_eq!(Exposure::parse("codemode"), Some(Exposure::Direct));
        assert_eq!(Exposure::parse("deferred"), Some(Exposure::Search));
        assert_eq!(Exposure::parse("codemode-deferred"), Some(Exposure::Search));
        assert_eq!(Exposure::parse("unknown"), None);
    }

    #[test]
    fn effective_exposure_prefers_exact_names_then_patterns() {
        let mut server = ServerConfig {
            name: "exa".into(),
            transport: TransportConfig::Http {
                url: "https://example.com/mcp".into(),
                headers: BTreeMap::new(),
                auth_provider: None,
                oauth: None,
            },
            enabled: true,
            description: None,
            timeout: Duration::from_secs(60),
            protocol: ProtocolMode::Auto,
            exposure: Exposure::Direct,
            tool_exposure: vec![
                ("get_*".into(), Exposure::Hidden),
                ("*_page".into(), Exposure::Search),
                ("get_code".into(), Exposure::Direct),
            ],
            tool_overrides: BTreeMap::new(),
            source_path: PathBuf::from("mcp.json"),
            override_only: false,
        };
        assert_eq!(server.effective_exposure("get_code"), Exposure::Direct);
        assert_eq!(server.effective_exposure("web_page"), Exposure::Search);
        assert_eq!(server.effective_exposure("get_page"), Exposure::Hidden);
        assert_eq!(server.effective_exposure("other"), Exposure::Direct);
        server.exposure = Exposure::Search;
        assert_eq!(server.effective_exposure("other"), Exposure::Search);
    }

    #[test]
    fn updates_enabled_and_exposure_preserving_other_content() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        let path = user_config_path(&data);
        write(
            &path,
            r#"{
    "extra": true,
    "mcpServers": {
        "docs": {
            "url": "https://example.com/mcp",
            "headers": { "X-Test": "1" }
        }
    }
}
"#,
        );
        set_server_enabled(&data, &cwd, "docs", false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["mcpServers"]["docs"]["enabled"], false);
        assert_eq!(value["mcpServers"]["docs"]["headers"]["X-Test"], "1");
        assert_eq!(value["extra"], true);

        set_server_exposure(&data, &cwd, "docs", Exposure::Search).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["mcpServers"]["docs"]["exposure"], "search");

        set_server_enabled(&data, &cwd, "docs", true).unwrap();
        set_server_exposure(&data, &cwd, "docs", Exposure::Direct).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(value["mcpServers"]["docs"].get("enabled").is_none());
        assert!(value["mcpServers"]["docs"].get("exposure").is_none());
    }

    #[test]
    fn updates_exact_tool_exposure_in_defining_file() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        let path = user_config_path(&data);
        write(
            &path,
            r#"{
  "extra": true,
  "mcpServers": {
    "docs": {
      "command": "server",
      "exposure": "codemode-deferred",
      "toolExposure": { "get_*": "hidden", "web_page": "deferred" }
    },
    "other": { "command": "other-server" }
  }
}"#,
        );
        set_server_tool_exposure(&data, &cwd, "docs", "get_Page", Exposure::Search).unwrap();
        set_server_tool_exposure(&data, &cwd, "docs", "get_Page", Exposure::Direct).unwrap();

        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let docs = &value["mcpServers"]["docs"];
        assert_eq!(docs["toolExposure"]["get_Page"], "direct");
        assert_eq!(docs["toolExposure"]["get_*"], "hidden");
        assert_eq!(docs["toolExposure"]["web_page"], "deferred");
        assert_eq!(docs["exposure"], "codemode-deferred");
        assert_eq!(value["extra"], true);
        assert_eq!(value["mcpServers"]["other"]["command"], "other-server");
        assert!(!project_config_path(&cwd).exists());

        let docs = find_server(&data, &cwd, "docs").unwrap();
        assert_eq!(docs.effective_exposure("get_Page"), Exposure::Direct);
        assert_eq!(docs.effective_exposure("get_page"), Exposure::Hidden);
        assert_eq!(docs.effective_exposure("web_page"), Exposure::Search);
        assert_eq!(docs.effective_exposure("other"), Exposure::Search);
    }

    #[test]
    fn seeds_inherited_tool_exposure_when_project_override_has_no_map() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        let user = user_config_path(&data);
        let project = project_config_path(&cwd);
        let original = r#"{"mcpServers":{"docs":{
            "command":"server","exposure":"deferred",
            "toolExposure":{"get_*":"hidden","*_page":"codemode-deferred","pinned":"codemode"}
        }}}"#;
        write(&user, original);
        write(&project, r#"{"mcpServers":{"docs":{"enabled":false}}}"#);

        set_server_tool_exposure(&data, &cwd, "docs", "get_code", Exposure::Direct).unwrap();
        set_server_exposure(&data, &cwd, "docs", Exposure::Direct).unwrap();
        assert_eq!(std::fs::read_to_string(&user).unwrap(), original);

        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&project).unwrap()).unwrap();
        let docs = &value["mcpServers"]["docs"];
        assert_eq!(docs["exposure"], "direct");
        assert!(docs.get("command").is_none());
        assert_eq!(docs["toolExposure"]["*_page"], "search");
        assert_eq!(docs["toolExposure"]["pinned"], "direct");

        let docs = find_server(&data, &cwd, "docs").unwrap();
        assert!(!docs.enabled);
        assert_eq!(docs.effective_exposure("get_code"), Exposure::Direct);
        assert_eq!(docs.effective_exposure("get_page"), Exposure::Hidden);
        assert_eq!(docs.effective_exposure("web_page"), Exposure::Search);
    }

    #[test]
    fn keeps_project_tool_exposure_map_independent_when_present() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        let project = project_config_path(&cwd);
        write(
            &user_config_path(&data),
            r#"{"mcpServers":{"docs":{"command":"server","toolExposure":{"get_*":"hidden"}}}}"#,
        );
        write(&project, r#"{"mcpServers":{"docs":{"toolExposure":{}}}}"#);

        set_server_tool_exposure(&data, &cwd, "docs", "get_code", Exposure::Hidden).unwrap();
        let docs = find_server(&data, &cwd, "docs").unwrap();
        assert_eq!(
            docs.tool_exposure,
            vec![("get_code".into(), Exposure::Hidden)]
        );
        assert_eq!(docs.effective_exposure("get_page"), Exposure::Direct);
    }

    #[test]
    fn exact_tool_edit_never_accidentally_writes_a_pattern() {
        let directory = tempdir().unwrap();
        let data = directory.path();
        let path = user_config_path(data);
        let original = r#"{"mcpServers":{"docs":{"command":"server"}}}"#;
        write(&path, original);
        assert!(set_server_tool_exposure(data, data, "docs", "get_*", Exposure::Hidden).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn tool_exposure_edit_preserves_config_symlink_and_updates_its_target() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        let path = user_config_path(&data);
        let target = directory.path().join("shared.json");
        let original = r#"{"mcpServers":{"docs":{"command":"server"}}}"#;
        write(&target, original);
        std::fs::create_dir_all(&data).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        set_server_tool_exposure(&data, &cwd, "docs", "get_code", Exposure::Search).unwrap();
        assert!(path.is_symlink());
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(
            updated["mcpServers"]["docs"]["toolExposure"]["get_code"],
            "search"
        );
        let docs = find_server(&data, &cwd, "docs").unwrap();
        assert_eq!(docs.effective_exposure("get_code"), Exposure::Search);
    }

    #[test]
    fn expands_config_value_templates_and_rejects_missing_variables() {
        let mut env = BTreeMap::new();
        env.insert("API_KEY".into(), "secret".into());
        assert_eq!(
            resolve_config_value("Bearer ${API_KEY}", &env).unwrap(),
            "Bearer secret"
        );
        assert_eq!(
            resolve_config_value("$$literal $!bang", &env).unwrap(),
            "$literal !bang"
        );
        env.insert("OTHER".into(), "value".into());
        assert_eq!(
            resolve_config_value("$OTHER-${API_KEY}", &env).unwrap(),
            "value-secret"
        );
        assert!(resolve_config_value("${MISSING}", &env).is_err());
    }

    #[test]
    fn config_value_can_run_a_command() {
        assert_eq!(
            resolve_config_value("!printf 'token'", &BTreeMap::new()).unwrap(),
            "token"
        );
    }

    #[test]
    fn config_command_errors_do_not_echo_secrets() {
        for command in ["!false private-token", "!true private-token"] {
            let error = resolve_config_value(command, &BTreeMap::new()).unwrap_err();
            assert!(!error.contains("private-token"));
        }
    }

    #[test]
    fn rejects_ambiguous_transports_and_invalid_urls_and_hides_query_secrets() {
        let directory = tempdir().unwrap();
        let data = directory.path();
        write(
            &user_config_path(data),
            r#"{"mcpServers":{
                "ambiguous":{"url":false,"command":"unexpected"},
                "bad-type":{"type":42,"command":"unexpected"},
                "missing-host":{"url":"https://"},
                "bad-port":{"url":"https://example.com:99999"},
                "userinfo":{"url":"https://user:private-token@example.com"},
                "ok":{"url":"https://example.com/mcp?key=private-token"}
            }}"#,
        );
        let loaded = load_config(data, data);
        assert_eq!(loaded.errors.len(), 5);
        assert!(!loaded.errors.join(" ").contains("private-token"));
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(
            loaded.servers[0].transport.describe(),
            "https://example.com/mcp"
        );
    }

    #[test]
    fn parses_protocol_and_oauth_settings() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        write(
            &user_config_path(&data),
            r#"{
  "mcpServers": {
    "stateless": { "url": "https://example.com/mcp", "protocol": "2026-07-28" },
    "oauth": {
      "url": "https://example.com/mcp",
      "oauth": {
        "clientId": "client",
        "clientSecret": "${SECRET}",
        "callbackPort": 8765,
        "scope": "read write",
        "clientName": "qw-test",
        "clientRegistration": "dcr",
        "authServerMetadataUrl": "https://auth.example.com/.well-known/openid-configuration"
      }
    },
    "authed": { "url": "https://example.com/mcp", "headers": { "authorization": "Bearer x" } },
    "bad-protocol": { "url": "https://example.com/mcp", "protocol": "1.0" },
    "cimd": { "url": "https://example.com/mcp", "oauth": { "clientRegistration": "cimd" } }
  }
}"#,
        );
        let loaded = load_config(&data, &cwd);
        let stateless = loaded
            .servers
            .iter()
            .find(|server| server.name == "stateless")
            .unwrap();
        assert_eq!(stateless.protocol, ProtocolMode::Stateless);
        assert!(stateless.uses_oauth());
        let oauth = loaded
            .servers
            .iter()
            .find(|server| server.name == "oauth")
            .unwrap();
        let settings = oauth.transport.oauth_settings().unwrap();
        assert_eq!(settings.client_id.as_deref(), Some("client"));
        assert_eq!(settings.callback_port, Some(8765));
        assert_eq!(settings.scope.as_deref(), Some("read write"));
        assert_eq!(settings.client_registration, ClientRegistration::Dcr);
        assert_eq!(
            settings.auth_server_metadata_url.as_deref(),
            Some("https://auth.example.com/.well-known/openid-configuration")
        );
        let authed = loaded
            .servers
            .iter()
            .find(|server| server.name == "authed")
            .unwrap();
        assert!(!authed.uses_oauth());
        assert!(
            loaded
                .errors
                .iter()
                .any(|error| error.contains("bad-protocol"))
        );
        assert!(loaded.errors.iter().any(|error| error.contains("cimd")));
    }

    #[test]
    fn validates_oauth_loopback_callback_settings() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        write(
            &user_config_path(&data),
            r#"{"mcpServers":{
                "bad-host":{"url":"https://example.com/mcp","oauth":{"callbackUrl":"http://example.com/callback"}},
                "bad-query":{"url":"https://example.com/mcp","oauth":{"callbackUrl":"http://127.0.0.1/callback?x=1"}},
                "bad-meta":{"url":"https://example.com/mcp","oauth":{"authServerMetadataUrl":"http://example.com/meta"}},
                "bad-port":{"url":"https://example.com/mcp","oauth":{"callbackUrl":"http://127.0.0.1:8000/callback","callbackPort":8001}},
                "ok":{"url":"https://example.com/mcp","oauth":{"callbackUrl":"http://localhost:8000/callback","callbackPort":8000}}
            }}"#,
        );
        let loaded = load_config(&data, &cwd);
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.errors.len(), 4);
    }

    #[test]
    fn invalid_utf8_is_reported_and_never_replaced_by_add_server() {
        let directory = tempdir().unwrap();
        let data = directory.path();
        let path = user_config_path(data);
        std::fs::write(&path, [0xff]).unwrap();
        assert_eq!(load_config(data, data).errors.len(), 1);
        let server = NewServer {
            name: "example".into(),
            scope: AddScope::User,
            transport: NewTransport::Http {
                url: "https://example.com/mcp".into(),
                headers: BTreeMap::new(),
            },
            description: None,
        };
        assert!(add_server(data, data, &server).is_err());
        assert_eq!(std::fs::read(path).unwrap(), [0xff]);
    }

    #[test]
    fn adds_servers_to_user_and_project_configs() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        write(
            &user_config_path(&data),
            r#"{
  "keep": true,
  "mcpServers": {
    "existing": { "command": "old" }
  }
}
"#,
        );
        let mut env = BTreeMap::new();
        env.insert("TOKEN".into(), "secret".into());
        let server = NewServer {
            name: "demo-x".into(),
            scope: AddScope::User,
            transport: NewTransport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "server".into()],
                env,
                cwd: Some("workspace".into()),
            },
            description: Some("Demo server".into()),
        };
        let path = add_server(&data, &cwd, &server).unwrap();
        assert_eq!(path, user_config_path(&data));
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["keep"], true);
        assert_eq!(value["mcpServers"]["existing"]["command"], "old");
        assert_eq!(value["mcpServers"]["demo-x"]["command"], "npx");
        assert_eq!(value["mcpServers"]["demo-x"]["args"][1], "server");
        assert_eq!(value["mcpServers"]["demo-x"]["env"]["TOKEN"], "secret");
        assert_eq!(value["mcpServers"]["demo-x"]["cwd"], "workspace");
        assert_eq!(value["mcpServers"]["demo-x"]["description"], "Demo server");
        assert_eq!(value["mcpServers"]["demo-x"]["exposure"], "direct");
        let loaded = load_config(&data, &cwd);
        assert_eq!(loaded.servers.len(), 2);

        assert!(add_server(&data, &cwd, &server).is_err());
        let mut conflicting = server.clone();
        conflicting.name = "demo_x".into();
        assert!(add_server(&data, &cwd, &conflicting).is_err());

        let project = NewServer {
            name: "remote".into(),
            scope: AddScope::Project,
            transport: NewTransport::Http {
                url: "https://example.com/mcp".into(),
                headers: BTreeMap::from([("Authorization".into(), "Bearer x".into())]),
            },
            description: None,
        };
        let project_path = add_server(&data, &cwd, &project).unwrap();
        assert_eq!(project_path, project_config_path(&cwd));
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&project_path).unwrap()).unwrap();
        assert_eq!(
            value["mcpServers"]["remote"]["url"],
            "https://example.com/mcp"
        );
        assert_eq!(
            value["mcpServers"]["remote"]["headers"]["Authorization"],
            "Bearer x"
        );
        assert!(value["mcpServers"]["remote"].get("description").is_none());
    }
    #[test]
    fn parses_and_updates_tool_name_and_description_overrides() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        let path = user_config_path(&data);
        write(
            &path,
            r#"{
  "keep": true,
  "mcpServers": {
    "docs": {
      "command": "server",
      "toolOverrides": {
        "get_page": {"name": "read_page", "description": "Read one page"}
      },
      "toolNames": { "search": "find_docs" },
      "toolDescriptions": { "search": "Search the docs" }
    }
  }
}"#,
        );
        let config = find_server(&data, &cwd, "docs").unwrap();
        let get_page = config.tool_override("get_page").unwrap();
        assert_eq!(get_page.name.as_deref(), Some("read_page"));
        assert_eq!(get_page.description.as_deref(), Some("Read one page"));
        let search = config.tool_override("search").unwrap();
        assert_eq!(search.name.as_deref(), Some("find_docs"));
        assert_eq!(search.description.as_deref(), Some("Search the docs"));

        set_server_tool_override(
            &data,
            &cwd,
            "docs",
            "get_page",
            Some("fetch_page"),
            Some("Fetch one page"),
        )
        .unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["keep"], true);
        let page = &value["mcpServers"]["docs"]["toolOverrides"]["get_page"];
        assert_eq!(page["name"], "fetch_page");
        assert_eq!(page["description"], "Fetch one page");
        assert!(value["mcpServers"]["docs"].get("toolNames").is_none());
        assert!(
            value["mcpServers"]["docs"]
                .get("toolDescriptions")
                .is_none()
        );
        let search = &value["mcpServers"]["docs"]["toolOverrides"]["search"];
        assert_eq!(search["name"], "find_docs");
        assert_eq!(search["description"], "Search the docs");

        set_server_tool_description(&data, &cwd, "docs", "get_page", None).unwrap();
        set_server_tool_name(&data, &cwd, "docs", "get_page", None).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            value["mcpServers"]["docs"]["toolOverrides"]
                .get("get_page")
                .is_none()
        );
    }

    #[test]
    fn clearing_last_inherited_tool_override_stays_cleared() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        write(
            &user_config_path(&data),
            r#"{"mcpServers":{"docs":{"command":"server","toolNames":{"search":"find_docs"}}}}"#,
        );
        write(
            &project_config_path(&cwd),
            r#"{"mcpServers":{"docs":{"enabled":true}}}"#,
        );
        set_server_tool_name(&data, &cwd, "docs", "search", None).unwrap();
        let project = find_server(&data, &cwd, "docs").unwrap();
        assert!(project.tool_override("search").is_none());
        let global = find_server(&data, directory.path(), "docs").unwrap();
        assert_eq!(
            global.tool_override("search").unwrap().name.as_deref(),
            Some("find_docs")
        );
    }

    #[test]
    fn rejects_invalid_tool_override_shapes() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        let path = user_config_path(&data);
        for config in [
            r#"{"mcpServers":{"docs":{"command":"s","toolOverrides":[]}}}"#,
            r#"{"mcpServers":{"docs":{"command":"s","toolOverrides":{"a":{"name":1}}}}}"#,
            r#"{"mcpServers":{"docs":{"command":"s","toolOverrides":{"a":{"extra":"x"}}}}}"#,
            r#"{"mcpServers":{"docs":{"command":"s","toolNames":{"a":1}}}}"#,
        ] {
            write(&path, config);
            assert!(!load_config(&data, &cwd).errors.is_empty(), "{config}");
        }
    }
    #[test]
    fn toggles_tool_prefixes_and_preserves_name_and_description() {
        let directory = tempdir().unwrap();
        let data = directory.path().join("data");
        let cwd = directory.path().join("project");
        let path = user_config_path(&data);
        write(
            &path,
            r#"{"mcpServers":{"docs":{"command":"server","toolOverrides":{
                "get_page":{"name":"read_page","description":"Read one page","mcpPrefix":false,"providerPrefix":false},
                "search":{"includeMcpPrefix":false}
            }}}}"#,
        );
        let config = find_server(&data, &cwd, "docs").unwrap();
        let page = config.tool_override("get_page").unwrap();
        assert!(!page.mcp_prefix_enabled());
        assert!(!page.provider_prefix_enabled());
        let search = config.tool_override("search").unwrap();
        assert!(!search.mcp_prefix_enabled());
        assert!(search.provider_prefix_enabled());

        set_server_tool_override_with_prefixes(
            &data,
            &cwd,
            "docs",
            "get_page",
            Some("fetch_page"),
            Some("Fetch one page"),
            true,
            false,
        )
        .unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let page = &value["mcpServers"]["docs"]["toolOverrides"]["get_page"];
        assert_eq!(page["name"], "fetch_page");
        assert_eq!(page["description"], "Fetch one page");
        assert!(page.get("mcpPrefix").is_none());
        assert_eq!(page["providerPrefix"], false);

        set_server_tool_prefixes(&data, &cwd, "docs", "get_page", true, true).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let page = &value["mcpServers"]["docs"]["toolOverrides"]["get_page"];
        assert_eq!(page["name"], "fetch_page");
        assert!(page.get("mcpPrefix").is_none());
        assert!(page.get("providerPrefix").is_none());

        set_server_tool_prefixes(&data, &cwd, "docs", "search", true, true).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            value["mcpServers"]["docs"]["toolOverrides"]
                .get("search")
                .is_none()
        );
    }
}
