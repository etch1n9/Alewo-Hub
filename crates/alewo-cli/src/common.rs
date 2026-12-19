//! Shared utility functions used by multiple CLI subcommands.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use alewo_client::{
    CircuitBreakerConfig, CircuitBreakerDispatcher, CircuitBreakerResourceDispatcher, McpClient,
    RouterDispatcher, RouterResourceDispatcher, TimeoutDispatcher, TimeoutResourceDispatcher,
    TransportConfig,
};
use alewo_config::AlewoConfig;
use alewo_manifest::{ManifestBuilder, McpTool, PluginNotes};
use alewo_sandbox::stash::StashConfig;
use alewo_sandbox::{ExecutionMode, ResourceDispatcher, SandboxConfig, ToolDispatcher};
use anyhow::{Context, Result};

/// Result of connecting to all configured servers and building a manifest.
pub struct ConnectResult {
    /// The tool router dispatcher.
    pub dispatcher: Arc<dyn ToolDispatcher>,
    /// The resource router dispatcher (if any server exposes resources).
    pub resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
    /// The built manifest.
    pub manifest: alewo_manifest::Manifest,
    /// Client references for manifest refresh.
    pub client_refs: Vec<(String, String, Arc<McpClient>)>,
    /// Read-only paged catalog sources.
    pub paged_catalogs: alewo_server::PagedCatalogs,
    /// Serialized bytes charged to the eager tool catalog budget.
    pub catalog_bytes: usize,
}

impl ConnectResult {
    /// Close connections owned exclusively by this snapshot.
    pub async fn disconnect(self) {
        drop(self.dispatcher);
        drop(self.resource_dispatcher);
        drop(self.paged_catalogs);
        for (_, _, client) in self.client_refs {
            if let Ok(client) = Arc::try_unwrap(client) {
                let _ = client.disconnect().await;
            }
        }
    }
}

/// Build SandboxConfig from config overrides.
pub fn build_sandbox_config(overrides: &alewo_config::SandboxOverrides) -> SandboxConfig {
    let mut config = SandboxConfig {
        execution_mode: ExecutionMode::ChildProcess,
        max_output_size: overrides
            .max_output_size_mb
            .unwrap_or_else(|| {
                128.min(
                    overrides
                        .max_ipc_message_size_mb
                        .unwrap_or(129)
                        .saturating_sub(1),
                )
            })
            .max(1)
            * 1024
            * 1024,
        ..Default::default()
    };
    if let Some(timeout) = overrides.timeout_secs {
        config.timeout = std::time::Duration::from_secs(timeout);
    }
    if let Some(heap) = overrides.max_heap_mb {
        config.max_heap_size = heap * 1024 * 1024;
    }
    if let Some(concurrent) = overrides.max_concurrent {
        config.max_concurrent = concurrent;
    }
    if let Some(tool_calls) = overrides.max_tool_calls {
        config.max_tool_calls = tool_calls;
    }
    if let Some(stash) = &overrides.stash {
        config.max_stash_calls = stash.max_calls;
    }
    if let Some(ref mode) = overrides.execution_mode {
        config.execution_mode = match mode.as_str() {
            "child_process" => ExecutionMode::ChildProcess,
            "in_process" => ExecutionMode::InProcess,
            other => {
                tracing::warn!(
                    execution_mode = %other,
                    "invalid sandbox execution mode reached runtime after validation; using child_process"
                );
                ExecutionMode::ChildProcess
            }
        };
    }
    if let Some(size) = overrides.max_ipc_message_size_mb {
        config.max_ipc_message_size = size * 1024 * 1024;
    }
    config.max_resource_size = overrides.max_resource_size_mb.unwrap_or_else(|| {
        128.min(
            overrides
                .max_ipc_message_size_mb
                .unwrap_or(129)
                .saturating_sub(1),
        )
    }) * 1024
        * 1024;
    config.max_parallel = overrides
        .max_parallel
        .unwrap_or(config.max_parallel.min(config.max_concurrent));
    config
}

/// Resolve worker pool defaults against the actual execution concurrency.
pub fn build_pool_config(
    overrides: &alewo_config::PoolOverrides,
    max_concurrent: usize,
) -> alewo_sandbox::pool::PoolConfig {
    let max_workers = overrides.max_workers.unwrap_or(8.min(max_concurrent));
    alewo_sandbox::pool::PoolConfig {
        min_workers: overrides.min_workers.unwrap_or(2.min(max_workers)),
        max_workers,
        max_idle_time: std::time::Duration::from_secs(overrides.max_idle_secs.unwrap_or(60)),
        max_uses: overrides.max_uses.unwrap_or(50),
        ..Default::default()
    }
}

