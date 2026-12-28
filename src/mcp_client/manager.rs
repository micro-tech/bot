//! Async MCP (Model Context Protocol) connection manager.
//!
//! Connects to each configured MCP server (stdio subprocess or streamable
//! HTTP), performs the MCP initialize handshake, and exposes the
//! `tools/list` and `tools/call` operations.
//! Connections are established lazily on first use and tool schemas are
//! cached after the first fetch.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{info, warn};
use rmcp::{
    RoleClient, ServiceError, ServiceExt,
    model::{CallToolRequestParams, CallToolResult, ContentBlock},
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::Value;
use tokio::sync::Mutex as TokioMutex;

use crate::config::mcp::{McpConfig, McpServerConfig, McpTransport};

use super::naming;

/// How long to wait for a server subprocess to spawn + complete the MCP
/// initialize handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a single `tools/call` may take before we give up.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a single `tools/list` may take before we give up (task 397 / M7:
/// the old code had no timeout here, so a hung server blocked the defs fetch
/// forever).
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// First reconnect delay after an MCP server failure (task 489). Doubles
/// per consecutive failure to `BACKOFF_MAX`, so a sick wire server is not
/// respawned/handshaken for 30 s on every hourly tick or tool call.
const BACKOFF_BASE: Duration = Duration::from_secs(15);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

fn backoff_delay(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(5);
    BACKOFF_BASE
        .checked_mul(1u32 << shift)
        .unwrap_or(BACKOFF_MAX)
        .min(BACKOFF_MAX)
}

#[derive(Debug, Clone)]
struct ServerHealth {
    consecutive_failures: u32,
    retry_after: Option<Instant>,
    last_error: String,
}

/// True when a service error means the transport is dead (the child died,
/// the pipe broke, or a send failed) — the connection must be dropped and
/// re-established, not just reported. A `McpError` (the server answered
/// with an MCP-level error) is NOT a transport error: the connection is
/// fine, only the call failed.
fn is_transport_error(e: &ServiceError) -> bool {
    matches!(
        e,
        ServiceError::TransportSend(_) | ServiceError::TransportClosed
    )
}

/// One live connection to an MCP server.
///
/// `RunningService` derefs to `Peer`, whose `call_tool` / `list_all_tools`
/// take `&self`, so a connection is shared through `Arc` and needs no
/// per-connection lock for calls — that is what makes per-server isolation
/// work (task 397 / M7): a hung call on one server holds no lock that
/// could block another server.
struct McpConnection {
    service: RunningService<RoleClient, ()>,
}

/// Async manager for all configured MCP servers.
///
/// Spawns each configured MCP server as a subprocess over stdio, performs the
/// MCP initialize handshake, and exposes `tools/list` + `tools/call`.
/// Connections are established lazily on first use and tool schemas are
/// cached after the first fetch.
///
/// Locking (task 397 / M7): the old code held ONE global mutex across every
/// call (up to 120 s), so a hung server blocked all MCP calls and the
/// chat-command worker leaked while holding it. Now the maps are behind
/// short-held mutexes that are never held across network I/O: a call
/// borrows the connection `Arc` (brief lock), then awaits on the shared
/// service with no lock held. A hung server can therefore only stall its
/// own calls.
pub struct McpManager {
    config: McpConfig,
    connections: TokioMutex<HashMap<String, Arc<McpConnection>>>,
    /// Cached Ollama-style tool definitions (namespaced), built once.
    /// Only a NON-EMPTY fetch is cached (task 397 / M7): caching an empty
    /// result forever meant a server that was down at first fetch stayed
    /// invisible for the life of the process.
    defs_cache: TokioMutex<Option<Vec<Value>>>,
    /// Per-server failure/backoff state (task 489 health gate).
    health: TokioMutex<HashMap<String, ServerHealth>>,
}

impl McpManager {
    pub fn new(config: McpConfig) -> Self {
        for server in &config.servers {
            if let Some(err) = server.validation_error() {
                warn!("{err}");
            }
        }
        Self {
            config,
            connections: TokioMutex::new(HashMap::new()),
            defs_cache: TokioMutex::new(None),
            health: TokioMutex::new(HashMap::new()),
        }
    }

    /// Drop the connection to `server` (if any) so the next use spawns a
    /// fresh one. Called on transport errors (reconnect) — never on a
    /// plain tool error, where the connection is fine.
    async fn evict(&self, server_name: &str) {
        self.connections.lock().await.remove(server_name);
    }

    async fn record_failure(&self, server_name: &str, error: &str) {
        let mut health = self.health.lock().await;
        let entry = health
            .entry(server_name.to_string())
            .or_insert(ServerHealth {
                consecutive_failures: 0,
                retry_after: None,
                last_error: String::new(),
            });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        let delay = backoff_delay(entry.consecutive_failures);
        entry.retry_after = Some(Instant::now() + delay);
        entry.last_error = error.chars().take(240).collect();
        warn!(
            "mcp: server '{server_name}' failure #{}; backing off {delay:?}",
            entry.consecutive_failures
        );
    }

    async fn record_success(&self, server_name: &str) {
        self.health.lock().await.remove(server_name);
    }

    async fn backoff_error(&self, server_name: &str) -> Option<String> {
        let health = self.health.lock().await;
        let entry = health.get(server_name)?;
        let retry_after = entry.retry_after?;
        let remaining = retry_after.checked_duration_since(Instant::now())?;
        Some(format!(
            "mcp: server '{server_name}' in backoff after {} failure(s), retry in {}s (last: {})",
            entry.consecutive_failures,
            remaining.as_secs().max(1),
            entry.last_error
        ))
    }

    /// Ensure we have a live connection to `server`, spawning the subprocess
    /// on first use. The map lock is held only to check/insert — never
    /// across the spawn + handshake, so a slow server cannot block other
    /// servers' connects. A failed server is skipped with a warning and is
    /// retried on the next use (its tools stay unavailable until then);
    /// nothing is cached for a failed connect.
    async fn ensure_connected(
        &self,
        server: &McpServerConfig,
    ) -> Result<Arc<McpConnection>, String> {
        self.ensure_connected_inner(server, false).await
    }

    async fn ensure_connected_inner(
        &self,
        server: &McpServerConfig,
        bypass_backoff: bool,
    ) -> Result<Arc<McpConnection>, String> {
        {
            let guard = self.connections.lock().await;
            if let Some(conn) = guard.get(&server.name) {
                return Ok(Arc::clone(conn));
            }
        }

        if !bypass_backoff && let Some(err) = self.backoff_error(&server.name).await {
            return Err(err);
        }
        let service_result = self.connect_service(server).await;
        let service = match service_result {
            Ok(s) => s,
            Err(e) => {
                self.record_failure(&server.name, &e).await;
                return Err(e);
            }
        };

        let conn = Arc::new(McpConnection { service });
        // First-wins on a concurrent-connect race: if another task already
        // inserted this server while we handshook, use theirs and drop ours.
        let mut guard = self.connections.lock().await;
        Ok(match guard.get(&server.name) {
            Some(existing) => Arc::clone(existing),
            None => {
                guard.insert(server.name.clone(), Arc::clone(&conn));
                conn
            }
        })
    }

    async fn connect_service(
        &self,
        server: &McpServerConfig,
    ) -> Result<RunningService<RoleClient, ()>, String> {
        match server.transport() {
            Some(McpTransport::Stdio) => {
                info!(
                    "mcp: spawning server '{}' ({} {:?})",
                    server.name, server.command, server.args
                );
                let mut cmd = tokio::process::Command::new(&server.command);
                cmd.args(&server.args);
                for (k, v) in &server.env {
                    cmd.env(k, v);
                }
                let transport = TokioChildProcess::new(cmd)
                    .map_err(|e| format!("mcp: failed to spawn server '{}': {e}", server.name))?;
                tokio::time::timeout(CONNECT_TIMEOUT, ().serve(transport))
                    .await
                    .map_err(|_| handshake_timeout(server))?
                    .map_err(|e| handshake_failed(server, e))
            }
            Some(McpTransport::Http) => {
                info!(
                    "mcp: connecting server '{}' over HTTP ({})",
                    server.name, server.url
                );
                let headers = build_headers(server)?;
                let config = StreamableHttpClientTransportConfig::with_uri(server.url.clone())
                    .custom_headers(headers);
                let transport = StreamableHttpClientTransport::from_config(config);
                tokio::time::timeout(CONNECT_TIMEOUT, ().serve(transport))
                    .await
                    .map_err(|_| handshake_timeout(server))?
                    .map_err(|e| handshake_failed(server, e))
            }
            None => Err(server
                .validation_error()
                .unwrap_or_else(|| format!("mcp: server '{}' is unusable", server.name))),
        }
    }

    /// Return Ollama-style tool definitions for every reachable server,
    /// namespaced as `mcp__<server>__<tool>`. Results are cached after the
    /// first NON-EMPTY fetch; an empty fetch is retried on the next call
    /// (a server that was down at first fetch must not stay invisible).
    /// Each server's `list_all_tools` is bounded by LIST_TIMEOUT, and a
    /// transport failure evicts that server so the next fetch reconnects.
    pub async fn tool_definitions(&self) -> Vec<Value> {
        {
            let guard = self.defs_cache.lock().await;
            if let Some(cached) = &*guard
                && !cached.is_empty()
            {
                return cached.clone();
            }
        }

        let mut defs = Vec::new();
        for server in self.config.usable_servers() {
            let conn = match self.ensure_connected(&server).await {
                Ok(c) => c,
                Err(e) => {
                    warn!("{e}");
                    continue;
                }
            };
            match tokio::time::timeout(LIST_TIMEOUT, conn.service.list_all_tools()).await {
                Ok(Ok(tools)) => {
                    self.record_success(&server.name).await;
                    for tool in tools {
                        let description = tool
                            .description
                            .map(|d| d.to_string())
                            .unwrap_or_else(|| format!("MCP tool '{}'", tool.name));
                        defs.push(serde_json::json!({
                            "type": "function",
                            "function": {
                                "name": naming::tool_name(&server.name, &tool.name),
                                "description": format!("[MCP:{}] {description}", server.name),
                                "parameters": Value::Object((*tool.input_schema).clone()),
                            }
                        }));
                    }
                }
                Ok(Err(e)) => {
                    warn!("mcp: tools/list failed for server '{}': {e}", server.name);
                    if is_transport_error(&e) {
                        self.evict(&server.name).await;
                        self.record_failure(&server.name, &e.to_string()).await;
                    }
                }
                Err(_) => {
                    // A timed-out connection is poisoned: evict it instead
                    // of letting every later call queue behind the hang.
                    warn!(
                        "mcp: tools/list for server '{}' timed out after {LIST_TIMEOUT:?}",
                        server.name
                    );
                    self.evict(&server.name).await;
                    self.record_failure(&server.name, "tools/list timed out")
                        .await;
                }
            }
        }

        // Cache only a non-empty result (task 397 / M7): an empty fetch
        // means every server was down, and caching it would hide a server
        // that comes up later.
        if !defs.is_empty() {
            let mut guard = self.defs_cache.lock().await;
            *guard = Some(defs.clone());
        }
        defs
    }

    /// Call an upstream tool on a server. `server`/`tool` are the un-namespaced
    /// parts (see [`super::naming::parse`]). Bounded by CALL_TIMEOUT; on a
    /// transport error the connection is dropped and the call is retried
    /// once against a fresh connection.
    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        args: &Value,
    ) -> Result<String, String> {
        self.call_tool_with_timeout(server_name, tool_name, args, CALL_TIMEOUT)
            .await
    }

    pub async fn call_tool_with_timeout(
        &self,
        server_name: &str,
        tool_name: &str,
        args: &Value,
        timeout: Duration,
    ) -> Result<String, String> {
        let server = self
            .config
            .usable_servers()
            .into_iter()
            .find(|s| s.name == server_name)
            .ok_or_else(|| format!("mcp: no server named '{server_name}' is configured"))?;

        let mut params = CallToolRequestParams::new(tool_name.to_owned());
        if let Some(obj) = args.as_object() {
            params = params.with_arguments(obj.clone());
        }

        match self.call_once(&server, &params, timeout, false).await {
            Ok(result) => Ok(result_to_string(&result)),
            Err(CallAttemptError::Transport(e)) => {
                // The transport died (child exited / pipe broke): drop the
                // dead connection and retry once on a fresh one. A plain
                // tool error is NOT retried — the connection is fine.
                warn!(
                    "mcp: transport error calling '{tool_name}' on '{server_name}' ({e}); reconnecting once"
                );
                self.evict(server_name).await;
                // The one reconnect retry bypasses the backoff gate;
                // if it also fails, that failure records fresh backoff.
                self.call_once(&server, &params, timeout, true)
                    .await
                    .map(|r| result_to_string(&r))
                    .map_err(|f| f.into_message(tool_name))
            }
            Err(other) => Err(other.into_message(tool_name)),
        }
    }

    /// One attempt at a tool call against a live connection, bounded by
    /// CALL_TIMEOUT. Distinguishes a dead transport (worth one reconnect
    /// + retry) from any other failure.
    async fn call_once(
        &self,
        server: &McpServerConfig,
        params: &CallToolRequestParams,
        timeout: Duration,
        bypass_backoff: bool,
    ) -> Result<CallToolResult, CallAttemptError> {
        let conn = self
            .ensure_connected_inner(server, bypass_backoff)
            .await
            .map_err(CallAttemptError::Other)?;
        match tokio::time::timeout(timeout, conn.service.call_tool(params.clone())).await {
            Ok(Ok(result)) => {
                // Server answered (even a tool error): connection healthy.
                self.record_success(&server.name).await;
                Ok(result)
            }
            Ok(Err(e)) if is_transport_error(&e) => {
                self.record_failure(&server.name, &e.to_string()).await;
                Err(CallAttemptError::Transport(e))
            }
            Ok(Err(e)) => Err(CallAttemptError::Other(format!(
                "mcp: tool call failed: {e}"
            ))),
            Err(_) => {
                // Evict the hung connection (task 489): retaining it made
                // every later wire call time out behind the same child.
                self.evict(&server.name).await;
                self.record_failure(&server.name, "tool call timed out")
                    .await;
                Err(CallAttemptError::Other(format!(
                    "mcp: tool call timed out after {timeout:?}"
                )))
            }
        }
    }
}

