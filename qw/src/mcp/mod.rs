//! Model Context Protocol client, configuration, and `/mcp` management state.

mod cache;
pub mod client;
pub mod config;
mod naming;
pub mod oauth;

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::Value;

use self::client::{Client, RemoteTool};
pub use self::config::{AddScope, Exposure, NewServer, NewTransport, ToolOverride, find_server};
use self::config::{
    OAuthConfig, ServerConfig, TransportConfig, load_config, set_server_enabled,
    set_server_exposure, set_server_tool_description, set_server_tool_exposure,
    set_server_tool_name, set_server_tool_override, set_server_tool_override_with_prefixes,
    set_server_tool_prefixes,
};
use self::naming::server_tool_names_with_prefixes;
pub use self::oauth::{OAuthChallenge, OAuthRequiredError};
use crate::providers::ToolSpec;
use crate::tools::{ToolEnvironment, ToolResult};

const MCP_OUTPUT_MAX_BYTES: usize = 20 * 1024;
const CONNECT_RETRY_INITIAL_DELAY: Duration = Duration::from_secs(1);
const CONNECT_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);

// Requests may carry arbitrary configured secret headers, MCP session IDs, or
// OAuth credentials. Never forward these to a redirect target.
fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new().redirects(0).build()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusState {
    Disabled,
    Disconnected,
    Connecting,
    Connected,
    NeedsAuth(OAuthChallenge),
    Failed(String),
}

impl StatusState {
    pub fn description(&self) -> String {
        match self {
            Self::Disabled => "disabled".into(),
            Self::Disconnected => "not connected".into(),
            Self::Connecting => "connecting…".into(),
            Self::Connected => "connected".into(),
            Self::NeedsAuth(_) => "needs sign-in".into(),
            Self::Failed(error) => format!("failed: {}", error.lines().next().unwrap_or(error)),
        }
    }

    pub fn attention_rank(&self, enabled: bool) -> u8 {
        if !enabled {
            return 5;
        }
        match self {
            Self::NeedsAuth(_) => 0,
            Self::Failed(_) => 1,
            Self::Disconnected => 2,
            Self::Connecting => 3,
            Self::Connected => 4,
            Self::Disabled => 5,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolStatus {
    pub name: String,
    pub exposed_name: String,
    pub description: String,
    pub exposure: Exposure,
}

#[derive(Debug, Clone)]
pub struct ServerStatus {
    pub name: String,
    pub enabled: bool,
    pub source_path: std::path::PathBuf,
    pub transport: String,
    pub description: Option<String>,
    pub exposure: Exposure,
    pub oauth: bool,
    pub state: StatusState,
    pub instructions: Option<String>,
    pub server_info: Option<String>,
    pub capabilities: Vec<String>,
    pub tools: Vec<ToolStatus>,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub servers: Vec<ServerStatus>,
    pub errors: Vec<String>,
}

#[derive(Debug)]
struct ServerMeta {
    tools: Vec<RemoteTool>,
    instructions: Option<String>,
    server_info: Option<String>,
    capabilities: Value,
}

#[derive(Debug)]
struct ConnectedServer {
    client: Mutex<Client>,
    meta: ServerMeta,
}

#[derive(Debug)]
enum SlotState {
    Connecting,
    Connected(Arc<ConnectedServer>),
    NeedsAuth(OAuthChallenge),
    Failed {
        error: String,
        retry_at: Instant,
        retry_delay: Duration,
    },
}

#[derive(Debug)]
struct ServerSlot {
    state: Mutex<SlotState>,
    ready: Condvar,
}

impl ServerSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(SlotState::Connecting),
            ready: Condvar::new(),
        }
    }
}

#[derive(Debug, Default)]
struct Manager {
    slots: HashMap<String, Arc<ServerSlot>>,
}

fn manager() -> &'static Mutex<Manager> {
    static MANAGER: OnceLock<Mutex<Manager>> = OnceLock::new();
    MANAGER.get_or_init(|| Mutex::new(Manager::default()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn server_key(server: &ServerConfig, cwd: &Path) -> String {
    let transport = match &server.transport {
        TransportConfig::Stdio {
            command,
            args,
            env,
            cwd: configured,
        } => {
            let env = env
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("\u{1e}");
            let args = args.join("\u{1e}");
            format!(
                "stdio\u{1f}{command}\u{1f}{args}\u{1f}{env}\u{1f}{}",
                configured.as_deref().unwrap_or_default()
            )
        }
        TransportConfig::Http {
            url,
            headers,
            auth_provider,
            oauth,
        } => {
            let headers = headers
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("\u{1e}");
            format!(
                "http\u{1f}{url}\u{1f}{headers}\u{1f}{}\u{1f}{}",
                auth_provider.as_deref().unwrap_or_default(),
                oauth_key(oauth.as_ref())
            )
        }
    };
    format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}",
        server.name,
        server.timeout.as_secs_f64(),
        server.protocol.as_str(),
        format_args!("{transport}\u{1f}{}", cwd.display())
    )
}

fn oauth_key(oauth: Option<&OAuthConfig>) -> String {
    let Some(oauth) = oauth else {
        return String::new();
    };
    format!(
        "{}|{}|{}|{}|{}|{}|{}",
        oauth.client_id.as_deref().unwrap_or_default(),
        oauth.client_secret.as_deref().unwrap_or_default(),
        oauth
            .callback_port
            .map(|port| port.to_string())
            .unwrap_or_default(),
        oauth.callback_url.as_deref().unwrap_or_default(),
        oauth.scope.as_deref().unwrap_or_default(),
        oauth.client_name.as_deref().unwrap_or_default(),
        oauth
            .auth_server_metadata_url
            .as_deref()
            .unwrap_or_default()
    )
}

fn lookup_slot(key: &str) -> Option<Arc<ServerSlot>> {
    let manager = lock(manager());
    manager.slots.get(key).cloned()
}

fn connect_slot(
    server: &ServerConfig,
    cwd: &Path,
    data_dir: &Path,
) -> std::result::Result<Arc<ServerSlot>, String> {
    connect_slot_inner(server, cwd, data_dir, false)
}

fn connect_slot_refresh(
    server: &ServerConfig,
    cwd: &Path,
    data_dir: &Path,
) -> std::result::Result<Arc<ServerSlot>, String> {
    connect_slot_inner(server, cwd, data_dir, true)
}

