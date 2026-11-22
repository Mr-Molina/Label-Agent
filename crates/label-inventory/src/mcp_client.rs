//! Streamable HTTP MCP client (`2025-03-26`) and Gemini JSON-Schema
//! sanitizer for `snipeit-mcp`.

use crate::error::InventoryError;
use serde_json::Map;
use serde_json::Value;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::Duration;

/// Canonical default local endpoint for the `snipeit-mcp` Streamable HTTP
/// server.
pub const DEFAULT_MCP_URL: &str = "http://127.0.0.1:8000/mcp";

/// MCP protocol revision sent during Streamable HTTP initialization.
const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Default HTTP read timeout for MCP JSON-RPC calls.
const DEFAULT_MCP_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout used for `GET /healthz` readiness probes.
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum number of `tools/list` cursor pages before halting pagination.
const MAX_TOOL_LIST_PAGES: usize = 64;

/// JSON-Schema keywords unsupported by Gemini function-calling declarations.
const STRIPPED_SCHEMA_KEYS: [&str; 6] = [
    "$schema",
    "additionalProperties",
    "$defs",
    "definitions",
    "default",
    "examples",
];

/// Policy controlling whether destructive (`delete_*`) MCP tools are exposed.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DestructiveToolPolicy {
    /// Exclude any MCP tool whose name starts with `"delete_"`.
    #[default]
    ExcludeDeletes,
    /// Expose all tools reported by the MCP server without filtering.
    AllowAll,
}

/// Sanitized MCP tool declaration formatted for Gemini function calling.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolDeclaration {
    name: String,
    description: String,
    gemini_parameters: Value,
}

impl McpToolDeclaration {
    /// Constructs a new [`McpToolDeclaration`].
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        gemini_parameters: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            gemini_parameters,
        }
    }

    /// Returns the MCP tool name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the human-readable tool description.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Returns the Gemini-sanitized JSON-Schema parameter specification.
    #[must_use]
    pub fn gemini_parameters(&self) -> &Value {
        &self.gemini_parameters
    }
}

/// Bridge trait for discovering Gemini-ready MCP tools and invoking them.
pub trait McpBridge: Send + Sync {
    /// Lists available MCP tools sanitized for Gemini under the given policy.
    ///
    /// # Errors
    ///
    /// Returns [`InventoryError`] if session initialization, HTTP transport,
    /// JSON-RPC execution, or payload deserialization fails.
    fn list_gemini_tools(
        &self,
        policy: DestructiveToolPolicy,
    ) -> Result<Vec<McpToolDeclaration>, InventoryError>;

    /// Calls an MCP tool by name with the supplied JSON arguments.
    ///
    /// # Errors
    ///
    /// Returns [`InventoryError`] if transport fails, the server returns a
    /// JSON-RPC error, or the tool reports `"isError": true`.
    fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, InventoryError>;

    /// Checks whether the MCP server's `/healthz` endpoint responds with 2xx.
    fn health_check(&self) -> bool;
}

/// Recursively sanitizes an MCP JSON Schema object into a Gemini-compatible
/// schema by stripping unsupported keywords, uppercasing `type` strings, and
/// normalizing `["<t>", "null"]` unions into `"type": "<T>", "nullable": true`.
#[must_use]
pub fn sanitize_mcp_schema_for_gemini(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => sanitize_schema_object(map),
        Value::Array(items) => {
            Value::Array(items.iter().map(sanitize_mcp_schema_for_gemini).collect())
        }
        other => other.clone(),
    }
}

/// Sanitizes a single JSON-Schema object node.
fn sanitize_schema_object(map: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    let mut nullable_from_type = false;

    for (key, value) in map {
        if STRIPPED_SCHEMA_KEYS.contains(&key.as_str()) {
            continue;
        }

        if key == "type" {
            match normalize_schema_type(value) {
                NormalizedType::Single(upper) => {
                    out.insert(key.clone(), Value::String(upper));
                }
                NormalizedType::Nullable(upper) => {
                    out.insert(key.clone(), Value::String(upper));
                    nullable_from_type = true;
                }
                NormalizedType::Passthrough => {
                    out.insert(key.clone(), sanitize_mcp_schema_for_gemini(value));
                }
            }
            continue;
        }

        if key == "properties" {
            if let Value::Object(props) = value {
                let mut clean_props = Map::new();
                for (prop_name, prop_schema) in props {
                    clean_props.insert(
                        prop_name.clone(),
                        sanitize_mcp_schema_for_gemini(prop_schema),
                    );
                }
                out.insert(key.clone(), Value::Object(clean_props));
                continue;
            }
        }

        out.insert(key.clone(), sanitize_mcp_schema_for_gemini(value));
    }

    if nullable_from_type {
        out.insert("nullable".to_owned(), Value::Bool(true));
    }

    Value::Object(out)
}

/// Normalized result for a JSON-Schema `"type"` value.
enum NormalizedType {
    Single(String),
    Nullable(String),
    Passthrough,
}