fn handshake_timeout(server: &McpServerConfig) -> String {
    format!(
        "mcp: server '{}' did not complete the MCP handshake within {CONNECT_TIMEOUT:?}",
        server.name
    )
}

fn handshake_failed(server: &McpServerConfig, e: impl std::fmt::Display) -> String {
    format!("mcp: handshake with server '{}' failed: {e}", server.name)
}

/// Parse configured HTTP headers. Error names the header only; values are
/// secrets and are never logged or echoed.
fn build_headers(
    server: &McpServerConfig,
) -> Result<HashMap<http::HeaderName, http::HeaderValue>, String> {
    let mut headers = HashMap::new();
    for (name, value) in &server.headers {
        let header_name = http::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            format!(
                "mcp: server '{}' has an invalid HTTP header name '{name}'",
                server.name
            )
        })?;
        let header_value = http::HeaderValue::from_str(value).map_err(|_| {
            format!(
                "mcp: server '{}' has an invalid value for HTTP header '{name}'",
                server.name
            )
        })?;
        headers.insert(header_name, header_value);
    }
    Ok(headers)
}

/// One call attempt's failure, so `call_tool` can tell a dead transport
/// (retry once on a fresh connection) from any other failure.
enum CallAttemptError {
    /// The transport died mid-call — reconnect and retry once.
    Transport(ServiceError),
    /// Anything else (spawn/handshake failure, MCP-level error, timeout)
    /// — report it, do not retry.
    Other(String),
}