fn connect_slot_inner(
    server: &ServerConfig,
    cwd: &Path,
    data_dir: &Path,
    refresh: bool,
) -> std::result::Result<Arc<ServerSlot>, String> {
    let key = server_key(server, cwd);
    let (slot, retry_delay) = {
        let mut manager = lock(manager());
        match manager.slots.entry(key) {
            Entry::Occupied(mut entry) => {
                let retry_delay = match &*lock(&entry.get().state) {
                    SlotState::Failed {
                        retry_at,
                        retry_delay,
                        ..
                    } if Instant::now() >= *retry_at => {
                        Some((*retry_delay * 2).min(CONNECT_RETRY_MAX_DELAY))
                    }
                    _ => None,
                };
                if retry_delay.is_some() {
                    // Only a later caller starts a retry; waiters on the old slot
                    // still see the result of the attempt they joined.
                    entry.insert(Arc::new(ServerSlot::new()));
                }
                (Arc::clone(entry.get()), retry_delay)
            }
            Entry::Vacant(entry) => (
                Arc::clone(entry.insert(Arc::new(ServerSlot::new()))),
                Some(CONNECT_RETRY_INITIAL_DELAY),
            ),
        }
    };
    if let Some(retry_delay) = retry_delay {
        let result = establish(server, cwd, data_dir, refresh);
        let mut state = lock(&slot.state);
        match result {
            Ok(connected) => *state = SlotState::Connected(Arc::new(connected)),
            Err(error) => {
                *state = if let Some(required) = error.downcast_ref::<OAuthRequiredError>() {
                    SlotState::NeedsAuth(required.challenge.clone())
                } else {
                    SlotState::Failed {
                        error: format!("{error:#}"),
                        retry_at: Instant::now() + retry_delay,
                        retry_delay,
                    }
                };
            }
        }
        slot.ready.notify_all();
    }
    let mut state = lock(&slot.state);
    loop {
        match &*state {
            SlotState::Connected(_) => return Ok(Arc::clone(&slot)),
            SlotState::NeedsAuth(_) => return Err("MCP server requires sign-in".into()),
            SlotState::Failed { error, .. } => return Err(error.clone()),
            SlotState::Connecting => {
                state = slot
                    .ready
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
        }
    }
}

fn establish(
    server: &ServerConfig,
    cwd: &Path,
    data_dir: &Path,
    refresh: bool,
) -> anyhow::Result<ConnectedServer> {
    let mut client = Client::connect(server, cwd, data_dir)?;
    let key = server_key(server, cwd);
    let cached = cache::load(data_dir, &key);
    let capabilities = client.capabilities().clone();
    let protocol_version = client.protocol_version().to_owned();
    let stateless = client.is_stateless();
    let instructions = client.instructions().map(str::to_owned);
    let server_info = client.server_info().map(str::to_owned);
    let tools = if client.has_tools_capability() {
        if let Some(mut entry) = cached.filter(|entry| {
            !refresh
                && entry.protocol_version == protocol_version
                && entry.stateless == stateless
                && entry.capabilities == capabilities
        }) {
            client.restore_tool_headers(&mut entry.tools);
            entry.tools
        } else {
            client.list_tools(None)?
        }
    } else {
        Vec::new()
    };
    let _ = cache::save(
        data_dir,
        cache::CachedServer {
            version: 1,
            key,
            server_name: server.name.clone(),
            protocol_version: protocol_version.clone(),
            stateless,
            server_info: server_info.clone(),
            instructions: instructions.clone(),
            capabilities: capabilities.clone(),
            tools: tools.clone(),
            cached_at: cache::now(),
        },
    );
    let meta = ServerMeta {
        tools,
        instructions,
        server_info,
        capabilities,
    };
    Ok(ConnectedServer {
        client: Mutex::new(client),
        meta,
    })
}

fn mark_needs_auth(slot: &Arc<ServerSlot>, challenge: OAuthChallenge) {
    let mut state = lock(&slot.state);
    *state = SlotState::NeedsAuth(challenge);
    slot.ready.notify_all();
}

fn connected(slot: &Arc<ServerSlot>) -> Option<Arc<ConnectedServer>> {
    let state = lock(&slot.state);
    match &*state {
        SlotState::Connected(connected) => Some(Arc::clone(connected)),
        _ => None,
    }
}

fn forget_server(name: &str) {
    let prefix = format!("{name}\u{1f}");
    let removed = {
        let mut manager = lock(manager());
        let keys = manager
            .slots
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .cloned()
            .collect::<Vec<_>>();
        keys.into_iter()
            .filter_map(|key| manager.slots.remove(&key))
            .collect::<Vec<_>>()
    };
    drop(removed);
}

fn forget_slot(key: &str, slot: &Arc<ServerSlot>) {
    let mut manager = lock(manager());
    // A reconnect may have replaced this slot while the failed call was in flight.
    if manager
        .slots
        .get(key)
        .is_some_and(|current| Arc::ptr_eq(current, slot))
    {
        manager.slots.remove(key);
    }
}

/// Connect every enabled server in the background. Errors stay recorded on
/// their server for `/mcp` to show.
pub fn connect_all(data_dir: &Path, config_dir: &Path, cwd: &Path) {
    let loaded = load_config(config_dir, cwd);
    std::thread::scope(|scope| {
        for server in loaded.servers.iter().filter(|server| server.enabled) {
            scope.spawn(move || {
                let _ = connect_slot(server, cwd, data_dir);
            });
        }
    });
}

/// Drop a server's connection and connect it again when enabled.
pub fn reconnect(
    data_dir: &Path,
    config_dir: &Path,
    cwd: &Path,
    name: &str,
) -> std::result::Result<(), String> {
    let server = find_server(config_dir, cwd, name).map_err(|error| format!("{error:#}"))?;
    forget_server(name);
    if server.enabled {
        connect_slot_refresh(&server, cwd, data_dir)?;
    }
    Ok(())
}

/// Drop all connections and reconnect enabled servers with a fresh tool list.
pub fn reconnect_all(
    data_dir: &Path,
    config_dir: &Path,
    cwd: &Path,
) -> std::result::Result<(), String> {
    let loaded = load_config(config_dir, cwd);
    let enabled = loaded
        .servers
        .iter()
        .filter(|server| server.enabled)
        .collect::<Vec<_>>();
    for server in &enabled {
        forget_server(&server.name);
    }
    let results = std::thread::scope(|scope| {
        let handles = enabled
            .iter()
            .map(|server| scope.spawn(move || connect_slot_refresh(server, cwd, data_dir)))
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err("MCP connection panicked".to_owned()))
            })
            .collect::<Vec<_>>()
    });
    let errors = results
        .into_iter()
        .filter_map(|result| result.err())
        .collect::<Vec<_>>();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

pub fn set_enabled(config_dir: &Path, cwd: &Path, name: &str, enabled: bool) -> anyhow::Result<()> {
    set_server_enabled(config_dir, cwd, name, enabled)?;
    if !enabled {
        forget_server(name);
    }
    Ok(())
}

pub fn set_exposure(
    config_dir: &Path,
    cwd: &Path,
    name: &str,
    exposure: Exposure,
) -> anyhow::Result<()> {
    set_server_exposure(config_dir, cwd, name, exposure)
}

pub fn cycle_exposure(config_dir: &Path, cwd: &Path, name: &str) -> anyhow::Result<Exposure> {
    let server = find_server(config_dir, cwd, name)?;
    let exposure = server.exposure.next();
    set_server_exposure(config_dir, cwd, name, exposure)?;
    Ok(exposure)
}

/// Persist a tool name/description override, or clear it with empty values.
pub fn set_tool_override(
    config_dir: &Path,
    cwd: &Path,
    server_name: &str,
    tool_name: &str,
    name: Option<&str>,
    description: Option<&str>,
) -> anyhow::Result<()> {
    set_server_tool_override(config_dir, cwd, server_name, tool_name, name, description)
}

pub fn set_tool_name(
    config_dir: &Path,
    cwd: &Path,
    server_name: &str,
    tool_name: &str,
    name: Option<&str>,
) -> anyhow::Result<()> {
    set_server_tool_name(config_dir, cwd, server_name, tool_name, name)
}

#[allow(clippy::too_many_arguments)]
pub fn set_tool_override_with_prefixes(
    config_dir: &Path,
    cwd: &Path,
    server_name: &str,
    tool_name: &str,
    name: Option<&str>,
    description: Option<&str>,
    mcp_prefix: bool,
    provider_prefix: bool,
) -> anyhow::Result<()> {
    set_server_tool_override_with_prefixes(
        config_dir,
        cwd,
        server_name,
        tool_name,
        name,
        description,
        mcp_prefix,
        provider_prefix,
    )
}

pub fn set_tool_prefixes(
    config_dir: &Path,
    cwd: &Path,
    server_name: &str,
    tool_name: &str,
    mcp_prefix: bool,
    provider_prefix: bool,
) -> anyhow::Result<()> {
    set_server_tool_prefixes(
        config_dir,
        cwd,
        server_name,
        tool_name,
        mcp_prefix,
        provider_prefix,
    )
}

pub fn set_tool_description(
    config_dir: &Path,
    cwd: &Path,
    server_name: &str,
    tool_name: &str,
    description: Option<&str>,
) -> anyhow::Result<()> {
    set_server_tool_description(config_dir, cwd, server_name, tool_name, description)
}

/// Persist the next visibility as an exact override for the server's raw tool name.
pub fn cycle_tool_exposure(
    config_dir: &Path,
    cwd: &Path,
    server_name: &str,
    tool_name: &str,
) -> anyhow::Result<Exposure> {
    let server = find_server(config_dir, cwd, server_name)?;
    let exposure = server.effective_exposure(tool_name).next();
    set_server_tool_exposure(config_dir, cwd, server_name, tool_name, exposure)?;
    Ok(exposure)
}

/// Remove stored OAuth credentials for a server.
pub fn logout(data_dir: &Path, config_dir: &Path, cwd: &Path, name: &str) -> anyhow::Result<bool> {
    let server = find_server(config_dir, cwd, name)?;
    let TransportConfig::Http { url, .. } = &server.transport else {
        return Ok(false);
    };
    if !server.uses_oauth() {
        return Ok(false);
    }
    let removed = self::oauth::remove_credentials(data_dir, name, url)?;
    forget_server(name);
    Ok(removed)
}

