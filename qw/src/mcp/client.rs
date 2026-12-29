//! Synchronous MCP client with stdio and streamable HTTP transports.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

use super::config::{
    OAuthConfig, ProtocolMode, ServerConfig, TransportConfig, expand_home, resolve_config_value,
};
use super::naming::server_tool_names;
use super::oauth::{self, OAuthRequiredError, parse_www_authenticate};

pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
pub const STATELESS_PROTOCOL_VERSION: &str = "2026-07-28";
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] = [
    LATEST_PROTOCOL_VERSION,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
const MAX_LIST_PAGES: usize = 1_000;
const MAX_STDERR_TAIL: usize = 4_096;
const ERROR_BODY_CHARS: usize = 500;
const CLOSE_STDIN_GRACE: Duration = Duration::from_millis(500);
const CLOSE_TERM_GRACE: Duration = Duration::from_millis(2_000);
const MAX_INPUT_ROUNDS: usize = 16;
const HEADER_MISMATCH_ERROR_CODE: i64 = -32020;
const STATELESS_ERROR_CODES: [i64; 3] = [HEADER_MISMATCH_ERROR_CODE, -32021, -32022];
const RESTART_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const INPUT_METHODS: [&str; 3] = ["tools/call", "resources/read", "prompts/get"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteTool {
    pub name: String,
    pub exposed_name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug)]
pub struct McpRpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for McpRpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "MCP error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for McpRpcError {}

#[derive(Debug)]
struct McpInitializeRejectedError {
    message: String,
    discover_timed_out: bool,
}

impl std::fmt::Display for McpInitializeRejectedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for McpInitializeRejectedError {}

#[derive(Debug)]
struct StatelessInitializeAnswered;

impl std::fmt::Display for StatelessInitializeAnswered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "MCP server answered initialize with the stateless protocol revision"
        )
    }
}

impl std::error::Error for StatelessInitializeAnswered {}

pub struct Client {
    transport: Transport,
    next_id: u64,
    protocol_version: String,
    timeout: Duration,
    server_name: String,
    server_info: Option<String>,
    instructions: Option<String>,
    server_capabilities: Value,
    stateless: bool,
    cwd: PathBuf,
    tool_headers: HashMap<String, Vec<(Vec<String>, String)>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Client")
            .field("protocol_version", &self.protocol_version)
            .field("server_name", &self.server_name)
            .finish()
    }
}

impl Client {
    pub fn connect(server: &ServerConfig, cwd: &Path, data_dir: &Path) -> Result<Self> {
        match connect_once(server, cwd, data_dir, server.protocol) {
            Ok(client) => Ok(client),
            Err(error) => {
                if server.protocol == ProtocolMode::Auto
                    && !server.transport.is_http()
                    && error
                        .downcast_ref::<McpInitializeRejectedError>()
                        .is_some_and(|rejected| !rejected.discover_timed_out)
                {
                    // Some stdio servers that only speak the stateless revision exit
                    // or refuse the process after rejecting `initialize`. Start once more.
                    let retry = connect_once(server, cwd, data_dir, ProtocolMode::Stateless);
                    return match retry {
                        Ok(client) => Ok(client),
                        Err(_) => Err(error),
                    };
                }
                Err(error)
            }
        }
    }

    pub fn server_info(&self) -> Option<&str> {
        self.server_info.as_deref()
    }