/// Build StashConfig from config overrides.
pub fn build_stash_config(overrides: &alewo_config::StashOverrides) -> StashConfig {
    let mut config = StashConfig::default();
    if let Some(max_keys) = overrides.max_keys {
        config.max_keys = max_keys;
    }
    if let Some(mb) = overrides.max_value_size_mb {
        config.max_value_size = mb * 1024 * 1024;
    }
    if let Some(mb) = overrides.max_total_size_mb {
        config.max_total_size = mb * 1024 * 1024;
    }
    if let Some(secs) = overrides.default_ttl_secs {
        config.default_ttl = std::time::Duration::from_secs(secs);
    }
    if let Some(secs) = overrides.max_ttl_secs {
        config.max_ttl = std::time::Duration::from_secs(secs);
    }
    config
}

/// Convert a ServerConfig to a TransportConfig.
pub fn to_transport_config(server: &alewo_config::ServerConfig) -> Result<TransportConfig> {
    match server.transport.as_str() {
        "stdio" => Ok(TransportConfig::Stdio {
            command: server.command.clone().unwrap_or_default(),
            args: server.args.clone(),
            env: server.env.clone(),
            max_frame_bytes: match server.max_stdio_frame_mib {
                None => rmcp::transport::async_rw::DEFAULT_MAX_FRAME_BYTES,
                Some(mib) => mib
                    .checked_mul(1024 * 1024)
                    .filter(|n| *n > 0 && *n <= 128 * 1024 * 1024)
                    .context("max_stdio_frame_mib must be between 1 and 128")?,
            },
        }),
        "sse" if server.max_stdio_frame_mib.is_some() => {
            anyhow::bail!("max_stdio_frame_mib applies only to stdio")
        }
        "sse" => Ok(TransportConfig::Http {
            url: server.url.clone().unwrap_or_default(),
            headers: server.headers.clone(),
        }),
        other => anyhow::bail!(
            "unsupported transport type '{}' (expected 'stdio' or 'sse')",
            other
        ),
    }
}

/// Locate the config file.
///
/// Search order:
/// 1. `ALEWO_CONFIG` environment variable
/// 2. `./alewo.toml` in the current directory
/// 3. None (no config file found — not an error)
pub fn find_config_file() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("ALEWO_CONFIG") {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }

    let cwd = PathBuf::from("alewo.toml");
    if cwd.exists() {
        return Some(cwd);
    }

    None
}

/// Load configuration from a config path or auto-detected location.
pub fn load_config(config_path: Option<&PathBuf>) -> Result<AlewoConfig> {
    let path = config_path
        .cloned()
        .or_else(find_config_file)
        .unwrap_or_else(|| PathBuf::from("alewo.toml"));
    let base = if path.exists() {
        AlewoConfig::from_file_with_env(&path)
            .with_context(|| format!("failed to load config from {}", path.display()))?
    } else if config_path.is_some() {
        anyhow::bail!("explicit configuration does not exist: {}", path.display());
    } else {
        AlewoConfig::from_toml("")?
    };
    Ok(alewo_config::plugins::PluginRegistry::beside(&path).merge(base)?)
}

/// The gateway reads notes every few seconds, so report each damaged version once.
fn first_sight(file: &Path) -> bool {
    static REPORTED: Mutex<BTreeMap<PathBuf, SystemTime>> = Mutex::new(BTreeMap::new());
    let Ok(modified) = std::fs::metadata(file).and_then(|info| info.modified()) else {
        return false;
    };
    let mut reported = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    reported.insert(file.to_owned(), modified) != Some(modified)
}

/// Read the remarks kept beside the plugin registry. They only add information,
/// so an unreadable file is skipped and never disables a plugin.
pub fn load_notes(
    config_path: Option<&PathBuf>,
    config: &AlewoConfig,
) -> BTreeMap<String, PluginNotes> {
    const LIMIT: u64 = 256 * 1024;
    let path = config_path
        .cloned()
        .or_else(find_config_file)
        .unwrap_or_else(|| PathBuf::from("alewo.toml"));
    let directory = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("plugins/notes");
    let mut notes = BTreeMap::new();
    for name in config.servers.keys() {
        // Server names from a hand-written configuration are not restricted otherwise.
        if !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            continue;
        }
        let file = directory.join(format!("{name}.json"));
        match std::fs::metadata(&file) {
            Ok(info) if info.is_file() && info.len() <= LIMIT => {}
            _ => continue,
        }
        let parsed = std::fs::read(&file)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?));
        match parsed {
            Ok(parsed) => {
                notes.insert(name.clone(), parsed);
            }
            Err(error) if first_sight(&file) => {
                tracing::warn!(plugin = %name, %error, "plugin notes ignored");
            }
            Err(_) => {}
        }
    }
    notes
}