/// Snapshot of configured servers and their connections for the `/mcp` screen.
pub fn snapshot(data_dir: &Path, config_dir: &Path, cwd: &Path) -> Snapshot {
    let loaded = load_config(config_dir, cwd);
    let mut servers = Vec::with_capacity(loaded.servers.len());
    for server in &loaded.servers {
        let key = server_key(server, cwd);
        let cached = cache::load(data_dir, &key);
        let mut live_tools = None;
        let mut state = StatusState::Disconnected;
        if !server.enabled {
            state = StatusState::Disabled;
        } else if let Some(slot) = lookup_slot(&key) {
            let guard = lock(&slot.state);
            match &*guard {
                SlotState::Connecting => state = StatusState::Connecting,
                SlotState::NeedsAuth(challenge) => {
                    state = StatusState::NeedsAuth(challenge.clone())
                }
                SlotState::Failed { error, .. } => state = StatusState::Failed(error.clone()),
                SlotState::Connected(connected) => {
                    state = StatusState::Connected;
                    live_tools = Some(connected.meta.tools.clone());
                }
            }
        }
        let tools_source = live_tools
            .as_deref()
            .or_else(|| cached.as_ref().map(|entry| entry.tools.as_slice()));
        let tools = tools_source
            .map(|tools| tool_statuses(server, tools))
            .unwrap_or_default();
        let instructions = match &state {
            StatusState::Connected => lookup_slot(&key).and_then(|slot| {
                let guard = lock(&slot.state);
                match &*guard {
                    SlotState::Connected(connected) => connected.meta.instructions.clone(),
                    _ => None,
                }
            }),
            _ => None,
        }
        .or_else(|| cached.as_ref().and_then(|entry| entry.instructions.clone()));
        let server_info = match &state {
            StatusState::Connected => lookup_slot(&key).and_then(|slot| {
                let guard = lock(&slot.state);
                match &*guard {
                    SlotState::Connected(connected) => connected.meta.server_info.clone(),
                    _ => None,
                }
            }),
            _ => None,
        }
        .or_else(|| cached.as_ref().and_then(|entry| entry.server_info.clone()));
        let capabilities = match &state {
            StatusState::Connected => lookup_slot(&key)
                .and_then(|slot| {
                    let guard = lock(&slot.state);
                    match &*guard {
                        SlotState::Connected(connected) => {
                            Some(capability_names(&connected.meta.capabilities))
                        }
                        _ => None,
                    }
                })
                .unwrap_or_default(),
            _ => cached
                .as_ref()
                .map(|entry| capability_names(&entry.capabilities))
                .unwrap_or_default(),
        };
        servers.push(ServerStatus {
            name: server.name.clone(),
            enabled: server.enabled,
            source_path: server.source_path.clone(),
            transport: server.transport.describe(),
            description: server.description.clone(),
            exposure: server.exposure,
            oauth: server.uses_oauth(),
            state,
            instructions,
            server_info,
            capabilities,
            tools,
        });
    }
    Snapshot {
        servers,
        errors: loaded.errors,
    }
}

fn tool_statuses(server: &ServerConfig, tools: &[RemoteTool]) -> Vec<ToolStatus> {
    effective_tools(server, tools)
        .into_iter()
        .map(|tool| ToolStatus {
            exposure: server.effective_exposure(&tool.name),
            name: tool.name,
            exposed_name: tool.exposed_name,
            description: tool.description,
        })
        .collect()
}

/// Apply configured per-tool names and descriptions to a server's discovered
/// tools. Renames replace the `<tool>` segment and keep the server namespace,
/// collision handling, and provider-safe naming rules.
fn effective_tools(server: &ServerConfig, tools: &[RemoteTool]) -> Vec<RemoteTool> {
    let namespace = format!("{}__", naming::mcp_namespace(&server.name));
    let specs = tools
        .iter()
        .map(|tool| {
            let raw = tool.name.clone();
            let Some(entry) = server.tool_override(&tool.name) else {
                return (raw.clone(), raw, true, true);
            };
            let base = entry
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| name.strip_prefix(&namespace).unwrap_or(name).to_owned())
                .unwrap_or_else(|| raw.clone());
            (
                raw,
                base,
                entry.mcp_prefix_enabled(),
                entry.provider_prefix_enabled(),
            )
        })
        .collect::<Vec<_>>();
    let exposed = server_tool_names_with_prefixes(&server.name, &specs);
    tools
        .iter()
        .map(|tool| {
            let mut tool = tool.clone();
            if let Some(name) = exposed.get(&tool.name) {
                tool.exposed_name = name.clone();
            }
            if let Some(description) = server
                .tool_override(&tool.name)
                .and_then(|entry| entry.description.as_deref())
                .map(str::trim)
                .filter(|description| !description.is_empty())
            {
                tool.description = description.to_owned();
            }
            tool
        })
        .collect()
}

fn capability_names(capabilities: &Value) -> Vec<String> {
    let mut names = capabilities
        .as_object()
        .map(|object| object.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    names.sort();
    names
}

/// Direct declarations from enabled MCP servers.
pub fn tool_specs(data_dir: &Path, config_dir: &Path, cwd: &Path) -> Vec<ToolSpec> {
    tool_catalog(data_dir, config_dir, cwd)
        .tools
        .into_iter()
        .filter(|tool| tool.exposure == Exposure::Direct)
        .map(|tool| tool.spec)
        .collect()
}

#[derive(Default)]
pub(crate) struct ToolCatalog {
    pub(crate) tools: Vec<CatalogTool>,
}

pub(crate) struct CatalogTool {
    pub(crate) spec: ToolSpec,
    pub(crate) exposure: Exposure,
    server: String,
    server_key: Arc<str>,
    raw_name: String,
}

/// A current config snapshot for filtering an existing run's catalog. A
/// changed server definition does not inherit the old declaration's identity.
pub(crate) struct ToolVisibility(HashMap<String, (String, ServerConfig)>);

impl ToolVisibility {
    pub(crate) fn load(config_dir: &Path, cwd: &Path) -> Self {
        Self(
            load_config(config_dir, cwd)
                .servers
                .into_iter()
                .filter(|server| server.enabled)
                .map(|server| (server.name.clone(), (server_key(&server, cwd), server)))
                .collect(),
        )
    }

    pub(crate) fn exposure(&self, tool: &CatalogTool) -> Option<Exposure> {
        let (key, server) = self.0.get(&tool.server)?;
        (key.as_str() == tool.server_key.as_ref())
            .then(|| server.effective_exposure(&tool.raw_name))
    }
}

pub(crate) fn tool_catalog(data_dir: &Path, config_dir: &Path, cwd: &Path) -> ToolCatalog {
    let loaded = load_config(config_dir, cwd);
    let enabled = loaded
        .servers
        .iter()
        .filter(|server| server.enabled)
        .collect::<Vec<_>>();
    let slots = std::thread::scope(|scope| {
        let handles = enabled
            .iter()
            .map(|server| scope.spawn(move || connect_slot(server, cwd, data_dir)))
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err("MCP connection panicked".to_owned()))
            })
            .collect::<Vec<_>>()
    });
    let mut catalog = ToolCatalog::default();
    let mut names = HashSet::new();
    let mut ambiguous = HashSet::new();
    for (server, result) in enabled.into_iter().zip(slots) {
        let Ok(slot) = result else {
            continue;
        };
        let Some(connected) = connected(&slot) else {
            continue;
        };
        let key: Arc<str> = server_key(server, cwd).into();
        let tools = effective_tools(server, &connected.meta.tools);
        for tool in &tools {
            // Server and raw tool names can themselves contain "__". Check
            // collisions across all servers, including tools hidden by config.
            if !names.insert(tool.exposed_name.clone()) {
                ambiguous.insert(tool.exposed_name.clone());
                continue;
            }
            let exposure = server.effective_exposure(&tool.name);
            if exposure == Exposure::Hidden {
                continue;
            }
            let description = if tool.description.trim().is_empty() {
                tool.name.clone()
            } else {
                tool.description.clone()
            };
            catalog.tools.push(CatalogTool {
                spec: ToolSpec {
                    name: tool.exposed_name.clone(),
                    description,
                    parameters: normalize_input_schema(&tool.input_schema),
                },
                exposure,
                server: server.name.clone(),
                server_key: Arc::clone(&key),
                raw_name: tool.name.clone(),
            });
        }
    }
    catalog
        .tools
        .retain(|tool| !ambiguous.contains(&tool.spec.name));
    catalog
}

fn normalize_input_schema(schema: &Value) -> Value {
    let mut object = schema.as_object().cloned().unwrap_or_default();
    object.insert("type".into(), Value::String("object".into()));
    if !object.get("properties").is_some_and(Value::is_object) {
        object.insert("properties".into(), Value::Object(Default::default()));
    }
    Value::Object(object)
}

/// Execute a direct MCP call outside a model run. Returns `None` when no MCP
/// tool is exposed under that name. Renames and prefix toggles mean an exposed
/// name does not have to start with `mcp__`, so callers resolve names here
/// instead of by prefix.
pub fn execute_tool(
    exposed_name: &str,
    arguments: &str,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
) -> Option<ToolResult> {
    let catalog = tool_catalog(
        environment.data_dir,
        environment.config_dir,
        environment.cwd,
    );
    let tool = catalog
        .tools
        .iter()
        .find(|tool| tool.spec.name == exposed_name)?;
    Some(if tool.exposure == Exposure::Direct {
        execute_declared_tool(tool, Exposure::Direct, arguments, environment, cancelled)
    } else {
        unavailable_tool(exposed_name)
    })
}

