#![warn(missing_docs)]

//! # alewo-server
//!
//! MCP server for the Alewo-Hub Code Mode Gateway.
//!
//! Exposes exactly two tools to agents:
//! - `search` — query the capability manifest to discover tools
//! - `execute` — run code against the tool API
//!
//! This collapses N servers x M tools into a fixed ~1,000 token footprint.

mod output;

use std::sync::{Arc, RwLock};
use std::time::Duration;

use alewo_manifest::{discovery::search, LiveManifest, Manifest};
use alewo_sandbox::groups::{
    GroupEnforcingDispatcher, GroupEnforcingResourceDispatcher, GroupPolicy, SharedGroupLock,
};
use alewo_sandbox::stash::{SessionStash, StashConfig};
use alewo_sandbox::{
    ResourceDispatcher, SandboxConfig, SandboxError, SandboxExecutor, StashDispatcher,
    ToolDispatcher,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Content, Implementation, ServerCapabilities, ServerInfo};
use rmcp::schemars::JsonSchema;
use rmcp::{tool, tool_handler, tool_router, ServerHandler};
use serde::Deserialize;

/// Maximum serialized size of a single response page, in bytes.
const MAX_RESULT_CHARS: usize = 24_000;

/// Longest wait for one of the upstream catalog page slots.
const CATALOG_WAIT: Duration = Duration::from_secs(15);

struct ToolOutput {
    text: String,
    failed: bool,
}

impl ToolOutput {
    fn success(text: String) -> Self {
        Self {
            text,
            failed: false,
        }
    }
}

impl From<Result<String, String>> for ToolOutput {
    fn from(page: Result<String, String>) -> Self {
        match page {
            Ok(text) => Self::success(text),
            Err(text) => Self { text, failed: true },
        }
    }
}

impl rmcp::handler::server::tool::IntoCallToolResult for ToolOutput {
    fn into_call_tool_result(self) -> Result<CallToolResult, rmcp::ErrorData> {
        let content = vec![Content::text(self.text)];
        Ok(if self.failed {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        })
    }
}

fn format_sandbox_result(
    result: Result<serde_json::Value, SandboxError>,
    store: &output::ResultStore,
) -> ToolOutput {
    let (value, failed) = match result {
        Ok(value) => (value, false),
        Err(SandboxError::DispatchResult(value)) => (*value, true),
        Err(error) => {
            let message = error.to_string();
            let clean = message
                .strip_prefix("javascript error: ")
                .unwrap_or(&message);
            let clean = alewo_sandbox::redact::redact_error_message(clean);
            (serde_json::json!({"error": clean}), true)
        }
    };
    let mut output = ToolOutput::from(store.render(&value, MAX_RESULT_CHARS));
    output.failed |= failed;
    output
}

/// The Alewo-Hub server handler.
///
/// Implements `ServerHandler` from rmcp to serve the `search` and `execute`
/// Code Mode tools over MCP stdio or SSE transport.
#[derive(Clone)]
pub struct AlewoServer {
    executor: Arc<SandboxExecutor>,
    backend: Arc<RwLock<Arc<BackendGeneration>>>,
    group_policy: Option<Arc<GroupPolicy>>,
    session_stash: Option<Arc<tokio::sync::Mutex<SessionStash>>>,
    tool_router: ToolRouter<Self>,
}

/// Read-only source of paginated tool metadata. Large catalogs are not materialized.
#[async_trait::async_trait]
pub trait CatalogPageSource: Send + Sync {
    /// Fetch one complete upstream page with its opaque continuation cursor.
    async fn page(&self, cursor: Option<String>) -> Result<serde_json::Value, String>;
}

/// Approved paged catalog sources belonging to a backend generation.
pub type PagedCatalogs = std::collections::BTreeMap<String, Arc<dyn CatalogPageSource>>;

struct BackendGeneration {
    manifest: LiveManifest,
    results: output::ResultStore,
    catalogs: PagedCatalogs,
    page_slots: tokio::sync::Semaphore,
    dispatcher: Arc<dyn ToolDispatcher>,
    resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
}

impl BackendGeneration {
    fn new(
        manifest: Manifest,
        dispatcher: Arc<dyn ToolDispatcher>,
        resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
        results: output::ResultStore,
    ) -> Self {
        Self {
            manifest: LiveManifest::new(manifest),
            results,
            catalogs: PagedCatalogs::new(),
            page_slots: tokio::sync::Semaphore::new(2),
            dispatcher,
            resource_dispatcher,
        }
    }
}