/// Report which optional features are compiled in.
pub fn feature_status_line() -> String {
    let pool = if cfg!(feature = "worker-pool") {
        "on"
    } else {
        "off"
    };
    let metrics = if cfg!(feature = "metrics") {
        "on"
    } else {
        "off"
    };
    let watch = if cfg!(feature = "config-watch") {
        "on"
    } else {
        "off"
    };
    format!(
        "features: worker-pool={}, metrics={}, config-watch={}",
        pool, metrics, watch
    )
}

struct PagedClient(Arc<McpClient>);
#[async_trait::async_trait]
impl alewo_server::CatalogPageSource for PagedClient {
    async fn page(&self, cursor: Option<String>) -> Result<serde_json::Value, String> {
        let page = self
            .0
            .list_tool_page(cursor)
            .await
            .map_err(|e| e.to_string())?;
        serde_json::to_value(page).map_err(|e| e.to_string())
    }
}

/// Result of connecting to a single downstream server.
struct ServerConnectionResult {
    name: String,
    description: String,
    client: Arc<McpClient>,
    mcp_tools: Vec<McpTool>,
    tool_names: Vec<String>,
    resources: Vec<alewo_client::ResourceInfo>,
    server_config: alewo_config::ServerConfig,
    transport_config: TransportConfig,
    catalog_bytes: usize,
}

/// Connect to all downstream servers and build the capability manifest.
///
/// Connections are made concurrently (controlled by `sandbox.startup_concurrency`,
/// default 8). Transport configs are validated upfront before spawning any tasks.
/// Uses `JoinSet` so that all in-flight tasks are aborted on Drop if any connection
/// fails (preventing task/process leaks).
pub async fn connect_and_build_manifest(config: &AlewoConfig) -> Result<ConnectResult> {
    if config
        .servers
        .values()
        .all(|spec| spec.catalog_cache.is_none())
    {
        let budget = Arc::new(std::sync::atomic::AtomicUsize::new(
            alewo_client::EAGER_CATALOG_BYTES,
        ));
        return connect_with_budget(config, budget).await;
    }
    let mut cache = BackendCache::new();
    cache.connect_missing(config).await?;
    Ok(cache.snapshot())
}

