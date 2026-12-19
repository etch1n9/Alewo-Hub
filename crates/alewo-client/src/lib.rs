#![warn(missing_docs)]

//! # alewo-client
//!
//! MCP client connections to downstream servers for the Alewo-Hub Code Mode Gateway.
//!
//! Provides [`McpClient`] for connecting to individual MCP servers over stdio
//! or HTTP transports, and [`RouterDispatcher`] for routing tool calls to the
//! correct downstream server.

pub mod circuit_breaker;
pub mod reconnect;
pub mod router;
pub mod timeout;

use std::borrow::Cow;
use std::collections::HashMap;

use alewo_sandbox::{ResourceDispatcher, ToolDispatcher};
use anyhow::{Context, Result};
use rmcp::model::{CallToolRequestParams, CallToolResult, Content, RawContent};
use rmcp::service::RunningService;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use serde_json::Value;
use tokio::process::Command;

pub use circuit_breaker::{
    CircuitBreakerConfig, CircuitBreakerDispatcher, CircuitBreakerResourceDispatcher,
};
pub use reconnect::ReconnectingClient;
pub use router::{RouterDispatcher, RouterResourceDispatcher};
pub use timeout::{TimeoutDispatcher, TimeoutResourceDispatcher};

/// Configuration for connecting to a downstream MCP server.
#[derive(Clone)]
#[non_exhaustive]
pub enum TransportConfig {
    /// Connect via stdio to a child process.
    Stdio {
        /// Command to execute.
        command: String,
        /// Arguments to the command.
        args: Vec<String>,
        /// Explicit environment variables for the child process.
        env: HashMap<String, String>,
        /// Incoming wire frame ceiling, in bytes.
        max_frame_bytes: usize,
    },
    /// Connect via HTTP (Streamable HTTP / SSE).
    Http {
        /// URL of the MCP server endpoint.
        url: String,
        /// Optional HTTP headers (e.g., Authorization).
        headers: HashMap<String, String>,
    },
}

impl std::fmt::Debug for TransportConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdio {
                command,
                args,
                env,
                max_frame_bytes,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("arg_count", &args.len())
                .field("env_keys", &env.keys().collect::<Vec<_>>())
                .field("max_frame_bytes", max_frame_bytes)
                .finish(),
            Self::Http { url, headers } => f
                .debug_struct("Http")
                .field("url", &redact_url_for_log(url))
                .field("header_names", &headers.keys().collect::<Vec<_>>())
                .finish(),
        }
    }
}

const STDIO_ENV_PASSTHROUGH: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "WINDIR",
    "PATHEXT",
    "TEMP",
    "TMP",
    "TMPDIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

fn stdio_child_env(explicit: &HashMap<String, String>) -> HashMap<String, String> {
    let mut env = HashMap::new();
    for key in STDIO_ENV_PASSTHROUGH {
        if let Ok(value) = std::env::var(key) {
            env.insert((*key).to_string(), value);
        }
    }
    for (key, value) in explicit {
        env.insert(key.clone(), value.clone());
    }
    env
}

fn redact_url_for_log(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return "[REDACTED URL]".into();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.to_string()
}

fn validate_http_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url).context("invalid MCP server URL")?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some(),
        "MCP server URL must use HTTP or HTTPS and include a host"
    );
    anyhow::ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "MCP server URL must not contain credentials; use HTTPS headers instead"
    );
    Ok(parsed)
}

fn http_client() -> Result<reqwest::Client> {
    // MCP credentials and session headers belong only to the configured endpoint.
    // Configure the final endpoint directly instead of following redirects, which
    // could otherwise forward custom credentials or downgrade an HTTPS request.
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        // Keep transport byte accounting independent of dependency feature
        // unification; do not inflate compressed responses implicitly.
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .default_headers({
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                reqwest::header::ACCEPT_ENCODING,
                reqwest::header::HeaderValue::from_static("identity"),
            );
            headers
        })
        .build()
        .context("failed to build MCP HTTP client")
}

fn http_headers(
    headers: &HashMap<String, String>,
) -> Result<HashMap<http::HeaderName, http::HeaderValue>> {
    headers
        .iter()
        .map(|(key, value)| {
            let header_name = http::HeaderName::from_bytes(key.as_bytes())
                .with_context(|| format!("invalid header name: {key}"))?;
            let mut header_value = http::HeaderValue::from_str(value)
                .with_context(|| format!("invalid header value for {key}"))?;
            // Custom header names can carry credentials too. Mark every
            // configured value sensitive so dependency debug logs redact it.
            header_value.set_sensitive(true);
            Ok((header_name, header_value))
        })
        .collect()
}

// Use one deadline for enqueueing and receiving a metadata request. If the
// request was sent, explicitly notify the peer of cancellation, with bounded
// grace for an unresponsive writer. The SDK also reaps abandoned local entries.
async fn metadata_request(
    peer: &rmcp::Peer<RoleClient>,
    request: rmcp::model::ClientRequest,
    timeout: std::time::Duration,
) -> Result<rmcp::model::ServerResult, rmcp::ServiceError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut handle = tokio::time::timeout_at(
        deadline,
        peer.send_request_with_option(request, rmcp::service::PeerRequestOptions::no_options()),
    )
    .await
    .map_err(|_| rmcp::ServiceError::Timeout { timeout })??;
    match tokio::time::timeout_at(deadline, &mut handle.rx).await {
        Ok(response) => response.map_err(|_| rmcp::ServiceError::TransportClosed)?,
        Err(_) => {
            let cancelled = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                handle.cancel(Some("metadata request deadline exceeded".into())),
            )
            .await;
            if !matches!(cancelled, Ok(Ok(()))) {
                tracing::warn!("metadata cancellation could not be delivered within grace period");
            }
            Err(rmcp::ServiceError::Timeout { timeout })
        }
    }
}