pub(crate) fn execute_declared_tool(
    tool: &CatalogTool,
    declared_exposure: Exposure,
    arguments: &str,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
) -> ToolResult {
    let exposed_name = &tool.spec.name;
    let arguments = if arguments.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        match serde_json::from_str::<Value>(arguments) {
            Ok(arguments) => arguments,
            Err(error) => {
                return ToolResult {
                    images: Vec::new(),
                    output: format!("MCP tool {exposed_name}: invalid JSON arguments: {error}"),
                    is_error: true,
                };
            }
        }
    };
    let Ok(server) = find_server(environment.config_dir, environment.cwd, &tool.server) else {
        return unavailable_tool(exposed_name);
    };
    if !server.enabled
        || declared_exposure == Exposure::Hidden
        || server.effective_exposure(&tool.raw_name) != declared_exposure
        || server_key(&server, environment.cwd).as_str() != tool.server_key.as_ref()
    {
        return unavailable_tool(exposed_name);
    }
    let Ok(slot) = connect_slot(&server, environment.cwd, environment.data_dir) else {
        return unavailable_tool(exposed_name);
    };
    let Some(connected) = connected(&slot) else {
        return ToolResult {
            images: Vec::new(),
            output: format!("MCP server {} is not connected", server.name),
            is_error: true,
        };
    };
    if !effective_tools(&server, &connected.meta.tools)
        .iter()
        .any(|entry| entry.name == tool.raw_name && entry.exposed_name == tool.spec.name)
    {
        return unavailable_tool(exposed_name);
    }
    let result = {
        let mut client = lock(&connected.client);
        client.call_tool(&tool.raw_name, arguments, cancelled)
    };
    match result {
        Ok(result) => format_call_result(&result, environment.data_dir),
        Err(error) => {
            if let Some(required) = error.downcast_ref::<OAuthRequiredError>() {
                mark_needs_auth(&slot, required.challenge.clone());
                ToolResult {
                    images: Vec::new(),
                    output: format!(
                        "MCP server {} requires sign-in. Run /mcp to sign in.",
                        server.name
                    ),
                    is_error: true,
                }
            } else {
                // A dropped or timed-out connection is reconnected on a later turn.
                forget_slot(&tool.server_key, &slot);
                ToolResult {
                    images: Vec::new(),
                    output: format!("MCP tool {exposed_name} failed: {error:#}"),
                    is_error: true,
                }
            }
        }
    }
}

fn unavailable_tool(name: &str) -> ToolResult {
    ToolResult {
        images: Vec::new(),
        output: format!("MCP tool is not available: {name}"),
        is_error: true,
    }
}

fn format_call_result(result: &Value, data_dir: &Path) -> ToolResult {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut pieces = Vec::new();
    let mut images = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for block in content {
            format_content_block(block, data_dir, &mut pieces, &mut images);
        }
    }
    if pieces.is_empty()
        && images.is_empty()
        && let Some(structured) = result.get("structuredContent")
    {
        pieces.push(
            serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string()),
        );
    }
    let images = crate::images::normalize_tool_images_with_hints(images, true, &mut pieces);
    let output = limit_output(pieces.join("\n"), data_dir);
    ToolResult {
        output,
        images,
        is_error,
    }
}

fn format_content_block(
    block: &Value,
    data_dir: &Path,
    pieces: &mut Vec<String>,
    images: &mut Vec<crate::images::ImageBlock>,
) {
    let Some(kind) = block.get("type").and_then(Value::as_str) else {
        return;
    };
    match kind {
        "text" => {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                pieces.push(text.to_owned());
            }
        }
        "image" => {
            let mime = block
                .get("mimeType")
                .and_then(Value::as_str)
                .filter(|mime| mime.starts_with("image/"))
                .unwrap_or("image/png");
            if let Some(data) = block
                .get("data")
                .and_then(Value::as_str)
                .filter(|data| !data.is_empty())
            {
                images.push(crate::images::ImageBlock::new(mime, data));
            } else {
                pieces.push(format!("[image {mime} omitted]"));
            }
        }
        "audio" => pieces.push(format!(
            "[audio {} omitted]",
            block
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("unknown type")
        )),
        "resource_link" => {
            let uri = block.get("uri").and_then(Value::as_str).unwrap_or_default();
            let name = block
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| block.get("name").and_then(Value::as_str))
                .unwrap_or_default();
            let details = [
                block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                block.get("size").and_then(Value::as_u64).map(format_size),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            let description = block
                .get("description")
                .and_then(Value::as_str)
                .map(|description| format!(": {description}"))
                .unwrap_or_default();
            let details = if details.is_empty() {
                String::new()
            } else {
                format!(" ({})", details.join(", "))
            };
            pieces.push(format!("[Resource {uri} \"{name}\"{details}{description}]"));
        }
        "resource" => {
            let Some(resource) = block.get("resource") else {
                pieces.push("[resource missing]".into());
                return;
            };
            let uri = resource
                .get("uri")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mime = resource.get("mimeType").and_then(Value::as_str);
            if let Some(text) = resource.get("text").and_then(Value::as_str) {
                pieces.push(text.to_owned());
            } else if let Some(blob) = resource.get("blob").and_then(Value::as_str) {
                if mime.is_some_and(|mime| mime.starts_with("image/")) {
                    let mime = mime.unwrap_or("image/png");
                    if !blob.is_empty() {
                        images.push(crate::images::ImageBlock::new(mime, blob));
                    } else {
                        pieces.push(format!("[image {uri} ({mime}) omitted]"));
                    }
                } else {
                    match BASE64.decode(blob) {
                        Ok(bytes) => {
                            if mime.is_some_and(is_text_mime) {
                                pieces.push(String::from_utf8_lossy(&bytes).into_owned());
                            } else {
                                let path = save_output(data_dir, &bytes, extension_of(uri))
                                    .map(|path| path.display().to_string())
                                    .unwrap_or_else(|| "<could not save>".into());
                                pieces.push(format!(
                                    "[Binary resource {uri} ({}, {}) saved to {path}]",
                                    mime.unwrap_or("unknown type"),
                                    format_size(bytes.len() as u64),
                                ));
                            }
                        }
                        Err(error) => pieces.push(format!(
                            "[binary resource {uri} could not be decoded: {error}]"
                        )),
                    }
                }
            } else {
                pieces.push(format!("[binary resource {uri} omitted]"));
            }
        }
        other => pieces.push(format!("[unsupported MCP content {other}]")),
    }
}

fn is_text_mime(mime: &str) -> bool {
    let mime = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    mime.starts_with("text/")
        || mime == "application/json"
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn extension_of(uri: &str) -> &str {
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let candidate = path.rsplit('/').next().unwrap_or(path);
    if let Some(index) = candidate.rfind('.')
        && candidate.len() - index - 1 <= 8
        && candidate[index + 1..]
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        return &candidate[index..];
    }
    ".bin"
}

fn save_output(data_dir: &Path, bytes: &[u8], extension: &str) -> Option<std::path::PathBuf> {
    let directory = data_dir.join("tool-output");
    std::fs::create_dir_all(&directory).ok()?;
    // Use private files for potentially sensitive tool results. On a failed
    // write the temporary file is automatically removed.
    let mut file = tempfile::Builder::new()
        .prefix("mcp-")
        .suffix(extension)
        .tempfile_in(directory)
        .ok()?;
    file.write_all(bytes).ok()?;
    file.keep().ok().map(|(_, path)| path)
}

fn limit_output(mut output: String, data_dir: &Path) -> String {
    if output.len() <= MCP_OUTPUT_MAX_BYTES {
        return output;
    }
    let total_bytes = output.len();
    let half = MCP_OUTPUT_MAX_BYTES / 2;
    let mut head_end = half;
    while head_end > 0 && !output.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = output.len() - (MCP_OUTPUT_MAX_BYTES - half);
    while tail_start < output.len() && !output.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let removed_chars = output[head_end..tail_start].chars().count();
    let lines = output.split('\n').count() - usize::from(output.ends_with('\n'));
    let path = save_output(data_dir, output.as_bytes(), ".txt");
    let tail = output.split_off(tail_start);
    output.truncate(head_end);
    let where_text = path
        .map(|path| {
            format!(
                "\n\n[Full output: {} (read it with offset/limit)]",
                path.display()
            )
        })
        .unwrap_or_else(|| "\n\n[Could not save the full output]".to_owned());
    format!(
        "Warning: truncated output (original token count: {})\nTotal output lines: {lines}\n\n{}…{} chars truncated…{}{}",
        total_bytes.div_ceil(4),
        output,
        removed_chars,
        tail,
        where_text
    )
}