/// Normalizes JSON-Schema `"type"` strings and two-element nullable unions.
fn normalize_schema_type(value: &Value) -> NormalizedType {
    match value {
        Value::String(s) => NormalizedType::Single(s.to_ascii_uppercase()),
        Value::Array(items) if items.len() == 2 => {
            let first = items[0].as_str();
            let second = items[1].as_str();
            match (first, second) {
                (Some(a), Some(b))
                    if a.eq_ignore_ascii_case("null") && !b.eq_ignore_ascii_case("null") =>
                {
                    NormalizedType::Nullable(b.to_ascii_uppercase())
                }
                (Some(a), Some(b))
                    if !a.eq_ignore_ascii_case("null") && b.eq_ignore_ascii_case("null") =>
                {
                    NormalizedType::Nullable(a.to_ascii_uppercase())
                }
                _ => NormalizedType::Passthrough,
            }
        }
        _ => NormalizedType::Passthrough,
    }
}

/// Internal MCP session tracking state guarded by a mutex.
#[derive(Debug, Default)]
struct SessionState {
    initialized: bool,
    session_id: Option<String>,
}

/// Streamable HTTP (`2025-03-26`) JSON-RPC 2.0 client for `snipeit-mcp`.
#[non_exhaustive]
#[derive(Debug)]
pub struct HttpMcpClient {
    endpoint_url: String,
    agent: ureq::Agent,
    timeout: Duration,
    session: Mutex<SessionState>,
    next_request_id: AtomicU64,
}

impl HttpMcpClient {
    /// Creates a new [`HttpMcpClient`] targeting `endpoint_url` with `timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`InventoryError::EmptyBaseUrl`] if `endpoint_url` is blank.
    pub fn new(endpoint_url: &str, timeout: Duration) -> Result<Self, InventoryError> {
        let trimmed = endpoint_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(InventoryError::EmptyBaseUrl);
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(timeout)
            .build();
        Ok(Self {
            endpoint_url: trimmed.to_owned(),
            agent,
            timeout,
            session: Mutex::new(SessionState::default()),
            next_request_id: AtomicU64::new(1),
        })
    }

    /// Creates an [`HttpMcpClient`] targeting [`DEFAULT_MCP_URL`].
    ///
    /// # Errors
    ///
    /// Returns [`InventoryError`] if client construction fails.
    pub fn with_default_url() -> Result<Self, InventoryError> {
        Self::new(DEFAULT_MCP_URL, DEFAULT_MCP_TIMEOUT)
    }