/// A client connection to a single downstream MCP server.
///
/// Wraps an rmcp client session and implements [`ToolDispatcher`] for routing
/// tool calls from the sandbox.
pub struct McpClient {
    name: String,
    inner: ClientInner,
}

enum ClientInner {
    Stdio(RunningService<RoleClient, ()>),
    Http(RunningService<RoleClient, ()>),
}

impl ClientInner {
    fn peer(&self) -> &rmcp::Peer<RoleClient> {
        match self {
            ClientInner::Stdio(s) => s,
            ClientInner::Http(s) => s,
        }
    }
}

/// Maximum combined serialized size for eager tool catalogs.
pub const EAGER_CATALOG_BYTES: usize = 24 * 1024 * 1024;

// Count serialized bytes without allocating a second full JSON buffer.
struct CatalogBytes {
    remaining: usize,
}
impl std::io::Write for CatalogBytes {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.remaining {
            return Err(std::io::Error::other("catalog byte budget exceeded"));
        }
        self.remaining -= buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Information about a tool discovered from a downstream server.
#[derive(Debug, Clone)]
pub struct ToolInfo {
    /// Public MCP metadata (title, outputSchema, annotations, execution and icons).
    pub mcp_metadata: Option<Value>,
    /// Tool name.
    pub name: String,
    /// Tool description.
    pub description: Option<String>,
    /// JSON Schema for the tool's input parameters.
    pub input_schema: Value,
}

fn public_tool_metadata(tool: &rmcp::model::Tool) -> Result<Option<Value>> {
    let mut fields = serde_json::Map::new();
    if let Some(title) = &tool.title {
        fields.insert("title".into(), Value::String(title.clone()));
    }
    if let Some(schema) = &tool.output_schema {
        fields.insert("outputSchema".into(), serde_json::to_value(schema)?);
    }
    if let Some(annotations) = &tool.annotations {
        fields.insert("annotations".into(), serde_json::to_value(annotations)?);
    }
    if let Some(execution) = &tool.execution {
        fields.insert("execution".into(), serde_json::to_value(execution)?);
    }
    if let Some(icons) = &tool.icons {
        fields.insert("icons".into(), serde_json::to_value(icons)?);
    }
    Ok((!fields.is_empty()).then_some(Value::Object(fields)))
}

/// Information about a resource discovered from a downstream server.
#[derive(Debug, Clone)]
pub struct ResourceInfo {
    /// Resource URI.
    pub uri: String,
    /// Human-readable name.
    pub name: String,
    /// Description.
    pub description: Option<String>,
    /// MIME type.
    pub mime_type: Option<String>,
}

impl McpClient {
    /// Connect to a downstream MCP server over stdio (child process).
    ///
    /// Spawns the given command as a child process and communicates via stdin/stdout.
    pub async fn connect_stdio(
        name: impl Into<String>,
        command: &str,
        args: &[&str],
    ) -> Result<Self> {
        Self::connect_stdio_with_env(name, command, args, HashMap::new()).await
    }

    /// Connect to a downstream MCP server over stdio with an explicit environment.
    ///
    /// The child process receives only a small launch environment plus `env`.
    /// Arbitrary parent-process environment variables are not inherited.
    pub async fn connect_stdio_with_env(
        name: impl Into<String>,
        command: &str,
        args: &[&str],
        env: HashMap<String, String>,
    ) -> Result<Self> {
        Self::connect_stdio_with_frame_budget(
            name,
            command,
            args,
            env,
            rmcp::transport::async_rw::DEFAULT_MAX_FRAME_BYTES,
        )
        .await
    }

    /// Connect with an explicit per-plugin wire frame ceiling.
    pub async fn connect_stdio_with_frame_budget(
        name: impl Into<String>,
        command: &str,
        args: &[&str],
        env: HashMap<String, String>,
        max_frame_bytes: usize,
    ) -> Result<Self> {
        anyhow::ensure!(max_frame_bytes > 0, "frame budget must be positive");
        let name = name.into();
        let args_owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let child_env = stdio_child_env(&env);
        let mut env_keys: Vec<&str> = child_env.keys().map(String::as_str).collect();
        env_keys.sort_unstable();

        tracing::info!(
            server = %name,
            command = %command,
            arg_count = args_owned.len(),
            env_keys = ?env_keys,
            "connecting to downstream MCP server (stdio)"
        );

        let (transport, _) = TokioChildProcess::builder(Command::new(command).configure(|cmd| {
            cmd.env_clear();
            for (key, value) in &child_env {
                cmd.env(key, value);
            }
            for arg in &args_owned {
                cmd.arg(arg);
            }
        }))
        .max_frame_bytes(max_frame_bytes)
        .spawn()
        .with_context(|| {
            format!(
                "failed to spawn stdio transport for server '{}' (command: {})",
                name, command
            )
        })?;

        let service: RunningService<RoleClient, ()> = ()
            .serve(transport)
            .await
            .with_context(|| format!("MCP handshake failed for server '{}'", name))?;

        tracing::info!(server = %name, "connected to downstream MCP server (stdio)");

        Ok(Self {
            name,
            inner: ClientInner::Stdio(service),
        })
    }