    pub fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }

    pub fn has_tools_capability(&self) -> bool {
        self.server_capabilities.get("tools").is_some()
    }

    pub fn has_resources_capability(&self) -> bool {
        self.server_capabilities.get("resources").is_some()
    }

    pub fn is_stateless(&self) -> bool {
        self.stateless
    }

    pub fn capabilities(&self) -> &Value {
        &self.server_capabilities
    }

    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    pub fn request(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancelled: Option<&AtomicBool>,
        retry: bool,
    ) -> Result<Value> {
        self.request_with_headers(method, params, timeout, cancelled, retry, &[])
    }

    fn request_with_headers(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancelled: Option<&AtomicBool>,
        retry: bool,
        headers: &[(String, String)],
    ) -> Result<Value> {
        if !self.stateless {
            return self.request_raw(method, params, timeout, cancelled, retry, headers);
        }
        let mut input: Option<Map<String, Value>> = None;
        for round in 0..MAX_INPUT_ROUNDS {
            let mut combined = match &params {
                Some(Value::Object(object)) => object.clone(),
                Some(_) => bail!("MCP {method} params must be an object"),
                None => Map::new(),
            };
            if let Some(input) = &input {
                for (key, value) in input {
                    combined.insert(key.clone(), value.clone());
                }
            }
            let combined = if combined.is_empty() && params.is_none() && input.is_none() {
                None
            } else {
                Some(Value::Object(combined))
            };
            let result = self.request_raw(method, combined, timeout, cancelled, retry, headers)?;
            match read_stateless_result(method, &result)? {
                StatelessResult::Complete(result) => return Ok(result),
                StatelessResult::InputRequired {
                    input_requests,
                    request_state,
                } => {
                    if round + 1 >= MAX_INPUT_ROUNDS {
                        bail!("MCP {method} still asks for input after {MAX_INPUT_ROUNDS} rounds");
                    }
                    let responses = self.answer_input_requests(&input_requests, cancelled)?;
                    let mut next = Map::new();
                    next.insert("inputResponses".into(), Value::Object(responses));
                    if let Some(request_state) = request_state {
                        next.insert("requestState".into(), Value::String(request_state));
                    }
                    input = Some(next);
                }
            }
        }
        bail!("MCP {method} still asks for input after {MAX_INPUT_ROUNDS} rounds")
    }

    fn request_raw(
        &mut self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancelled: Option<&AtomicBool>,
        retry: bool,
        extra_headers: &[(String, String)],
    ) -> Result<Value> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let params = if self.stateless {
            Some(with_stateless_meta(
                params,
                &self.client_info(),
                &self.client_capabilities(),
            ))
        } else {
            params
        };
        let mut headers = Vec::<(String, String)>::new();
        if self.stateless {
            for (name, value) in extra_headers {
                set_header(&mut headers, name, value);
            }
            for (name, value) in standard_request_headers(method, params.as_ref()) {
                set_header(&mut headers, &name, &value);
            }
        }
        match &mut self.transport {
            Transport::Stdio(transport) => {
                transport.request(id, method, params, timeout, cancelled)
            }
            Transport::Http(transport) => {
                transport.request(id, method, params, timeout, cancelled, retry, &headers)
            }
        }
    }

    fn client_info(&self) -> Value {
        json!({
            "name": "qw",
            "version": env!("CARGO_PKG_VERSION"),
        })
    }

    fn client_capabilities(&self) -> Value {
        json!({ "roots": {} })
    }

    fn workspace_roots(&self) -> Value {
        let uri = Url::from_directory_path(&self.cwd)
            .map(|url| url.to_string())
            .unwrap_or_else(|_| format!("file://{}", self.cwd.display()));
        let name = self
            .cwd
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("/");
        json!({ "roots": [{ "uri": uri, "name": name }] })
    }

    fn answer_input_requests(
        &self,
        requests: &Value,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Map<String, Value>> {
        let Some(object) = requests.as_object() else {
            bail!("Invalid input requests in MCP result");
        };
        let mut responses = Map::new();
        for (key, request) in object {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                bail!("MCP request cancelled");
            }
            let Some(request) = request.as_object() else {
                bail!("Invalid input request in MCP result");
            };
            let method = request
                .get("method")
                .and_then(Value::as_str)
                .context("Invalid input request in MCP result: missing method")?;
            let response = match method {
                "roots/list" => self.workspace_roots(),
                "ping" => json!({}),
                other => bail!("MCP server asked for input this client does not provide: {other}"),
            };
            responses.insert(key.clone(), response);
        }
        Ok(responses)
    }

    pub fn notify(&mut self, method: &str, params: Option<Value>, timeout: Duration) -> Result<()> {
        match &mut self.transport {
            Transport::Stdio(transport) => transport.notify(method, params),
            Transport::Http(transport) => transport.notify(method, params, timeout),
        }
    }

    pub fn list_tools(&mut self, cancelled: Option<&AtomicBool>) -> Result<Vec<RemoteTool>> {
        let mut raw_tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut cursors = HashSet::new();
        for page in 1..=MAX_LIST_PAGES {
            let params = cursor.as_ref().map(|cursor| json!({ "cursor": cursor }));
            let result = self.request("tools/list", params, self.timeout, cancelled, true)?;
            let object = result
                .as_object()
                .context("Invalid MCP tools/list result: expected an object")?;
            let tools = object
                .get("tools")
                .and_then(Value::as_array)
                .context("Invalid MCP tools/list result: missing tools")?;
            for tool in tools {
                let tool_object = tool
                    .as_object()
                    .context("Invalid entry in MCP tools/list result")?;
                let name = tool_object
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .context("Invalid entry in MCP tools/list result: missing name")?;
                let input_schema = tool_object
                    .get("inputSchema")
                    .filter(|schema| schema.is_object())
                    .cloned()
                    .context("Invalid entry in MCP tools/list result: missing inputSchema")?;
                let description = tool_object
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|description| !description.trim().is_empty())
                    .or_else(|| tool_object.get("title").and_then(Value::as_str))
                    .unwrap_or(name)
                    .to_owned();
                raw_tools.push((name.to_owned(), description, input_schema));
            }
            let Some(next) = next_tool_cursor(object, page)? else {
                break;
            };
            if !cursors.insert(next.clone()) {
                bail!("MCP tools/list returned duplicate cursor: {next}");
            }
            cursor = Some(next);
        }

        self.tool_headers.clear();
        raw_tools.retain(|(name, _, schema)| self.bind_tool_headers(name, schema));

        let names = raw_tools
            .iter()
            .map(|(name, _, _)| name.clone())
            .collect::<Vec<_>>();
        let exposed = server_tool_names(&self.server_name, &names);
        Ok(raw_tools
            .into_iter()
            .map(|(name, description, input_schema)| RemoteTool {
                exposed_name: exposed.get(&name).cloned().unwrap_or_else(|| name.clone()),
                name,
                description,
                input_schema,
            })
            .collect())
    }

    pub(super) fn restore_tool_headers(&mut self, tools: &mut Vec<RemoteTool>) {
        self.tool_headers.clear();
        tools.retain(|tool| self.bind_tool_headers(&tool.name, &tool.input_schema));
    }

    fn bind_tool_headers(&mut self, name: &str, schema: &Value) -> bool {
        if !self.stateless || !self.transport.is_http() {
            return true;
        }
        let Ok(bindings) = tool_header_bindings(schema) else {
            // Tools with invalid x-mcp-header annotations are excluded.
            return false;
        };
        if !bindings.is_empty() {
            self.tool_headers.insert(name.to_owned(), bindings);
        }
        true
    }

    pub fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Value> {
        let params = json!({ "name": name, "arguments": arguments.clone() });
        for attempt in 0..2 {
            let headers = if self.stateless && self.transport.is_http() {
                self.tool_headers
                    .get(name)
                    .map(|bindings| tool_param_headers(bindings, &arguments))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            match self.request_with_headers(
                "tools/call",
                Some(params.clone()),
                self.timeout,
                cancelled,
                false,
                &headers,
            ) {
                Ok(result) => return Ok(result),
                Err(error)
                    if attempt == 0
                        && self.stateless
                        && error
                            .downcast_ref::<McpRpcError>()
                            .is_some_and(|error| error.code == HEADER_MISMATCH_ERROR_CODE) =>
                {
                    self.list_tools(cancelled)?;
                }
                Err(error) => return Err(error),
            }
        }
        bail!("MCP tool {name} failed after re-listing tools")
    }
}

// Never publish or cache an incomplete catalog as a successful discovery.
fn next_tool_cursor(object: &Map<String, Value>, page: usize) -> Result<Option<String>> {
    let next = match object.get("nextCursor") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(next)) if next.is_empty() => return Ok(None),
        Some(Value::String(next)) => next,
        Some(_) => bail!("Invalid MCP tools/list result: nextCursor must be a string"),
    };
    if page >= MAX_LIST_PAGES {
        bail!("MCP tools/list exceeded {MAX_LIST_PAGES} pages");
    }
    Ok(Some(next.clone()))
}