    /// Returns the configured MCP endpoint URL.
    #[must_use]
    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }

    /// Returns the configured HTTP read timeout.
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Runs a read-only closure with the cached `Mcp-Session-Id`, if any.
    ///
    /// # Errors
    ///
    /// Returns [`InventoryError::HttpTransport`] if the session mutex is
    /// poisoned.
    pub fn with_session_id<R>(
        &self,
        f: impl FnOnce(Option<&str>) -> R,
    ) -> Result<R, InventoryError> {
        self.with_session_state(|state| f(state.session_id.as_deref()))
    }

    /// Runs a read-only closure against the cached [`SessionState`].
    fn with_session_state<R>(
        &self,
        f: impl FnOnce(&SessionState) -> R,
    ) -> Result<R, InventoryError> {
        let guard = self
            .session
            .lock()
            .map_err(|_| InventoryError::HttpTransport {
                message: "MCP session mutex poisoned".to_owned(),
            })?;
        Ok(f(&guard))
    }

    /// Runs a mutable closure against the cached [`SessionState`].
    fn with_mut_session_state<R>(
        &self,
        f: impl FnOnce(&mut SessionState) -> R,
    ) -> Result<R, InventoryError> {
        let mut guard = self
            .session
            .lock()
            .map_err(|_| InventoryError::HttpTransport {
                message: "MCP session mutex poisoned".to_owned(),
            })?;
        Ok(f(&mut guard))
    }

    /// Clears the cached MCP initialization flag and `Mcp-Session-Id`.
    fn reset_session(&self) -> Result<(), InventoryError> {
        self.with_mut_session_state(|state| {
            state.initialized = false;
            state.session_id = None;
        })
    }

    /// Explicitly runs the MCP `initialize` and `notifications/initialized`
    /// handshake if no session has been initialized yet.
    ///
    /// # Errors
    ///
    /// Returns [`InventoryError`] if the handshake HTTP request or JSON-RPC
    /// negotiation fails.
    pub fn initialize(&self) -> Result<(), InventoryError> {
        let (already_initialized, cached_sid) =
            self.with_session_state(|state| (state.initialized, state.session_id.clone()))?;
        if already_initialized {
            return Ok(());
        }

        let init_id = self.next_id();
        let init_payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": init_id,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "label-agent",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }
        });

        let (init_resp, captured_sid) =
            self.post_jsonrpc(&init_payload, cached_sid.as_deref(), true)?;
        let resp_val = init_resp.ok_or_else(|| InventoryError::Deserialization {
            message: "MCP initialize returned empty response".to_owned(),
        })?;
        if resp_val.get("result").is_none() {
            return Err(InventoryError::Deserialization {
                message: "MCP initialize response missing 'result' field".to_owned(),
            });
        }

        let active_sid = captured_sid.or(cached_sid);
        let notif_payload = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let (_, notif_sid) = self.post_jsonrpc(&notif_payload, active_sid.as_deref(), false)?;

        let final_sid = notif_sid.or(active_sid);
        self.with_mut_session_state(|state| {
            state.session_id = final_sid;
            state.initialized = true;
        })?;
        Ok(())
    }

    /// Allocates a monotonically increasing JSON-RPC request identifier.
    fn next_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Posts a JSON-RPC payload, preserving HTTP status on error so callers can
    /// detect stale `Mcp-Session-Id` values (`400` or `404`).
    fn post_jsonrpc_with_status(
        &self,
        payload: &Value,
        session_id: Option<&str>,
        expect_body: bool,
    ) -> Result<JsonRpcOutcome, JsonRpcCallError> {
        let mut req = self
            .agent
            .post(&self.endpoint_url)
            .set("Accept", "application/json, text/event-stream")
            .set("Content-Type", "application/json");
        if let Some(sid) = session_id {
            req = req.set("Mcp-Session-Id", sid);
        }

        match req.send_json(payload) {
            Ok(resp) => {
                let new_sid = resp
                    .header("Mcp-Session-Id")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let content_type = resp
                    .header("Content-Type")
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let body = resp.into_string().map_err(|err| {
                    JsonRpcCallError::from(InventoryError::Deserialization {
                        message: err.to_string(),
                    })
                })?;

                if body.trim().is_empty() {
                    if expect_body {
                        return Err(JsonRpcCallError::from(InventoryError::Deserialization {
                            message: "empty MCP response body".to_owned(),
                        }));
                    }
                    return Ok(JsonRpcOutcome {
                        payload: None,
                        session_id: new_sid,
                    });
                }

                let parsed = if content_type.contains("text/event-stream") {
                    parse_sse_jsonrpc(&body).map_err(JsonRpcCallError::from)?
                } else {
                    serde_json::from_str::<Value>(&body).map_err(|err| {
                        JsonRpcCallError::from(InventoryError::Deserialization {
                            message: err.to_string(),
                        })
                    })?
                };

                check_jsonrpc_error(&parsed).map_err(JsonRpcCallError::from)?;
                Ok(JsonRpcOutcome {
                    payload: Some(parsed),
                    session_id: new_sid,
                })
            }
            Err(ureq::Error::Status(status, resp)) => {
                let detail = resp.into_string().unwrap_or_default();
                Err(JsonRpcCallError {
                    status: Some(status),
                    error: map_mcp_http_status(status, &self.endpoint_url, &detail),
                })
            }
            Err(ureq::Error::Transport(err)) => {
                Err(JsonRpcCallError::from(InventoryError::HttpTransport {
                    message: err.to_string(),
                }))
            }
        }
    }

    /// Posts a JSON-RPC payload to the MCP endpoint and decodes JSON or SSE
    /// responses, returning the parsed payload and any `Mcp-Session-Id` header.
    fn post_jsonrpc(
        &self,
        payload: &Value,
        session_id: Option<&str>,
        expect_body: bool,
    ) -> Result<(Option<Value>, Option<String>), InventoryError> {
        self.post_jsonrpc_with_status(payload, session_id, expect_body)
            .map(|out| (out.payload, out.session_id))
            .map_err(|failure| failure.error)
    }

    /// Posts an initialized JSON-RPC request and retries once after
    /// re-initializing if an active `Mcp-Session-Id` receives HTTP 400 or 404.
    fn post_jsonrpc_with_session_retry(
        &self,
        build_payload: impl Fn(u64) -> Value,
        expect_body: bool,
    ) -> Result<(Option<Value>, Option<String>), InventoryError> {
        self.initialize()?;
        let session_id = self.cached_session_id()?;
        let payload = build_payload(self.next_id());
        match self.post_jsonrpc_with_status(&payload, session_id.as_deref(), expect_body) {
            Ok(out) => Ok((out.payload, out.session_id)),
            Err(JsonRpcCallError {
                status: Some(400 | 404),
                ..
            }) if session_id.is_some() => {
                self.reset_session()?;
                self.initialize()?;
                let fresh_sid = self.cached_session_id()?;
                let retry_payload = build_payload(self.next_id());
                self.post_jsonrpc(&retry_payload, fresh_sid.as_deref(), expect_body)
            }
            Err(failure) => Err(failure.error),
        }
    }

    /// Reads the cached `Mcp-Session-Id` snapshot without holding the lock
    /// across network I/O.
    fn cached_session_id(&self) -> Result<Option<String>, InventoryError> {
        self.with_session_id(|sid| sid.map(str::to_owned))
    }
}

struct JsonRpcOutcome {
    payload: Option<Value>,
    session_id: Option<String>,
}

struct JsonRpcCallError {
    status: Option<u16>,
    error: InventoryError,
}

impl From<InventoryError> for JsonRpcCallError {
    fn from(error: InventoryError) -> Self {
        Self {
            status: None,
            error,
        }
    }
}