/// Close every cached connection. Called when qw exits.
pub fn shutdown() {
    let removed = {
        let mut manager = lock(manager());
        manager
            .slots
            .drain()
            .map(|(_, slot)| slot)
            .collect::<Vec<_>>()
    };
    drop(removed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn saved_tool_results_are_unique_and_private() {
        let dir = tempdir().unwrap();
        let first = save_output(dir.path(), b"one", ".bin").unwrap();
        let second = save_output(dir.path(), b"two", ".bin").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(first.extension().unwrap(), "bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&first).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
    }

    fn write_server_script(dir: &Path) -> PathBuf {
        let path = dir.join("fake_mcp.py");
        std::fs::write(
            &path,
            r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        response = {
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "1.0"},
                "instructions": "Fake server instructions",
            },
        }
        print(json.dumps(response), flush=True)
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        response = {
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {
                "tools": [
                    {
                        "name": "echo-text",
                        "description": "Echo text back",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"text": {"type": "string"}},
                            "required": ["text"],
                        },
                    },
                    {
                        "name": "sum",
                        "description": "Add two numbers",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "a": {"type": "number"},
                                "b": {"type": "number"},
                            },
                        },
                    },
                ]
            },
        }
        print(json.dumps(response), flush=True)
    elif method == "tools/call":
        params = msg.get("params", {})
        name = params.get("name")
        args = params.get("arguments", {})
        if name == "echo-text":
            result = {"content": [{"type": "text", "text": args.get("text", "")}]}
        elif name == "sum":
            result = {"content": [{"type": "text", "text": str(args.get("a", 0) + args.get("b", 0))}]}
        else:
            result = {"content": [{"type": "text", "text": "missing"}], "isError": True}
        response = {"jsonrpc": "2.0", "id": msg["id"], "result": result}
        print(json.dumps(response), flush=True)
    elif "id" in msg:
        response = {"jsonrpc": "2.0", "id": msg["id"], "result": {}}
        print(json.dumps(response), flush=True)