struct ExecutionDispatchers {
    dispatcher: Arc<dyn ToolDispatcher>,
    resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
    group_lock: Option<SharedGroupLock>,
}

/// Stash dispatcher that wraps a shared [`SessionStash`] behind a Mutex.
///
/// Created per-execution by `AlewoServer::execute()` to provide the stash API
/// to sandbox code. The `current_group` is set from the server group context.
struct ServerStashDispatcher {
    stash: Arc<tokio::sync::Mutex<SessionStash>>,
    group_lock: Option<SharedGroupLock>,
}

impl ServerStashDispatcher {
    async fn current_group(&self, op_group: Option<String>) -> Option<String> {
        if let Some(lock) = &self.group_lock {
            return lock.lock().await.clone();
        }
        op_group
    }
}

#[async_trait::async_trait]
impl StashDispatcher for ServerStashDispatcher {
    async fn put(
        &self,
        key: &str,
        value: serde_json::Value,
        ttl_secs: Option<u32>,
        current_group: Option<String>,
    ) -> Result<serde_json::Value, alewo_error::DispatchError> {
        let ttl = ttl_secs
            .filter(|&s| s > 0)
            .map(|s| Duration::from_secs(s as u64));
        let current_group = self.current_group(current_group).await;
        let mut stash = self.stash.lock().await;
        stash
            .put(key, value, ttl, current_group.as_deref())
            .map_err(|e| alewo_error::DispatchError::Internal(e.into()))?;
        Ok(serde_json::json!({"ok": true}))
    }

    async fn get(
        &self,
        key: &str,
        current_group: Option<String>,
    ) -> Result<serde_json::Value, alewo_error::DispatchError> {
        let current_group = self.current_group(current_group).await;
        let stash = self.stash.lock().await;
        match stash
            .get(key, current_group.as_deref())
            .map_err(|e| alewo_error::DispatchError::Internal(e.into()))?
        {
            Some(v) => Ok(v.clone()),
            None => Ok(serde_json::Value::Null),
        }
    }

    async fn delete(
        &self,
        key: &str,
        current_group: Option<String>,
    ) -> Result<serde_json::Value, alewo_error::DispatchError> {
        let current_group = self.current_group(current_group).await;
        let mut stash = self.stash.lock().await;
        let deleted = stash
            .delete(key, current_group.as_deref())
            .map_err(|e| alewo_error::DispatchError::Internal(e.into()))?;
        Ok(serde_json::json!({"deleted": deleted}))
    }

    async fn keys(
        &self,
        current_group: Option<String>,
    ) -> Result<serde_json::Value, alewo_error::DispatchError> {
        let current_group = self.current_group(current_group).await;
        let stash = self.stash.lock().await;
        let keys: Vec<&str> = stash.keys(current_group.as_deref());
        Ok(serde_json::json!(keys))
    }
}

impl AlewoServer {
    /// Create a new Alewo server with the given config, manifest, dispatcher,
    /// and optional resource dispatcher.
    pub fn new(
        config: SandboxConfig,
        manifest: Manifest,
        dispatcher: Arc<dyn ToolDispatcher>,
        resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
    ) -> Self {
        let result_limit = config.max_output_size;
        Self {
            executor: Arc::new(SandboxExecutor::new(config)),
            backend: Arc::new(RwLock::new(Arc::new(BackendGeneration::new(
                manifest,
                dispatcher,
                resource_dispatcher,
                output::ResultStore::new(result_limit),
            )))),
            group_policy: None,
            session_stash: None,
            tool_router: Self::tool_router(),
        }
    }

    /// Set a group policy for cross-server data flow enforcement.
    ///
    /// When set, each `execute()` call wraps the dispatcher with a fresh
    /// [`GroupEnforcingDispatcher`] that tracks group access for that execution.
    /// If a resource dispatcher is also configured, it is wrapped with a
    /// [`GroupEnforcingResourceDispatcher`] sharing the same lock.
    pub fn with_group_policy(mut self, policy: GroupPolicy) -> Self {
        if !policy.is_empty() {
            self.group_policy = Some(Arc::new(policy));
        }
        self
    }

    /// Enable the session stash with the given configuration.
    ///
    /// When enabled, `alewo.stash.put/get/delete/keys()` are available in
    /// sandbox execute mode.
    pub fn with_stash(mut self, config: StashConfig) -> Self {
        self.session_stash = Some(Arc::new(tokio::sync::Mutex::new(SessionStash::new(config))));
        self
    }