impl McpBridge for HttpMcpClient {
    fn list_gemini_tools(
        &self,
        policy: DestructiveToolPolicy,
    ) -> Result<Vec<McpToolDeclaration>, InventoryError> {
        let mut declarations = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_TOOL_LIST_PAGES {
            let params = match &cursor {
                Some(token) => serde_json::json!({ "cursor": token }),
                None => serde_json::json!({}),
            };
            let (resp_opt, _) = self.post_jsonrpc_with_session_retry(
                |req_id| {
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "method": "tools/list",
                        "params": params,
                    })
                },
                true,
            )?;
            let resp = resp_opt.ok_or_else(|| InventoryError::Deserialization {
                message: "MCP tools/list returned empty body".to_owned(),
            })?;
            let result = resp
                .get("result")
                .ok_or_else(|| InventoryError::Deserialization {
                    message: "MCP tools/list response missing 'result'".to_owned(),
                })?;
            let tools = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| InventoryError::Deserialization {
                    message: "MCP tools/list result missing 'tools' array".to_owned(),
                })?;

            for tool in tools {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .ok_or_else(|| InventoryError::Deserialization {
                        message: "MCP tool entry missing non-empty 'name'".to_owned(),
                    })?;

                if policy == DestructiveToolPolicy::ExcludeDeletes && name.starts_with("delete_") {
                    continue;
                }

                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let default_schema = serde_json::json!({
                    "type": "object",
                    "properties": {}
                });
                let raw_schema = tool.get("inputSchema").unwrap_or(&default_schema);
                let gemini_parameters = sanitize_mcp_schema_for_gemini(raw_schema);
                declarations.push(McpToolDeclaration::new(
                    name,
                    description,
                    gemini_parameters,
                ));
            }

            let next_cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            match next_cursor {
                Some(token) => cursor = Some(token),
                None => break,
            }
        }

        Ok(declarations)
    }

    fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, InventoryError> {
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            return Err(InventoryError::HttpTransport {
                message: "MCP tool name cannot be empty".to_owned(),
            });
        }

        let (resp_opt, _) = self.post_jsonrpc_with_session_retry(
            |req_id| {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {
                        "name": trimmed_name,
                        "arguments": arguments,
                    }
                })
            },
            true,
        )?;
        let resp = resp_opt.ok_or_else(|| InventoryError::Deserialization {
            message: format!("MCP tools/call '{trimmed_name}' returned empty body"),
        })?;
        let result =
            resp.get("result")
                .cloned()
                .ok_or_else(|| InventoryError::Deserialization {
                    message: format!("MCP tools/call '{trimmed_name}' missing 'result'"),
                })?;

        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let detail = extract_mcp_error_detail(&result);
            return Err(InventoryError::HttpTransport {
                message: format!("MCP tool '{trimmed_name}' failed: {detail}"),
            });
        }

        Ok(result)
    }

    fn health_check(&self) -> bool {
        let url = healthz_url(&self.endpoint_url);
        self.agent
            .get(&url)
            .timeout(HEALTH_CHECK_TIMEOUT)
            .call()
            .is_ok()
    }
}

/// Derives `<origin>/healthz` from the configured MCP endpoint URL.
fn healthz_url(endpoint_url: &str) -> String {
    if let Some(scheme_end) = endpoint_url.find("://") {
        let after_scheme = &endpoint_url[scheme_end + 3..];
        let authority_end = after_scheme
            .find('/')
            .map_or(endpoint_url.len(), |idx| scheme_end + 3 + idx);
        let origin = &endpoint_url[..authority_end];
        return format!("{origin}/healthz");
    }
    format!("{}/healthz", endpoint_url.trim_end_matches('/'))
}

/// Parses the first valid JSON-RPC payload from a `text/event-stream` response.
fn parse_sse_jsonrpc(body: &str) -> Result<Value, InventoryError> {
    let mut current_data = String::new();
    let mut parsed_events = Vec::new();

    for raw_line in body.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if !current_data.is_empty() {
                if let Ok(val) = serde_json::from_str::<Value>(&current_data) {
                    parsed_events.push(val);
                }
                current_data.clear();
            }
            continue;
        }
        if let Some(data_part) = line.strip_prefix("data:") {
            let chunk = data_part.strip_prefix(' ').unwrap_or(data_part);
            if !current_data.is_empty() {
                current_data.push('\n');
            }
            current_data.push_str(chunk);
        }
    }

    if !current_data.is_empty() {
        if let Ok(val) = serde_json::from_str::<Value>(&current_data) {
            parsed_events.push(val);
        }
    }

    parsed_events
        .into_iter()
        .find(|val| val.get("result").is_some() || val.get("error").is_some())
        .ok_or_else(|| InventoryError::Deserialization {
            message: "SSE stream contained no valid JSON-RPC response".to_owned(),
        })
}