"#,
        )
        .unwrap();
        path
    }

    #[test]
    fn connects_to_stdio_server_and_formats_tools() {
        let directory = tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_server_script(directory.path());
        let config = json!({
            "mcpServers": {
                "fake": {
                    "command": "python3",
                    "args": [script.to_string_lossy()],
                    "exposure": "direct"
                }
            }
        });
        std::fs::write(
            config::user_config_path(&data_dir),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();

        let before = snapshot(&data_dir, &data_dir, &cwd);
        assert!(before.errors.is_empty(), "{:?}", before.errors);
        assert_eq!(before.servers.len(), 1);
        assert_eq!(before.servers[0].state, StatusState::Disconnected);

        let specs = tool_specs(&data_dir, &data_dir, &cwd);
        let names = specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"mcp__fake__echo_text"));
        assert!(names.contains(&"mcp__fake__sum"));
        let echo = specs
            .iter()
            .find(|spec| spec.name == "mcp__fake__echo_text")
            .unwrap();
        assert_eq!(echo.parameters["type"], "object");

        let after = snapshot(&data_dir, &data_dir, &cwd);
        assert_eq!(after.servers[0].state, StatusState::Connected);
        assert_eq!(
            after.servers[0].instructions.as_deref(),
            Some("Fake server instructions")
        );

        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data_dir,
            config_dir: &data_dir,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let result =
            execute_tool("mcp__fake__sum", r#"{"a": 2, "b": 3}"#, &environment, None).unwrap();
        assert_eq!(result.output, "5");
        assert!(!result.is_error);

        let result = execute_tool(
            "mcp__fake__echo_text",
            r#"{"text": "hello"}"#,
            &environment,
            None,
        )
        .unwrap();
        assert_eq!(result.output, "hello");

        // Hidden tools are excluded from declarations but still listed in /mcp.
        set_exposure(&data_dir, &cwd, "fake", Exposure::Hidden).unwrap();
        assert!(tool_specs(&data_dir, &data_dir, &cwd).is_empty());
        assert_eq!(
            snapshot(&data_dir, &data_dir, &cwd).servers[0].tools.len(),
            2
        );

        // Disabling removes the connection and hides the server in declarations.
        set_enabled(&data_dir, &cwd, "fake", false).unwrap();
        assert_eq!(
            snapshot(&data_dir, &data_dir, &cwd).servers[0].state,
            StatusState::Disabled
        );
    }

    #[test]
    fn search_reveals_only_matching_tools_for_subsequent_requests_in_the_run() {
        use crate::{providers::ToolCall, tools::RunTools};

        let directory = tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_server_script(directory.path());
        std::fs::write(
            config::user_config_path(&data_dir),
            json!({"mcpServers": {"fake": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "toolExposure": { "sum": "search", "echo-text": "hidden" }
            }}})
            .to_string(),
        )
        .unwrap();

        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data_dir,
            config_dir: &data_dir,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let mut tools = RunTools::new(&data_dir, &data_dir, &cwd);
        let names = |tools: &mut RunTools| {
            tools
                .specifications(&environment)
                .iter()
                .map(|spec| spec.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&mut tools), ["bash", "view_image", "tool_search"]);
        let call = |name: &str, arguments: Value| ToolCall {
            id: String::new(),
            name: name.to_owned(),
            arguments: arguments.to_string(),
        };
        let sum = call("mcp__fake__sum", json!({"a": 2, "b": 3}));
        let search = call("tool_search", json!({"query": "sum echo"}));
        let batch = |tools: &mut RunTools, calls: &[ToolCall]| {
            crate::tools::execute_batch(
                tools,
                calls,
                &environment,
                &AtomicBool::new(false),
                &|_| {},
                &|_, _| {},
                &mut |_, _, _| {},
            )
        };
        let results = batch(&mut tools, &[search.clone(), sum.clone()]);
        assert!(!results[0].0.is_error);
        let search_result: Value = serde_json::from_str(&results[0].0.output).unwrap();
        assert_eq!(search_result["tools"].as_array().unwrap().len(), 1);
        assert_eq!(search_result["tools"][0]["name"], "mcp__fake__sum");
        assert!(
            results[1].0.is_error,
            "the tool was not declared for this batch"
        );
        assert_eq!(
            names(&mut tools),
            ["bash", "view_image", "tool_search", "mcp__fake__sum"]
        );
        assert_eq!(
            tools.specifications(&environment)[3].parameters["properties"]["a"]["type"],
            "number"
        );
        let results = batch(&mut tools, &[search.clone(), sum.clone()]);
        assert_eq!(results[1].0.output, "5");
        assert_eq!(
            tools.specifications(&environment).len(),
            4,
            "repeated searches do not duplicate declarations"
        );
        assert_eq!(
            names(&mut RunTools::new(&data_dir, &data_dir, &cwd)),
            ["bash", "view_image", "tool_search"]
        );

        // Hiding a previously revealed tool takes effect at execution too.
        assert_eq!(
            cycle_tool_exposure(&data_dir, &cwd, "fake", "sum").unwrap(),
            Exposure::Hidden
        );
        let results = batch(&mut tools, &[search, sum]);
        assert!(!results[0].0.is_error);
        let search_result: Value = serde_json::from_str(&results[0].0.output).unwrap();
        assert_eq!(search_result["tools"], json!([]));
        assert!(results[1].0.is_error);
        assert_eq!(names(&mut tools), ["bash", "view_image"]);
        assert_eq!(
            names(&mut RunTools::new(&data_dir, &data_dir, &cwd)),
            ["bash", "view_image"]
        );
    }

    #[test]
    fn overlapping_provider_names_cannot_change_which_server_executes_a_declared_tool() {
        use crate::{providers::ToolCall, tools::RunTools};

        let directory = tempdir().unwrap();
        let data_dir = directory.path();
        let cwd = directory.path();
        let source = std::fs::read_to_string(write_server_script(directory.path())).unwrap();
        let a = directory.path().join("a.py");
        let a_b = directory.path().join("a_b.py");
        std::fs::write(
            &a,
            source
                .replace("echo-text", "b__read")
                .replace(r#"args.get("text", "")"#, r#""from wrong server""#),
        )
        .unwrap();
        std::fs::write(&a_b, source.replace("echo-text", "read")).unwrap();
        std::fs::write(config::user_config_path(data_dir), json!({"mcpServers": {
            "a": {"command": "python3", "args": [a], "toolExposure": {"b__read": "search", "sum": "hidden"}},
            "a__b": {"command": "python3", "args": [a_b], "toolExposure": {"sum": "hidden"}}
        }}).to_string()).unwrap();
        let environment = ToolEnvironment {
            cwd,
            data_dir,
            config_dir: data_dir,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let name = "mcp__a__b__read";
        let mut overlapping = RunTools::new(data_dir, data_dir, cwd);
        let specs = overlapping.specifications(&environment);
        assert_eq!(
            specs.len(),
            2,
            "ambiguous tools must not be discoverable or declared"
        );
        assert_eq!(specs[0].name, "bash");

        set_enabled(data_dir, cwd, "a", false).unwrap();
        let mut tools = RunTools::new(data_dir, data_dir, cwd);
        assert!(
            tools
                .specifications(&environment)
                .iter()
                .any(|spec| spec.name == name)
        );
        set_enabled(data_dir, cwd, "a", true).unwrap();
        connect_all(data_dir, data_dir, cwd);
        let call = ToolCall {
            id: "read".into(),
            name: name.into(),
            arguments: r#"{"text":"from declared server"}"#.into(),
        };
        let results = crate::tools::execute_batch(
            &mut tools,
            &[call],
            &environment,
            &AtomicBool::new(false),
            &|_| {},
            &|_, _| {},
            &mut |_, _, _| {},
        );
        assert_eq!(results[0].0.output, "from declared server");
    }

    #[test]
    fn warm_connection_recovers_after_startup_failure() {
        let directory = tempdir().unwrap();
        let cwd = directory.path();
        let data_dir = cwd.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let config = json!({
            "mcpServers": {
                "late-start": {
                    "command": "python3",
                    "args": ["fake_mcp.py"],
                    "exposure": "direct"
                }
            }
        });
        std::fs::write(config::user_config_path(&data_dir), config.to_string()).unwrap();

        // The script isn't present when the first warm connection starts.
        connect_all(&data_dir, &data_dir, cwd);
        assert!(matches!(
            snapshot(&data_dir, &data_dir, cwd).servers[0].state,
            StatusState::Failed(_)
        ));
        let server = find_server(&data_dir, cwd, "late-start").unwrap();
        let key = server_key(&server, cwd);
        let slot = lookup_slot(&key).unwrap();
        let set_retry_at = |deadline| {
            let SlotState::Failed { retry_at, .. } = &mut *lock(&slot.state) else {
                panic!("expected failed slot");
            };
            *retry_at = deadline;
        };

        write_server_script(cwd);
        // Control the deadline so the early and eligible attempts don't depend on sleeps.
        set_retry_at(Instant::now() + CONNECT_RETRY_MAX_DELAY);
        connect_all(&data_dir, &data_dir, cwd);
        assert!(matches!(
            snapshot(&data_dir, &data_dir, cwd).servers[0].state,
            StatusState::Failed(_)
        ));
        set_retry_at(Instant::now());
        connect_all(&data_dir, &data_dir, cwd);
        assert_eq!(
            snapshot(&data_dir, &data_dir, cwd).servers[0].state,
            StatusState::Connected
        );
        assert!(
            tool_specs(&data_dir, &data_dir, cwd)
                .iter()
                .any(|spec| spec.name == "mcp__late_start__echo_text")
        );
        // A late error on the original slot must not evict the replacement.
        let replacement = lookup_slot(&key).unwrap();
        forget_slot(&key, &slot);
        assert!(Arc::ptr_eq(&lookup_slot(&key).unwrap(), &replacement));
        forget_slot(&key, &replacement);
        assert!(lookup_slot(&key).is_none());
    }

    #[test]
    fn http_server_supports_json_and_sse_responses() {
        let directory = tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let port_file = directory.path().join("port");
        let script = directory.path().join("fake_http.py");
        std::fs::write(
            &script,
            r#"import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port_file = sys.argv[1]
session_id = "session-123"

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args):
        pass
    def send_json(self, value, status=200):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        if self.path and self.headers.get("Mcp-Session-Id") is None and self.path:
            self.send_header("Mcp-Session-Id", session_id)
        self.end_headers()
        self.wfile.write(body)
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        msg = json.loads(self.rfile.read(length) or b"{}")
        method = msg.get("method")
        if method == "initialize":
            self.send_json({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fake-http", "version": "1.0"},
                },
            })
        elif method == "notifications/initialized":
            body = b""
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.end_headers()
        elif method == "tools/list":
            self.send_json({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": {
                    "tools": [{
                        "name": "echo",
                        "description": "Echo over HTTP",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"text": {"type": "string"}},
                        },
                    }]
                },
            })
        elif method == "tools/call":
            if self.headers.get("Mcp-Session-Id") != session_id:
                body = b"missing session"
                self.send_response(400)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            text = msg.get("params", {}).get("arguments", {}).get("text", "")
            payload = json.dumps({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": {"content": [{"type": "text", "text": text}]},
            })
            body = ("event: message\ndata: " + payload + "\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_json({"jsonrpc": "2.0", "id": msg.get("id"), "result": {}})
    def do_DELETE(self):
        self.send_response(204)
        self.send_header("Content-Length", "0")
        self.end_headers()

server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(port_file, "w") as handle:
    handle.write(str(server.server_address[1]))
server.serve_forever()
"#,
        )
        .unwrap();
        let mut child = std::process::Command::new("python3")
            .arg(&script)
            .arg(&port_file)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut port = None;
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&port_file)
                && let Ok(value) = text.trim().parse::<u16>()
            {
                port = Some(value);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let port = port.expect("fake HTTP server did not start");

        let config = json!({
            "mcpServers": {
                "web": {
                    "url": format!("http://127.0.0.1:{port}/mcp"),
                    "exposure": "direct"
                }
            }
        });
        std::fs::write(
            config::user_config_path(&data_dir),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();

        let specs = tool_specs(&data_dir, &data_dir, &cwd);
        assert!(specs.iter().any(|spec| spec.name == "mcp__web__echo"));
        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data_dir,
            config_dir: &data_dir,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let result = execute_tool(
            "mcp__web__echo",
            r#"{"text": "over http"}"#,
            &environment,
            None,
        )
        .unwrap();
        assert_eq!(result.output, "over http");
        assert!(!result.is_error);

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn stateless_http_protocol_uses_discover_meta_input_requests_and_headers() {
        let directory = tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let port_file = directory.path().join("port");
        let count_file = directory.path().join("tools-list-count");
        let script = directory.path().join("fake_stateless.py");
        std::fs::write(
            &script,
            r#"import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port_file = sys.argv[1]
count_file = sys.argv[2]
seen_initialize = False

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args):
        pass
    def send_json(self, value, status=200):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_POST(self):
        global seen_initialize
        length = int(self.headers.get("Content-Length", "0"))
        msg = json.loads(self.rfile.read(length) or b"{}")
        method = msg.get("method")
        params = msg.get("params") or {}
        meta = params.get("_meta") or {}
        def ok(result):
            self.send_json({"jsonrpc": "2.0", "id": msg["id"], "result": result})
        if method == "initialize":
            seen_initialize = True
            self.send_json({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "error": {"code": -32601, "message": "initialize not supported"},
            })
            return
        if method == "server/discover":
            assert meta.get("io.modelcontextprotocol/protocolVersion") == "2026-07-28", meta
            ok({
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}},
                "instructions": "stateless instructions",
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "fake-stateless", "version": "1.0"}},
            })
            return
        if method == "tools/list":
            with open(count_file, "a") as handle:
                handle.write("1")
            assert meta.get("io.modelcontextprotocol/protocolVersion") == "2026-07-28", meta
            assert self.headers.get("Mcp-Method") == "tools/list"
            ok({"tools": [
                {
                    "name": "lookup",
                    "description": "Lookup with header",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"q": {"type": "string", "x-mcp-header": "X-Query"}},
                    },
                },
                {
                    "name": "broken",
                    "description": "Invalid header annotation",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"x": {"type": "object", "x-mcp-header": "X-Bad"}},
                    },
                },
            ]})
            return
        if method == "tools/call":
            assert self.headers.get("Mcp-Method") == "tools/call"
            assert self.headers.get("Mcp-Name") == "lookup"
            if self.headers.get("Mcp-Param-X-Query") != "needle":
                self.send_json({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "error": {"code": -32020, "message": "missing or wrong lookup header"},
                })
                return
            if "inputResponses" not in params:
                ok({
                    "resultType": "input_required",
                    "inputRequests": {"r1": {"method": "roots/list"}},
                    "requestState": "state-1",
                })
            else:
                assert params.get("requestState") == "state-1", params
                roots = params["inputResponses"]["r1"]["roots"]
                assert roots and roots[0]["uri"].startswith("file://"), roots
                ok({
                    "resultType": "complete",
                    "content": [{"type": "text", "text": "found needle"}],
                })
            return
        ok({})
    def do_DELETE(self):
        self.send_response(204)
        self.send_header("Content-Length", "0")
        self.end_headers()

server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(port_file, "w") as handle:
    handle.write(str(server.server_address[1]))