    /// Create a new Alewo server with a pre-configured executor.
    ///
    /// Use this when you need to attach a worker pool to the executor
    /// before wrapping it in the server.
    pub fn new_with_executor(
        executor: SandboxExecutor,
        manifest: Manifest,
        dispatcher: Arc<dyn ToolDispatcher>,
        resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
    ) -> Self {
        let result_limit = executor.max_output_size();
        Self {
            executor: Arc::new(executor),
            backend: Arc::new(RwLock::new(Arc::new(BackendGeneration::new(
                manifest,
                dispatcher,
                resource_dispatcher,
                output::ResultStore::new(result_limit),
            )))),
            group_policy: None,
            session_stash: None,
            tool_router: Self::tool_router(),
        }
    }

    /// Get a reference to the live manifest for external updates.
    ///
    /// Background tasks can call [`LiveManifest::update()`] to refresh
    /// the manifest without restarting the server.
    pub fn live_manifest(&self) -> LiveManifest {
        self.backend_snapshot().manifest.clone()
    }

    fn backend_snapshot(&self) -> Arc<BackendGeneration> {
        self.backend
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Release expired temporary data without requiring a new tool call.
    /// Returns whether any retained result was released.
    pub async fn reap_expired(&self) -> bool {
        let released = self.backend_snapshot().results.reap_expired();
        if let Some(stash) = &self.session_stash {
            stash.lock().await.reap_expired();
        }
        released
    }

    /// Publish a single coherent generation including read-only paged catalogs.
    pub fn replace_with_catalogs(
        &self,
        manifest: Manifest,
        dispatcher: Arc<dyn ToolDispatcher>,
        resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
        catalogs: PagedCatalogs,
    ) {
        let mut backend = self.backend.write().unwrap_or_else(|e| e.into_inner());
        let mut next = BackendGeneration::new(
            manifest,
            dispatcher,
            resource_dispatcher,
            backend.results.next_generation(),
        );
        next.catalogs = catalogs;
        *backend = Arc::new(next);
    }

    /// Atomically replace the registry and both dispatchers. Existing executions
    /// retain their old generation; new calls use only the new generation.
    pub fn replace_backends(
        &self,
        manifest: Manifest,
        dispatcher: Arc<dyn ToolDispatcher>,
        resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
    ) {
        let mut backend = self.backend.write().unwrap_or_else(|e| e.into_inner());
        let next = Arc::new(BackendGeneration::new(
            manifest,
            dispatcher,
            resource_dispatcher,
            backend.results.next_generation(),
        ));
        *backend = next;
    }
}

/// Input for the `search` tool.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SearchInput {
    /// Optional JavaScript async arrow function querying manifest.servers.
    #[serde(default)]
    pub code: String,
    /// Plain words, a plugin id, or an exact server/tool path. Empty lists the
    /// plugins. Mutually exclusive with code.
    #[serde(default)]
    pub query: Option<String>,
}

/// Input for the `execute` tool.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExecuteInput {
    /// JavaScript async arrow function to execute against the tool API.
    /// Use `alewo.callTool(server, tool, args)` or
    /// `alewo.server("name").category.tool(args)` to call tools.
    ///
    /// Runs in a sandboxed V8 isolate — no filesystem, network, or module access.
    /// `import()`, `require()`, `eval()`, and `Deno.*` are all blocked.
    pub code: String,
}