fn connect_once(
    server: &ServerConfig,
    cwd: &Path,
    data_dir: &Path,
    protocol: ProtocolMode,
) -> Result<Client> {
    let timeout = server.timeout;
    let transport = match &server.transport {
        TransportConfig::Stdio { .. } => {
            Transport::Stdio(StdioTransport::start(server, cwd, timeout, protocol)?)
        }
        TransportConfig::Http { .. } => Transport::Http(HttpTransport::new(server, data_dir)?),
    };
    let mut client = Client {
        transport,
        next_id: 1,
        protocol_version: LATEST_PROTOCOL_VERSION.to_owned(),
        timeout,
        server_name: server.name.clone(),
        server_info: None,
        instructions: None,
        server_capabilities: json!({}),
        stateless: false,
        cwd: cwd.to_owned(),
        tool_headers: HashMap::new(),
    };
    if protocol == ProtocolMode::Stateless {
        let discover_timeout = if server.protocol == ProtocolMode::Auto {
            timeout.min(RESTART_CONNECT_TIMEOUT)
        } else {
            timeout
        };
        discover_stateless(&mut client, discover_timeout)?;
        return Ok(client);
    }
    match initialize(&mut client, timeout) {
        Ok(()) => Ok(client),
        Err(error) => {
            let Some(kind) = initialize_rejection(&error) else {
                return Err(error);
            };
            match discover_stateless(&mut client, timeout) {
                Ok(()) => Ok(client),
                Err(discover_error) => {
                    if discover_error.is::<OAuthRequiredError>() {
                        return Err(discover_error);
                    }
                    let answered = discover_error.downcast_ref::<McpRpcError>().is_some();
                    let connection_lost = is_connection_lost(&discover_error);
                    if kind == RejectionKind::Stateless && !answered && !connection_lost {
                        return Err(discover_error);
                    }
                    let message = if kind == RejectionKind::Stateless && answered {
                        discover_error.to_string()
                    } else {
                        error.to_string()
                    };
                    let discover_timed_out = discover_error.to_string().contains("timed out");
                    Err(anyhow::Error::new(McpInitializeRejectedError {
                        message,
                        discover_timed_out,
                    }))
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RejectionKind {
    Stateless,
    Unknown,
}

fn initialize_rejection(error: &anyhow::Error) -> Option<RejectionKind> {
    if error
        .downcast_ref::<StatelessInitializeAnswered>()
        .is_some()
    {
        return Some(RejectionKind::Stateless);
    }
    let rpc_error = error.downcast_ref::<McpRpcError>()?;
    Some(if STATELESS_ERROR_CODES.contains(&rpc_error.code) {
        RejectionKind::Stateless
    } else {
        RejectionKind::Unknown
    })
}

fn is_connection_lost(error: &anyhow::Error) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("connection closed") || text.contains("connection lost")
}

fn initialize(client: &mut Client, timeout: Duration) -> Result<()> {
    let result = client.request_raw(
        "initialize",
        Some(json!({
            "protocolVersion": LATEST_PROTOCOL_VERSION,
            "capabilities": client.client_capabilities(),
            "clientInfo": client.client_info(),
        })),
        timeout,
        None,
        true,
        &[],
    )?;
    let object = result
        .as_object()
        .context("Invalid MCP initialize result: expected an object")?;
    let version = object
        .get("protocolVersion")
        .and_then(Value::as_str)
        .context("Invalid MCP initialize result: missing protocolVersion")?;
    if version == STATELESS_PROTOCOL_VERSION {
        return Err(anyhow::Error::new(StatelessInitializeAnswered));
    }
    if !SUPPORTED_PROTOCOL_VERSIONS.contains(&version) {
        bail!("MCP server selected unsupported protocol version {version}");
    }
    let capabilities = object
        .get("capabilities")
        .filter(|capabilities| capabilities.is_object())
        .cloned()
        .context("Invalid MCP initialize result: missing capabilities")?;
    let info = object
        .get("serverInfo")
        .and_then(Value::as_object)
        .context("Invalid MCP initialize result: missing serverInfo")?;
    let name = info
        .get("name")
        .and_then(Value::as_str)
        .context("Invalid MCP initialize result: missing serverInfo.name")?;
    let info_version = info
        .get("version")
        .and_then(Value::as_str)
        .context("Invalid MCP initialize result: missing serverInfo.version")?;
    if let Some(instructions) = object.get("instructions")
        && !instructions.is_string()
    {
        bail!("Invalid MCP initialize result: instructions must be a string");
    }
    client.protocol_version = version.to_owned();
    client.transport.set_protocol_version(version);
    client.server_info = Some(format!("{name} {info_version}"));
    client.instructions = object
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::to_owned);
    client.server_capabilities = capabilities;
    client.notify("notifications/initialized", None, timeout)?;
    Ok(())
}

fn discover_stateless(client: &mut Client, timeout: Duration) -> Result<()> {
    client.stateless = true;
    client.protocol_version = STATELESS_PROTOCOL_VERSION.to_owned();
    client.transport.set_stateless(true);
    client
        .transport
        .set_protocol_version(STATELESS_PROTOCOL_VERSION);
    let result = client.request_raw("server/discover", None, timeout, None, true, &[])?;
    let object = result
        .as_object()
        .context("Invalid MCP server/discover result")?;
    let versions = object
        .get("supportedVersions")
        .and_then(Value::as_array)
        .context("Invalid MCP server/discover result: missing supportedVersions")?;
    if versions.iter().any(|version| !version.is_string()) {
        bail!("Invalid MCP server/discover result: supportedVersions");
    }
    if !versions
        .iter()
        .any(|version| version.as_str() == Some(STATELESS_PROTOCOL_VERSION))
    {
        bail!(
            "MCP server supports none of this client's protocol versions: {}",
            versions
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let capabilities = object
        .get("capabilities")
        .filter(|capabilities| capabilities.is_object())
        .cloned()
        .context("Invalid MCP server/discover result: missing capabilities")?;
    if let Some(instructions) = object.get("instructions")
        && !instructions.is_string()
    {
        bail!("Invalid MCP server/discover result: instructions must be a string");
    }
    let server_info = object
        .get("_meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("io.modelcontextprotocol/serverInfo"))
        .and_then(Value::as_object)
        .and_then(|info| {
            let name = info.get("name")?.as_str()?;
            let version = info.get("version")?.as_str()?;
            Some(format!("{name} {version}"))
        });
    client.server_info = server_info;
    client.instructions = object
        .get("instructions")
        .and_then(Value::as_str)
        .map(str::to_owned);
    client.server_capabilities = capabilities;
    Ok(())
}

enum StatelessResult {
    Complete(Value),
    InputRequired {
        input_requests: Value,
        request_state: Option<String>,
    },
}

fn read_stateless_result(method: &str, value: &Value) -> Result<StatelessResult> {
    let Some(object) = value.as_object() else {
        bail!("Invalid MCP {method} result");
    };
    let result_type = object.get("resultType");
    let Some(result_type) = result_type else {
        return Ok(StatelessResult::Complete(value.clone()));
    };
    let Some(result_type) = result_type.as_str() else {
        bail!("Unsupported MCP {method} result type: {result_type}");
    };
    if result_type == "complete" {
        return Ok(StatelessResult::Complete(value.clone()));
    }
    if result_type != "input_required" {
        bail!("Unsupported MCP {method} result type: {result_type}");
    }
    if !INPUT_METHODS.contains(&method) {
        bail!("MCP {method} result asks for input, which it may not");
    }
    let input_requests = object
        .get("inputRequests")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Some(input_requests) = input_requests.as_object() {
        for request in input_requests.values() {
            let Some(request) = request.as_object() else {
                bail!("Invalid input requests in MCP {method} result");
            };
            if request.get("method").and_then(Value::as_str).is_none()
                || request
                    .get("params")
                    .is_some_and(|params| !params.is_object() && !params.is_null())
            {
                bail!("Invalid input requests in MCP {method} result");
            }
        }
    } else {
        bail!("Invalid input requests in MCP {method} result");
    }
    let request_state = match object.get("requestState") {
        Some(Value::String(state)) => Some(state.clone()),
        Some(Value::Null) | None => None,
        Some(_) => bail!("Invalid requestState in MCP {method} result"),
    };
    if !object.contains_key("inputRequests") && request_state.is_none() {
        bail!(
            "MCP {method} result requires input but names neither input requests nor request state"
        );
    }
    Ok(StatelessResult::InputRequired {
        input_requests,
        request_state,
    })
}

fn with_stateless_meta(params: Option<Value>, client_info: &Value, capabilities: &Value) -> Value {
    let mut object = match params {
        Some(Value::Object(object)) => object,
        _ => Map::new(),
    };
    let mut meta = match object.remove("_meta") {
        Some(Value::Object(meta)) => meta,
        _ => Map::new(),
    };
    meta.insert(
        "io.modelcontextprotocol/protocolVersion".into(),
        Value::String(STATELESS_PROTOCOL_VERSION.into()),
    );
    meta.insert(
        "io.modelcontextprotocol/clientInfo".into(),
        client_info.clone(),
    );
    meta.insert(
        "io.modelcontextprotocol/clientCapabilities".into(),
        capabilities.clone(),
    );
    object.insert("_meta".into(), Value::Object(meta));
    Value::Object(object)
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    let lower = name.to_ascii_lowercase();
    if let Some(existing) = headers
        .iter_mut()
        .find(|(existing, _)| existing.to_ascii_lowercase() == lower)
    {
        existing.1 = value.to_owned();
    } else {
        headers.push((name.to_owned(), value.to_owned()));
    }
}

fn standard_request_headers(method: &str, params: Option<&Value>) -> Vec<(String, String)> {
    let mut headers = vec![("Mcp-Method".to_owned(), method.to_owned())];
    let name = match method {
        "resources/read" => params
            .and_then(|params| params.get("uri"))
            .and_then(Value::as_str),
        "tools/call" | "prompts/get" => params
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str),
        _ => None,
    };
    if let Some(name) = name {
        headers.push(("Mcp-Name".to_owned(), encode_header_value(name)));
    }
    headers
}

fn encode_header_value(value: &str) -> String {
    let plain = value.trim() == value
        && !(value.starts_with("=?base64?") && value.ends_with("?="))
        && value
            .chars()
            .all(|character| ('\u{20}'..='\u{7e}').contains(&character));
    if plain {
        value.to_owned()
    } else {
        format!("=?base64?{}?=", BASE64.encode(value.as_bytes()))
    }
}

fn tool_header_bindings(schema: &Value) -> std::result::Result<Vec<(Vec<String>, String)>, String> {
    const MAX_SCHEMA_DEPTH: usize = 64;
    const DATA_KEYWORDS: [&str; 4] = ["const", "default", "enum", "examples"];
    let mut bindings = Vec::new();
    let mut seen = Vec::<String>::new();
    let mut problem = None;
    fn read_annotation(
        schema: &Value,
        seen: &mut Vec<String>,
    ) -> std::result::Result<String, String> {
        let Some(header) = schema.get("x-mcp-header").and_then(Value::as_str) else {
            return Err("x-mcp-header must be a non-empty string".into());
        };
        if header.is_empty() {
            return Err("x-mcp-header must be a non-empty string".into());
        }
        if !header.chars().all(is_header_token_char) {
            return Err(format!("\"{header}\" is not a valid header name"));
        }
        if seen
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(header))
        {
            return Err(format!("\"{header}\" is not unique"));
        }
        let types = match schema.get("type") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .filter(|item| *item != "null")
                .collect::<Vec<_>>(),
            Some(Value::String(item)) => vec![item.as_str()],
            _ => Vec::new(),
        };
        if types.len() != 1 || !matches!(types[0], "string" | "integer" | "boolean") {
            return Err(format!(
                "\"{header}\" must be on a string, integer, or boolean property"
            ));
        }
        seen.push(header.to_owned());
        Ok(header.to_owned())
    }
    fn visit(
        schema: &Value,
        path: Option<&Vec<String>>,
        depth: usize,
        bindings: &mut Vec<(Vec<String>, String)>,
        seen: &mut Vec<String>,
        problem: &mut Option<String>,
    ) {
        if problem.is_some() || depth > MAX_SCHEMA_DEPTH {
            return;
        }
        if let Some(items) = schema.as_array() {
            for item in items {
                visit(item, None, depth + 1, bindings, seen, problem);
            }
            return;
        }
        let Some(object) = schema.as_object() else {
            return;
        };
        if object.contains_key("x-mcp-header") {
            let Some(path) = path else {
                *problem = Some("x-mcp-header outside of nested properties".into());
                return;
            };
            match read_annotation(schema, seen) {
                Ok(header) => bindings.push((path.clone(), header)),
                Err(error) => {
                    *problem = Some(error);
                    return;
                }
            }
        }
        for (key, value) in object {
            if key == "properties"
                && path.is_some()
                && let Some(properties) = value.as_object()
            {
                for (name, property) in properties {
                    let mut child_path = path.cloned().unwrap_or_default();
                    child_path.push(name.clone());
                    visit(
                        property,
                        Some(&child_path),
                        depth + 1,
                        bindings,
                        seen,
                        problem,
                    );
                }
            } else if key != "x-mcp-header" && !DATA_KEYWORDS.contains(&key.as_str()) {
                visit(value, None, depth + 1, bindings, seen, problem);
            }
        }
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            visit(
                property,
                Some(&vec![name.clone()]),
                1,
                &mut bindings,
                &mut seen,
                &mut problem,
            );
        }
    }
    if let Some(object) = schema.as_object() {
        for (key, value) in object {
            if key == "x-mcp-header" {
                problem.get_or_insert_with(|| "x-mcp-header on the schema root".into());
            } else if key != "properties" && !DATA_KEYWORDS.contains(&key.as_str()) {
                visit(value, None, 1, &mut bindings, &mut seen, &mut problem);
            }
        }
    }
    if let Some(problem) = problem {
        return Err(problem);
    }
    Ok(bindings)
}

fn is_header_token_char(character: char) -> bool {
    character.is_ascii_alphanumeric()
        || matches!(
            character,
            '!' | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '*'
                | '+'
                | '-'
                | '.'
                | '^'
                | '_'
                | '`'
                | '|'
                | '~'
        )
}

fn tool_param_headers(
    bindings: &[(Vec<String>, String)],
    arguments: &Value,
) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    for (path, header) in bindings {
        let mut value = arguments;
        for key in path {
            match value.get(key) {
                Some(next) => value = next,
                None => {
                    value = &Value::Null;
                    break;
                }
            }
        }
        let encoded = match value {
            Value::String(text) => Some(encode_header_value(text)),
            Value::Bool(flag) => Some(flag.to_string()),
            Value::Number(number) => number
                .as_i64()
                .map(|value| value.to_string())
                .or_else(|| number.as_u64().map(|value| value.to_string()))
                .or_else(|| {
                    number
                        .as_f64()
                        .filter(|value| value.fract() == 0.0)
                        .map(|value| format!("{}", value as i64))
                }),
            _ => None,
        };
        if let Some(encoded) = encoded {
            headers.push((format!("Mcp-Param-{header}"), encoded));
        }
    }
    headers
}

impl Drop for Client {
    fn drop(&mut self) {
        self.transport.close();
    }
}

#[allow(clippy::large_enum_variant)]
enum Transport {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

impl Transport {
    fn set_protocol_version(&mut self, version: &str) {
        if let Transport::Http(transport) = self {
            transport.protocol_version = Some(version.to_owned());
        }
    }

    fn set_stateless(&mut self, value: bool) {
        if let Transport::Http(transport) = self {
            transport.stateless = value;
            if value {
                transport.session_id = None;
            }
        }
    }

    fn is_http(&self) -> bool {
        matches!(self, Transport::Http(_))
    }

    fn close(&mut self) {
        match self {
            Transport::Stdio(transport) => transport.close(),
            Transport::Http(transport) => transport.close(),
        }
    }
}

fn parse_response(message: &Value) -> Result<Value> {
    if let Some(error) = message.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(anyhow::Error::new(McpRpcError {
            code,
            message: text.to_owned(),
        }));
    }
    message
        .get("result")
        .cloned()
        .context("Invalid MCP response: missing result or error")
}

fn parse_json_rpc_error_in(body: &str) -> Option<McpRpcError> {
    let value: Value = serde_json::from_str(body).ok()?;
    let object = value.as_object()?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return None;
    }
    let error = object.get("error")?.as_object()?;
    let code = error.get("code")?.as_i64()?;
    let message = error.get("message")?.as_str()?.to_owned();
    Some(McpRpcError { code, message })
}