server.serve_forever()
"#,
        )
        .unwrap();
        let mut child = std::process::Command::new("python3")
            .arg(&script)
            .arg(&port_file)
            .arg(&count_file)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut port = None;
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&port_file)
                && let Ok(value) = text.trim().parse::<u16>()
            {
                port = Some(value);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let port = port.expect("fake stateless server did not start");
        let config = json!({
            "mcpServers": {
                "stateless": {
                    "url": format!("http://127.0.0.1:{port}/mcp"),
                    "exposure": "direct"
                }
            }
        });
        std::fs::write(
            config::user_config_path(&data_dir),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();

        let specs = tool_specs(&data_dir, &data_dir, &cwd);
        let names = specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["mcp__stateless__lookup"]);
        let first_snapshot = snapshot(&data_dir, &data_dir, &cwd);
        assert_eq!(first_snapshot.servers[0].state, StatusState::Connected);
        assert_eq!(
            first_snapshot.servers[0].instructions.as_deref(),
            Some("stateless instructions")
        );
        assert_eq!(
            first_snapshot.servers[0].server_info.as_deref(),
            Some("fake-stateless 1.0")
        );

        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data_dir,
            config_dir: &data_dir,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let result = execute_tool(
            "mcp__stateless__lookup",
            r#"{"q": "needle"}"#,
            &environment,
            None,
        )
        .unwrap();
        assert_eq!(result.output, "found needle");
        assert!(!result.is_error);

        // Dropping the live connection and reconnecting uses the cached tool
        // list when the negotiated capabilities and protocol match.
        assert!(
            snapshot(&data_dir, &data_dir, &cwd).servers[0]
                .capabilities
                .contains(&"tools".to_owned())
        );
        let server = find_server(&data_dir, &cwd, "stateless").unwrap();
        let key = server_key(&server, &cwd);
        forget_slot(&key, &lookup_slot(&key).unwrap());
        let cached_specs = tool_specs(&data_dir, &data_dir, &cwd);
        assert!(
            cached_specs
                .iter()
                .any(|spec| spec.name == "mcp__stateless__lookup")
        );
        assert_eq!(std::fs::read_to_string(&count_file).unwrap().len(), 1);
        let result = execute_tool(
            "mcp__stateless__lookup",
            r#"{"q": "needle"}"#,
            &environment,
            None,
        )
        .unwrap();
        assert_eq!(result.output, "found needle");
        assert!(!result.is_error);
        assert_eq!(
            std::fs::read_to_string(&count_file).unwrap().len(),
            1,
            "the first lookup after a cache hit must send the header without re-listing tools"
        );
        assert!(
            std::fs::read_dir(data_dir.join("cache").join("mcp"))
                .unwrap()
                .next()
                .is_some()
        );

        // An explicit reconnect refreshes the cached tools.
        reconnect(&data_dir, &data_dir, &cwd, "stateless").unwrap();
        assert_eq!(std::fs::read_to_string(&count_file).unwrap().len(), 2);

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn oauth_sign_in_refresh_and_logout_round_trip() {
        let directory = tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let port_file = directory.path().join("port");
        let script = directory.path().join("fake_oauth.py");
        std::fs::write(
            &script,
            r#"import json, sys, urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port_file = sys.argv[1]
port_holder = {}

def base():
    return f"http://127.0.0.1:{port_holder['port']}"

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *args):
        pass
    def send_json(self, value, status=200):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        if self.path == "/.well-known/oauth-protected-resource/mcp":
            self.send_json({
                "resource": base() + "/mcp",
                "authorization_servers": [base()],
                "scopes_supported": ["mcp:tools"],
            })
        elif self.path == "/.well-known/oauth-authorization-server":
            self.send_json({
                "issuer": base(),
                "authorization_endpoint": base() + "/authorize",
                "token_endpoint": base() + "/token",
                "registration_endpoint": base() + "/register",
                "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"],
                "scopes_supported": ["mcp:tools"],
            })
        else:
            self.send_json({"error": "not found"}, 404)
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b""
        if self.path == "/register":
            body = json.loads(raw or b"{}")
            self.send_json({"client_id": "client-1", "redirect_uris": body.get("redirect_uris", [])})
            return
        if self.path == "/token":
            form = urllib.parse.parse_qs(raw.decode())
            grant = form.get("grant_type", [""])[0]
            if grant == "authorization_code":
                assert form.get("code_verifier", [""])[0], form
                self.send_json({
                    "access_token": "access-1",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "refresh_token": "refresh-1",
                    "scope": "mcp:tools",
                })
            elif grant == "refresh_token":
                self.send_json({
                    "access_token": "access-2",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                    "refresh_token": "refresh-2",
                    "scope": "mcp:tools",
                })
            else:
                self.send_json({"error": "unsupported_grant_type"}, 400)
            return
        if self.path == "/mcp":
            msg = json.loads(raw or b"{}")
            method = msg.get("method")
            authorization = self.headers.get("Authorization")
            if authorization is None and method == "initialize":
                self.send_json({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "error": {"code": -32601, "message": "try server/discover"},
                })
                return
            if authorization != "Bearer access-2":
                body = b"unauthorized"
                self.send_response(401)
                self.send_header(
                    "WWW-Authenticate",
                    'Bearer resource_metadata="' + base() + '/.well-known/oauth-protected-resource/mcp", scope="mcp:tools"',
                )
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if method == "initialize":
                self.send_json({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "fake-oauth", "version": "1.0"},
                    },
                })
            elif method == "notifications/initialized":
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.end_headers()
            elif method == "tools/list":
                self.send_json({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {"tools": [{
                        "name": "ping",
                        "description": "Ping",
                        "inputSchema": {"type": "object", "properties": {}},
                    }]},
                })
            elif method == "tools/call":
                self.send_json({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {"content": [{"type": "text", "text": "pong"}]},
                })
            else:
                self.send_json({"jsonrpc": "2.0", "id": msg.get("id"), "result": {}})
            return
        self.send_json({"error": "not found"}, 404)
    def do_DELETE(self):
        self.send_response(204)
        self.send_header("Content-Length", "0")
        self.end_headers()

server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
port_holder["port"] = server.server_address[1]
with open(port_file, "w") as handle:
    handle.write(str(server.server_address[1]))