    /// Connect to a downstream MCP server over HTTP (Streamable HTTP / SSE).
    pub async fn connect_http(
        name: impl Into<String>,
        url: &str,
        headers: Option<HashMap<String, String>>,
    ) -> Result<Self> {
        let name = name.into();

        let parsed_url = validate_http_url(url)?;
        let url = parsed_url.as_str();

        if parsed_url.scheme() == "http" {
            tracing::warn!(
                server = %name,
                url = %redact_url_for_log(url),
                "connecting over plain HTTP — consider using HTTPS for production"
            );
        }

        tracing::info!(
            server = %name,
            url = %redact_url_for_log(url),
            "connecting to downstream MCP server (HTTP)"
        );

        let mut config = StreamableHttpClientTransportConfig::with_uri(url);

        // Fail-closed: reject credentials on plain HTTP
        if let Some(ref hdrs) = headers {
            check_http_credential_safety(url, hdrs)?;
        }

        // Defense-in-depth belt: also strip sensitive headers on plain HTTP
        let headers = headers.map(|mut h| {
            sanitize_headers_for_transport(url, &mut h);
            h
        });

        if let Some(hdrs) = &headers {
            for key in hdrs.keys() {
                tracing::debug!(server = %name, header = %key, "setting header (value redacted)");
            }
            config = config.custom_headers(http_headers(hdrs)?);
        }

        let transport = StreamableHttpClientTransport::with_client(http_client()?, config);
        let service: RunningService<RoleClient, ()> = ()
            .serve(transport)
            .await
            .with_context(|| format!("MCP handshake failed for server '{}' (HTTP)", name))?;

        tracing::info!(server = %name, "connected to downstream MCP server (HTTP)");

        Ok(Self {
            name,
            inner: ClientInner::Http(service),
        })
    }

    /// Connect using a [`TransportConfig`].
    pub async fn connect(name: impl Into<String>, config: &TransportConfig) -> Result<Self> {
        let name = name.into();
        match config {
            TransportConfig::Stdio {
                command,
                args,
                env,
                max_frame_bytes,
            } => {
                let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                Self::connect_stdio_with_frame_budget(
                    name,
                    command,
                    &arg_refs,
                    env.clone(),
                    *max_frame_bytes,
                )
                .await
            }
            TransportConfig::Http { url, headers } => {
                let hdrs = if headers.is_empty() {
                    None
                } else {
                    Some(headers.clone())
                };
                Self::connect_http(name, url, hdrs).await
            }
        }
    }

    /// Read one downstream catalog page without loading all tools.
    pub async fn list_tool_page(
        &self,
        cursor: Option<String>,
    ) -> Result<rmcp::model::ListToolsResult> {
        Ok(self.list_tool_page_sized(cursor).await?.0)
    }

    // Return the measured serialized size to avoid counting each page twice.

    /// The transport has already decoded this page before these limits apply.
    async fn list_tool_page_sized(
        &self,
        cursor: Option<String>,
    ) -> Result<(rmcp::model::ListToolsResult, usize)> {
        let result = metadata_request(
            self.inner.peer(),
            rmcp::model::ClientRequest::ListToolsRequest(rmcp::model::ListToolsRequest {
                method: Default::default(),
                params: Some(rmcp::model::PaginatedRequestParams::default().with_cursor(cursor)),
                extensions: Default::default(),
            }),
            std::time::Duration::from_secs(30),
        )
        .await
        .context("catalog page request failed")?;
        let rmcp::model::ServerResult::ListToolsResult(result) = result else {
            return Err(rmcp::ServiceError::UnexpectedResponse.into());
        };
        anyhow::ensure!(
            result.tools.len() <= 4096,
            "catalog page exceeds 4096 tools"
        );
        if let Some(cursor) = &result.next_cursor {
            anyhow::ensure!(cursor.len() <= 512, "catalog cursor exceeds 512 bytes");
        }
        let mut count = CatalogBytes {
            remaining: 4 * 1024 * 1024,
        };
        serde_json::to_writer(&mut count, &result).context("catalog page exceeds 4 MiB")?;
        Ok((result, 4 * 1024 * 1024 - count.remaining))
    }

    /// List an eager catalog with bounded total size and page traversal.
    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>> {
        let budget = std::sync::atomic::AtomicUsize::new(EAGER_CATALOG_BYTES);
        Ok(self.list_tools_budgeted(&budget).await?.0)
    }