impl CallAttemptError {
    fn into_message(self, tool_name: &str) -> String {
        match self {
            CallAttemptError::Transport(e) => {
                format!("mcp: tool call '{tool_name}' failed: {e}")
            }
            CallAttemptError::Other(msg) => msg,
        }
    }
}

/// Flatten a `tools/call` result into the plain String the tool dispatcher
/// expects. Text blocks are concatenated; non-text blocks get a placeholder.
/// When the server flagged the result as an error, the text is marked as such.
fn result_to_string(result: &CallToolResult) -> String {
    let mut parts: Vec<String> = Vec::new();

    if let Some(structured) = &result.structured_content {
        parts.push(
            serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string()),
        );
    }

    for block in &result.content {
        match block {
            ContentBlock::Text(t) => {
                // Servers commonly return the same payload as both
                // structuredContent and a JSON text block (the MCP
                // spec's back-compat pattern). Keeping both made the
                // reply two JSON documents back to back, which broke
                // strict JSON parsers downstream (/emotion, live
                // 2026-12-20). Drop a text block that is exactly the
                // structured payload; keep any other text.
                let duplicate = result.structured_content.as_ref().is_some_and(|s| {
                    serde_json::from_str::<serde_json::Value>(&t.text).is_ok_and(|v| &v == s)
                });
                if !duplicate {
                    parts.push(t.text.clone());
                }
            }
            ContentBlock::Image(_) => parts.push("[mcp: image content omitted]".to_string()),
            ContentBlock::Audio(_) => parts.push("[mcp: audio content omitted]".to_string()),
            ContentBlock::Resource(_) => parts.push("[mcp: embedded resource omitted]".to_string()),
            ContentBlock::ResourceLink(r) => parts.push(format!("[mcp: resource link: {}]", r.uri)),
            // ContentBlock is #[non_exhaustive]: future block kinds degrade
            // to a placeholder instead of failing to compile.
            _ => parts.push("[mcp: non-text content omitted]".to_string()),
        }
    }

    if parts.is_empty() {
        parts.push("[mcp: tool returned no content]".to_string());
    }

    let joined = parts.join("\n");
    if result.is_error.unwrap_or(false) {
        format!("MCP tool reported an error:\n{joined}")
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mcp::McpServerConfig;

    fn bad_server_config() -> McpConfig {
        McpConfig {
            enabled: true,
            servers: vec![McpServerConfig {
                name: "ghost".into(),
                command: "/nonexistent/helix-mcp-test-binary".into(),
                ..Default::default()
            }],
        }
    }

    #[test]
    fn backoff_delay_doubles_and_caps() {
        assert_eq!(backoff_delay(1), Duration::from_secs(15));
        assert_eq!(backoff_delay(2), Duration::from_secs(30));
        assert_eq!(backoff_delay(3), Duration::from_secs(60));
        assert_eq!(backoff_delay(20), BACKOFF_MAX);
    }

    #[tokio::test]
    async fn failed_server_enters_backoff_and_fails_fast() {
        let mgr = McpManager::new(bad_server_config());
        let first = mgr.call_tool("ghost", "whatever", &Value::Null).await;
        assert!(first.is_err());
        let second = mgr
            .call_tool("ghost", "whatever", &Value::Null)
            .await
            .expect_err("backoff must fail fast");
        assert!(second.contains("in backoff"), "got: {second}");
        assert!(second.contains("ghost"), "got: {second}");
    }

    #[test]
    fn is_transport_error_matches_only_dead_transports() {
        // Task 397 / M7: only a dead transport triggers evict + reconnect.
        // An MCP-level error (the server answered) or a timeout is NOT a
        // transport error — the connection is fine, only the call failed.
        assert!(is_transport_error(&ServiceError::TransportClosed));
        assert!(!is_transport_error(&ServiceError::Timeout {
            timeout: Duration::from_secs(1)
        }));
        let mcp_err = ServiceError::McpError(rmcp::model::ErrorData {
            code: rmcp::model::ErrorCode::INTERNAL_ERROR,
            message: "boom".into(),
            data: None,
        });
        assert!(!is_transport_error(&mcp_err));
    }

    #[tokio::test]
    async fn empty_defs_fetch_does_not_poison_manager() {
        // Task 397 / M7: an empty defs fetch (all servers down) must not
        // be cached forever and must not poison later calls — a second
        // fetch retries (returns empty again, no panic), and call_tool
        // still reports the spawn failure.
        let mgr = McpManager::new(bad_server_config());
        assert!(mgr.tool_definitions().await.is_empty());
        assert!(mgr.tool_definitions().await.is_empty());
        let err = mgr
            .call_tool("ghost", "whatever", &Value::Null)
            .await
            .expect_err("must fail");
        assert!(err.contains("ghost"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn definitions_empty_when_server_cannot_spawn() {
        let mgr = McpManager::new(bad_server_config());
        let defs = mgr.tool_definitions().await;
        assert!(defs.is_empty());
    }

    #[tokio::test]
    async fn mail_template_without_binary_advertises_no_tools() {
        // Task 255: the support@ watcher's mail-mcp entry degrades gracefully
        // when the binary is not installed (the sandbox never has it).
        // No mcp__mail__* tool may be advertised, and nothing may panic.
        let mgr = McpManager::new(McpConfig {
            enabled: true,
            servers: vec![McpServerConfig {
                name: "mail".into(),
                command: "/home/cobble/.local/bin/mail-mcp".into(),
                ..Default::default()
            }],
        });
        let defs = mgr.tool_definitions().await;
        assert!(
            defs.is_empty(),
            "missing mail-mcp binary must advertise no tools"
        );
        for d in &defs {
            let name = d
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");
            assert!(!name.starts_with("mcp__mail__"), "leaked tool: {name}");
        }
    }

    #[tokio::test]
    async fn call_reports_spawn_failure_as_error() {
        let mgr = McpManager::new(bad_server_config());
        let err = mgr
            .call_tool("ghost", "whatever", &Value::Null)
            .await
            .expect_err("must fail");
        assert!(err.contains("ghost"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn call_unknown_server_is_an_error() {
        let mgr = McpManager::new(McpConfig::default());
        let err = mgr
            .call_tool("nope", "whatever", &Value::Null)
            .await
            .expect_err("must fail");
        assert!(err.contains("nope"), "unexpected error: {err}");
    }

    #[test]
    fn result_to_string_extracts_text() {
        use rmcp::model::{CallToolResult, ContentBlock, TextContent};
        let result = CallToolResult::success(vec![ContentBlock::Text(TextContent::new("hello"))]);
        assert_eq!(result_to_string(&result), "hello");
    }

    #[test]
    fn result_to_string_dedupes_structured_plus_text() {
        use rmcp::model::{CallToolResult, ContentBlock, TextContent};
        // emotion-bubble-mcp shape: same report as structuredContent
        // and as a JSON text block. Reply must be one JSON document.
        let report = serde_json::json!({"sector": "calm", "valence": 3.0, "arousal": -2.0});
        let mut result = CallToolResult::success(vec![ContentBlock::Text(TextContent::new(
            report.to_string(),
        ))]);
        result.structured_content = Some(report.clone());
        let s = result_to_string(&result);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&s).unwrap(),
            report,
            "single parseable JSON document: {s}"
        );
        // Distinct text alongside structured content is kept.
        let mut result = CallToolResult::success(vec![ContentBlock::Text(TextContent::new(
            "note for the model",
        ))]);
        result.structured_content = Some(report);
        let s = result_to_string(&result);
        assert!(
            s.contains("note for the model") && s.contains("calm"),
            "{s}"
        );
    }

    #[test]
    fn result_to_string_marks_errors() {
        use rmcp::model::{CallToolResult, ContentBlock, TextContent};
        let mut result =
            CallToolResult::success(vec![ContentBlock::Text(TextContent::new("boom"))]);
        result.is_error = Some(true);
        let s = result_to_string(&result);
        assert!(s.contains("error"), "got: {s}");
        assert!(s.contains("boom"), "got: {s}");
    }

    #[test]
    fn build_headers_parses_and_never_echoes_values() {
        let server = McpServerConfig {
            name: "you".into(),
            url: "https://api.you.com/mcp/free".into(),
            headers: HashMap::from([("X-Api-Key".to_string(), "secret-value".to_string())]),
            ..Default::default()
        };
        let headers = build_headers(&server).unwrap();
        assert_eq!(headers.len(), 1);
        let bad = McpServerConfig {
            headers: HashMap::from([("Bad Header".to_string(), "secret-value".to_string())]),
            ..server
        };
        let err = build_headers(&bad).unwrap_err();
        assert!(err.contains("Bad Header"), "got: {err}");
        assert!(!err.contains("secret-value"), "got: {err}");
    }

    // Live end-to-end test against the real google-mcp server binary.
    // Requires the binary on PATH (or MCP_TEST_SERVER set) AND Google OAuth
    // credentials; tools/list itself needs no auth, but the binary must run.
    #[tokio::test]
    #[ignore = "needs the real google-mcp server binary and Google OAuth credentials"]
    async fn live_list_tools_against_google_mcp() {
        let command = std::env::var("MCP_TEST_SERVER").unwrap_or_else(|_| "google-mcp".into());
        let mgr = McpManager::new(McpConfig {
            enabled: true,
            servers: vec![McpServerConfig {
                name: "google".into(),
                command,
                ..Default::default()
            }],
        });
        let defs = mgr.tool_definitions().await;
        assert!(!defs.is_empty(), "expected tools from google-mcp");
        let names: Vec<_> = defs
            .iter()
            .filter_map(|d| d.get("function")?.get("name")?.as_str())
            .collect();
        assert!(
            names.iter().any(|n| n.contains("gmail_search")),
            "missing gmail_search in {names:?}"
        );
    }

    // Live test against You.com free MCP endpoint (100 queries/day, no key).
    // tools/list only; run manually with --ignored.
    #[tokio::test]
    #[ignore = "needs network access to api.you.com"]
    async fn live_list_tools_against_you_free_mcp() {
        let mgr = McpManager::new(McpConfig {
            enabled: true,
            servers: vec![McpServerConfig {
                name: "you".into(),
                url: "https://api.you.com/mcp/free".into(),
                ..Default::default()
            }],
        });
        let defs = mgr.tool_definitions().await;
        let names: Vec<_> = defs
            .iter()
            .filter_map(|d| d.get("function")?.get("name")?.as_str())
            .collect();
        assert!(
            names.iter().any(|n| n.starts_with("mcp__you__")),
            "expected mcp__you__* tools, got {names:?}"
        );
    }
}