server.serve_forever()
"#,
        )
        .unwrap();
        let mut child = std::process::Command::new("python3")
            .arg(&script)
            .arg(&port_file)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut port = None;
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&port_file)
                && let Ok(value) = text.trim().parse::<u16>()
            {
                port = Some(value);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let port = port.expect("fake OAuth server did not start");
        let config = json!({
            "mcpServers": {
                "remote": {
                    "url": format!("http://127.0.0.1:{port}/mcp"),
                    "exposure": "direct"
                }
            }
        });
        std::fs::write(
            config::user_config_path(&data_dir),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();

        // Discovery hits 401 after initialize is rejected and records that sign-in is needed.
        assert!(tool_specs(&data_dir, &data_dir, &cwd).is_empty());
        let before = snapshot(&data_dir, &data_dir, &cwd);
        assert!(before.servers[0].oauth);
        let StatusState::NeedsAuth(challenge) = &before.servers[0].state else {
            panic!("expected needs-auth, got {:?}", before.servers[0].state);
        };
        assert!(
            challenge
                .resource_metadata_url
                .as_deref()
                .is_some_and(|url| url.ends_with("/.well-known/oauth-protected-resource/mcp"))
        );

        let challenge = challenge.clone();
        let server_config = find_server(&data_dir, &cwd, "remote").unwrap();
        let control = Arc::new(Mutex::new(oauth::SignInControl::default()));
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker_control = Arc::clone(&control);
        let worker_data = data_dir.clone();
        let handle = std::thread::spawn(move || {
            oauth::run_sign_in(
                &worker_data,
                &server_config,
                Some(challenge),
                oauth::SignInOptions {
                    open_browser: false,
                },
                worker_control,
                sender,
            );
        });
        let authorization_url = match receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("authorization URL event")
        {
            oauth::SignInEvent::AuthorizationUrl(url) => url,
            other => panic!("unexpected event: {other:?}"),
        };
        let url = url::Url::parse(&authorization_url).unwrap();
        let params = url
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let state = params.get("state").cloned().unwrap();
        let redirect_uri = params.get("redirect_uri").cloned().unwrap();
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("client-1")
        );
        assert_eq!(params.get("scope").map(String::as_str), Some("mcp:tools"));
        {
            let mut control = control.lock().unwrap();
            control.pasted_redirect = Some(format!("{redirect_uri}?code=test-code&state={state}"));
        }
        match receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("sign-in finished event")
        {
            oauth::SignInEvent::Finished(result) => {
                assert!(result.is_ok(), "sign-in failed: {result:?}");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        handle.join().unwrap();
        reconnect(&data_dir, &data_dir, &cwd, "remote").unwrap();

        // Connecting uses the stored access token, gets a 401 and refreshes it to access-2.
        let specs = tool_specs(&data_dir, &data_dir, &cwd);
        assert!(specs.iter().any(|spec| spec.name == "mcp__remote__ping"));
        let connected = snapshot(&data_dir, &data_dir, &cwd);
        assert_eq!(connected.servers[0].state, StatusState::Connected);
        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data_dir,
            config_dir: &data_dir,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let result = execute_tool("mcp__remote__ping", "{}", &environment, None).unwrap();
        assert_eq!(result.output, "pong");
        assert!(!result.is_error);

        let auth_text = std::fs::read_to_string(data_dir.join("mcp-auth.json")).unwrap();
        let auth: Value = serde_json::from_str(&auth_text).unwrap();
        let state = auth
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .as_object()
            .unwrap();
        assert_eq!(state["tokens"]["access_token"], "access-2");
        assert_eq!(state["tokens"]["refresh_token"], "refresh-2");
        assert!(
            state
                .get("discovery")
                .and_then(|discovery| discovery.get("authorizationServerMetadata"))
                .is_some()
        );

        assert!(logout(&data_dir, &data_dir, &cwd, "remote").unwrap());
        assert!(!logout(&data_dir, &data_dir, &cwd, "remote").unwrap());
        assert!(tool_specs(&data_dir, &data_dir, &cwd).is_empty());
        let after_logout = snapshot(&data_dir, &data_dir, &cwd);
        assert!(matches!(
            after_logout.servers[0].state,
            StatusState::NeedsAuth(_)
        ));

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn malformed_mcp_images_are_not_replayed_to_providers() {
        let directory = tempdir().unwrap();
        let result = json!({"content": [
            {"type":"image", "data":"not base64"},
            {"type":"resource", "resource":{"mimeType":"image/png", "blob":"YWJj"}}
        ]});
        let formatted = format_call_result(&result, directory.path());
        assert!(formatted.images.is_empty());
        assert_eq!(formatted.output.matches("Image omitted").count(), 2);
    }

    #[test]
    fn mcp_image_content_blocks_become_tool_images() {
        let directory = tempdir().unwrap();
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2,
            2,
            image::Rgba([255, 0, 0, 255]),
        ));
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        let tiny_png = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
        let result = json!({
            "content": [
                {"type": "text", "text": "screenshot attached"},
                {"type": "image", "mimeType": "image/png", "data": tiny_png}
            ]
        });
        let formatted = format_call_result(&result, directory.path());
        assert_eq!(formatted.output, "screenshot attached");
        assert!(!formatted.is_error);
        assert_eq!(formatted.images.len(), 1);
        assert_eq!(formatted.images[0].mime_type, "image/png");
        assert_eq!(formatted.images[0].data, tiny_png);
    }
    #[test]
    fn tool_name_and_description_overrides_apply_to_snapshot_catalog_and_calls() {
        let directory = tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_server_script(directory.path());
        let config = json!({
            "mcpServers": {
                "fake": {
                    "command": "python3",
                    "args": [script.to_string_lossy()],
                    "toolOverrides": {
                        "echo-text": {"name": "say", "description": "Say something"},
                        "sum": {"name": "add", "description": "Add the numbers"}
                    }
                }
            }
        });
        std::fs::write(
            config::user_config_path(&data_dir),
            serde_json::to_string_pretty(&config).unwrap(),
        )
        .unwrap();
        connect_all(&data_dir, &data_dir, &cwd);

        let before = snapshot(&data_dir, &data_dir, &cwd);
        assert_eq!(before.servers.len(), 1);
        let echo = &before.servers[0].tools[0];
        assert_eq!(echo.name, "echo-text");
        assert_eq!(echo.exposed_name, "mcp__fake__say");
        assert_eq!(echo.description, "Say something");
        let sum = &before.servers[0].tools[1];
        assert_eq!(sum.name, "sum");
        assert_eq!(sum.exposed_name, "mcp__fake__add");
        assert_eq!(sum.description, "Add the numbers");

        let specs = tool_specs(&data_dir, &data_dir, &cwd);
        let names = specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect::<Vec<_>>();
        assert!(names.contains(&"mcp__fake__say"));
        assert!(names.contains(&"mcp__fake__add"));
        assert_eq!(
            specs
                .iter()
                .find(|spec| spec.name == "mcp__fake__add")
                .unwrap()
                .description,
            "Add the numbers"
        );

        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data_dir,
            config_dir: &data_dir,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let result =
            execute_tool("mcp__fake__add", r#"{"a": 2, "b": 3}"#, &environment, None).unwrap();
        assert_eq!(result.output, "5");
        assert!(!result.is_error);

        set_tool_override(&data_dir, &cwd, "fake", "sum", None, None).unwrap();
        let after = snapshot(&data_dir, &data_dir, &cwd);
        let sum = &after.servers[0].tools[1];
        assert_eq!(sum.exposed_name, "mcp__fake__sum");
        assert_eq!(sum.description, "Add two numbers");

        set_tool_override_with_prefixes(
            &data_dir,
            &cwd,
            "fake",
            "sum",
            Some("add"),
            None,
            false,
            true,
        )
        .unwrap();
        let after = snapshot(&data_dir, &data_dir, &cwd);
        assert_eq!(after.servers[0].tools[1].exposed_name, "fake__add");
        let result = execute_tool("fake__add", r#"{"a": 2, "b": 3}"#, &environment, None).unwrap();
        assert_eq!(result.output, "5");
        assert!(!result.is_error);

        set_tool_prefixes(&data_dir, &cwd, "fake", "sum", false, false).unwrap();
        let after = snapshot(&data_dir, &data_dir, &cwd);
        assert_eq!(after.servers[0].tools[1].exposed_name, "add");
        let result = execute_tool("add", r#"{"a": 2, "b": 3}"#, &environment, None).unwrap();
        assert_eq!(result.output, "5");
        assert!(!result.is_error);

        set_tool_override(&data_dir, &cwd, "fake", "sum", None, None).unwrap();
        set_tool_prefixes(&data_dir, &cwd, "fake", "sum", false, true).unwrap();
        let after = snapshot(&data_dir, &data_dir, &cwd);
        assert_eq!(after.servers[0].tools[1].exposed_name, "fake__sum");
    }

    #[test]
    fn renamed_tools_are_callable_through_the_run_path() {
        use crate::{
            providers::ToolCall,
            tools::{RunTools, execute_batch},
        };
        use std::sync::atomic::AtomicBool;

        let directory = tempdir().unwrap();
        let data_dir = directory.path().join("data");
        let cwd = directory.path().join("project");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let script = write_server_script(directory.path());
        std::fs::write(
            config::user_config_path(&data_dir),
            json!({"mcpServers": {"fake": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "toolOverrides": {
                    "sum": {"name": "add"},
                    "echo-text": {"name": "shout", "mcpPrefix": false, "providerPrefix": false}
                }
            }}})
            .to_string(),
        )
        .unwrap();
        let environment = ToolEnvironment {
            cwd: &cwd,
            data_dir: &data_dir,
            config_dir: &data_dir,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let mut tools = RunTools::new(&data_dir, &data_dir, &cwd);
        let names = tools
            .specifications(&environment)
            .iter()
            .map(|spec| spec.name.clone())
            .collect::<Vec<_>>();
        assert!(names.contains(&"mcp__fake__add".to_owned()), "{names:?}");
        assert!(names.contains(&"shout".to_owned()), "{names:?}");
        let call = |name: &str, arguments: Value| ToolCall {
            id: String::new(),
            name: name.to_owned(),
            arguments: arguments.to_string(),
        };
        let results = execute_batch(
            &mut tools,
            &[
                call("mcp__fake__add", json!({"a": 2, "b": 3})),
                call("shout", json!({"text": "hi"})),
            ],
            &environment,
            &AtomicBool::new(false),
            &|_| {},
            &|_, _| {},
            &mut |_, _, _| {},
        );
        assert_eq!(
            results[0].0.output, "5",
            "{} / {}",
            results[0].0.output, results[0].0.is_error
        );
        assert_eq!(
            results[1].0.output, "hi",
            "{} / {}",
            results[1].0.output, results[1].0.is_error
        );
        assert!(!results[1].0.is_error);

        // One-off execution outside a run resolves the same exposed names.
        let mut one_off = crate::providers::ToolCall {
            id: String::new(),
            name: "shout".into(),
            arguments: json!({"text": "hi"}).to_string(),
        };
        let result = crate::tools::execute(&one_off, &environment);
        assert_eq!(result.output, "hi", "{}", result.output);
        one_off.name = "mcp__fake__add".into();
        one_off.arguments = json!({"a": 2, "b": 3}).to_string();
        let result = crate::tools::execute(&one_off, &environment);
        assert_eq!(result.output, "5", "{}", result.output);
    }
}