#[tool_router(router = tool_router)]
impl AlewoServer {
    /// Search the capability manifest to discover available tools across all
    /// connected servers. The manifest is available as `globalThis.manifest`.
    #[tool(
        name = "search",
        description = "Find tools of the installed plugins. query: plain words in any wording return the best matches with their arguments (follow next_query for more); empty lists the plugins; a plugin id lists its tools; server/tool returns the full schema. Use @catalog to list read-only paged catalogs; @catalog plus JSON server/cursor fetches a complete upstream page. Retrieve a result page using query @result ID OFFSET. Alternatively use code: a JavaScript async arrow function over manifest.servers. Provide one input only."
    )]
    #[tracing::instrument(skip(self, input), fields(code_len = input.code.len()))]
    async fn search_tool(
        &self,
        Parameters(input): Parameters<SearchInput>,
    ) -> Result<ToolOutput, String> {
        tracing::info!("search: starting");

        // Snapshot the manifest for this search — lock-free read
        let backend = self.backend_snapshot();
        if let Some(query) = input.query.as_deref() {
            if !input.code.trim().is_empty() {
                return Err("provide either query or code, not both".into());
            }
            if query.len() > 1024 {
                return Err("query exceeds 1024 bytes".into());
            }
            if let Some(cursor) = query.strip_prefix("@result ") {
                let parts: Vec<_> = cursor.split_whitespace().collect();
                if parts.len() != 2 {
                    return Err("expected @result ID OFFSET".into());
                }
                let id = parts[0].parse::<u64>().map_err(|_| "invalid result ID")?;
                let offset = parts[1]
                    .parse::<usize>()
                    .map_err(|_| "invalid result offset")?;
                return Ok(ToolOutput::from(backend.results.retrieve(
                    id,
                    offset,
                    MAX_RESULT_CHARS,
                )));
            }
            if query == "@catalog" {
                return Ok(ToolOutput::success(serde_json::json!({"paged_catalogs":backend.catalogs.keys().collect::<Vec<_>>(),"mode":"discovery-only"}).to_string()));
            }
            if let Some(request) = query.strip_prefix("@catalog ") {
                let args: serde_json::Value = serde_json::from_str(request).map_err(|_| {
                    "expected @catalog followed by JSON with server and optional cursor"
                })?;
                let name = args
                    .get("server")
                    .and_then(|v| v.as_str())
                    .ok_or("missing server")?;
                let cursor = match args.get("cursor") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(v) => {
                        let cursor = v.as_str().ok_or("cursor must be a string")?;
                        if cursor.len() > 512 {
                            return Err("catalog cursor exceeds 512 bytes".into());
                        }
                        Some(cursor.to_owned())
                    }
                };
                let source = backend.catalogs.get(name).ok_or("unknown paged catalog")?;
                let _permit = tokio::time::timeout(CATALOG_WAIT, backend.page_slots.acquire())
                    .await
                    .map_err(|_| "catalog concurrency limit")?
                    .map_err(|_| "catalog closed")?;
                let page = source.page(cursor).await?;
                return Ok(ToolOutput::from(
                    backend.results.render(&page, MAX_RESULT_CHARS),
                ));
            }
            if query.trim().is_empty() && !backend.catalogs.is_empty() {
                let manifest = backend.manifest.current();
                return Ok(ToolOutput::success(serde_json::json!({"servers":manifest.total_servers(),"tools":manifest.total_tools(),"paged_catalogs":backend.catalogs.keys().collect::<Vec<_>>(),"counts_exclude_paged_catalogs":true}).to_string()));
            }
            return Ok(ToolOutput::from(backend.results.render(
                &search(&backend.manifest.current(), query),
                MAX_RESULT_CHARS,
            )));
        }
        let manifest_json = backend
            .manifest
            .current_raw_json()
            .map_err(|e| format!("manifest serialization failed: {e}"))?;

        let result = self
            .executor
            .execute_search_raw(&input.code, manifest_json)
            .await;

        if result.is_ok() {
            tracing::info!("search: complete");
        } else {
            tracing::warn!("search: failed");
        }

        Ok(format_sandbox_result(result, &backend.results))
    }

    /// Execute code against the tool API in a sandboxed V8 isolate.
    #[tool(
        name = "execute",
        description = "Run a JavaScript async arrow function in isolated V8. Call tools with alewo.callTool(server, tool, args), using the two parts of a search path. Combine several steps in one script and return only needed data. Also alewo.parallel, alewo.readResource and alewo.stash. No filesystem, network, imports or eval."
    )]
    #[tracing::instrument(skip(self, input), fields(code_len = input.code.len()))]
    async fn execute_tool(
        &self,
        Parameters(input): Parameters<ExecuteInput>,
    ) -> Result<ToolOutput, String> {
        tracing::info!("execute: starting");

        let backend = self.backend_snapshot();
        // Wrap dispatcher(s) with group enforcement if a policy is configured.
        // A fresh pair of GroupEnforcingDispatcher/GroupEnforcingResourceDispatcher
        // is created per-execution so that group locking state doesn't leak
        // between executions. Both share the same lock for consistent enforcement.
        let dispatchers = match &self.group_policy {
            Some(policy) => {
                let tool_enforcer =
                    GroupEnforcingDispatcher::new(backend.dispatcher.clone(), policy.clone());
                let shared_lock = tool_enforcer.shared_lock();

                let resource = backend.resource_dispatcher.as_ref().map(|rd| {
                    Arc::new(GroupEnforcingResourceDispatcher::new(
                        rd.clone(),
                        policy.clone(),
                        shared_lock.clone(),
                    )) as Arc<dyn ResourceDispatcher>
                });

                ExecutionDispatchers {
                    dispatcher: Arc::new(tool_enforcer),
                    resource_dispatcher: resource,
                    group_lock: Some(shared_lock),
                }
            }
            None => ExecutionDispatchers {
                dispatcher: backend.dispatcher.clone(),
                resource_dispatcher: backend.resource_dispatcher.clone(),
                group_lock: None,
            },
        };

        // Create stash dispatcher if session stash is configured
        let stash_dispatcher: Option<Arc<dyn StashDispatcher>> =
            self.session_stash.as_ref().map(|stash| {
                Arc::new(ServerStashDispatcher {
                    stash: stash.clone(),
                    group_lock: dispatchers.group_lock.clone(),
                }) as Arc<dyn StashDispatcher>
            });

        // Use the manifest belonging to the dispatcher generation.
        let manifest = backend.manifest.current();

        // SR-R6: Collect known server names from manifest for op-level validation
        let known_servers: std::collections::HashSet<String> =
            manifest.servers.iter().map(|s| s.name.clone()).collect();

        // Shared (server, tool) pairs for suggestions in structured errors
        let known_tools = backend.manifest.current_tool_names();

        let result = self
            .executor
            .execute_code_with_status(
                &input.code,
                dispatchers.dispatcher,
                dispatchers.resource_dispatcher,
                stash_dispatcher,
                Some(known_servers),
                Some(known_tools),
            )
            .await;

        if result.is_ok() {
            tracing::info!("execute: complete");
        } else {
            tracing::warn!("execute: failed");
        }

        Ok(format_sandbox_result(result, &backend.results))
    }
}