/// Surfaces JSON-RPC `"error"` objects as [`InventoryError::HttpTransport`].
fn check_jsonrpc_error(payload: &Value) -> Result<(), InventoryError> {
    if let Some(err_obj) = payload.get("error").filter(|v| !v.is_null()) {
        let code = err_obj
            .get("code")
            .and_then(Value::as_i64)
            .map_or_else(|| "unknown".to_owned(), |c| c.to_string());
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unspecified JSON-RPC error");
        return Err(InventoryError::HttpTransport {
            message: format!("MCP JSON-RPC error ({code}): {message}"),
        });
    }
    Ok(())
}

/// Extracts human-readable text from an MCP `"isError": true` result object.
fn extract_mcp_error_detail(result: &Value) -> String {
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        let texts: Vec<&str> = items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .filter(|text| !text.trim().is_empty())
            .collect();
        if !texts.is_empty() {
            return texts.join("; ");
        }
    }
    result.to_string()
}

/// Maps HTTP status codes from the MCP endpoint to [`InventoryError`].
fn map_mcp_http_status(status: u16, url: &str, detail: &str) -> InventoryError {
    match status {
        401 | 403 => InventoryError::Unauthorized,
        404 => InventoryError::NotFound {
            resource: url.to_owned(),
        },
        429 => InventoryError::RateLimited,
        code => {
            let trimmed = detail.trim();
            let message = if trimmed.is_empty() {
                format!("HTTP status {code} from MCP endpoint {url}")
            } else {
                format!("HTTP status {code} from MCP endpoint {url}: {trimmed}")
            };
            InventoryError::HttpTransport { message }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::io::BufReader;
    use std::io::Read;
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn test_sanitize_mcp_schema_for_gemini_strips_unsupported_keywords_and_normalizes_nullable() {
        let raw = serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "$defs": { "Tag": { "type": "string" } },
            "definitions": { "Old": { "type": "integer" } },
            "properties": {
                "serial": { "type": ["string", "null"], "description": "Optional serial" },
                "count": { "type": ["null", "integer"], "examples": [1, 2] },
                "limit": { "type": "integer", "default": 20 },
                "tags": { "type": "array", "items": { "type": "string" } },
                "active": { "type": "boolean" },
                "score": { "type": "number" }
            },
            "required": ["limit"]
        });
        let clean = sanitize_mcp_schema_for_gemini(&raw);
        assert!(clean.get("$schema").is_none());
        assert!(clean.get("additionalProperties").is_none());
        assert!(clean.get("$defs").is_none());
        assert!(clean.get("definitions").is_none());
        assert_eq!(clean["type"], "OBJECT");
        assert_eq!(clean["properties"]["serial"]["type"], "STRING");
        assert_eq!(clean["properties"]["serial"]["nullable"], true);
        assert_eq!(clean["properties"]["count"]["type"], "INTEGER");
        assert_eq!(clean["properties"]["count"]["nullable"], true);
        assert!(clean["properties"]["count"].get("examples").is_none());
        assert_eq!(clean["properties"]["limit"]["type"], "INTEGER");
        assert!(clean["properties"]["limit"].get("default").is_none());
        assert_eq!(clean["properties"]["tags"]["type"], "ARRAY");
        assert_eq!(clean["properties"]["tags"]["items"]["type"], "STRING");
        assert_eq!(clean["properties"]["active"]["type"], "BOOLEAN");
        assert_eq!(clean["properties"]["score"]["type"], "NUMBER");
        assert_eq!(clean["required"], serde_json::json!(["limit"]));
    }

    #[test]
    fn test_http_mcp_client_rejects_empty_url() {
        let err =
            HttpMcpClient::new("   ", Duration::from_secs(2)).expect_err("empty URL must fail");
        assert_eq!(err, InventoryError::EmptyBaseUrl);
    }

    fn read_http_request(
        stream: &mut std::net::TcpStream,
    ) -> (String, String, Vec<(String, String)>, String) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone tcp stream"));
        let mut request_line = String::new();
        reader
            .read_line(&mut request_line)
            .expect("read request line");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let path = parts.next().unwrap_or("").to_owned();

        let mut headers = Vec::new();
        let mut content_length: usize = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header line");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let key_lower = k.trim().to_ascii_lowercase();
                let val = v.trim().to_owned();
                if key_lower == "content-length" {
                    content_length = val.parse().unwrap_or(0);
                }
                headers.push((key_lower, val));
            }
        }

        let mut body_buf = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body_buf).expect("read body");
        }
        let body = String::from_utf8(body_buf).expect("utf8 body");
        (method, path, headers, body)
    }

    fn write_http_response(
        stream: &mut std::net::TcpStream,
        status: &str,
        extra_headers: &[(&str, &str)],
        content_type: &str,
        body: &str,
    ) {
        let mut resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
             Connection: close\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        resp.push_str(body);
        stream.write_all(resp.as_bytes()).expect("write response");
        stream.flush().expect("flush response");
    }

    #[test]
    fn test_http_mcp_client_filters_deletes_and_forwards_session_id() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");

        let server = thread::spawn(move || {
            // 1. GET /healthz
            let (mut s1, _) = listener.accept().expect("accept healthz");
            let (m1, p1, _, _) = read_http_request(&mut s1);
            assert_eq!(m1, "GET");
            assert_eq!(p1, "/healthz");
            write_http_response(&mut s1, "200 OK", &[], "application/json", r#"{"ok":true}"#);

            // 2. POST /mcp initialize
            let (mut s2, _) = listener.accept().expect("accept initialize");
            let (m2, p2, h2, b2) = read_http_request(&mut s2);
            assert_eq!(m2, "POST");
            assert_eq!(p2, "/mcp");
            let accept = h2
                .iter()
                .find(|(k, _)| k == "accept")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            assert!(accept.contains("application/json"));
            assert!(accept.contains("text/event-stream"));
            let req2: Value = serde_json::from_str(&b2).expect("parse init json");
            assert_eq!(req2["method"], "initialize");
            let init_resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req2["id"],
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "snipeit-mcp", "version": "1.0.0" }
                }
            });
            write_http_response(
                &mut s2,
                "200 OK",
                &[("Mcp-Session-Id", "sess-abc-123")],
                "application/json",
                &init_resp.to_string(),
            );

            // 3. POST /mcp notifications/initialized
            let (mut s3, _) = listener.accept().expect("accept initialized notif");
            let (_, _, h3, b3) = read_http_request(&mut s3);
            let sid3 = h3
                .iter()
                .find(|(k, _)| k == "mcp-session-id")
                .map(|(_, v)| v.as_str());
            assert_eq!(sid3, Some("sess-abc-123"));
            let req3: Value = serde_json::from_str(&b3).expect("parse notif json");
            assert_eq!(req3["method"], "notifications/initialized");
            write_http_response(&mut s3, "202 Accepted", &[], "application/json", "");

            // 4. POST /mcp tools/list (ExcludeDeletes)
            let (mut s4, _) = listener.accept().expect("accept tools/list 1");
            let (_, _, h4, b4) = read_http_request(&mut s4);
            let sid4 = h4
                .iter()
                .find(|(k, _)| k == "mcp-session-id")
                .map(|(_, v)| v.as_str());
            assert_eq!(sid4, Some("sess-abc-123"));
            let req4: Value = serde_json::from_str(&b4).expect("parse list json");
            assert_eq!(req4["method"], "tools/list");
            let tools_payload = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req4["id"],
                "result": {
                    "tools": [
                        {
                            "name": "search_assets",
                            "description": "Search Snipe-IT assets",
                            "inputSchema": {
                                "$schema": "https://json-schema.org/draft/2020-12/schema",
                                "type": "object",
                                "additionalProperties": false,
                                "properties": {
                                    "query": { "type": "string" }
                                }
                            }
                        },
                        {
                            "name": "create_location",
                            "description": "Create location",
                            "inputSchema": { "type": "object", "properties": {} }
                        },
                        {
                            "name": "delete_asset",
                            "description": "Delete asset",
                            "inputSchema": { "type": "object", "properties": {} }
                        },
                        {
                            "name": "delete_location",
                            "description": "Delete location",
                            "inputSchema": { "type": "object", "properties": {} }
                        }
                    ]
                }
            });
            write_http_response(
                &mut s4,
                "200 OK",
                &[],
                "application/json",
                &tools_payload.to_string(),
            );

            // 5. POST /mcp tools/list (AllowAll) via SSE
            let (mut s5, _) = listener.accept().expect("accept tools/list 2");
            let (_, _, h5, b5) = read_http_request(&mut s5);
            let sid5 = h5
                .iter()
                .find(|(k, _)| k == "mcp-session-id")
                .map(|(_, v)| v.as_str());
            assert_eq!(sid5, Some("sess-abc-123"));
            let req5: Value = serde_json::from_str(&b5).expect("parse list 2");
            let tools_payload_2 = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req5["id"],
                "result": {
                    "tools": [
                        {
                            "name": "search_assets",
                            "description": "Search",
                            "inputSchema": { "type": "object" }
                        },
                        {
                            "name": "delete_asset",
                            "description": "Delete",
                            "inputSchema": { "type": "object" }
                        }
                    ]
                }
            });
            let sse = format!("event: message\ndata: {tools_payload_2}\n\n");
            write_http_response(&mut s5, "200 OK", &[], "text/event-stream", &sse);

            // 6. POST /mcp tools/call
            let (mut s6, _) = listener.accept().expect("accept tools/call");
            let (_, _, h6, b6) = read_http_request(&mut s6);
            let sid6 = h6
                .iter()
                .find(|(k, _)| k == "mcp-session-id")
                .map(|(_, v)| v.as_str());
            assert_eq!(sid6, Some("sess-abc-123"));
            let req6: Value = serde_json::from_str(&b6).expect("parse call json");
            assert_eq!(req6["method"], "tools/call");
            assert_eq!(req6["params"]["name"], "search_assets");
            assert_eq!(req6["params"]["arguments"]["query"], "BOX-042");
            let call_resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req6["id"],
                "result": {
                    "content": [{ "type": "text", "text": "found 1 asset" }],
                    "isError": false
                }
            });
            write_http_response(
                &mut s6,
                "200 OK",
                &[],
                "application/json",
                &call_resp.to_string(),
            );
        });

        let client = HttpMcpClient::new(&format!("http://{addr}/mcp"), Duration::from_secs(5))
            .expect("valid url");
        assert!(client.health_check());

        let filtered = client
            .list_gemini_tools(DestructiveToolPolicy::ExcludeDeletes)
            .expect("list filtered tools");
        let names: Vec<&str> = filtered.iter().map(McpToolDeclaration::name).collect();
        assert_eq!(names, vec!["search_assets", "create_location"]);
        assert_eq!(filtered[0].gemini_parameters()["type"], "OBJECT");
        assert!(filtered[0].gemini_parameters().get("$schema").is_none());

        client
            .with_session_id(|sid| assert_eq!(sid, Some("sess-abc-123")))
            .expect("session lock");

        let all_tools = client
            .list_gemini_tools(DestructiveToolPolicy::AllowAll)
            .expect("list all tools via SSE");
        let all_names: Vec<&str> = all_tools.iter().map(McpToolDeclaration::name).collect();
        assert_eq!(all_names, vec!["search_assets", "delete_asset"]);

        let result = client
            .call_tool("search_assets", &serde_json::json!({ "query": "BOX-042" }))
            .expect("call_tool succeeds");
        assert_eq!(result["content"][0]["text"], "found 1 asset");

        server.join().expect("server thread");
    }

    #[test]
    fn test_http_mcp_client_surfaces_jsonrpc_and_mcp_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");

        let server = thread::spawn(move || {
            // initialize
            let (mut s1, _) = listener.accept().expect("accept init");
            let (_, _, _, b1) = read_http_request(&mut s1);
            let req1: Value = serde_json::from_str(&b1).expect("init json");
            let r1 = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req1["id"],
                "result": { "protocolVersion": "2025-03-26", "capabilities": {} }
            });
            write_http_response(
                &mut s1,
                "200 OK",
                &[("Mcp-Session-Id", "sess-err-1")],
                "application/json",
                &r1.to_string(),
            );

            // notifications/initialized
            let (mut s2, _) = listener.accept().expect("accept notif");
            let _ = read_http_request(&mut s2);
            write_http_response(&mut s2, "202 Accepted", &[], "application/json", "");

            // tools/call returning JSON-RPC error
            let (mut s3, _) = listener.accept().expect("accept jsonrpc error");
            let (_, _, _, b3) = read_http_request(&mut s3);
            let req3: Value = serde_json::from_str(&b3).expect("call json");
            let r3 = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req3["id"],
                "error": { "code": -32602, "message": "Invalid params" }
            });
            write_http_response(&mut s3, "200 OK", &[], "application/json", &r3.to_string());

            // tools/call returning MCP isError: true
            let (mut s4, _) = listener.accept().expect("accept isError");
            let (_, _, _, b4) = read_http_request(&mut s4);
            let req4: Value = serde_json::from_str(&b4).expect("call json 2");
            let r4 = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req4["id"],
                "result": {
                    "content": [{ "type": "text", "text": "Snipe-IT asset not found" }],
                    "isError": true
                }
            });
            write_http_response(&mut s4, "200 OK", &[], "application/json", &r4.to_string());
        });

        let client = HttpMcpClient::new(&format!("http://{addr}/mcp"), Duration::from_secs(5))
            .expect("valid url");

        let rpc_err = client
            .call_tool("bad_tool", &serde_json::json!({}))
            .expect_err("JSON-RPC error must surface");
        assert!(rpc_err.to_string().contains("Invalid params"));

        let mcp_err = client
            .call_tool("get_asset", &serde_json::json!({ "id": 9999 }))
            .expect_err("MCP isError must surface");
        assert!(mcp_err.to_string().contains("Snipe-IT asset not found"));

        server.join().expect("server thread");
    }

    #[test]
    fn test_http_mcp_client_resets_stale_session_and_retries_once_on_404_or_400() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");

        let server = thread::spawn(move || {
            let init_reply = |id: &Value| {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "protocolVersion": "2025-03-26", "capabilities": {} }
                })
                .to_string()
            };

            // 1. Initial initialize -> sess-v1
            let (mut s1, _) = listener.accept().expect("accept init 1");
            let (_, _, h1, b1) = read_http_request(&mut s1);
            assert!(h1.iter().all(|(k, _)| k != "mcp-session-id"));
            let req1: Value = serde_json::from_str(&b1).expect("init 1 json");
            write_http_response(
                &mut s1,
                "200 OK",
                &[("Mcp-Session-Id", "sess-v1")],
                "application/json",
                &init_reply(&req1["id"]),
            );

            // 2. Initial notifications/initialized
            let (mut s2, _) = listener.accept().expect("accept notif 1");
            let _ = read_http_request(&mut s2);
            write_http_response(&mut s2, "202 Accepted", &[], "application/json", "");

            // 3. tools/list with stale sess-v1 -> 404 Not Found (simulates restart)
            let (mut s3, _) = listener.accept().expect("accept stale tools/list");
            let (_, _, h3, b3) = read_http_request(&mut s3);
            let sid3 = h3
                .iter()
                .find(|(k, _)| k == "mcp-session-id")
                .map(|(_, v)| v.as_str());
            assert_eq!(sid3, Some("sess-v1"));
            let req3: Value = serde_json::from_str(&b3).expect("stale list json");
            assert_eq!(req3["method"], "tools/list");
            write_http_response(
                &mut s3,
                "404 Not Found",
                &[],
                "text/plain",
                "Unknown session",
            );

            // 4. Automatic re-initialize without stale session id -> sess-v2
            let (mut s4, _) = listener.accept().expect("accept init 2");
            let (_, _, h4, b4) = read_http_request(&mut s4);
            assert!(
                h4.iter().all(|(k, _)| k != "mcp-session-id"),
                "re-init must not send stale Mcp-Session-Id"
            );
            let req4: Value = serde_json::from_str(&b4).expect("init 2 json");
            assert_eq!(req4["method"], "initialize");
            write_http_response(
                &mut s4,
                "200 OK",
                &[("Mcp-Session-Id", "sess-v2")],
                "application/json",
                &init_reply(&req4["id"]),
            );

            // 5. Re-initialize notifications/initialized with sess-v2
            let (mut s5, _) = listener.accept().expect("accept notif 2");
            let (_, _, h5, _) = read_http_request(&mut s5);
            let sid5 = h5
                .iter()
                .find(|(k, _)| k == "mcp-session-id")
                .map(|(_, v)| v.as_str());
            assert_eq!(sid5, Some("sess-v2"));
            write_http_response(&mut s5, "202 Accepted", &[], "application/json", "");

            // 6. Retried tools/list with fresh sess-v2 -> 200 OK
            let (mut s6, _) = listener.accept().expect("accept retried tools/list");
            let (_, _, h6, b6) = read_http_request(&mut s6);
            let sid6 = h6
                .iter()
                .find(|(k, _)| k == "mcp-session-id")
                .map(|(_, v)| v.as_str());
            assert_eq!(sid6, Some("sess-v2"));
            let req6: Value = serde_json::from_str(&b6).expect("retried list json");
            assert_eq!(req6["method"], "tools/list");
            let tools_resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req6["id"],
                "result": {
                    "tools": [{
                        "name": "search_assets",
                        "description": "Search",
                        "inputSchema": { "type": "object" }
                    }]
                }
            });
            write_http_response(
                &mut s6,
                "200 OK",
                &[],
                "application/json",
                &tools_resp.to_string(),
            );

            // 7. tools/call with sess-v2 -> 400 -> re-init sess-v3 -> retry
            let (mut s7, _) = listener.accept().expect("accept stale tools/call");
            let (_, _, h7, _) = read_http_request(&mut s7);
            let sid7 = h7
                .iter()
                .find(|(k, _)| k == "mcp-session-id")
                .map(|(_, v)| v.as_str());
            assert_eq!(sid7, Some("sess-v2"));
            write_http_response(&mut s7, "400 Bad Request", &[], "text/plain", "Bad session");

            let (mut s8, _) = listener.accept().expect("accept init 3");
            let (_, _, h8, b8) = read_http_request(&mut s8);
            assert!(h8.iter().all(|(k, _)| k != "mcp-session-id"));
            let req8: Value = serde_json::from_str(&b8).expect("init 3 json");
            write_http_response(
                &mut s8,
                "200 OK",
                &[("Mcp-Session-Id", "sess-v3")],
                "application/json",
                &init_reply(&req8["id"]),
            );

            let (mut s9, _) = listener.accept().expect("accept notif 3");
            let _ = read_http_request(&mut s9);
            write_http_response(&mut s9, "202 Accepted", &[], "application/json", "");

            let (mut s10, _) = listener.accept().expect("accept retried tools/call");
            let (_, _, h10, b10) = read_http_request(&mut s10);
            let sid10 = h10
                .iter()
                .find(|(k, _)| k == "mcp-session-id")
                .map(|(_, v)| v.as_str());
            assert_eq!(sid10, Some("sess-v3"));
            let req10: Value = serde_json::from_str(&b10).expect("retried call json");
            let call_resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req10["id"],
                "result": { "content": [{ "type": "text", "text": "recovered" }], "isError": false }
            });
            write_http_response(
                &mut s10,
                "200 OK",
                &[],
                "application/json",
                &call_resp.to_string(),
            );
        });

        let client = HttpMcpClient::new(&format!("http://{addr}/mcp"), Duration::from_secs(5))
            .expect("valid url");
        let tools = client
            .list_gemini_tools(DestructiveToolPolicy::ExcludeDeletes)
            .expect("tools/list must recover after 404 re-init");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "search_assets");
        client
            .with_session_id(|sid| assert_eq!(sid, Some("sess-v2")))
            .expect("session read");

        let call_res = client
            .call_tool("search_assets", &serde_json::json!({ "query": "BOX-042" }))
            .expect("tools/call must recover after 400 re-init");
        assert_eq!(call_res["content"][0]["text"], "recovered");
        client
            .with_session_id(|sid| assert_eq!(sid, Some("sess-v3")))
            .expect("session read");

        server.join().expect("server thread");
    }
}