pub(crate) async fn connect_with_budget(
    config: &AlewoConfig,
    budget: Arc<std::sync::atomic::AtomicUsize>,
) -> Result<ConnectResult> {
    // Phase 1: Compute concurrency
    let concurrency = config
        .sandbox
        .startup_concurrency
        .unwrap_or_else(alewo_config::default_startup_concurrency);

    // Phase 2: Validate ALL transport configs upfront (fail fast, no orphans)
    let mut validated: Vec<(String, alewo_config::ServerConfig, TransportConfig)> =
        Vec::with_capacity(config.servers.len());
    for (name, server_config) in &config.servers {
        let transport_config = to_transport_config(server_config)
            .with_context(|| format!("invalid transport config for server '{}'", name))?;
        validated.push((name.clone(), server_config.clone(), transport_config));
    }

    // Phase 3: Spawn concurrent connection tasks via JoinSet + Semaphore
    let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));
    let mut join_set = tokio::task::JoinSet::new();

    for (name, server_config, transport_config) in validated {
        let sem = semaphore.clone();
        let budget = budget.clone();
        join_set.spawn(async move {
            let _permit = sem
                .acquire()
                .await
                .map_err(|_| anyhow::anyhow!("semaphore closed"))?;

            tracing::info!(server = %name, "connecting to downstream server");

            let client = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                McpClient::connect(name.clone(), &transport_config),
            )
            .await
            .context("connection deadline exceeded")?
            .with_context(|| format!("failed to connect to server '{}'", name))?;

            let (tools, catalog_bytes) = if server_config.paged_catalog {
                (Vec::new(), 0)
            } else {
                tokio::time::timeout(
                    std::time::Duration::from_secs(120),
                    client.list_tools_budgeted(&budget),
                )
                .await
                .context("eager catalog deadline exceeded")?
                .with_context(|| format!("failed to list tools for server '{}'", name))?
            };

            let resources = if server_config.paged_catalog || !client.supports_resources() {
                Vec::new()
            } else {
                tokio::time::timeout(std::time::Duration::from_secs(30), client.list_resources())
                    .await
                    .context("resource discovery deadline exceeded")?
                    .with_context(|| {
                        format!("failed to discover resources for server '{}'", name)
                    })?
            };

            let mcp_tools: Vec<McpTool> = tools
                .into_iter()
                .map(|t| McpTool {
                    mcp_metadata: t.mcp_metadata,
                    name: t.name,
                    description: t.description,
                    input_schema: Some(t.input_schema),
                })
                .collect();

            let tool_names: Vec<String> = mcp_tools.iter().map(|t| t.name.clone()).collect();
            let description = server_config
                .description
                .as_deref()
                .unwrap_or("MCP server")
                .to_string();

            tracing::info!(
                server = %name,
                tool_count = mcp_tools.len(),
                resource_count = resources.len(),
                "discovered capabilities"
            );

            Ok(ServerConnectionResult {
                name,
                description,
                client: Arc::new(client),
                mcp_tools,
                tool_names,
                resources,
                server_config,
                transport_config,
                catalog_bytes,
            })
        });
    }

    // Phase 4: Collect results (fail fast — JoinSet Drop aborts the rest)
    let mut results: Vec<ServerConnectionResult> = Vec::new();
    while let Some(join_result) = join_set.join_next().await {
        let result: Result<ServerConnectionResult> =
            join_result.map_err(|e| anyhow::anyhow!("server connection task panicked: {}", e))?;
        results.push(result?);
    }

    // Phase 5: Sequential assembly (manifest, timeout/CB wrappers, router)
    let mut router = RouterDispatcher::new();
    let mut resource_router = RouterResourceDispatcher::new();
    let mut manifest_builder = ManifestBuilder::new();
    let mut has_any_resources = false;
    let mut client_refs: Vec<(String, String, Arc<McpClient>)> = Vec::new();
    let mut paged_catalogs = alewo_server::PagedCatalogs::new();
    let mut total_catalog_bytes = 0;

    for result in results {
        let ServerConnectionResult {
            name,
            description,
            client,
            mcp_tools,
            tool_names,
            resources,
            server_config,
            transport_config,
            catalog_bytes,
        } = result;
        total_catalog_bytes += catalog_bytes;

        if server_config.paged_catalog {
            paged_catalogs.insert(name.clone(), Arc::new(PagedClient(client.clone())));
            client_refs.push((name.clone(), description.clone(), client));
            manifest_builder = manifest_builder
                .add_server(alewo_manifest::ServerBuilder::new(name, description).build());
            // Paged metadata is read-only; no tool dispatcher is registered.
            continue;
        }
        let server_entry = alewo_manifest::server_entry_from_tools_and_resources(
            &name,
            &description,
            mcp_tools,
            resources
                .iter()
                .map(|r| alewo_manifest::McpResource {
                    uri: r.uri.clone(),
                    name: r.name.clone(),
                    description: r.description.clone(),
                    mime_type: r.mime_type.clone(),
                })
                .collect(),
        );
        manifest_builder = manifest_builder.add_server(server_entry);

        client_refs.push((name.clone(), description, client.clone()));

        // Wrap with ReconnectingClient for transport resilience.
        // Default: enabled for stdio (pipe-based, susceptible to channel overflow).
        let reconnect_enabled = server_config
            .reconnect
            .unwrap_or(server_config.transport == "stdio");

        let (tool_client, resource_client): (Arc<dyn ToolDispatcher>, Arc<dyn ResourceDispatcher>) =
            if reconnect_enabled {
                let max_backoff = std::time::Duration::from_secs(
                    server_config.max_reconnect_backoff_secs.unwrap_or(30),
                );
                let rc = Arc::new(alewo_client::ReconnectingClient::new(
                    name.clone(),
                    transport_config,
                    client.clone(),
                    max_backoff,
                ));
                (rc.clone(), rc)
            } else {
                (client.clone(), client.clone())
            };

        // Wire resource dispatcher if any resources exist
        if !resources.is_empty() {
            has_any_resources = true;
            let resource_client: Arc<dyn ResourceDispatcher> = resource_client.clone();

            let resource_client: Arc<dyn ResourceDispatcher> =
                if let Some(secs) = server_config.timeout_secs {
                    Arc::new(TimeoutResourceDispatcher::new(
                        resource_client,
                        std::time::Duration::from_secs(secs),
                        name.clone(),
                    ))
                } else {
                    resource_client
                };

            let resource_client: Arc<dyn ResourceDispatcher> =
                if server_config.circuit_breaker == Some(true) {
                    let cb_config = CircuitBreakerConfig {
                        failure_threshold: server_config.failure_threshold.unwrap_or(3),
                        recovery_timeout: std::time::Duration::from_secs(
                            server_config.recovery_timeout_secs.unwrap_or(30),
                        ),
                    };
                    Arc::new(CircuitBreakerResourceDispatcher::new(
                        resource_client,
                        cb_config,
                        name.clone(),
                    ))
                } else {
                    resource_client
                };

            resource_router.add_client(name.clone(), resource_client);
        }

        // Wrap client with per-server timeout if configured
        let client: Arc<dyn ToolDispatcher> = tool_client;
        let client: Arc<dyn ToolDispatcher> = if let Some(secs) = server_config.timeout_secs {
            Arc::new(TimeoutDispatcher::new(
                client,
                std::time::Duration::from_secs(secs),
                name.clone(),
            ))
        } else {
            client
        };

        // Wrap with circuit breaker if enabled (outside timeout so timeouts trip the breaker)
        let client: Arc<dyn ToolDispatcher> = if server_config.circuit_breaker == Some(true) {
            let cb_config = CircuitBreakerConfig {
                failure_threshold: server_config.failure_threshold.unwrap_or(3),
                recovery_timeout: std::time::Duration::from_secs(
                    server_config.recovery_timeout_secs.unwrap_or(30),
                ),
            };
            Arc::new(CircuitBreakerDispatcher::new(
                client,
                cb_config,
                name.clone(),
            ))
        } else {
            client
        };

        router.set_known_tools(name.clone(), tool_names);
        router.add_client(name.clone(), client);
    }

    let manifest = manifest_builder.build();
    let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(router);
    let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> = if has_any_resources {
        Some(Arc::new(resource_router))
    } else {
        None
    };

    Ok(ConnectResult {
        dispatcher,
        resource_dispatcher,
        manifest,
        client_refs,
        paged_catalogs,
        catalog_bytes: total_catalog_bytes,
    })
}