    /// Accumulate tools against a budget shared by all eager connections.
    /// The caller owns the budget for the entire connection attempt.
    pub async fn list_tools_budgeted(
        &self,
        budget: &std::sync::atomic::AtomicUsize,
    ) -> Result<(Vec<ToolInfo>, usize)> {
        use std::sync::atomic::Ordering;
        let mut tools = Vec::new();
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        let mut bytes = 0usize;
        for _ in 0..4096 {
            let (page, size) = self.list_tool_page_sized(cursor).await?;
            anyhow::ensure!(
                tools.len() + page.tools.len() <= 20_000,
                "eager catalog exceeds 20,000 tools; use paged_catalog for discovery"
            );
            let mut remaining = budget.load(Ordering::Acquire);
            loop {
                let next = remaining.checked_sub(size).ok_or_else(|| {
                    anyhow::anyhow!(
                        "combined eager catalog exceeds 24 MiB; use paged_catalog for discovery"
                    )
                })?;
                match budget.compare_exchange_weak(
                    remaining,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => remaining = actual,
                }
            }
            bytes += size;
            for t in page.tools {
                anyhow::ensure!(
                    names.insert(t.name.to_string()),
                    "duplicate catalog tool name"
                );
                let mcp_metadata = public_tool_metadata(&t)?;
                tools.push(ToolInfo {
                    mcp_metadata,
                    name: t.name.to_string(),
                    description: t.description.map(|d: Cow<'_, str>| d.to_string()),
                    input_schema: Value::Object(
                        std::sync::Arc::try_unwrap(t.input_schema)
                            .unwrap_or_else(|schema| (*schema).clone()),
                    ),
                });
            }
            cursor = page.next_cursor;
            match &cursor {
                None => return Ok((tools, bytes)),
                Some(next) => anyhow::ensure!(seen.insert(next.clone()), "catalog cursor repeated"),
            }
        }
        anyhow::bail!("catalog exceeds 4096 pages; use paged_catalog for discovery")
    }

    /// Whether the peer declared MCP resources during initialization.
    pub fn supports_resources(&self) -> bool {
        self.inner
            .peer()
            .peer_info()
            .is_some_and(|info| info.capabilities.resources.is_some())
    }

    /// List resources with explicit pagination and bounded metadata retention.
    pub async fn list_resources(&self) -> Result<Vec<ResourceInfo>> {
        let mut resources = Vec::new();
        let mut cursor = None;
        let mut cursors = std::collections::HashSet::new();
        let mut uris = std::collections::HashSet::new();
        let mut budget = CatalogBytes {
            remaining: 2 * 1024 * 1024,
        };
        for _ in 0..1024 {
            let result = metadata_request(
                self.inner.peer(),
                rmcp::model::ClientRequest::ListResourcesRequest(
                    rmcp::model::ListResourcesRequest {
                        method: Default::default(),
                        params: Some(
                            rmcp::model::PaginatedRequestParams::default().with_cursor(cursor),
                        ),
                        extensions: Default::default(),
                    },
                ),
                std::time::Duration::from_secs(10),
            )
            .await;
            let page = match result {
                Ok(rmcp::model::ServerResult::ListResourcesResult(page)) => page,
                Ok(_) => return Err(rmcp::ServiceError::UnexpectedResponse.into()),
                Err(e)
                    if resources.is_empty()
                        && cursors.is_empty()
                        && (e.to_string().contains("Method not found")
                            || e.to_string().contains("method not found")
                            || e.to_string().contains("-32601")) =>
                {
                    return Ok(Vec::new())
                }
                Err(e) => return Err(e.into()),
            };
            anyhow::ensure!(
                resources.len() + page.resources.len() <= 4096,
                "resource catalog exceeds 4096 entries"
            );
            serde_json::to_writer(&mut budget, &page).context("resource catalog exceeds 2 MiB")?;
            for r in page.resources {
                anyhow::ensure!(uris.insert(r.uri.clone()), "duplicate resource URI");
                resources.push(ResourceInfo {
                    uri: r.uri.clone(),
                    name: r.name.clone(),
                    description: r.description.clone(),
                    mime_type: r.mime_type.clone(),
                });
            }
            cursor = page.next_cursor;
            match &cursor {
                None => return Ok(resources),
                Some(next) => {
                    anyhow::ensure!(next.len() <= 512, "resource cursor exceeds 512 bytes");
                    anyhow::ensure!(cursors.insert(next.clone()), "resource cursor repeated");
                }
            }
        }
        anyhow::bail!("resource catalog exceeds 1024 pages")
    }

    /// Read a specific resource by URI.
    pub async fn read_resource(&self, uri: &str) -> Result<Value> {
        let result = self
            .inner
            .peer()
            .read_resource(rmcp::model::ReadResourceRequestParams::new(uri))
            .await
            .with_context(|| {
                format!(
                    "resource read failed: server='{}', uri='{}'",
                    self.name, uri
                )
            })?;

        // Convert resource contents to JSON
        let contents = result.contents;
        if contents.is_empty() {
            return Ok(Value::Null);
        }

        if contents.len() == 1 {
            resource_content_to_value(contents.into_iter().next().expect("one resource"))
        } else {
            let values = contents
                .into_iter()
                .map(resource_content_to_value)
                .collect::<Result<Vec<Value>>>()?;
            Ok(Value::Array(values))
        }
    }

    /// Get the server name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Gracefully disconnect from the server.
    pub async fn disconnect(self) -> Result<()> {
        tracing::info!(server = %self.name, "disconnecting from downstream MCP server");
        match self.inner {
            ClientInner::Stdio(s) => {
                let _ = s.cancel().await;
            }
            ClientInner::Http(s) => {
                let _ = s.cancel().await;
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ToolDispatcher for McpClient {
    async fn call_tool(
        &self,
        _server: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, alewo_error::DispatchError> {
        let arguments = match args {
            Value::Object(map) => map,
            Value::Null => serde_json::Map::new(),
            _ => {
                return Err(alewo_error::DispatchError::ToolError {
                    server: self.name.clone(),
                    tool: tool.into(),
                    message: "MCP tool arguments must be a JSON object".into(),
                })
            }
        };

        let result: CallToolResult = self
            .inner
            .peer()
            .call_tool(CallToolRequestParams::new(tool.to_string()).with_arguments(arguments))
            .await
            .map_err(|e| {
                let msg = format!("tool call failed: tool='{}': {}", tool, e);
                if matches!(
                    &e,
                    rmcp::ServiceError::TransportClosed | rmcp::ServiceError::TransportSend(_)
                ) {
                    alewo_error::DispatchError::TransportDead {
                        server: self.name.clone(),
                        reason: msg,
                    }
                } else {
                    alewo_error::DispatchError::Upstream {
                        server: self.name.clone(),
                        message: msg,
                    }
                }
            })?;

        // Tool-level errors (isError: true) mean the server is healthy but
        // the tool rejected the request (wrong params, missing state, etc.).
        // These must NOT trip the circuit breaker.
        if result.is_error == Some(true) {
            let error_text = result
                .content
                .iter()
                .filter_map(|c| match &c.raw {
                    RawContent::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            return Err(alewo_error::DispatchError::ToolError {
                server: self.name.clone(),
                tool: tool.to_string(),
                message: error_text,
            });
        }

        call_tool_result_to_value(result).map_err(|e| alewo_error::DispatchError::Upstream {
            server: self.name.clone(),
            message: e.to_string(),
        })
    }
}

#[async_trait::async_trait]
impl ResourceDispatcher for McpClient {
    async fn read_resource(
        &self,
        _server: &str,
        uri: &str,
    ) -> Result<Value, alewo_error::DispatchError> {
        self.read_resource(uri).await.map_err(|e| {
            let msg = format!("resource read failed: uri='{}': {}", uri, e);
            if e.chain().any(|cause| {
                matches!(
                    cause.downcast_ref::<rmcp::ServiceError>(),
                    Some(
                        rmcp::ServiceError::TransportClosed | rmcp::ServiceError::TransportSend(_)
                    )
                )
            }) {
                alewo_error::DispatchError::TransportDead {
                    server: self.name.clone(),
                    reason: msg,
                }
            } else {
                alewo_error::DispatchError::Upstream {
                    server: self.name.clone(),
                    message: msg,
                }
            }
        })
    }
}

/// Returns true if the error string indicates a permanently dead transport.
///
/// Detects patterns from rmcp's internal channel overflow, broken pipes,
/// and closed transports that indicate the MCP client session is unrecoverable.
#[cfg(test)]
fn is_transport_dead(err_str: &str) -> bool {
    err_str.contains("TransportClosed")
        || err_str.contains("transport closed")
        || err_str.contains("channel closed")
        || err_str.contains("broken pipe")
        || err_str.contains("Broken pipe")
        || err_str.contains("BrokenPipe")
}

/// Convert a resource content item to a JSON Value.
fn resource_content_to_value(content: rmcp::model::ResourceContents) -> Result<Value> {
    match content {
        rmcp::model::ResourceContents::TextResourceContents { text, .. } => {
            // Try to parse as JSON first, fall back to string
            serde_json::from_str(&text).or_else(|_| Ok(Value::String(text)))
        }
        rmcp::model::ResourceContents::BlobResourceContents {
            blob, mime_type, ..
        } => Ok(Value::Object(serde_json::Map::from_iter([
            ("_type".into(), Value::String("blob".into())),
            ("_encoding".into(), Value::String("base64".into())),
            ("data".into(), Value::String(blob)),
            (
                "mime_type".into(),
                Value::String(mime_type.unwrap_or_else(|| "application/octet-stream".into())),
            ),
        ]))),
    }
}

/// Convert an MCP CallToolResult to a JSON Value.
fn call_tool_result_to_value(result: CallToolResult) -> Result<Value> {
    if result.is_error == Some(true) {
        let error_text = result
            .content
            .iter()
            .filter_map(|c| match &c.raw {
                RawContent::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Err(anyhow::anyhow!("tool returned error: {}", error_text));
    }

    if let Some(structured) = result.structured_content {
        return Ok(structured);
    }

    if result.content.is_empty() {
        Ok(Value::Null)
    } else if result.content.len() == 1 {
        content_into_value(result.content.into_iter().next().expect("one content item"))
    } else {
        Ok(Value::Array(
            result
                .content
                .into_iter()
                .map(content_into_value)
                .collect::<Result<Vec<_>>>()?,
        ))
    }
}

// Preserve data rather than converting a large successful result to a preview.
// Transport and result admission policies remain separate, explicit safeguards.
fn content_into_value(content: Content) -> Result<Value> {
    match content.raw {
        RawContent::Text(t) => match serde_json::from_str(&t.text) {
            Ok(value) => Ok(value),
            Err(_) => Ok(Value::String(t.text)),
        },
        RawContent::Image(img) => Ok(binary_content("image", img.data, img.mime_type)),
        RawContent::Audio(a) => Ok(binary_content("audio", a.data, a.mime_type)),
        RawContent::Resource(r) => Ok(serde_json::json!({
            "type": "resource", "resource": serde_json::to_value(r.resource)?,
        })),
        other => Ok(serde_json::to_value(other)?),
    }
}

fn binary_content(kind: &str, data: String, mime: String) -> Value {
    Value::Object(serde_json::Map::from_iter([
        ("type".into(), Value::String(kind.into())),
        ("data".into(), Value::String(data)),
        ("mime_type".into(), Value::String(mime)),
    ]))
}

#[cfg(test)]
fn content_to_value(content: &Content) -> Result<Value> {
    content_into_value(content.clone())
}

/// Sensitive header name substrings (lowercase). Any header whose lowercased name
/// contains one of these is stripped on plain HTTP connections.
const SENSITIVE_HEADER_PATTERNS: &[&str] = &[
    "authorization",
    "cookie",
    "token",
    "secret",
    "key",
    "credential",
    "password",
    "auth",
];

/// Returns true if the header name matches a sensitive pattern.
fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_lowercase();
    SENSITIVE_HEADER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// Check that credentials are not being sent over plain HTTP.
///
/// Returns an error if any sensitive headers are present on an `http://` connection.
/// This is fail-closed: operators must fix their config to use HTTPS before credentials
/// will be sent.
fn check_http_credential_safety(
    url: &str,
    headers: &HashMap<String, String>,
) -> Result<(), anyhow::Error> {
    if validate_http_url(url)?.scheme() == "http" {
        let sensitive: Vec<&String> = headers.keys().filter(|k| is_sensitive_header(k)).collect();
        if !sensitive.is_empty() {
            return Err(anyhow::anyhow!(
                "refusing to send credentials over plain HTTP (headers: {}). \
                 Use HTTPS or remove sensitive headers.",
                sensitive
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    Ok(())
}

/// Strip sensitive headers from HTTP connections over plain HTTP.
///
/// Defense-in-depth belt behind [`check_http_credential_safety`].
/// Strips any header whose name contains "auth", "token", "secret", "key",
/// "cookie", "credential", or "password" (case-insensitive) to prevent
/// accidental credential leakage over unencrypted transports.
fn sanitize_headers_for_transport(url: &str, headers: &mut HashMap<String, String>) {
    // Preserve credentials only for a successfully parsed HTTPS endpoint.
    if !matches!(validate_http_url(url), Ok(url) if url.scheme() == "https") {
        let removed: Vec<String> = headers
            .keys()
            .filter(|k| is_sensitive_header(k))
            .cloned()
            .collect();
        for key in &removed {
            headers.remove(key);
        }
        if !removed.is_empty() {
            tracing::warn!(
                url = %redact_url_for_log(url),
                removed_headers = ?removed,
                "stripped sensitive headers from plain HTTP connection — use HTTPS to send credentials"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{Content, RawContent};

    #[test]
    fn content_to_value_text_string() {
        let content = Content::text("hello");
        let val = content_to_value(&content).unwrap();
        assert_eq!(val, Value::String("hello".into()));
    }

    #[test]
    fn content_to_value_text_json() {
        let content = Content::text(r#"{"k":"v"}"#);
        let val = content_to_value(&content).unwrap();
        assert_eq!(val, serde_json::json!({"k": "v"}));
    }

    #[test]
    fn content_to_value_small_image_preserved() {
        let small_data = "a".repeat(1024); // 1KB
        let content = Content::image(small_data.clone(), "image/png");
        let val = content_to_value(&content).unwrap();
        assert_eq!(val["type"], "image");
        assert_eq!(val["data"], small_data);
        assert!(val.get("truncated").is_none());
    }

    #[test]
    fn content_to_value_large_image_preserved() {
        let data = "a".repeat(2 * 1024 * 1024);
        let val = content_into_value(Content::image(data.clone(), "image/png")).unwrap();
        assert_eq!(val["data"], data);
        assert_eq!(val["mime_type"], "image/png");
    }

    #[test]
    fn content_to_value_large_audio_preserved() {
        let data = "a".repeat(2 * 1024 * 1024);
        let val = content_into_value(Content {
            raw: RawContent::Audio(rmcp::model::RawAudioContent {
                data: data.clone(),
                mime_type: "audio/wav".into(),
            }),
            annotations: None,
        })
        .unwrap();
        assert_eq!(val["data"], data);
    }

    #[test]
    fn content_to_value_large_unicode_text_preserved() {
        let text = "€日本".repeat(2 * 1024 * 1024);
        let val = content_into_value(Content::text(text.clone())).unwrap();
        assert_eq!(val, Value::String(text));
    }

    #[test]
    fn structured_error_never_becomes_success() {
        let result: CallToolResult = serde_json::from_value(serde_json::json!({
            "content":[{"type":"text","text":"local operation failed"}],
            "structuredContent":{"partial":true},"isError":true
        }))
        .unwrap();
        assert!(call_tool_result_to_value(result)
            .unwrap_err()
            .to_string()
            .contains("local operation failed"));
    }

    #[test]
    fn content_to_value_normal_text_not_truncated() {
        let normal_text = "x".repeat(1024); // 1KB — well under limit
        let content = Content::text(normal_text.clone());
        let val = content_to_value(&content).unwrap();
        assert_eq!(val, Value::String(normal_text));
    }

    #[test]
    fn sanitize_headers_strips_auth_on_http() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".into(), "Bearer secret".into());
        headers.insert("Content-Type".into(), "application/json".into());
        sanitize_headers_for_transport("http://example.com/mcp", &mut headers);
        assert!(!headers.contains_key("Authorization"));
        assert!(headers.contains_key("Content-Type"));
    }

    #[test]
    fn sanitize_headers_strips_api_key_on_http() {
        let mut headers = HashMap::new();
        headers.insert("X-Api-Key".into(), "sk-123".into());
        headers.insert("Content-Type".into(), "application/json".into());
        sanitize_headers_for_transport("http://example.com/mcp", &mut headers);
        assert!(!headers.contains_key("X-Api-Key"));
        assert!(headers.contains_key("Content-Type"));
    }

    #[test]
    fn sanitize_headers_strips_cookie_on_http() {
        let mut headers = HashMap::new();
        headers.insert("Cookie".into(), "session=abc123".into());
        sanitize_headers_for_transport("http://example.com/mcp", &mut headers);
        assert!(!headers.contains_key("Cookie"));
    }

    #[test]
    fn sanitize_headers_strips_custom_token_on_http() {
        let mut headers = HashMap::new();
        headers.insert("X-Auth-Token".into(), "tok_secret".into());
        headers.insert("X-Secret-Key".into(), "s3cr3t".into());
        headers.insert("X-Custom-Credential".into(), "cred".into());
        headers.insert("X-Password".into(), "pass".into());
        headers.insert("Accept".into(), "application/json".into());
        sanitize_headers_for_transport("http://example.com/mcp", &mut headers);
        assert!(!headers.contains_key("X-Auth-Token"));
        assert!(!headers.contains_key("X-Secret-Key"));
        assert!(!headers.contains_key("X-Custom-Credential"));
        assert!(!headers.contains_key("X-Password"));
        assert!(headers.contains_key("Accept"));
    }

    #[test]
    fn sanitize_headers_preserves_all_on_https() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".into(), "Bearer secret".into());
        headers.insert("X-Api-Key".into(), "sk-123".into());
        headers.insert("Cookie".into(), "session=abc".into());
        sanitize_headers_for_transport("https://example.com/mcp", &mut headers);
        assert!(headers.contains_key("Authorization"));
        assert!(headers.contains_key("X-Api-Key"));
        assert!(headers.contains_key("Cookie"));
    }

    // --- HTTP-SEC-01: rejects credentials on plain HTTP ---
    #[test]
    fn http_sec_01_rejects_creds_on_http() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".into(), "Bearer secret".into());
        let err = check_http_credential_safety("http://example.com/mcp", &headers);
        assert!(err.is_err(), "should reject creds on HTTP");
        let msg = err.unwrap_err().to_string();
        assert!(
            msg.contains("plain HTTP"),
            "error should mention plain HTTP: {msg}"
        );
    }

    // --- HTTP-SEC-02: allows HTTP without credentials ---
    #[test]
    fn http_sec_02_allows_http_without_creds() {
        let mut headers = HashMap::new();
        headers.insert("Content-Type".into(), "application/json".into());
        assert!(check_http_credential_safety("http://example.com/mcp", &headers).is_ok());
        // Empty headers also OK
        assert!(check_http_credential_safety("http://example.com/mcp", &HashMap::new()).is_ok());
    }

    // --- HTTP-SEC-03: allows HTTPS with credentials ---
    #[test]
    fn http_sec_03_allows_https_with_creds() {
        let mut headers = HashMap::new();
        headers.insert("Authorization".into(), "Bearer secret".into());
        headers.insert("X-Api-Key".into(), "sk-123".into());
        assert!(check_http_credential_safety("https://example.com/mcp", &headers).is_ok());
    }

    #[test]
    fn is_sensitive_header_matches() {
        assert!(is_sensitive_header("Authorization"));
        assert!(is_sensitive_header("x-api-key"));
        assert!(is_sensitive_header("Cookie"));
        assert!(is_sensitive_header("X-Auth-Token"));
        assert!(is_sensitive_header("X-Secret-Key"));
        assert!(is_sensitive_header("X-Custom-Credential"));
        assert!(is_sensitive_header("X-Password"));
        assert!(!is_sensitive_header("Content-Type"));
        assert!(!is_sensitive_header("Accept"));
        assert!(!is_sensitive_header("User-Agent"));
    }

    #[test]
    fn stdio_child_env_only_preserves_launch_allowlist_and_explicit_env() {
        let mut explicit = HashMap::new();
        explicit.insert("GITHUB_TOKEN".to_string(), "secret123".to_string());

        let env = stdio_child_env(&explicit);

        assert_eq!(
            env.get("GITHUB_TOKEN").map(String::as_str),
            Some("secret123")
        );
        for key in env.keys() {
            assert!(
                STDIO_ENV_PASSTHROUGH.contains(&key.as_str()) || key == "GITHUB_TOKEN",
                "unexpected inherited env var: {key}"
            );
        }
    }

    #[test]
    fn redact_url_for_log_removes_credentials_query_and_fragment() {
        assert_eq!(
            redact_url_for_log(
                "https://reader:example-password@example.com/mcp?token=example-token#private"
            ),
            "https://example.com/mcp"
        );
        assert_eq!(
            redact_url_for_log("https://example.com/mcp"),
            "https://example.com/mcp"
        );
        assert_eq!(redact_url_for_log("invalid-url"), "[REDACTED URL]");
    }

    #[test]
    fn transport_debug_omits_credential_values() {
        let http = TransportConfig::Http {
            url: "https://example.com/mcp?token=example-token".into(),
            headers: HashMap::from([("X-Api-Key".into(), "example-key".into())]),
        };
        let stdio = TransportConfig::Stdio {
            command: "example-server".into(),
            args: vec!["example-argument".into()],
            env: HashMap::from([("TOKEN".into(), "example-env-value".into())]),
            max_frame_bytes: 256 * 1024 * 1024,
        };
        let debug = format!("{http:?} {stdio:?}");
        for value in [
            "example-token",
            "example-key",
            "example-argument",
            "example-env-value",
        ] {
            assert!(!debug.contains(value));
        }
        assert!(debug.contains("X-Api-Key"));
        assert!(debug.contains("TOKEN"));
    }

    #[test]
    fn custom_header_values_are_sensitive_even_without_known_names() {
        let configured = HashMap::from([
            ("Authorization".into(), "Bearer example-token".into()),
            ("X-Api-Key".into(), "example-key".into()),
            ("Example".into(), "example-private-value".into()),
        ]);
        let headers = http_headers(&configured).unwrap();
        assert!(headers.values().all(http::HeaderValue::is_sensitive));
        let debug = format!("{headers:?}");
        for value in configured.values() {
            assert!(!debug.contains(value));
        }
        assert_eq!(
            headers[&http::HeaderName::from_static("example")]
                .to_str()
                .unwrap(),
            "example-private-value"
        );
    }

    #[test]
    fn http_url_validation_accepts_http_and_https_only() {
        assert_eq!(
            validate_http_url("HTTPS://example.com/mcp")
                .unwrap()
                .scheme(),
            "https"
        );
        for url in ["file:///example", "ftp://example.com/mcp", "not-a-url"] {
            assert!(validate_http_url(url).is_err());
        }
        assert!(validate_http_url("https://reader:example-password@example.com/mcp").is_err());
    }

    #[test]
    fn credential_policy_uses_normalized_url_scheme() {
        let headers = HashMap::from([("X-Api-Key".into(), "example-key".into())]);
        assert!(check_http_credential_safety("HTTP://example.com/mcp", &headers).is_err());
        assert!(check_http_credential_safety("HTTPS://example.com/mcp", &headers).is_ok());
        let mut sanitized = headers.clone();
        sanitize_headers_for_transport("HTTP://example.com/mcp", &mut sanitized);
        assert!(sanitized.is_empty());
    }

    #[tokio::test]
    async fn http_client_returns_redirect_response_without_following() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let bytes_read = socket.read(&mut request).await.unwrap();
            assert!(bytes_read > 0);
            socket.write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /canonical\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let response = http_client()
            .unwrap()
            .get(format!("http://{address}/mcp"))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(response.url().path(), "/mcp");
        server.await.unwrap();
    }

    // --- isError classification tests ---

    #[test]
    fn public_mcp_tool_metadata_retains_schema_and_annotations_not_private_meta() {
        let tool:rmcp::model::Tool=serde_json::from_value(serde_json::json!({
            "name":"sample","title":"Sample","description":"Local sample",
            "inputSchema":{"type":"object"},"outputSchema":{"type":"object","properties":{"count":{"type":"integer"}}},
            "annotations":{"readOnlyHint":true},"execution":{"taskSupport":"optional"},
            "_meta":{"clientOnly":"private"}
        })).unwrap();
        let meta = public_tool_metadata(&tool).unwrap().unwrap();
        assert_eq!(meta["title"], "Sample");
        assert_eq!(
            meta["outputSchema"]["properties"]["count"]["type"],
            "integer"
        );
        assert_eq!(meta["annotations"]["readOnlyHint"], true);
        assert_eq!(meta["execution"]["taskSupport"], "optional");
        assert!(meta.get("_meta").is_none());
    }

    #[test]
    fn call_tool_result_is_error_true_returns_err() {
        let result = CallToolResult::error(vec![Content::text(
            "Invalid params: missing field 'base_url'",
        )]);
        let err = call_tool_result_to_value(result);
        assert!(err.is_err());
        let msg = err.unwrap_err().to_string();
        assert!(
            msg.contains("Invalid params"),
            "expected error text, got: {msg}"
        );
    }

    #[test]
    fn call_tool_result_success_returns_ok() {
        let result = CallToolResult::success(vec![Content::text(r#"{"status": "ok"}"#)]);
        let val = call_tool_result_to_value(result).unwrap();
        assert_eq!(val["status"], "ok");
    }

    #[test]
    fn call_tool_result_error_takes_priority_over_structured_content() {
        let structured = serde_json::json!({"data": "important"});
        let mut result = CallToolResult::error(vec![Content::text("error text")]);
        result.structured_content = Some(structured.clone());
        assert!(call_tool_result_to_value(result)
            .unwrap_err()
            .to_string()
            .contains("error text"));
    }

    // --- Transport death detection tests ---

    #[test]
    fn transport_dead_detects_transport_closed() {
        assert!(is_transport_dead("TransportClosed: channel full"));
        assert!(is_transport_dead("error: transport closed unexpectedly"));
        assert!(is_transport_dead("channel closed by peer"));
        assert!(is_transport_dead("broken pipe while writing"));
        assert!(is_transport_dead("Broken pipe (os error 32)"));
        assert!(is_transport_dead("BrokenPipe"));
    }

    #[test]
    fn transport_dead_rejects_normal_errors() {
        assert!(!is_transport_dead("tool not found: echo"));
        assert!(!is_transport_dead("timeout after 5000ms"));
        assert!(!is_transport_dead("Invalid params: missing field"));
        assert!(!is_transport_dead("connection refused"));
    }

    /// Compile-time guard: TransportConfig is #[non_exhaustive].
    #[test]
    #[allow(unreachable_patterns)]
    fn ne_transport_config_is_non_exhaustive() {
        let config = TransportConfig::Stdio {
            command: "test".into(),
            args: vec![],
            env: HashMap::new(),
            max_frame_bytes: 256 * 1024 * 1024,
        };
        match config {
            TransportConfig::Stdio { .. } | TransportConfig::Http { .. } => {}
            _ => {}
        }
    }
}

#[cfg(test)]
mod metadata_deadline_tests {
    use super::*;
    use rmcp::model::{ClientRequest, ListToolsRequest, PaginatedRequestParams};
    use rmcp::service::{serve_directly, QuitReason};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn request() -> ClientRequest {
        ClientRequest::ListToolsRequest(ListToolsRequest {
            method: Default::default(),
            params: Some(PaginatedRequestParams::default()),
            extensions: Default::default(),
        })
    }

    #[tokio::test]
    async fn metadata_deadline_cancels_exact_id_and_next_request_succeeds() -> Result<()> {
        let (client, server) = tokio::io::duplex(4096);
        let service = serve_directly::<RoleClient, _, _, _, _>((), client, None);
        let (reader, mut writer) = tokio::io::split(server);
        let mut reader = BufReader::new(reader);
        let (result, peer_result) = tokio::join!(
            metadata_request(service.peer(), request(), Duration::from_millis(80)),
            async {
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await??;
                let sent: Value = serde_json::from_str(&line)?;
                assert_eq!(sent["method"], "tools/list");
                line.clear();
                tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await??;
                let cancelled: Value = serde_json::from_str(&line)?;
                assert_eq!(cancelled["method"], "notifications/cancelled");
                assert_eq!(cancelled["params"]["requestId"], sent["id"]);
                // Deliver a late response that must not satisfy a subsequent request.
                let late = serde_json::json!({"jsonrpc":"2.0","id":sent["id"],"error":{"code":-32603,"message":"late metadata response"}});
                writer.write_all(format!("{late}\n").as_bytes()).await?;
                anyhow::Ok(())
            }
        );
        peer_result?;
        assert!(matches!(result, Err(rmcp::ServiceError::Timeout { .. })));
        let (result, peer_result) = tokio::join!(
            metadata_request(service.peer(), request(), Duration::from_secs(2)),
            async {
                let mut line = String::new();
                reader.read_line(&mut line).await?;
                let sent: Value = serde_json::from_str(&line)?;
                let reply =
                    serde_json::json!({"jsonrpc":"2.0","id":sent["id"],"result":{"tools":[]}});
                writer.write_all(format!("{reply}\n").as_bytes()).await?;
                anyhow::Ok(())
            }
        );
        peer_result?;
        assert!(matches!(
            result?,
            rmcp::model::ServerResult::ListToolsResult(_)
        ));
        writer.shutdown().await?;
        assert!(matches!(service.waiting().await?, QuitReason::Closed));
        Ok(())
    }

    #[tokio::test]
    async fn blocked_metadata_writer_cannot_extend_deadline_indefinitely() -> Result<()> {
        let (client, _peer) = tokio::io::duplex(1);
        let service = serve_directly::<RoleClient, _, _, _, _>((), client, None);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            metadata_request(service.peer(), request(), Duration::from_millis(50)),
        )
        .await?;
        assert!(matches!(result, Err(rmcp::ServiceError::Timeout { .. })));
        // Release the blocked pipe before shutdown.
        drop(_peer);
        tokio::time::timeout(Duration::from_secs(6), service.waiting()).await??;
        Ok(())
    }
}