fn response_matches(message: &Value, id: u64) -> bool {
    if message.get("method").is_some() {
        return false;
    }
    match message.get("id") {
        Some(Value::Number(number)) => number.as_u64() == Some(id),
        Some(Value::String(text)) => text.parse::<u64>().ok() == Some(id),
        _ => false,
    }
}

fn server_request_response(message: &Value) -> Option<Value> {
    let method = message.get("method")?.as_str()?;
    let id = message.get("id")?.clone();
    if id.is_null() {
        return None;
    }
    Some(match method {
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "roots/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "roots": [] } }),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}"),
            }
        }),
    })
}

struct StdioTransport {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    receiver: Receiver<Value>,
    stderr: Arc<Mutex<String>>,
}

impl StdioTransport {
    fn start(
        server: &ServerConfig,
        cwd: &Path,
        _timeout: Duration,
        _protocol: ProtocolMode,
    ) -> Result<Self> {
        let TransportConfig::Stdio {
            command,
            args,
            env,
            cwd: configured_cwd,
        } = &server.transport
        else {
            bail!("not a stdio MCP server");
        };
        let mut resolved_env = BTreeMap::new();
        for (name, value) in env {
            let resolved = resolve_config_value(value, env)
                .map_err(|error| anyhow!("environment variable {name}: {error}"))?;
            resolved_env.insert(name.clone(), resolved);
        }
        let mut resolved_args = Vec::with_capacity(args.len());
        for arg in args {
            let expanded = if arg.starts_with("~/") || arg == "~" {
                expand_home(arg).to_string_lossy().into_owned()
            } else {
                arg.clone()
            };
            resolved_args.push(expanded);
        }
        let command_path = if command.starts_with("~/") || command == "~" {
            expand_home(command)
        } else {
            PathBuf::from(command)
        };
        let workdir = match configured_cwd {
            Some(value) => {
                let expanded = if value.starts_with("~/") || value == "~" {
                    expand_home(value)
                } else {
                    PathBuf::from(value)
                };
                if expanded.is_absolute() {
                    expanded
                } else {
                    cwd.join(expanded)
                }
            }
            None => cwd.to_owned(),
        };
        let mut builder = Command::new(command_path);
        builder
            .args(resolved_args)
            .current_dir(workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in resolved_env {
            builder.env(name, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            builder.process_group(0);
        }
        let mut child = builder
            .spawn()
            .with_context(|| format!("failed to start MCP server {}", server.name))?;
        let stdin = child.stdin.take().context("MCP server stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .context("MCP server stdout unavailable")?;
        let stderr_pipe = child
            .stderr
            .take()
            .context("MCP server stderr unavailable")?;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(message) = serde_json::from_str::<Value>(trimmed)
                    && sender.send(message).is_err()
                {
                    break;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let stderr_reader = Arc::clone(&stderr);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr_pipe);
            let mut buffer = [0_u8; 1024];
            while let Ok(read) = reader.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&buffer[..read]);
                if let Ok(mut tail) = stderr_reader.lock() {
                    tail.push_str(&text);
                    if tail.len() > MAX_STDERR_TAIL * 2 {
                        let mut start = tail.len() - MAX_STDERR_TAIL;
                        while start < tail.len() && !tail.is_char_boundary(start) {
                            start += 1;
                        }
                        *tail = tail[start..].to_owned();
                    }
                }
            }
        });
        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
            receiver,
            stderr,
        })
    }

    fn write_message(&mut self, message: &Value) -> Result<()> {
        let payload = format!("{}\n", message);
        let stdin = self.stdin.as_mut().context("MCP connection closed")?;
        stdin
            .write_all(payload.as_bytes())
            .and_then(|()| stdin.flush())
            .context("failed to write to MCP server")?;
        Ok(())
    }

    fn stderr_suffix(&self) -> String {
        let Ok(tail) = self.stderr.lock() else {
            return String::new();
        };
        let text = tail.trim();
        if text.is_empty() {
            String::new()
        } else {
            format!("\nstderr: {text}")
        }
    }

    fn request(
        &mut self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Value> {
        let mut message = json!({ "jsonrpc": "2.0", "id": id, "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        // A tool may have been cancelled while queued behind another call.
        // Once written, even a request whose response we ignore can have side effects.
        if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            bail!("MCP request cancelled");
        }
        self.write_message(&message)
            .map_err(|error| anyhow!("{error}{}", self.stderr_suffix()))?;
        let deadline = Instant::now() + timeout;
        loop {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                bail!("MCP request cancelled");
            }
            let now = Instant::now();
            if now >= deadline {
                bail!("MCP request timed out after {}s", timeout.as_secs_f64());
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            match self.receiver.recv_timeout(wait) {
                Ok(message) => {
                    if response_matches(&message, id) {
                        return parse_response(&message);
                    }
                    if let Some(response) = server_request_response(&message) {
                        let _ = self.write_message(&response);
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("MCP connection closed{}", self.stderr_suffix());
                }
            }
        }
    }

    fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        let mut message = json!({ "jsonrpc": "2.0", "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        self.write_message(&message)
    }

    fn close(&mut self) {
        self.stdin.take();
        let Some(mut child) = self.child.take() else {
            return;
        };
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if started.elapsed() < CLOSE_STDIN_GRACE => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        kill_process_group(child.id(), "TERM");
        let terminated = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if terminated.elapsed() < CLOSE_TERM_GRACE => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        kill_process_group(child.id(), "KILL");
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.close();
    }
}

fn kill_process_group(pid: u32, signal: &str) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(format!("-{pid}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, signal);
    }
}

struct HttpTransport {
    url: String,
    headers: Vec<(String, String)>,
    session_id: Option<String>,
    protocol_version: Option<String>,
    stateless: bool,
    data_dir: PathBuf,
    server_name: String,
    auth_provider: Option<String>,
    oauth: Option<OAuthConfig>,
    agent: ureq::Agent,
}

struct AttemptError {
    retryable: bool,
    error: anyhow::Error,
}

impl AttemptError {
    fn fatal(error: impl Into<anyhow::Error>) -> Self {
        Self {
            retryable: false,
            error: error.into(),
        }
    }

    fn retryable(error: anyhow::Error) -> Self {
        Self {
            retryable: true,
            error,
        }
    }
}

impl HttpTransport {
    fn new(server: &ServerConfig, data_dir: &Path) -> Result<Self> {
        let TransportConfig::Http {
            url,
            headers,
            auth_provider,
            ..
        } = &server.transport
        else {
            bail!("not an HTTP MCP server");
        };
        let mut resolved_headers = Vec::with_capacity(headers.len());
        let empty = BTreeMap::new();
        for (name, value) in headers {
            let resolved = resolve_config_value(value, &empty)
                .map_err(|error| anyhow!("header {name}: {error}"))?;
            if resolved
                .bytes()
                .any(|byte| byte.is_ascii_control() && byte != b'\t')
            {
                bail!("invalid control character in MCP header {name}");
            }
            resolved_headers.push((name.clone(), resolved));
        }
        Ok(Self {
            url: url.clone(),
            headers: resolved_headers,
            session_id: None,
            protocol_version: None,
            stateless: false,
            data_dir: data_dir.to_owned(),
            server_name: server.name.clone(),
            auth_provider: auth_provider.clone(),
            oauth: server.transport.oauth_settings(),
            agent: super::http_agent(),
        })
    }

    fn build_request(
        &self,
        timeout: Duration,
        extra_headers: &[(String, String)],
        token: Option<&str>,
    ) -> Result<ureq::Request, AttemptError> {
        let mut request = self
            .agent
            .post(&self.url)
            .timeout(timeout)
            .set("Accept", "application/json, text/event-stream")
            .set("Content-Type", "application/json");
        for (name, value) in &self.headers {
            request = request.set(name, value);
        }
        for (name, value) in extra_headers {
            request = request.set(name, value);
        }
        if !self.stateless
            && let Some(session) = &self.session_id
        {
            request = request.set("Mcp-Session-Id", session);
        }
        if let Some(version) = &self.protocol_version {
            request = request.set("MCP-Protocol-Version", version);
        }
        if let Some(provider) = &self.auth_provider {
            let Some(token) = crate::providers::access_token(&self.data_dir, provider) else {
                return Err(AttemptError::fatal(anyhow!(
                    "MCP server needs /providers login for {provider}"
                )));
            };
            request = request.set("Authorization", &format!("Bearer {token}"));
        } else if let Some(token) = token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        Ok(request)
    }

    fn post_once(
        &self,
        body: &str,
        timeout: Duration,
        extra_headers: &[(String, String)],
    ) -> std::result::Result<ureq::Response, AttemptError> {
        let mut token = self.oauth.as_ref().and_then(|settings| {
            oauth::access_token(&self.data_dir, &self.server_name, &self.url, Some(settings))
        });
        let mut refreshed = false;
        loop {
            let request = self.build_request(timeout, extra_headers, token.as_deref())?;
            match request.send_string(body) {
                Ok(response) if (300..400).contains(&response.status()) => {
                    return Err(AttemptError::fatal(anyhow!(
                        "MCP HTTP redirect refused (status {}); configure the final server URL",
                        response.status()
                    )));
                }
                Ok(response) => return Ok(response),
                Err(ureq::Error::Status(status, response)) => {
                    let www_authenticate = response.header("www-authenticate").map(str::to_owned);
                    let body_text = response.into_string().unwrap_or_default();
                    let challenge = www_authenticate
                        .as_deref()
                        .map(parse_www_authenticate)
                        .unwrap_or_default();
                    let insufficient_scope =
                        status == 403 && challenge.error.as_deref() == Some("insufficient_scope");
                    if self.oauth.is_some() && (status == 401 || insufficient_scope) {
                        if insufficient_scope {
                            return Err(AttemptError::fatal(anyhow::Error::new(
                                OAuthRequiredError {
                                    challenge,
                                    detail: None,
                                },
                            )));
                        }
                        if !refreshed {
                            refreshed = true;
                            match oauth::refresh_tokens(
                                &self.data_dir,
                                &self.server_name,
                                &self.url,
                                self.oauth.as_ref(),
                                token.as_deref(),
                                Some(&challenge),
                            ) {
                                Ok(Some(new_token)) => {
                                    token = Some(new_token);
                                    continue;
                                }
                                Ok(None) => {}
                                Err(detail) => {
                                    return Err(AttemptError::fatal(anyhow::Error::new(
                                        OAuthRequiredError {
                                            challenge,
                                            detail: Some(detail),
                                        },
                                    )));
                                }
                            }
                        }
                        return Err(AttemptError::fatal(anyhow::Error::new(
                            OAuthRequiredError {
                                challenge,
                                detail: None,
                            },
                        )));
                    }
                    if (400..500).contains(&status)
                        && status != 401
                        && let Some(rpc_error) = parse_json_rpc_error_in(&body_text)
                    {
                        return Err(AttemptError::fatal(anyhow::Error::new(rpc_error)));
                    }
                    let snippet = truncate_error_body(&body_text);
                    let retryable =
                        status == 408 || status == 429 || (status >= 500 && status != 501);
                    let error = if status == 401 {
                        anyhow!("MCP server requires authentication{snippet}")
                    } else {
                        anyhow!("MCP HTTP request failed with status {status}{snippet}")
                    };
                    if retryable {
                        return Err(AttemptError::retryable(error));
                    }
                    return Err(AttemptError::fatal(error));
                }
                Err(ureq::Error::Transport(error)) => {
                    return Err(AttemptError::retryable(anyhow!(
                        "MCP HTTP request failed: {:?}",
                        error.kind()
                    )));
                }
            }
        }
    }

    fn capture_session(&mut self, response: &ureq::Response) {
        if self.stateless {
            return;
        }
        if let Some(session) = response.header("mcp-session-id")
            && !session.is_empty()
        {
            self.session_id = Some(session.to_owned());
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn request(
        &mut self,
        id: u64,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancelled: Option<&AtomicBool>,
        retry: bool,
        extra_headers: &[(String, String)],
    ) -> Result<Value> {
        let mut message = json!({ "jsonrpc": "2.0", "id": id, "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        let body = message.to_string();
        let attempts = if retry { 3 } else { 1 };
        let mut last_error = None;
        for attempt in 0..attempts {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                bail!("MCP request cancelled");
            }
            match self.post_and_read(&body, id, timeout, extra_headers) {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => bail!("MCP server accepted request {method} without a response"),
                Err(error) => {
                    if error.retryable && attempt + 1 < attempts {
                        last_error = Some(error.error);
                        std::thread::sleep(Duration::from_millis(150 * (attempt + 1) as u64));
                        continue;
                    }
                    return Err(error.error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("MCP request failed")))
    }

    fn post_and_read(
        &mut self,
        body: &str,
        id: u64,
        timeout: Duration,
        extra_headers: &[(String, String)],
    ) -> std::result::Result<Option<Value>, AttemptError> {
        let response = self.post_once(body, timeout, extra_headers)?;
        let status = response.status();
        self.capture_session(&response);
        if status == 202 || status == 204 {
            return Ok(None);
        }
        let content_type = response
            .header("content-type")
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if content_type == "text/event-stream" {
            let reader = response.into_reader();
            return self.read_sse_response(reader, id, timeout);
        }
        if content_type != "application/json" {
            return Err(AttemptError::fatal(anyhow!(
                "Unsupported MCP response content type: {}",
                if content_type.is_empty() {
                    "missing"
                } else {
                    content_type.as_str()
                }
            )));
        }
        let text = response.into_string().map_err(|error| {
            AttemptError::fatal(anyhow!("failed to read MCP response: {error}"))
        })?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| AttemptError::fatal(anyhow!("Invalid MCP JSON response: {error}")))?;
        let messages = match value {
            Value::Array(items) => items,
            other => vec![other],
        };
        for message in messages {
            if response_matches(&message, id) {
                return parse_response(&message)
                    .map(Some)
                    .map_err(AttemptError::fatal);
            }
            if let Some(response) = server_request_response(&message) {
                let _ = self.post_message(&response, timeout);
            }
        }
        Err(AttemptError::fatal(anyhow!(
            "MCP response did not contain a result for request {id}"
        )))
    }

    fn read_sse_response(
        &mut self,
        reader: impl Read,
        id: u64,
        timeout: Duration,
    ) -> std::result::Result<Option<Value>, AttemptError> {
        let mut reader = BufReader::new(reader);
        let mut data_lines = Vec::<String>::new();
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line).map_err(|error| {
                AttemptError::retryable(anyhow!("failed to read MCP response stream: {error}"))
            })?;
            if read == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if data_lines.is_empty() {
                    continue;
                }
                let data = data_lines.join("\n");
                data_lines.clear();
                let Ok(message) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                if response_matches(&message, id) {
                    return parse_response(&message)
                        .map(Some)
                        .map_err(AttemptError::fatal);
                }
                if let Some(response) = server_request_response(&message) {
                    let _ = self.post_message(&response, timeout);
                }
            } else if let Some(rest) = trimmed.strip_prefix("data:") {
                let rest = rest.strip_prefix(' ').unwrap_or(rest);
                data_lines.push(rest.to_owned());
            }
        }
        if !data_lines.is_empty() {
            let data = data_lines.join("\n");
            if let Ok(message) = serde_json::from_str::<Value>(&data)
                && response_matches(&message, id)
            {
                return parse_response(&message)
                    .map(Some)
                    .map_err(AttemptError::fatal);
            }
        }
        Err(AttemptError::retryable(anyhow!(
            "MCP response stream ended without a response"
        )))
    }

    fn post_message(&mut self, message: &Value, timeout: Duration) -> Result<()> {
        let body = message.to_string();
        let response = self
            .post_once(&body, timeout, &[])
            .map_err(|error| error.error)?;
        self.capture_session(&response);
        let _ = response.into_string();
        Ok(())
    }

    fn notify(&mut self, method: &str, params: Option<Value>, timeout: Duration) -> Result<()> {
        let mut message = json!({ "jsonrpc": "2.0", "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        let body = message.to_string();
        let mut last_error = None;
        for attempt in 0..3 {
            match self.post_once(&body, timeout, &[]) {
                Ok(response) => {
                    self.capture_session(&response);
                    let _ = response.into_string();
                    return Ok(());
                }
                Err(error) => {
                    if error.retryable && attempt < 2 {
                        last_error = Some(error.error);
                        std::thread::sleep(Duration::from_millis(150 * (attempt + 1) as u64));
                        continue;
                    }
                    return Err(error.error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("MCP notification failed")))
    }

    fn close(&mut self) {
        if self.stateless {
            return;
        }
        let Some(session) = self.session_id.take() else {
            return;
        };
        let mut request = self.agent.delete(&self.url).timeout(Duration::from_secs(1));
        for (name, value) in &self.headers {
            request = request.set(name, value);
        }
        request = request.set("Mcp-Session-Id", &session);
        if let Some(provider) = &self.auth_provider
            && let Some(token) = crate::providers::access_token(&self.data_dir, provider)
        {
            request = request.set("Authorization", &format!("Bearer {token}"));
        } else if let Some(settings) = &self.oauth
            && let Some(token) =
                oauth::access_token(&self.data_dir, &self.server_name, &self.url, Some(settings))
        {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        if let Ok(response) = request.call() {
            let _ = response.into_string();
        }
    }
}

fn truncate_error_body(body: &str) -> String {
    let text = body.trim();
    if text.is_empty() {
        return String::new();
    }
    let snippet = if text.chars().count() > ERROR_BODY_CHARS {
        format!(
            "{}...",
            text.chars().take(ERROR_BODY_CHARS - 3).collect::<String>()
        )
    } else {
        text.to_owned()
    };
    format!(": {snippet}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_redirects_do_not_forward_configured_credentials() {
        use std::net::TcpListener;
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = json!({"mcpServers": {"test": {
            "url": format!("http://{}/mcp?key=private-token", listener.local_addr().unwrap()),
            "headers": {"X-Api-Key": "private-token"}
        }}});
        std::fs::write(dir.path().join("mcp.json"), config.to_string()).unwrap();
        let server = crate::mcp::find_server(dir.path(), dir.path(), "test").unwrap();
        let mut transport = HttpTransport::new(&server, dir.path()).unwrap();
        let address = target.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            let mut body = [0; 2];
            reader.read_exact(&mut body).unwrap();
            write!(stream, "HTTP/1.1 302 Found\r\nLocation: http://{address}/other\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        let error = transport
            .post_message(&json!({}), Duration::from_secs(2))
            .unwrap_err();
        worker.join().unwrap();
        assert!(error.to_string().contains("redirect refused"));
        assert!(!error.to_string().contains("private-token"));
        target.set_nonblocking(true).unwrap();
        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn tool_pagination_rejects_incomplete_catalogs() {
        let mut page = Map::new();
        assert_eq!(next_tool_cursor(&page, MAX_LIST_PAGES).unwrap(), None);
        page.insert("nextCursor".into(), json!("more"));
        assert_eq!(next_tool_cursor(&page, 1).unwrap().as_deref(), Some("more"));
        assert!(next_tool_cursor(&page, MAX_LIST_PAGES).is_err());
        page.insert("nextCursor".into(), json!(123));
        assert!(next_tool_cursor(&page, 1).is_err());
    }

    #[test]
    fn response_requires_a_result_or_error() {
        assert!(parse_response(&json!({"jsonrpc": "2.0", "id": 1})).is_err());
        assert_eq!(
            parse_response(&json!({"id": 1, "result": null})).unwrap(),
            Value::Null
        );
    }

    #[test]
    fn cancelled_stdio_request_does_not_attempt_a_write() {
        let mut transport = StdioTransport {
            child: None,
            stdin: None,
            receiver: mpsc::channel().1,
            stderr: Arc::default(),
        };
        let cancelled = AtomicBool::new(true);
        let error = transport
            .request(1, "tools/call", None, Duration::ZERO, Some(&cancelled))
            .unwrap_err();
        // A write attempt would have failed with "MCP connection closed" instead.
        assert_eq!(error.to_string(), "MCP request cancelled");
    }
}