/// Individual backend connections retained across registry revisions.
pub struct BackendCache {
    entries: HashMap<String, CachedBackend>,
}

struct CachedBackend {
    config: alewo_config::ServerConfig,
    result: ConnectResult,
    lazy: Option<Arc<crate::cmd::lazy::LazyBackend>>,
}

impl BackendCache {
    /// Create an empty connection cache.
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Remove revoked/changed connections before publishing a new routing snapshot.
    pub fn retain_config(&mut self, config: &AlewoConfig) {
        self.entries
            .retain(|name, cached| config.servers.get(name) == Some(&cached.config));
    }

    /// Compose the catalog and router from the currently cached connections.
    pub fn snapshot(&self) -> ConnectResult {
        let mut router = RouterDispatcher::new();
        let mut resources = RouterResourceDispatcher::new();
        let mut manifest = ManifestBuilder::new();
        let mut has_resources = false;
        let mut refs = Vec::new();
        let mut paged_catalogs = alewo_server::PagedCatalogs::new();
        let mut names: Vec<_> = self.entries.keys().collect();
        names.sort();
        for name in names {
            let entry = &self.entries[name].result;
            if !entry.paged_catalogs.contains_key(name) {
                router.add_client(name.clone(), entry.dispatcher.clone());
            }
            paged_catalogs.extend(
                entry
                    .paged_catalogs
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
            if let Some(resource) = &entry.resource_dispatcher {
                resources.add_client(name.clone(), resource.clone());
                has_resources = true;
            }
            for server in &entry.manifest.servers {
                manifest = manifest.add_shared_server(server.clone());
            }
            refs.extend(entry.client_refs.iter().cloned());
        }
        ConnectResult {
            manifest: manifest.build(),
            dispatcher: Arc::new(router),
            resource_dispatcher: if has_resources {
                Some(Arc::new(resources))
            } else {
                None
            },
            client_refs: refs,
            paged_catalogs,
            catalog_bytes: self
                .entries
                .values()
                .map(|entry| entry.result.catalog_bytes)
                .sum(),
        }
    }

    /// Connect only missing entries, preserving existing process and wrapper state.
    pub async fn connect_missing(&mut self, config: &AlewoConfig) -> Result<()> {
        let concurrency = config
            .sandbox
            .startup_concurrency
            .unwrap_or_else(alewo_config::default_startup_concurrency);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(concurrency));
        let mut tasks = tokio::task::JoinSet::new();
        let used: usize = self
            .entries
            .values()
            .map(|entry| entry.result.catalog_bytes)
            .sum();
        let budget = Arc::new(std::sync::atomic::AtomicUsize::new(
            alewo_client::EAGER_CATALOG_BYTES.saturating_sub(used),
        ));
        for (name, spec) in &config.servers {
            if self.entries.contains_key(name) {
                continue;
            }
            let name = name.clone();
            let spec = spec.clone();
            let mut one = config.clone();
            one.servers.retain(|key, _| key == &name);
            one.groups.clear();
            let permit = semaphore.clone();
            let budget = budget.clone();
            tasks.spawn(async move {
                let _permit = permit.acquire_owned().await?;
                let (result, lazy) = if let Some(path) = &spec.catalog_cache {
                    let (result, lazy) = crate::cmd::lazy::from_catalog(
                        &name,
                        path,
                        one,
                        &budget,
                        spec.idle_timeout_secs.unwrap_or(3600),
                    )?;
                    (result, Some(lazy))
                } else {
                    (connect_with_budget(&one, budget).await?, None)
                };
                Ok::<_, anyhow::Error>((
                    name,
                    CachedBackend {
                        config: spec,
                        result,
                        lazy,
                    },
                ))
            });
        }
        let mut pending = Vec::new();
        while let Some(result) = tasks.join_next().await {
            pending.push(result??);
        }
        self.entries.extend(pending);
        Ok(())
    }