impl AlewoServer {
    /// Search the catalog or run a search script and return the JSON text.
    pub async fn search(&self, input: Parameters<SearchInput>) -> Result<String, String> {
        self.search_tool(input).await.map(|output| output.text)
    }

    /// Execute sandboxed code and return the JSON text.
    pub async fn execute(&self, input: Parameters<ExecuteInput>) -> Result<String, String> {
        self.execute_tool(input).await.map(|output| output.text)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AlewoServer {
    fn get_info(&self) -> ServerInfo {
        let manifest = self.backend_snapshot().manifest.current();
        let instructions = concat!(
            "search({query}) takes plain words and returns the best tools with their arguments. An empty query lists the plugins, a plugin id lists its tools. ",
            "A path is server/tool, the two names for alewo.callTool. Query a path only when the shown arguments are not enough; it returns the full input_schema. ",
            "execute({code}) runs one JavaScript async arrow function. Combine steps in it, filter there, and return only the data needed. ",
            "Sandbox: no filesystem, network, imports or eval. ",
            "Large results are paged: use search query @result ID OFFSET with _next_offset until null. _data_is_fragment means concatenate the JSON text before parsing.\n",
            "Example: async () => { const page = await alewo.callTool(\"server\", \"tool\", { limit: 20 }); return page.items.map(item => item.name); }\n",
            "interface Alewo {\n",
            "callTool(server:string,tool:string,args?:object):Promise<unknown>;\n",
            "readResource(server:string,uri:string):Promise<unknown>;\n",
            "parallel(calls:(()=>Promise<unknown>)[],opts?:{concurrency?:number,failFast?:boolean}):Promise<{results:unknown[],errors:{index:number,error:string}[],aborted:boolean}>;\n",
            "stash:AlewoStash;\n",
            "}\n",
            "interface AlewoStash { put(key:string,value:unknown,options?:{ttl?:number}):Promise<{ok:boolean}>; get(key:string):Promise<unknown|null>; delete(key:string):Promise<{deleted:boolean}>; keys():Promise<string[]>; }\n",
            "The stash lasts for this session; ttl is in seconds. A failed call returns {error:true,code,message}."
        );
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(format!(
                "Alewo-Hub reaches every installed plugin through two tools. When a task fits one of these plugins, use it before looking for another way. Plugins: {}. At the start: {} servers, {} tools; more may be added later. {}",
                alewo_manifest::discovery::introduction(&manifest),
                manifest.total_servers(),
                manifest.total_tools(),
                instructions
            ))
            .with_server_info(Implementation::new("alewo-hub", env!("CARGO_PKG_VERSION")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alewo_manifest::{Category, ManifestBuilder, ServerBuilder, ToolEntry};

    #[tokio::test]
    async fn search_paths_can_be_called_as_shown() {
        let server = test_server();
        let query = |text: &str| {
            Parameters(SearchInput {
                query: Some(text.into()),
                ..Default::default()
            })
        };
        let found = server.search(query("echo")).await.unwrap();
        let found: serde_json::Value = serde_json::from_str(&found).unwrap();
        let path = found["matches"][0]["path"].as_str().unwrap();
        let (name, tool) = path.split_once('/').unwrap();
        let code = format!("async () => await alewo.callTool('{name}', '{tool}', {{}})");
        let result = server.execute(Parameters(ExecuteInput { code })).await;
        let result: serde_json::Value = serde_json::from_str(&result.unwrap()).unwrap();
        assert_eq!(
            (&result["server"], &result["tool"]),
            (&serde_json::json!(name), &serde_json::json!(tool))
        );
    }

    #[tokio::test]
    async fn parallel_returns_the_documented_shape() {
        let code = "async () => { const done = await alewo.parallel([() => alewo.callTool('test-server', 'tools.echo', {}), () => Promise.reject(new Error('no'))]); return { keys: Object.keys(done), first: done.results[0].status, failed: done.errors[0].index }; }";
        let result = test_server()
            .execute(Parameters(ExecuteInput { code: code.into() }))
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(
            result,
            serde_json::json!({"keys": ["results", "errors", "aborted"], "first": "ok", "failed": 1})
        );
    }

    struct TestDispatcher;

    #[async_trait::async_trait]
    impl ToolDispatcher for TestDispatcher {
        async fn call_tool(
            &self,
            server: &str,
            tool: &str,
            args: serde_json::Value,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            if tool == "tools.fail" {
                return Err(alewo_error::DispatchError::ToolError {
                    server: server.into(),
                    tool: tool.into(),
                    message: "operation failed".into(),
                });
            }
            Ok(serde_json::json!({
                "server": server,
                "tool": tool,
                "args": args,
                "status": "ok"
            }))
        }
    }

    fn test_server() -> AlewoServer {
        let manifest = ManifestBuilder::new()
            .add_server(
                ServerBuilder::new("test-server", "A test server")
                    .add_category(Category {
                        name: "tools".into(),
                        description: "Test tools".into(),
                        tools: vec![ToolEntry {
                            mcp_metadata: None,
                            name: "echo".into(),
                            description: "Echoes input".into(),
                            params: vec![],
                            returns: Some("The input".into()),
                            input_schema: None,
                        }],
                    })
                    .build(),
            )
            .build();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        AlewoServer::new(SandboxConfig::default(), manifest, dispatcher, None)
    }

    #[tokio::test]
    async fn stash_dispatcher_uses_group_lock_for_writes_and_reads() {
        let stash = Arc::new(tokio::sync::Mutex::new(SessionStash::new(
            StashConfig::default(),
        )));
        let internal_lock: SharedGroupLock =
            Arc::new(tokio::sync::Mutex::new(Some("internal".to_string())));
        let external_lock: SharedGroupLock =
            Arc::new(tokio::sync::Mutex::new(Some("external".to_string())));

        let internal = ServerStashDispatcher {
            stash: stash.clone(),
            group_lock: Some(internal_lock),
        };
        internal
            .put("secret", serde_json::json!({"token": "red"}), None, None)
            .await
            .unwrap();

        let same_group = internal.get("secret", None).await.unwrap();
        assert_eq!(same_group["token"], "red");

        let external = ServerStashDispatcher {
            stash,
            group_lock: Some(external_lock),
        };
        let err = external.get("secret", None).await.unwrap_err();
        assert!(
            err.to_string().contains("cross-group"),
            "expected cross-group denial, got: {err}"
        );
    }

    #[test]
    fn get_info_returns_correct_metadata() {
        let server = test_server();
        let info = server.get_info();
        assert_eq!(info.server_info.name, "alewo-hub");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
        let instructions = info.instructions.unwrap();
        assert!(instructions.contains("search({query})"));
        assert!(instructions.contains("execute({code})"));
        assert!(instructions.contains("1 servers, 1 tools"));
        // Verify improved documentation is present
        assert!(
            instructions.contains("async arrow function"),
            "instructions should mention async arrow function format"
        );
        assert!(
            instructions.contains("Plugins: test-server: A test server."),
            "instructions should name the installed plugins"
        );
        assert!(
            instructions.contains("input_schema"),
            "instructions should mention input_schema for parameter discovery"
        );
        assert!(
            instructions.contains("no filesystem"),
            "instructions should mention sandbox constraints"
        );
        assert!(
            instructions.contains("A path is server/tool"),
            "instructions should explain how to identify downstream tools"
        );
    }

    #[tokio::test]
    async fn search_returns_json() {
        let server = test_server();
        let result = server
            .search(Parameters(SearchInput {
                code: r#"async () => { return manifest.servers.map(s => s.name); }"#.into(),
                query: None,
            }))
            .await;
        match result {
            Ok(json) => {
                let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
                let names = parsed.as_array().unwrap();
                assert_eq!(names[0], "test-server");
            }
            Err(e) => panic!("search should succeed: {e}"),
        }
    }

    #[tokio::test]
    async fn search_with_invalid_code_returns_error() {
        let server = test_server();
        let result = server
            .search(Parameters(SearchInput {
                // eval( is a banned pattern
                code: r#"async () => { return eval("bad"); }"#.into(),
                query: None,
            }))
            .await;
        // WI-1: Errors return Ok with JSON error field (not Err) to prevent
        // sibling tool call cascade failures.
        assert!(result.is_ok(), "should return Ok with error JSON");
        let json = result.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            parsed["error"].as_str().unwrap().contains("banned pattern"),
            "error should mention banned pattern: {parsed}"
        );
    }

    #[tokio::test]
    async fn execute_calls_tool() {
        let server = test_server();
        let result = server
            .execute(Parameters(ExecuteInput {
                code: r#"async () => {
                    return await alewo.callTool("test-server", "tools.echo", { msg: "hi" });
                }"#
                .into(),
            }))
            .await;
        match result {
            Ok(json) => {
                let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
                assert_eq!(parsed["server"], "test-server");
                assert_eq!(parsed["tool"], "tools.echo");
                assert_eq!(parsed["status"], "ok");
            }
            Err(e) => panic!("execute should succeed: {e}"),
        }
    }

    #[tokio::test]
    async fn unavailable_result_page_is_a_tool_error() {
        use rmcp::handler::server::tool::IntoCallToolResult;

        let page = test_server()
            .search_tool(Parameters(SearchInput {
                code: String::new(),
                query: Some("@result 0 0".into()),
            }))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&page.text).unwrap()["_complete"],
            false
        );
        assert_eq!(page.into_call_tool_result().unwrap().is_error, Some(true));
    }

    #[tokio::test]
    async fn dispatch_status_does_not_depend_on_the_returned_json_shape() {
        use rmcp::handler::server::tool::IntoCallToolResult;

        let server = test_server();
        let failed = server
            .execute_tool(Parameters(ExecuteInput {
                code: r#"async () => await alewo.callTool("test-server", "tools.fail", {})"#.into(),
            }))
            .await
            .unwrap();

        let content: serde_json::Value = serde_json::from_str(&failed.text).unwrap();
        assert_eq!(content["code"], "TOOL_ERROR");
        assert_eq!(failed.into_call_tool_result().unwrap().is_error, Some(true));

        let same_content = server
            .execute_tool(Parameters(ExecuteInput {
                code: format!("async () => ({content})"),
            }))
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&same_content.text).unwrap(),
            content
        );
        assert_eq!(
            same_content.into_call_tool_result().unwrap().is_error,
            Some(false)
        );
    }

    #[tokio::test]
    async fn execute_with_banned_code_returns_error() {
        let server = test_server();
        let result = server
            .execute(Parameters(ExecuteInput {
                code: r#"async () => { return eval("bad"); }"#.into(),
            }))
            .await;
        // WI-1: Errors return Ok with JSON error field (not Err)
        assert!(result.is_ok(), "should return Ok with error JSON");
        let json = result.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            parsed["error"].as_str().unwrap().contains("banned pattern"),
            "error should mention banned pattern: {parsed}"
        );
    }

    #[tokio::test]
    async fn empty_code_returns_error() {
        let server = test_server();
        let result = server
            .search(Parameters(SearchInput {
                code: "   ".into(),
                query: None,
            }))
            .await;
        // WI-1: Errors return Ok with JSON error field (not Err)
        assert!(result.is_ok(), "should return Ok with error JSON");
        let json = result.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            parsed["error"].as_str().unwrap().contains("empty"),
            "error should mention empty: {parsed}"
        );
    }

    fn reconstruct_error(message: &str) {
        let store = output::ResultStore::default();
        let first = format_sandbox_result(
            Err(SandboxError::JsError {
                message: message.into(),
            }),
            &store,
        )
        .text;
        let expected = alewo_sandbox::redact::redact_error_message(message);
        let mut page: serde_json::Value = serde_json::from_str(&first).unwrap();
        if page.get("_result_id").is_none() {
            assert_eq!(page, serde_json::json!({"error":expected}));
            return;
        }
        assert!(first.len() <= MAX_RESULT_CHARS);
        let mut data = String::new();
        loop {
            assert_eq!(page["_data_is_fragment"], true);
            data.push_str(page["data"].as_str().unwrap());
            let Some(offset) = page["_next_offset"].as_u64() else {
                break;
            };
            let next = store
                .retrieve(
                    page["_result_id"].as_u64().unwrap(),
                    offset as usize,
                    MAX_RESULT_CHARS,
                )
                .unwrap();
            assert!(next.len() <= MAX_RESULT_CHARS);
            page = serde_json::from_str(&next).unwrap();
        }
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&data).unwrap(),
            serde_json::json!({"error":expected})
        );
    }

    #[test]
    fn error_paging_short() {
        reconstruct_error("small diagnostic");
    }
    #[test]
    fn error_paging_ascii() {
        reconstruct_error(&"x".repeat(MAX_RESULT_CHARS + 1000));
    }
    #[test]
    fn error_paging_unicode() {
        reconstruct_error(&"漢😀é".repeat(10000));
    }
    #[test]
    fn error_paging_json_escaping() {
        reconstruct_error(&"\"\\\n\u{0001}".repeat(10000));
    }
    #[test]
    fn error_paging_multiline() {
        reconstruct_error(&"local diagnostic, line\n".repeat(10000));
    }
    #[test]
    fn error_paging_long_token() {
        reconstruct_error(&"a".repeat(3 * MAX_RESULT_CHARS));
    }
    #[test]
    fn tr_07_format_sandbox_result_ok() {
        let value = serde_json::json!({"result": "hello"});
        let result = format_sandbox_result(Ok(value), &output::ResultStore::default());
        assert!(!result.failed);
        let json = result.text;
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["result"], "hello");
    }

    #[test]
    fn tr_08_format_sandbox_result_err_strips_prefix() {
        let result = format_sandbox_result(
            Err(SandboxError::JsError {
                message: "some problem".into(),
            }),
            &output::ResultStore::default(),
        );
        assert!(result.failed);
        let json = result.text;
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["error"], "some problem");
    }

    #[test]
    fn sandbox_errors_redact_host_details() {
        let result = format_sandbox_result(
            Err(SandboxError::JsError {
                message: "worker failed at /Users/example/alewo/worker: token=example-secret"
                    .into(),
            }),
            &output::ResultStore::default(),
        )
        .text;
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        let error = parsed["error"].as_str().unwrap();
        assert!(error.contains("worker failed"));
        assert!(!error.contains("/Users/example"));
        assert!(!error.contains("example-secret"));
    }

    #[test]
    fn sandbox_errors_obey_page_budget_and_reconstruct() {
        reconstruct_error(&"x".repeat(MAX_RESULT_CHARS + 1000));
    }

    // --- Phase R3: ALEWO_DTS in instructions ---

    #[test]
    fn dts_01_instructions_contain_typescript_defs() {
        let server = test_server();
        let info = server.get_info();
        let instructions = info.instructions.unwrap();
        assert!(
            instructions.contains("callTool"),
            "instructions should contain callTool: {instructions}"
        );
    }

    #[test]
    fn dts_02_instructions_contain_alewo_interface() {
        let server = test_server();
        let info = server.get_info();
        let instructions = info.instructions.unwrap();
        assert!(
            instructions.contains("interface") || instructions.contains("Alewo"),
            "instructions should contain Alewo interface"
        );
    }

    #[test]
    fn dts_03_instructions_contain_stash_types() {
        let server = test_server();
        let info = server.get_info();
        let instructions = info.instructions.unwrap();
        assert!(
            instructions.contains("AlewoStash"),
            "instructions should contain AlewoStash type"
        );
    }
}