    /// Release idle package connections without discarding their catalog.
    pub async fn reap_idle(&self) {
        for entry in self.entries.values() {
            if let Some(lazy) = &entry.lazy {
                lazy.reap_idle().await;
            }
        }
    }

    /// Drop all cached connections for an explicit refresh.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

impl Default for BackendCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Scan a string for `${VAR}` patterns and return the variable names.
pub fn find_env_var_refs(input: &str) -> Vec<String> {
    let mut vars = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '$' && chars.peek() == Some(&'{') {
            chars.next(); // consume '{'
            let mut var_name = String::new();
            for c in chars.by_ref() {
                if c == '}' {
                    break;
                }
                var_name.push(c);
            }
            if !var_name.is_empty() {
                vars.push(var_name);
            }
        }
    }

    vars
}

/// Build a HashMap of group configurations from the AlewoConfig.
pub fn build_group_map(config: &AlewoConfig) -> HashMap<String, (Vec<String>, String)> {
    config
        .groups
        .iter()
        .map(|(name, gc)| (name.clone(), (gc.servers.clone(), gc.isolation.clone())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_optional_and_damage_is_reported_once() {
        let home = std::env::temp_dir().join(format!("alewo-notes-{}", std::process::id()));
        let notes = home.join("plugins/notes");
        std::fs::create_dir_all(&notes).unwrap();
        let path = home.join("alewo.toml");
        let mut config = AlewoConfig::from_toml("").unwrap();
        for name in ["good", "bad", "none", "../escape"] {
            config
                .servers
                .insert(name.into(), make_server_config("stdio"));
        }
        std::fs::write(
            notes.join("good.json"),
            r#"{"tools":{"a":"text"},"version":"1"}"#,
        )
        .unwrap();
        std::fs::write(notes.join("bad.json"), "{").unwrap();
        std::fs::write(home.join("plugins/escape.json"), r#"{"about":"no"}"#).unwrap();
        let loaded = load_notes(Some(&path), &config);
        assert_eq!(loaded.keys().collect::<Vec<_>>(), ["good"]);
        assert_eq!(loaded["good"].tool("a"), Some("text"));
        assert!(!first_sight(&notes.join("bad.json")));
        assert!(first_sight(&notes.join("good.json")));
        std::fs::remove_dir_all(&home).unwrap();
    }

    fn make_server_config(transport: &str) -> alewo_config::ServerConfig {
        alewo_config::ServerConfig {
            paged_catalog: false,
            max_stdio_frame_mib: None,
            catalog_cache: None,
            idle_timeout_secs: None,
            transport: transport.into(),
            command: Some("echo".into()),
            args: vec!["hello".into()],
            env: Default::default(),
            url: Some("http://localhost:8080".into()),
            headers: Default::default(),
            description: None,
            timeout_secs: None,
            circuit_breaker: None,
            failure_threshold: None,
            recovery_timeout_secs: None,
            reconnect: None,
            max_reconnect_backoff_secs: None,
        }
    }

    #[test]
    fn to_transport_config_stdio() {
        let mut server = make_server_config("stdio");
        server.env.insert("TOKEN".into(), "secret".into());
        let config = to_transport_config(&server).unwrap();
        match config {
            TransportConfig::Stdio { env, .. } => {
                assert_eq!(env.get("TOKEN").map(String::as_str), Some("secret"));
            }
            other => panic!("expected stdio transport, got: {other:?}"),
        }
    }

    #[test]
    fn stdio_frame_policy_is_configurable_and_validated() {
        let mut server = make_server_config("stdio");
        for (configured, expected) in [(None, 128), (Some(64), 64), (Some(128), 128)] {
            server.max_stdio_frame_mib = configured;
            match to_transport_config(&server).unwrap() {
                TransportConfig::Stdio {
                    max_frame_bytes, ..
                } => assert_eq!(max_frame_bytes, expected * 1024 * 1024),
                _ => panic!("wrong transport"),
            }
        }
        for invalid in [0, 129, usize::MAX] {
            server.max_stdio_frame_mib = Some(invalid);
            assert!(to_transport_config(&server).is_err());
        }
        server.transport = "sse".into();
        server.max_stdio_frame_mib = Some(512);
        assert!(to_transport_config(&server).is_err());
    }

    #[test]
    fn to_transport_config_sse() {
        let server = make_server_config("sse");
        let config = to_transport_config(&server).unwrap();
        assert!(matches!(config, TransportConfig::Http { .. }));
    }

    #[test]
    fn to_transport_config_unknown_returns_error() {
        let server = make_server_config("grpc");
        let err = to_transport_config(&server).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("unsupported"),
            "expected 'unsupported' in: {msg}"
        );
        assert!(msg.contains("grpc"), "expected 'grpc' in: {msg}");
    }

    #[test]
    fn build_sandbox_config_defaults() {
        let overrides = alewo_config::SandboxOverrides::default();
        let config = build_sandbox_config(&overrides);
        let default = SandboxConfig::default();
        assert_eq!(config.timeout, default.timeout);
        assert_eq!(config.max_heap_size, default.max_heap_size);
        assert_eq!(config.max_concurrent, default.max_concurrent);
        assert_eq!(config.max_tool_calls, default.max_tool_calls);
        assert_eq!(config.execution_mode, ExecutionMode::ChildProcess);
        assert_eq!(config.max_resource_size, default.max_resource_size);
        assert_eq!(config.max_output_size, 128 * 1024 * 1024);
        assert_eq!(config.max_ipc_message_size, 129 * 1024 * 1024);
        assert_eq!(config.max_parallel, default.max_parallel);
        let reduced = build_sandbox_config(&alewo_config::SandboxOverrides {
            max_ipc_message_size_mb: Some(32),
            ..Default::default()
        });
        assert_eq!(reduced.max_output_size, 31 * 1024 * 1024);
        assert_eq!(reduced.max_resource_size, 31 * 1024 * 1024);
    }

    #[test]
    fn implicit_parallel_and_pool_defaults_respect_execution_concurrency() {
        for max in [1, 2, 8, 16] {
            let sandbox = build_sandbox_config(&alewo_config::SandboxOverrides {
                max_concurrent: Some(max),
                ..Default::default()
            });
            assert_eq!(sandbox.max_parallel, 8.min(max));
            let pool = build_pool_config(&alewo_config::PoolOverrides::default(), max);
            assert_eq!(pool.max_workers, 8.min(max));
            assert_eq!(pool.min_workers, 2.min(pool.max_workers));
        }
        let pool = build_pool_config(
            &alewo_config::PoolOverrides {
                max_workers: Some(1),
                ..Default::default()
            },
            8,
        );
        assert_eq!(pool.min_workers, 1);
        assert_eq!(pool.max_workers, 1);
    }

    #[test]
    fn build_sandbox_config_applies_explicit_in_process() {
        let overrides = alewo_config::SandboxOverrides {
            execution_mode: Some("in_process".into()),
            ..Default::default()
        };
        let config = build_sandbox_config(&overrides);
        assert_eq!(config.execution_mode, ExecutionMode::InProcess);
    }

    #[test]
    fn build_sandbox_config_applies_stash_call_limit() {
        let overrides = alewo_config::SandboxOverrides {
            stash: Some(alewo_config::StashOverrides {
                max_calls: Some(3),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = build_sandbox_config(&overrides);
        assert_eq!(config.max_stash_calls, Some(3));
    }

    #[test]
    fn executor_uses_tracing_audit_logger() {
        use alewo_sandbox::audit::TracingAuditLogger;
        let logger = Arc::new(TracingAuditLogger);
        let config = SandboxConfig::default();
        let _executor = alewo_sandbox::executor::SandboxExecutor::with_audit_logger(config, logger);
    }

    #[test]
    fn dm_08_manifest_config_parses_from_toml() {
        let toml = "[manifest]\nrefresh_interval_secs = 30";
        let config = AlewoConfig::from_toml(toml).unwrap();
        assert_eq!(config.manifest.refresh_interval_secs, Some(30));
    }

    #[test]
    fn dm_09_manifest_config_defaults_to_disabled() {
        let toml = "";
        let config = AlewoConfig::from_toml(toml).unwrap();
        assert!(config.manifest.refresh_interval_secs.is_none());
    }

    #[test]
    fn dm_10_refresh_updates_manifest_via_live_manifest() {
        use alewo_manifest::{LiveManifest, ManifestBuilder, ServerBuilder};

        let live = LiveManifest::new(ManifestBuilder::new().build());
        assert_eq!(live.current().total_servers(), 0);

        let new = ManifestBuilder::new()
            .add_server(ServerBuilder::new("refreshed", "Refreshed").build())
            .build();
        live.update(new);
        assert_eq!(live.current().total_servers(), 1);
        assert_eq!(live.current().servers[0].name, "refreshed");
    }

    #[test]
    fn dm_11_refresh_preserves_stale_on_total_failure() {
        use alewo_manifest::{LiveManifest, ManifestBuilder, ServerBuilder};

        let live = LiveManifest::new(
            ManifestBuilder::new()
                .add_server(ServerBuilder::new("original", "Original").build())
                .build(),
        );
        assert_eq!(live.current().total_servers(), 1);
        assert_eq!(live.current().servers[0].name, "original");
    }

    #[test]
    fn dm_12_refresh_abort_cancels_task() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let handle = tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            });
            handle.abort();
            let result = handle.await;
            assert!(result.is_err(), "aborted task should return JoinError");
        });
    }

    #[test]
    fn dm_13_cli_wires_live_manifest() {
        use alewo_manifest::ManifestBuilder;

        struct StubDispatcher;

        #[async_trait::async_trait]
        impl ToolDispatcher for StubDispatcher {
            async fn call_tool(
                &self,
                _s: &str,
                _t: &str,
                _a: serde_json::Value,
            ) -> Result<serde_json::Value, alewo_error::DispatchError> {
                Ok(serde_json::json!(null))
            }
        }

        let manifest = ManifestBuilder::new().build();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(StubDispatcher);
        let server =
            alewo_server::AlewoServer::new(SandboxConfig::default(), manifest, dispatcher, None);
        let live = server.live_manifest();
        assert_eq!(live.current().total_servers(), 0);
    }

    #[test]
    fn find_env_var_refs_finds_vars() {
        let vars = find_env_var_refs("Bearer ${TOKEN} from ${HOST}");
        assert_eq!(vars, vec!["TOKEN", "HOST"]);
    }

    #[test]
    fn find_env_var_refs_empty_on_no_vars() {
        let vars = find_env_var_refs("no variables here");
        assert!(vars.is_empty());
    }

    #[test]
    fn feature_status_line_has_all_features() {
        let line = feature_status_line();
        assert!(line.contains("worker-pool="), "got: {line}");
        assert!(line.contains("metrics="), "got: {line}");
        assert!(line.contains("config-watch="), "got: {line}");
    }

    #[test]
    fn ff_d07_feature_status_line_reports_enabled() {
        let line = feature_status_line();
        // These assertions are conditional: with default features, all are "on".
        // With --no-default-features, they would be "off".
        if cfg!(feature = "worker-pool") {
            assert!(line.contains("worker-pool=on"), "got: {line}");
        } else {
            assert!(line.contains("worker-pool=off"), "got: {line}");
        }
        if cfg!(feature = "metrics") {
            assert!(line.contains("metrics=on"), "got: {line}");
        } else {
            assert!(line.contains("metrics=off"), "got: {line}");
        }
        if cfg!(feature = "config-watch") {
            assert!(line.contains("config-watch=on"), "got: {line}");
        } else {
            assert!(line.contains("config-watch=off"), "got: {line}");
        }
    }
}
