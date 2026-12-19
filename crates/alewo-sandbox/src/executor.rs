//! Sandbox executor — creates fresh V8 isolates and runs LLM-generated code.
//!
//! Each execution gets a brand new runtime. No state leaks between calls.
//!
//! V8 isolates are `!Send`, so all JsRuntime operations run on a dedicated
//! thread with its own single-threaded tokio runtime. The public API is
//! fully async and `Send`-safe.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use deno_core::{v8, JsRuntime, PollEventLoopOptions, RuntimeOptions};
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::audit::{
    AuditEntryBuilder, AuditLogger, AuditOperation, AuditingDispatcher, AuditingResourceDispatcher,
    AuditingStashDispatcher, NoopAuditLogger, ResourceReadAudit, StashOperationAudit,
    ToolCallAudit,
};
use crate::error::SandboxError;
use crate::ops::{
    alewo_ext, CurrentGroup, ExecutionResult, KnownServers, KnownTools, MaxResourceSize,
    StashCallLimits, ToolCallLimits,
};
use crate::validator::validate_code;
use crate::{ResourceDispatcher, StashDispatcher, ToolDispatcher};

/// How the sandbox executes code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExecutionMode {
    /// Run V8 in-process on a dedicated thread (default, suitable for tests).
    #[default]
    InProcess,
    /// Spawn an isolated child process per execution (production security mode).
    ChildProcess,
}

/// Configuration for the sandbox executor.
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    /// Maximum execution time before the sandbox is terminated.
    pub timeout: Duration,
    /// Maximum size of LLM-generated code in bytes.
    pub max_code_size: usize,
    /// Maximum size of the JSON result in bytes.
    pub max_output_size: usize,
    /// V8 heap limit in bytes.
    pub max_heap_size: usize,
    /// Maximum concurrent sandbox executions.
    pub max_concurrent: usize,
    /// Maximum tool calls per execution.
    pub max_tool_calls: usize,
    /// Maximum stash operations per execution.
    pub max_stash_calls: Option<usize>,
    /// Maximum size of tool call arguments in bytes.
    pub max_tool_call_args_size: usize,
    /// Execution mode: in-process or child-process isolation.
    pub execution_mode: ExecutionMode,
    /// Maximum resource content size in bytes (default: 128 MiB).
    pub max_resource_size: usize,
    /// Maximum concurrent calls in alewo.parallel() (default: 8).
    pub max_parallel: usize,
    /// Maximum IPC message size in bytes (default: 129 MiB).
    pub max_ipc_message_size: usize,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(5),
            max_code_size: 64 * 1024,        // 64 KB
            max_output_size: 1024 * 1024,    // 1 MB
            max_heap_size: 64 * 1024 * 1024, // 64 MB
            max_concurrent: 8,
            max_tool_calls: 50,
            max_stash_calls: None,
            max_tool_call_args_size: 1024 * 1024, // 1 MB
            execution_mode: ExecutionMode::default(),
            max_resource_size: crate::ipc::DEFAULT_MAX_RESOURCE_SIZE,
            max_parallel: 8,
            max_ipc_message_size: crate::ipc::DEFAULT_MAX_IPC_MESSAGE_SIZE,
        }
    }
}

/// The sandbox executor. Creates fresh V8 isolates for each execution.
///
/// This is `Send + Sync` safe — all V8 operations are dispatched to a
/// dedicated thread internally. A concurrency semaphore limits the number
/// of simultaneous V8 isolates.
pub struct SandboxExecutor {
    config: SandboxConfig,
    semaphore: Arc<Semaphore>,
    audit_logger: Arc<dyn AuditLogger>,
    /// Optional worker pool for reusing child processes.
    pool: Option<Arc<crate::pool::WorkerPool>>,
}

impl SandboxExecutor {
    /// Create a new sandbox executor with the given configuration.
    pub fn new(config: SandboxConfig) -> Self {
        let semaphore = Arc::new(Semaphore::new(config.max_concurrent));
        Self {
            config,
            semaphore,
            audit_logger: Arc::new(NoopAuditLogger),
            pool: None,
        }
    }

    /// Create a new sandbox executor with an audit logger.
    pub fn with_audit_logger(config: SandboxConfig, logger: Arc<dyn AuditLogger>) -> Self {
        let semaphore = Arc::new(Semaphore::new(config.max_concurrent));
        Self {
            config,
            semaphore,
            audit_logger: logger,
            pool: None,
        }
    }

    /// Wait for a free slot, so short bursts queue instead of failing. The wait
    /// never exceeds the time one execution may take.
    async fn execution_slot(&self) -> Result<tokio::sync::OwnedSemaphorePermit, SandboxError> {
        let limit = || SandboxError::ConcurrencyLimit {
            max: self.config.max_concurrent,
        };
        if self.config.max_concurrent == 0 {
            return Err(limit());
        }
        tokio::time::timeout(self.config.timeout, self.semaphore.clone().acquire_owned())
            .await
            .map_err(|_| limit())?
            .map_err(|_| limit())
    }

    /// Configured result size ceiling.
    pub fn max_output_size(&self) -> usize {
        self.config.max_output_size
    }

    /// Attach a worker pool for reusing child processes.
    ///
    /// When a pool is set and the execution mode is `ChildProcess`, workers
    /// are acquired from the pool instead of spawning fresh processes.
    pub fn with_pool(mut self, pool: Arc<crate::pool::WorkerPool>) -> Self {
        self.pool = Some(pool);
        self
    }

    /// Execute a `search()` call — runs code against the capability manifest.
    ///
    /// The manifest is injected as `globalThis.manifest` in the sandbox.
    /// The LLM's code is an async arrow function that queries it.
    /// Search always runs in-process (read-only, no credential exposure risk).
    pub async fn execute_search(
        &self,
        code: &str,
        manifest: &Value,
    ) -> Result<Value, SandboxError> {
        self.execute_search_shared(code, Arc::new(manifest.clone()))
            .await
    }

    /// Execute a compact catalog snapshot using the selected process mode.
    pub async fn execute_search_raw(
        &self,
        code: &str,
        manifest: Arc<serde_json::value::RawValue>,
    ) -> Result<Value, SandboxError> {
        if self.config.execution_mode == ExecutionMode::InProcess {
            let value = serde_json::from_str(manifest.get())?;
            return self.execute_search_shared(code, Arc::new(value)).await;
        }
        validate_code(code, Some(self.config.max_code_size))?;
        let _permit = self.execution_slot().await?;
        let audit = AuditEntryBuilder::new(code, AuditOperation::Search);
        let result = crate::host::SandboxHost::search_in_child(code, &manifest, &self.config).await;
        self.audit_logger.log(&audit.finish(&result)).await;
        result
    }

    /// Search using a shared immutable catalog snapshot to avoid a deep copy.
    #[tracing::instrument(skip(self, code, manifest), fields(code_len = code.len()))]
    pub async fn execute_search_shared(
        &self,
        code: &str,
        manifest: Arc<Value>,
    ) -> Result<Value, SandboxError> {
        tracing::info!("execute_search: starting");

        let audit_builder = AuditEntryBuilder::new(code, AuditOperation::Search);

        validate_code(code, Some(self.config.max_code_size))?;

        let _permit = self.execution_slot().await?;

        let code = code.to_string();
        let config = self.config.clone();

        // V8 isolates are !Send — run everything on a dedicated thread
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            // Keep the concurrency slot until the actual thread finishes, even if the caller cancels.
            let _permit = _permit;
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    if tx.send(Err(SandboxError::Execution(e.into()))).is_err() {
                        tracing::warn!("sandbox result receiver dropped");
                    }
                    return;
                }
            };
            let result = rt.block_on(run_search(&config, &code, &manifest));
            if tx.send(result).is_err() {
                tracing::warn!("sandbox result receiver dropped before result was sent");
            }
        });

        let result = rx
            .await
            .map_err(|_| SandboxError::Execution(anyhow::anyhow!("sandbox thread panicked")))?;

        // Emit audit entry
        let entry = audit_builder.finish(&result);
        self.audit_logger.log(&entry).await;

        match &result {
            Ok(_) => tracing::info!("execute_search: complete"),
            Err(e) => tracing::warn!(error = %e, "execute_search: failed"),
        }

        result
    }

    /// Execute an `execute()` call — runs code against the tool API.
    ///
    /// Tool calls go through `alewo.callTool(server, tool, args)` which
    /// dispatches to the Rust-side ToolDispatcher via `op_alewo_call_tool`.
    /// Resource reads go through `alewo.readResource(server, uri)` which
    /// dispatches to the Rust-side ResourceDispatcher via `op_alewo_read_resource`.
    ///
    /// In `ChildProcess` mode, spawns an isolated worker process. In `InProcess`
    /// mode (default), runs V8 on a dedicated thread in the current process.
    pub async fn execute_code(
        &self,
        code: &str,
        dispatcher: Arc<dyn ToolDispatcher>,
        resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
        stash_dispatcher: Option<Arc<dyn StashDispatcher>>,
    ) -> Result<Value, SandboxError> {
        self.execute_code_with_options(
            code,
            dispatcher,
            resource_dispatcher,
            stash_dispatcher,
            None,
            None,
        )
        .await
    }

    /// Execute code with additional options (known servers for SR-R6 validation,
    /// known tools for structured error fuzzy matching).
    #[tracing::instrument(skip(self, code, dispatcher, resource_dispatcher, stash_dispatcher, known_servers, known_tools), fields(code_len = code.len(), mode = ?self.config.execution_mode))]
    pub async fn execute_code_with_options(
        &self,
        code: &str,
        dispatcher: Arc<dyn ToolDispatcher>,
        resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
        stash_dispatcher: Option<Arc<dyn StashDispatcher>>,
        known_servers: Option<std::collections::HashSet<String>>,
        known_tools: Option<Arc<[(String, String)]>>,
    ) -> Result<Value, SandboxError> {
        SandboxError::as_legacy_result(
            self.execute_code_with_status(
                code,
                dispatcher,
                resource_dispatcher,
                stash_dispatcher,
                known_servers,
                known_tools,
            )
            .await,
        )
    }

    /// Execute a workflow and preserve the status of a returned downstream error.
    pub async fn execute_code_with_status(
        &self,
        code: &str,
        dispatcher: Arc<dyn ToolDispatcher>,
        resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
        stash_dispatcher: Option<Arc<dyn StashDispatcher>>,
        known_servers: Option<std::collections::HashSet<String>>,
        known_tools: Option<Arc<[(String, String)]>>,
    ) -> Result<Value, SandboxError> {
        tracing::info!("execute_code: starting");

        let mut audit_builder = AuditEntryBuilder::new(code, AuditOperation::Execute);

        validate_code(code, Some(self.config.max_code_size))?;

        let _permit = self.execution_slot().await?;

        // Wrap dispatcher with audit tracking
        let (audit_tx, mut audit_rx) = tokio::sync::mpsc::unbounded_channel::<ToolCallAudit>();
        let auditing_dispatcher: Arc<dyn ToolDispatcher> =
            Arc::new(AuditingDispatcher::new(dispatcher, audit_tx));

        // Wrap resource dispatcher with audit tracking
        let (resource_audit_tx, mut resource_audit_rx) =
            tokio::sync::mpsc::unbounded_channel::<ResourceReadAudit>();
        let auditing_resource_dispatcher = resource_dispatcher.map(|rd| {
            Arc::new(
                AuditingResourceDispatcher::new(rd, resource_audit_tx)
                    .with_limit(self.config.max_resource_size),
            ) as Arc<dyn ResourceDispatcher>
        });

        // Wrap stash dispatcher with audit tracking
        let (stash_audit_tx, mut stash_audit_rx) =
            tokio::sync::mpsc::unbounded_channel::<StashOperationAudit>();
        let auditing_stash_dispatcher = stash_dispatcher.map(|sd| {
            Arc::new(AuditingStashDispatcher::new(sd, stash_audit_tx)) as Arc<dyn StashDispatcher>
        });

        let result = match self.config.execution_mode {
            ExecutionMode::ChildProcess => {
                if let Some(ref pool) = self.pool {
                    // Pool mode: acquire a warm worker, execute, release
                    match pool.acquire(&self.config).await {
                        Ok(mut worker) => {
                            let exec_result = worker
                                .execute(
                                    code,
                                    &self.config,
                                    crate::pool::PooledExecutionContext {
                                        dispatcher: auditing_dispatcher,
                                        resource_dispatcher: auditing_resource_dispatcher,
                                        stash_dispatcher: auditing_stash_dispatcher,
                                        known_servers,
                                        known_tools,
                                    },
                                )
                                .await;
                            let outcome = if is_fatal_sandbox_error(&exec_result) {
                                crate::pool::ReleaseOutcome::Fatal
                            } else {
                                crate::pool::ReleaseOutcome::Ok
                            };
                            pool.release(worker, outcome).await;
                            exec_result
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "pool acquire failed, falling back to fresh process");
                            crate::host::SandboxHost::execute_in_child(
                                code,
                                &self.config,
                                auditing_dispatcher,
                                auditing_resource_dispatcher,
                                auditing_stash_dispatcher,
                                known_servers,
                                known_tools,
                            )
                            .await
                        }
                    }
                } else {
                    // No pool: spawn fresh child process
                    crate::host::SandboxHost::execute_in_child(
                        code,
                        &self.config,
                        auditing_dispatcher,
                        auditing_resource_dispatcher,
                        auditing_stash_dispatcher,
                        known_servers,
                        known_tools,
                    )
                    .await
                }
            }
            ExecutionMode::InProcess => {
                self.execute_code_in_process(
                    code,
                    auditing_dispatcher,
                    auditing_resource_dispatcher,
                    auditing_stash_dispatcher,
                    known_servers,
                    known_tools,
                )
                .await
            }
        };

        // Collect tool call audits
        while let Ok(tool_audit) = audit_rx.try_recv() {
            audit_builder.record_tool_call(tool_audit);
        }

        // Collect resource read audits
        while let Ok(resource_audit) = resource_audit_rx.try_recv() {
            audit_builder.record_resource_read(resource_audit);
        }

        // Collect stash operation audits
        while let Ok(stash_audit) = stash_audit_rx.try_recv() {
            audit_builder.record_stash_op(stash_audit);
        }

        // Emit audit entry
        let entry = audit_builder.finish(&result);
        self.audit_logger.log(&entry).await;

        match &result {
            Ok(_) => tracing::info!("execute_code: complete"),
            Err(e) => tracing::warn!(error = %e, "execute_code: failed"),
        }

        result
    }

    /// In-process execution: spawn a dedicated thread with its own V8 isolate.
    async fn execute_code_in_process(
        &self,
        code: &str,
        dispatcher: Arc<dyn ToolDispatcher>,
        resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
        stash_dispatcher: Option<Arc<dyn StashDispatcher>>,
        known_servers: Option<std::collections::HashSet<String>>,
        known_tools: Option<Arc<[(String, String)]>>,
    ) -> Result<Value, SandboxError> {
        let code = code.to_string();
        let config = self.config.clone();

        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    if tx.send(Err(SandboxError::Execution(e.into()))).is_err() {
                        tracing::warn!("sandbox result receiver dropped");
                    }
                    return;
                }
            };
            let result = rt.block_on(run_execute_with_status(
                &config,
                &code,
                dispatcher,
                resource_dispatcher,
                stash_dispatcher,
                known_servers,
                known_tools,
            ));
            if tx.send(result).is_err() {
                tracing::warn!("sandbox result receiver dropped before result was sent");
            }
        });

        rx.await
            .map_err(|_| SandboxError::Execution(anyhow::anyhow!("sandbox thread panicked")))?
    }
}

/// Determine if a sandbox execution result indicates a fatal worker condition.
///
/// Workers that time out or exceed their heap limit must be killed rather than
/// reused. With the `ErrorKind` field in `ExecutionComplete`, the host now
/// reconstructs the correct typed `SandboxError` variant, so this function
/// only needs to match the native types.
fn is_fatal_sandbox_error(result: &Result<Value, SandboxError>) -> bool {
    matches!(
        result,
        Err(SandboxError::Timeout { .. })
            | Err(SandboxError::HeapLimitExceeded)
            | Err(SandboxError::Execution(_))
            | Err(SandboxError::Serialization(_))
    )
}

/// State for the near-heap-limit callback.
struct HeapLimitState {
    handle: v8::IsolateHandle,
    /// Whether the heap limit has been triggered. Uses AtomicBool so the callback
    /// can use a shared `&` reference instead of `&mut`, eliminating aliasing concerns.
    triggered: AtomicBool,
}

/// V8 near-heap-limit callback. Terminates execution and grants 1MB grace
/// for the termination to propagate cleanly.
extern "C" fn near_heap_limit_callback(
    data: *mut std::ffi::c_void,
    current_heap_limit: usize,
    _initial_heap_limit: usize,
) -> usize {
    // SAFETY: `data` points to `heap_state` (Box<HeapLimitState>) allocated below.
    // The Box outlives this callback because: (1) the watchdog thread is joined
    // before heap_state is dropped, and (2) V8 only invokes this callback while the
    // isolate's event loop is running, which completes before the join.
    // We use a shared `&` reference (not `&mut`) because `triggered` is AtomicBool,
    // so no aliasing concerns even if V8 were to call this callback re-entrantly.
    let state = unsafe { &*(data as *const HeapLimitState) };
    if !state.triggered.swap(true, Ordering::SeqCst) {
        state.handle.terminate_execution();
    }
    // Grant 1MB grace so the termination exception can propagate
    current_heap_limit + 1024 * 1024
}

// JSON integer tokens beyond Number.MAX_SAFE_INTEGER must retain their
// original digits across V8. Native JSON.parse source context and rawJSON
// preserve wire integers without changing ordinary strings or safe numbers.
const LOSSLESS_JSON: &str = r#"
    const parseWire = (text) => {
        if (!/[0-9]{16}/.test(text)) return JSON.parse(text);
        return JSON.parse(text, (_key, value, context) => {
            if (typeof value === "number" && Number.isInteger(value)
                && !Number.isSafeInteger(value) && /^-?[0-9]+$/.test(context.source)) {
                return BigInt(context.source);
            }
            return value;
        });
    };
    const stringifyWire = (value) => JSON.stringify(value, (_key, item) => {
        if (typeof item !== "bigint") return item;
        if (item < -9223372036854775808n || item > 18446744073709551615n) {
            throw new RangeError("integer outside supported JSON i64/u64 range");
        }
        return JSON.rawJSON(item.toString());
    });
"#;

/// Run a search operation on the current thread (must be called from a
/// dedicated thread, not the main tokio runtime).
///
/// Public for reuse in the worker binary.
pub async fn run_search(
    config: &SandboxConfig,
    code: &str,
    manifest: &Value,
) -> Result<Value, SandboxError> {
    let mut runtime = create_runtime(
        None,
        None,
        config.max_heap_size,
        None,
        None,
        None,
        None,
        None,
        None,
    )?;

    // Parse data as JSON, not as a JavaScript object literal (which has
    // different __proto__ and large integer semantics).
    let manifest_json = serde_json::to_string(manifest)?;
    let manifest_literal = serde_json::to_string(&manifest_json)?;
    drop(manifest_json);
    let bootstrap = format!(
        "(() => {{ {LOSSLESS_JSON} globalThis.manifest = parseWire({manifest_literal}); }})();"
    );
    runtime
        .execute_script("[alewo:manifest]", bootstrap)
        .map_err(|e| SandboxError::JsError {
            message: e.to_string(),
        })?;

    // Bootstrap: capture ops in closures, create minimal alewo object, delete Deno,
    // and remove dangerous code generation primitives.
    runtime
        .execute_script(
            "[alewo:bootstrap]",
            r#"
                ((ops) => {
                    __WIRE_JSON__
                    const setResult = (value) => ops.op_alewo_set_result(stringifyWire(value), false);
                    const log = (msg) => ops.op_alewo_log(String(msg));
                    globalThis.alewo = Object.freeze({
                        __setResult: setResult,
                        log: log,
                    });
                    delete globalThis.Deno;

                    // Remove code generation primitives to prevent prototype chain attacks.
                    // Even with the validator banning eval( and Function(, an attacker could
                    // reach Function via alewo.log.constructor or similar prototype chain access.
                    delete globalThis.eval;
                    const AsyncFunction = (async function(){}).constructor;
                    const GeneratorFunction = (function*(){}).constructor;
                    Object.defineProperty(Function.prototype, 'constructor', {
                        value: undefined, configurable: false, writable: false
                    });
                    Object.defineProperty(AsyncFunction.prototype, 'constructor', {
                        value: undefined, configurable: false, writable: false
                    });
                    Object.defineProperty(GeneratorFunction.prototype, 'constructor', {
                        value: undefined, configurable: false, writable: false
                    });
                })(Deno.core.ops);
            "#
            .replace("__WIRE_JSON__", LOSSLESS_JSON),
        )
        .map_err(|e| SandboxError::JsError {
            message: e.to_string(),
        })?;

    run_user_code(&mut runtime, code, config).await
}

/// Run an execute operation on the current thread.
///
/// Public for reuse in the worker binary.
pub async fn run_execute(
    config: &SandboxConfig,
    code: &str,
    dispatcher: Arc<dyn ToolDispatcher>,
    resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
    stash_dispatcher: Option<Arc<dyn StashDispatcher>>,
) -> Result<Value, SandboxError> {
    run_execute_with_known_servers(
        config,
        code,
        dispatcher,
        resource_dispatcher,
        stash_dispatcher,
        None,
        None,
    )
    .await
}

/// Run an execute operation with an optional set of known server names for SR-R6 validation
/// and known tools for structured error fuzzy matching.
pub async fn run_execute_with_known_servers(
    config: &SandboxConfig,
    code: &str,
    dispatcher: Arc<dyn ToolDispatcher>,
    resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
    stash_dispatcher: Option<Arc<dyn StashDispatcher>>,
    known_servers: Option<std::collections::HashSet<String>>,
    known_tools: Option<Arc<[(String, String)]>>,
) -> Result<Value, SandboxError> {
    SandboxError::as_legacy_result(
        run_execute_with_status(
            config,
            code,
            dispatcher,
            resource_dispatcher,
            stash_dispatcher,
            known_servers,
            known_tools,
        )
        .await,
    )
}

/// Run a workflow on the current worker and preserve a returned dispatch error.
pub async fn run_execute_with_status(
    config: &SandboxConfig,
    code: &str,
    dispatcher: Arc<dyn ToolDispatcher>,
    resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
    stash_dispatcher: Option<Arc<dyn StashDispatcher>>,
    known_servers: Option<std::collections::HashSet<String>>,
    known_tools: Option<Arc<[(String, String)]>>,
) -> Result<Value, SandboxError> {
    let limits = ToolCallLimits {
        max_calls: config.max_tool_calls,
        max_args_size: config.max_tool_call_args_size,
        calls_made: 0,
        slots: Arc::new(Semaphore::new(config.max_parallel.max(1))),
    };
    let stash_call_limits = config.max_stash_calls.map(|max_calls| StashCallLimits {
        max_calls: Some(max_calls),
        calls_made: 0,
    });
    let mut runtime = create_runtime(
        Some(dispatcher),
        resource_dispatcher.clone(),
        config.max_heap_size,
        Some(limits),
        Some(config.max_resource_size),
        stash_dispatcher.clone(),
        stash_call_limits,
        known_servers,
        known_tools,
    )?;

    // Determine which capabilities are available
    let has_resource_dispatcher = resource_dispatcher.is_some();
    let has_stash_dispatcher = stash_dispatcher.is_some();

    // Bootstrap: capture ops in closures, create full alewo API, delete Deno,
    // and remove dangerous code generation primitives.
    // User code accesses tools via alewo.callTool() or alewo.server("x").cat.tool().
    // Conditionally includes readResource and stash based on available dispatchers.
    let bootstrap = build_execute_bootstrap(
        has_resource_dispatcher,
        has_stash_dispatcher,
        config.max_parallel,
    );

    runtime
        .execute_script("[alewo:bootstrap]", bootstrap)
        .map_err(|e| SandboxError::JsError {
            message: e.to_string(),
        })?;

    run_user_code(&mut runtime, code, config).await
}

/// Build the bootstrap JavaScript for execute mode.
///
/// Conditionally includes `readResource` and `stash` APIs based on which
/// dispatchers are available.
fn build_execute_bootstrap(has_resource: bool, has_stash: bool, max_parallel: usize) -> String {
    let mut parts = Vec::new();

    // Always available ops + frozen concurrency cap
    parts.push(format!(
        r#"((ops) => {{
                    {LOSSLESS_JSON}
                    const callToolOp = ops.op_alewo_call_tool;
                    const failedResults = new WeakSet();
                    const isDispatchError = failedResults.has.bind(failedResults);
                    const rememberFailure = failedResults.add.bind(failedResults);
                    const decodeDispatch = (json) => {{
                        if (json[0] !== '\u0000') return parseWire(json);
                        const diagnostic = parseWire(json.slice(1));
                        rememberFailure(diagnostic);
                        return diagnostic;
                    }};
                    const setResult = (value) =>
                        ops.op_alewo_set_result(stringifyWire(value), isDispatchError(value.ok));
                    const log = (msg) => ops.op_alewo_log(String(msg));
                    const __MAX_PARALLEL = Object.freeze({max_parallel});

                    const callTool = async (server, tool, args) => {{
                        const resultJson = await callToolOp(
                            server, tool, stringifyWire(args ?? {{}})
                        );
                        return decodeDispatch(resultJson);
                    }};"#
    ));

    // readResource binding (conditional)
    if has_resource {
        parts.push(
            r#"
                    const readResourceOp = ops.op_alewo_read_resource;
                    const readResource = async (server, uri) => {
                        const resultJson = await readResourceOp(server, uri);
                        return decodeDispatch(resultJson);
                    };"#
            .to_string(),
        );
    }

    // stash bindings (conditional)
    if has_stash {
        parts.push(
            r#"
                    const stashPutOp = ops.op_alewo_stash_put;
                    const stashGetOp = ops.op_alewo_stash_get;
                    const stashDeleteOp = ops.op_alewo_stash_delete;
                    const stashKeysOp = ops.op_alewo_stash_keys;"#
                .to_string(),
        );
    }

    // Build the alewo object properties
    let mut alewo_props = vec![
        "                        __setResult: setResult".to_string(),
        "                        log: log".to_string(),
        "                        callTool: callTool".to_string(),
    ];

    if has_resource {
        alewo_props.push("                        readResource: readResource".to_string());
    }

    if has_stash {
        alewo_props.push(
            r#"                        stash: Object.freeze({
                            put: async (key, value, opts) => {
                                const ttl = (opts && opts.ttl) ? opts.ttl : 0;
                                const resultJson = await stashPutOp(key, stringifyWire(value), ttl);
                                return parseWire(resultJson);
                            },
                            get: async (key) => {
                                const resultJson = await stashGetOp(key);
                                return parseWire(resultJson);
                            },
                            delete: async (key) => {
                                const resultJson = await stashDeleteOp(key);
                                return parseWire(resultJson);
                            },
                            keys: async () => {
                                const resultJson = await stashKeysOp();
                                return parseWire(resultJson);
                            }
                        })"#
            .to_string(),
        );
    }

    // server proxy is always included
    alewo_props.push(
        r#"                        server: (name) => {
                            return new Proxy({}, {
                                get(_target, category) {
                                    return new Proxy({}, {
                                        get(_target2, tool) {
                                            return async (args) => {
                                                const toolName = category === 'general' ? tool : `${category}.${tool}`;
                                                return callTool(
                                                    name,
                                                    toolName,
                                                    args || {}
                                                );
                                            };
                                        }
                                    });
                                }
                            });
                        }"#
        .to_string(),
    );

    // alewo.parallel() — bounded concurrency wrapper over callTool/readResource
    alewo_props.push(
        r#"                        parallel: async (calls, opts) => {
                            opts = opts || {};
                            const concurrency = Math.min(
                                opts.concurrency || __MAX_PARALLEL,
                                __MAX_PARALLEL
                            );
                            const failFast = opts.failFast || false;
                            const results = new Array(calls.length).fill(null);
                            const errors = [];
                            let aborted = false;

                            for (let i = 0; i < calls.length && !aborted; i += concurrency) {
                                const batch = calls.slice(i, i + concurrency);
                                await Promise.allSettled(
                                    batch.map((item, idx) => {
                                        const fn_ = typeof item === 'function' ? item : item.fn;
                                        return fn_().then(
                                            val => {
                                                if (val && val.error === true && val.code) {
                                                    errors.push({ index: i + idx, error: val.message || val.code });
                                                } else {
                                                    results[i + idx] = val;
                                                }
                                                if (errors.length > 0 && failFast) aborted = true;
                                            },
                                            err => {
                                                errors.push({ index: i + idx, error: err.message || String(err) });
                                                if (failFast) aborted = true;
                                            }
                                        );
                                    })
                                );
                            }

                            return { results, errors, aborted };
                        }"#
        .to_string(),
    );

    let alewo_obj = format!(
        r#"
                    globalThis.alewo = Object.freeze({{
{}
                    }});"#,
        alewo_props.join(",\n")
    );
    parts.push(alewo_obj);

    // Security: remove dangerous globals
    parts.push(
        r#"
                    delete globalThis.Deno;

                    // Remove code generation primitives to prevent prototype chain attacks.
                    delete globalThis.eval;
                    const AsyncFunction = (async function(){}).constructor;
                    const GeneratorFunction = (function*(){}).constructor;
                    Object.defineProperty(Function.prototype, 'constructor', {
                        value: undefined, configurable: false, writable: false
                    });
                    Object.defineProperty(AsyncFunction.prototype, 'constructor', {
                        value: undefined, configurable: false, writable: false
                    });
                    Object.defineProperty(GeneratorFunction.prototype, 'constructor', {
                        value: undefined, configurable: false, writable: false
                    });
                })(Deno.core.ops);"#
            .to_string(),
    );

    parts.join("\n")
}

/// Create a fresh JsRuntime with the alewo extension loaded and V8 heap limits set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_runtime(
    dispatcher: Option<Arc<dyn ToolDispatcher>>,
    resource_dispatcher: Option<Arc<dyn ResourceDispatcher>>,
    max_heap_size: usize,
    tool_call_limits: Option<ToolCallLimits>,
    max_resource_size: Option<usize>,
    stash_dispatcher: Option<Arc<dyn StashDispatcher>>,
    stash_call_limits: Option<StashCallLimits>,
    known_servers: Option<std::collections::HashSet<String>>,
    known_tools: Option<Arc<[(String, String)]>>,
) -> Result<JsRuntime, SandboxError> {
    let create_params = v8::CreateParams::default().heap_limits(0, max_heap_size);

    let runtime = JsRuntime::new(RuntimeOptions {
        extensions: vec![alewo_ext::init()],
        create_params: Some(create_params),
        ..Default::default()
    });

    if let Some(d) = dispatcher {
        runtime.op_state().borrow_mut().put(d);
    }
    if let Some(rd) = resource_dispatcher {
        runtime.op_state().borrow_mut().put(rd);
    }
    if let Some(limits) = tool_call_limits {
        runtime.op_state().borrow_mut().put(limits);
    }
    if let Some(size) = max_resource_size {
        runtime.op_state().borrow_mut().put(MaxResourceSize(size));
    }
    if let Some(sd) = stash_dispatcher {
        runtime.op_state().borrow_mut().put(sd);
        // CurrentGroup defaults to None; the AlewoServer level sets the actual group
        runtime.op_state().borrow_mut().put(CurrentGroup(None));
    }
    if let Some(limits) = stash_call_limits {
        runtime.op_state().borrow_mut().put(limits);
    }
    if let Some(servers) = known_servers {
        runtime.op_state().borrow_mut().put(KnownServers(servers));
    }
    if let Some(tools) = known_tools {
        runtime.op_state().borrow_mut().put(KnownTools(tools));
    }

    Ok(runtime)
}

/// Wrap the user's async arrow function, execute it, and extract the result.
///
/// Sets up a CPU watchdog thread and near-heap-limit callback before running
/// user code. The watchdog terminates V8 execution if the timeout elapses
/// (handles CPU-bound infinite loops). The heap callback terminates execution
/// if V8 approaches the heap limit (prevents OOM abort).
async fn run_user_code(
    runtime: &mut JsRuntime,
    code: &str,
    config: &SandboxConfig,
) -> Result<Value, SandboxError> {
    // --- Set up heap limit callback ---
    let heap_state = Box::new(HeapLimitState {
        handle: runtime.v8_isolate().thread_safe_handle(),
        triggered: AtomicBool::new(false),
    });
    runtime.v8_isolate().add_near_heap_limit_callback(
        near_heap_limit_callback,
        &*heap_state as *const HeapLimitState as *mut std::ffi::c_void,
    );

    // --- Set up CPU watchdog ---
    let watchdog_handle = runtime.v8_isolate().thread_safe_handle();
    let timed_out = Arc::new(AtomicBool::new(false));
    let watchdog_timed_out = timed_out.clone();
    let timeout = config.timeout;
    let (cancel_tx, cancel_rx) = std::sync::mpsc::channel::<()>();

    let watchdog = std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = cancel_rx.recv_timeout(timeout) {
            watchdog_timed_out.store(true, Ordering::SeqCst);
            watchdog_handle.terminate_execution();
        }
    });

    // --- Execute user code ---
    let wrapped = format!(
        r#"
        (async () => {{
            try {{
                const __userFn = {code};
                const __result = await __userFn();
                alewo.__setResult({{ ok: __result }});
            }} catch (e) {{
                alewo.__setResult({{ error: e.message || String(e) }});
            }}
        }})();
        "#
    );

    let exec_error = match runtime.execute_script("[alewo:execute]", wrapped) {
        Ok(_) => {
            // Drive the event loop to resolve async operations
            match tokio::time::timeout(
                config.timeout,
                runtime.run_event_loop(PollEventLoopOptions::default()),
            )
            .await
            {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("async timeout".to_string()),
            }
        }
        Err(e) => Some(e.to_string()),
    };

    // --- Cleanup: cancel watchdog and wait for it to exit ---
    // This ensures the watchdog thread is done before we drop the runtime,
    // preventing use-after-free on the IsolateHandle.
    let _ = cancel_tx.send(());
    let _ = watchdog.join();

    // --- Check error causes in priority order ---
    if heap_state.triggered.load(Ordering::SeqCst) {
        return Err(SandboxError::HeapLimitExceeded);
    }

    if timed_out.load(Ordering::SeqCst) {
        return Err(SandboxError::Timeout {
            timeout_ms: config.timeout.as_millis() as u64,
        });
    }

    if let Some(err_msg) = exec_error {
        return Err(SandboxError::JsError { message: err_msg });
    }

    // --- Extract result from OpState ---
    let output = {
        let state = runtime.op_state();
        let mut state = state.borrow_mut();
        state
            .try_take::<ExecutionResult>()
            .ok_or_else(|| SandboxError::JsError {
                message: "no result returned from sandbox execution".into(),
            })?
    };

    if output.json.len() > config.max_output_size {
        return Err(SandboxError::OutputTooLarge {
            max: config.max_output_size,
        });
    }

    let mut envelope: Value = serde_json::from_str(&output.json)?;

    if let Some(error) = envelope.get("error") {
        return Err(SandboxError::JsError {
            message: error.as_str().unwrap_or("unknown error").to_string(),
        });
    }

    let value = envelope
        .get_mut("ok")
        .map(Value::take)
        .unwrap_or(Value::Null);
    if output.dispatch_failed {
        return Err(SandboxError::DispatchResult(Box::new(value)));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executor() -> SandboxExecutor {
        SandboxExecutor::new(SandboxConfig::default())
    }

    /// Test dispatcher that echoes back the server/tool/args.
    struct TestDispatcher;

    #[async_trait::async_trait]
    impl ToolDispatcher for TestDispatcher {
        async fn call_tool(
            &self,
            server: &str,
            tool: &str,
            args: serde_json::Value,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            Ok(serde_json::json!({
                "server": server,
                "tool": tool,
                "args": args,
                "status": "ok"
            }))
        }
    }

    #[tokio::test]
    async fn wire_integer_precision_preserved_in_search_and_tool_roundtrip() {
        let input = serde_json::json!({"small":17,"max":u64::MAX,"min":i64::MIN,"nested":[9007199254740993u64, -9007199254740993i64], "text":"18446744073709551615","decimal":1.25});
        let exec = executor();
        let result = exec
            .execute_search("async () => manifest", &input)
            .await
            .unwrap();
        assert_eq!(result, input);
        struct Numbers;
        #[async_trait::async_trait]
        impl ToolDispatcher for Numbers {
            async fn call_tool(
                &self,
                _: &str,
                tool: &str,
                args: Value,
            ) -> Result<Value, alewo_error::DispatchError> {
                if tool == "read" {
                    Ok(serde_json::json!({"max":u64::MAX,"min":i64::MIN,"safe":42}))
                } else {
                    Ok(args)
                }
            }
        }
        let result=exec.execute_code(r#"async () => { const data=await alewo.callTool("local","read",{}); return await alewo.callTool("local","echo",data); }"#,
            Arc::new(Numbers),None,None).await.unwrap();
        assert_eq!(
            result,
            serde_json::json!({"max":u64::MAX,"min":i64::MIN,"safe":42})
        );
        let result = exec
            .execute_search("async () => 18446744073709551616n", &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(result
            .to_string()
            .contains("integer outside supported JSON"));
    }

    #[tokio::test]
    async fn search_returns_manifest_data() {
        let exec = executor();
        let manifest = serde_json::json!({
            "tools": [
                {"name": "parse_ast", "category": "ast"},
                {"name": "find_symbols", "category": "symbols"},
            ]
        });

        let code = r#"async () => {
            return manifest.tools.filter(t => t.category === "ast");
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        let tools = result.as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "parse_ast");
    }

    #[tokio::test]
    async fn search_handles_complex_queries() {
        let exec = executor();
        let manifest = serde_json::json!({
            "servers": [
                {
                    "name": "lookup",
                    "categories": {
                        "ast": { "tools": ["parse", "query", "walk"] },
                        "symbols": { "tools": ["find", "references"] }
                    }
                }
            ]
        });

        let code = r#"async () => {
            return manifest.servers
                .map(s => ({ name: s.name, categories: Object.keys(s.categories) }));
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        let servers = result.as_array().unwrap();
        assert_eq!(servers[0]["name"], "lookup");
    }

    #[tokio::test]
    async fn timeout_is_enforced() {
        let exec = SandboxExecutor::new(SandboxConfig {
            timeout: Duration::from_millis(200),
            ..Default::default()
        });
        let manifest = serde_json::json!({});

        // A never-resolving promise should trigger a timeout
        let code = r#"async () => {
            await new Promise(() => {});
        }"#;

        let start = std::time::Instant::now();
        let err = exec.execute_search(code, &manifest).await.unwrap_err();
        let elapsed = start.elapsed();

        // Should be a timeout or a "no result" error (the event loop completes
        // when there are no more pending ops, even if the promise is unresolved)
        match &err {
            SandboxError::Timeout { .. } => {}
            SandboxError::JsError { message } if message.contains("no result") => {
                // deno_core's event loop exits when there are no pending ops,
                // so the never-resolving promise doesn't actually block
            }
            other => panic!("unexpected error: {other:?}, elapsed: {elapsed:?}"),
        }
    }

    #[tokio::test]
    async fn js_errors_are_captured() {
        let exec = executor();
        let manifest = serde_json::json!({});

        let code = r#"async () => {
            throw new Error("intentional test error");
        }"#;

        let err = exec.execute_search(code, &manifest).await.unwrap_err();
        assert!(matches!(err, SandboxError::JsError { .. }));
        let msg = err.to_string();
        assert!(msg.contains("intentional test error"));
    }

    #[tokio::test]
    async fn no_filesystem_access() {
        let exec = executor();
        let manifest = serde_json::json!({});

        // require() is a banned pattern — caught by validator
        let code = r#"async () => {
            const fs = require("fs");
            return "ESCAPED";
        }"#;

        let err = exec.execute_search(code, &manifest).await;
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn no_network_access() {
        let exec = executor();
        let manifest = serde_json::json!({});

        let code = r#"async () => {
            try {
                await fetch("https://example.com");
                return "ESCAPED";
            } catch(e) {
                return "CONTAINED";
            }
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(result, "CONTAINED");
    }

    // --- WU4 new tests ---

    #[tokio::test]
    async fn cpu_bound_infinite_loop_is_terminated() {
        let exec = SandboxExecutor::new(SandboxConfig {
            timeout: Duration::from_millis(500),
            ..Default::default()
        });
        let manifest = serde_json::json!({});

        let code = r#"async () => {
            while(true) {}
        }"#;

        let start = std::time::Instant::now();
        let err = exec.execute_search(code, &manifest).await.unwrap_err();
        let elapsed = start.elapsed();

        assert!(
            matches!(err, SandboxError::Timeout { .. }),
            "expected timeout, got: {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "should complete reasonably fast, took: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn heap_limit_prevents_oom() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_heap_size: 10 * 1024 * 1024,  // 10 MB
            timeout: Duration::from_secs(30), // Long timeout so heap fills first
            ..Default::default()
        });
        let manifest = serde_json::json!({});

        // Rapidly allocate memory to exceed the heap limit
        let code = r#"async () => {
            const arr = [];
            while(true) {
                arr.push(new Array(100000).fill("x"));
            }
        }"#;

        let err = exec.execute_search(code, &manifest).await.unwrap_err();
        assert!(
            matches!(
                err,
                SandboxError::HeapLimitExceeded | SandboxError::JsError { .. }
            ),
            "expected heap limit or JS error, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn concurrency_limit_enforced() {
        // Use max_concurrent=0 so no executions are allowed (deterministic test)
        let exec = SandboxExecutor::new(SandboxConfig {
            max_concurrent: 0,
            ..Default::default()
        });

        let code = r#"async () => { return 1; }"#;
        let err = exec
            .execute_search(code, &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, SandboxError::ConcurrencyLimit { max: 0 }),
            "expected concurrency limit, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn bursts_wait_for_a_slot_within_the_execution_timeout() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_concurrent: 1,
            timeout: Duration::from_millis(300),
            ..Default::default()
        });
        let held = exec.execution_slot().await.unwrap();
        assert!(matches!(
            exec.execution_slot().await,
            Err(SandboxError::ConcurrencyLimit { max: 1 })
        ));
        let release = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(held);
        };
        let (next, ()) = tokio::join!(exec.execution_slot(), release);
        assert!(next.is_ok());
    }

    #[tokio::test]
    async fn deno_global_is_not_accessible() {
        let exec = executor();
        let manifest = serde_json::json!({});

        let code = r#"async () => {
            const props = Object.getOwnPropertyNames(globalThis);
            return !props.includes("Deno");
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(result, true);
    }

    #[tokio::test]
    async fn alewo_object_is_frozen() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            return Object.isFrozen(alewo);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result, true);
    }

    #[tokio::test]
    async fn tool_call_rate_limit() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_tool_calls: 2,
            ..Default::default()
        });
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            await alewo.callTool("test", "tool1", {});
            await alewo.callTool("test", "tool2", {});
            try {
                await alewo.callTool("test", "tool3", {});
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert!(
            result
                .as_str()
                .unwrap()
                .contains("tool call limit exceeded"),
            "expected tool call limit message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn tool_call_args_size_limit() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_tool_call_args_size: 100,
            ..Default::default()
        });
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            try {
                await alewo.callTool("test", "tool", { data: "x".repeat(200) });
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert!(
            result.as_str().unwrap().contains("too large"),
            "expected args too large message, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn alewo_log_works() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            alewo.log("test message from sandbox");
            return "ok";
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result, "ok");
    }

    #[tokio::test]
    async fn alewo_server_proxy_calls_tool() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            const result = await alewo.server("lookup").ast.parse({ file: "test.rs" });
            return result;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result["server"], "lookup");
        assert_eq!(result["tool"], "ast.parse");
        assert_eq!(result["status"], "ok");
    }

    #[tokio::test]
    async fn alewo_server_proxy_general_category_strips_prefix() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Tools in the "general" category should NOT have "general." prepended
        let code = r#"async () => {
            const result = await alewo.server("lookup").general.find_symbols({ pattern: "main" });
            return result;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result["server"], "lookup");
        assert_eq!(result["tool"], "find_symbols");
        assert_eq!(result["status"], "ok");
    }

    #[tokio::test]
    async fn multiple_tool_calls_in_single_execution() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            const r1 = await alewo.callTool("server1", "tool1", {});
            const r2 = await alewo.callTool("server2", "tool2", {});
            return [r1, r2];
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        let arr = result.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["server"], "server1");
        assert_eq!(arr[1]["server"], "server2");
    }

    #[tokio::test]
    async fn eval_is_not_accessible() {
        let exec = executor();
        let manifest = serde_json::json!({});

        let code = r#"async () => {
            return typeof globalThis.eval;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(result, "undefined");
    }

    #[tokio::test]
    async fn function_constructor_is_blocked() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Try to access Function via prototype chain — should get undefined
        let code = r#"async () => {
            const ctor = alewo.log.constructor;
            return String(ctor);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result, "undefined");
    }

    #[tokio::test]
    async fn async_function_constructor_is_blocked() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Try to access AsyncFunction via prototype chain
        let code = r#"async () => {
            const fn1 = async () => {};
            const ctor = fn1.constructor;
            return String(ctor);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result, "undefined");
    }

    // --- Resource read test dispatchers ---

    /// Resource dispatcher that echoes back server/uri.
    struct TestResourceDispatcher;

    #[async_trait::async_trait]
    impl ResourceDispatcher for TestResourceDispatcher {
        async fn read_resource(
            &self,
            server: &str,
            uri: &str,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            Ok(serde_json::json!({
                "server": server,
                "uri": uri,
                "content": "test resource content"
            }))
        }
    }

    /// Resource dispatcher that returns a large payload.
    struct LargeResourceDispatcher {
        content_size: usize,
    }

    #[async_trait::async_trait]
    impl ResourceDispatcher for LargeResourceDispatcher {
        async fn read_resource(
            &self,
            _server: &str,
            _uri: &str,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            Ok(serde_json::json!({
                "data": "x".repeat(self.content_size)
            }))
        }
    }

    /// Resource dispatcher that always fails with a configurable error.
    struct FailingResourceDispatcher {
        error_msg: String,
    }

    #[async_trait::async_trait]
    impl ResourceDispatcher for FailingResourceDispatcher {
        async fn read_resource(
            &self,
            _server: &str,
            _uri: &str,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            Err(anyhow::anyhow!("{}", self.error_msg).into())
        }
    }

    // --- RS-U01: readResource routes to correct server ---
    #[tokio::test]
    async fn rs_u01_read_resource_routes_to_correct_server() {
        let exec = executor();
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(TestResourceDispatcher));

        let code = r#"async () => {
            const result = await alewo.readResource("my-server", "file:///logs/app.log");
            return result;
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        assert_eq!(result["server"], "my-server");
        assert_eq!(result["uri"], "file:///logs/app.log");
        assert_eq!(result["content"], "test resource content");
    }

    // --- RS-U02: readResource increments ToolCallLimits.calls_made ---
    #[tokio::test]
    async fn rs_u02_read_resource_shares_rate_limit_with_tool_calls() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_tool_calls: 3,
            ..Default::default()
        });
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(TestResourceDispatcher));

        // 1 tool call + 2 resource reads = 3 (limit), then 4th fails
        let code = r#"async () => {
            await alewo.callTool("s", "t", {});
            await alewo.readResource("s", "file:///a");
            await alewo.readResource("s", "file:///b");
            try {
                await alewo.readResource("s", "file:///c");
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        assert!(
            result
                .as_str()
                .unwrap()
                .contains("tool call limit exceeded"),
            "expected rate limit message, got: {result:?}"
        );
    }

    // --- RS-U03: readResource rejects when limits exhausted ---
    #[tokio::test]
    async fn rs_u03_read_resource_rejects_when_limits_exhausted() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_tool_calls: 1,
            ..Default::default()
        });
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(TestResourceDispatcher));

        let code = r#"async () => {
            await alewo.readResource("s", "file:///a");
            try {
                await alewo.readResource("s", "file:///b");
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        assert!(
            result
                .as_str()
                .unwrap()
                .contains("tool call limit exceeded"),
            "expected rate limit error, got: {result:?}"
        );
    }

    #[tokio::test]
    async fn rs_u08_resource_over_limit_is_explicit_error() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_resource_size: 100,
            ..Default::default()
        });
        let result = exec
            .execute_code(
                r#"async () => await alewo.readResource("s", "file:///big")"#,
                Arc::new(TestDispatcher),
                Some(Arc::new(LargeResourceDispatcher { content_size: 500 })),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result["error"], true, "{result:?}");
        assert!(result["message"]
            .as_str()
            .unwrap()
            .contains("resource exceeds configured size limit"));
        assert!(result.get("data").is_none());
    }

    // --- RS-U09: errors redacted through redact_error_for_llm ---
    #[tokio::test]
    async fn rs_u09_read_resource_redacts_errors() {
        let exec = executor();
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(FailingResourceDispatcher {
                error_msg: "connection refused: http://internal.corp:9876/secret/path".into(),
            }));

        // Structured errors are returned as values, not thrown
        let code = r#"async () => {
            const result = await alewo.readResource("my-server", "file:///logs/secret.log");
            return result;
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        assert_eq!(
            result["error"], true,
            "should be structured error: {result}"
        );
        let msg = result["message"].as_str().unwrap();
        assert!(
            !msg.contains("internal.corp"),
            "should not leak internal URL: {msg}"
        );
        assert!(!msg.contains("9876"), "should not leak port: {msg}");
        assert!(
            msg.contains("my-server"),
            "should mention server name: {msg}"
        );
    }

    // --- RS-U10: binary content (base64 encoding) ---
    #[tokio::test]
    async fn rs_u10_read_resource_handles_binary_content() {
        struct Base64ResourceDispatcher;

        #[async_trait::async_trait]
        impl ResourceDispatcher for Base64ResourceDispatcher {
            async fn read_resource(
                &self,
                _server: &str,
                _uri: &str,
            ) -> Result<serde_json::Value, alewo_error::DispatchError> {
                Ok(serde_json::json!({
                    "content": "SGVsbG8gV29ybGQ=",
                    "_encoding": "base64"
                }))
            }
        }

        let exec = executor();
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(Base64ResourceDispatcher));

        let code = r#"async () => {
            const result = await alewo.readResource("s", "file:///binary");
            return result;
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        assert_eq!(result["_encoding"], "base64");
        assert_eq!(result["content"], "SGVsbG8gV29ybGQ=");
    }

    // --- RS-U11: error for nonexistent resource ---
    #[tokio::test]
    async fn rs_u11_read_resource_error_for_nonexistent() {
        let exec = executor();
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(FailingResourceDispatcher {
                error_msg: "resource not found".into(),
            }));

        // Structured errors are returned as values, not thrown
        let code = r#"async () => {
            const result = await alewo.readResource("s", "file:///nonexistent");
            return result;
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        assert_eq!(
            result["error"], true,
            "should be structured error: {result}"
        );
        let msg = result["message"].as_str().unwrap();
        assert!(
            msg.contains("failed"),
            "should indicate failure: {result:?}"
        );
    }

    // --- RS-U12: handles large (>1MB) content ---
    #[tokio::test]
    async fn rs_u12_read_resource_handles_large_content() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_resource_size: 2 * 1024 * 1024, // 2 MB
            timeout: Duration::from_secs(10),
            ..Default::default()
        });
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(LargeResourceDispatcher {
                content_size: 1_100_000,
            }));

        let code = r#"async () => {
            const result = await alewo.readResource("s", "file:///large");
            return result.data.length;
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        assert_eq!(result, 1_100_000);
    }

    // --- RS-S05: URI for non-file-server — error redacted, no path leakage ---
    #[tokio::test]
    async fn rs_s05_error_on_invalid_resource_uri_for_server() {
        let exec = executor();
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(FailingResourceDispatcher {
                error_msg: "unknown resource URI: file:///etc/shadow".into(),
            }));

        // Structured errors are returned as values, not thrown
        let code = r#"async () => {
            const result = await alewo.readResource("postgres-server", "file:///etc/shadow");
            return result;
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        assert_eq!(
            result["error"], true,
            "should be structured error: {result}"
        );
        let msg = result["message"].as_str().unwrap();
        // SR-R5: Error should use "readResource" not the raw URI
        assert!(
            !msg.contains("/etc/shadow"),
            "should not leak file path: {msg}"
        );
        // Should still mention server for context
        assert!(
            msg.contains("postgres-server"),
            "should mention server: {msg}"
        );
        assert!(
            msg.contains("readResource"),
            "should use safe identifier: {msg}"
        );
    }

    // --- RS-S06: error message does not leak full URI path ---
    #[tokio::test]
    async fn rs_s06_error_message_does_not_leak_full_uri() {
        let exec = executor();
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(FailingResourceDispatcher {
                error_msg: "file not found: /var/secrets/database/credentials.json".into(),
            }));

        let code = r#"async () => {
            try {
                await alewo.readResource("server", "file:///var/secrets/database/credentials.json");
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        let msg = result.as_str().unwrap();
        // Paths are redacted by redact_error_message
        assert!(!msg.contains("/var/secrets"), "should not leak path: {msg}");
        assert!(
            !msg.contains("credentials.json"),
            "should not leak filename: {msg}"
        );
        // URI itself should not appear in error (SR-R5)
        assert!(
            !msg.contains("file:///var/secrets"),
            "should not leak URI: {msg}"
        );
    }

    #[tokio::test]
    async fn rs_s07_large_resource_rejected_without_partial_result() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_resource_size: 1024,
            ..Default::default()
        });
        let result = exec
            .execute_code(
                r#"async () => await alewo.readResource("s", "file:///huge")"#,
                Arc::new(TestDispatcher),
                Some(Arc::new(LargeResourceDispatcher {
                    content_size: 1_000_000,
                })),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result["error"], true);
        assert!(result.get("data").is_none());
    }

    #[tokio::test]
    async fn rs_s07b_unicode_resource_exact_or_explicit_error() {
        struct UnicodeResource;
        #[async_trait::async_trait]
        impl ResourceDispatcher for UnicodeResource {
            async fn read_resource(
                &self,
                _: &str,
                _: &str,
            ) -> Result<Value, alewo_error::DispatchError> {
                Ok(serde_json::json!({"data":"漢".repeat(1000)}))
            }
        }
        let expected = serde_json::json!({"data":"漢".repeat(1000)});
        let exact = serde_json::to_vec(&expected).unwrap().len();
        for limit in [exact - 1, exact] {
            let exec = SandboxExecutor::new(SandboxConfig {
                max_resource_size: limit,
                ..Default::default()
            });
            let result = exec
                .execute_code(
                    r#"async () => await alewo.readResource("s","file:///unicode")"#,
                    Arc::new(TestDispatcher),
                    Some(Arc::new(UnicodeResource)),
                    None,
                )
                .await
                .unwrap();
            if limit == exact {
                assert_eq!(result, expected);
            } else {
                assert_eq!(result["error"], true);
                assert!(result.get("data").is_none());
            }
        }
    }

    #[test]
    fn worker_ipc_failures_are_fatal_but_application_errors_are_not() {
        assert!(is_fatal_sandbox_error(&Err(SandboxError::Execution(
            anyhow::anyhow!("IPC stream closed")
        ))));
        assert!(!is_fatal_sandbox_error(&Err(SandboxError::JsError {
            message: "ordinary error".into()
        })));
    }

    // --- RS-S08: many resource reads hit rate limit ---
    #[tokio::test]
    async fn rs_s08_many_reads_hit_rate_limit() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_tool_calls: 5,
            ..Default::default()
        });
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(TestResourceDispatcher));

        let code = r#"async () => {
            let count = 0;
            for (let i = 0; i < 1000; i++) {
                try {
                    await alewo.readResource("s", "file:///r" + i);
                    count++;
                } catch(e) {
                    return { count, error: e.message };
                }
            }
            return { count, error: null };
        }"#;

        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        assert_eq!(
            result["count"], 5,
            "should allow exactly max_tool_calls reads"
        );
        assert!(result["error"]
            .as_str()
            .unwrap()
            .contains("tool call limit exceeded"));
    }

    // --- RS-S09: search mode blocks resource read ---
    #[tokio::test]
    async fn rs_s09_search_mode_blocks_resource_read() {
        let exec = executor();
        let manifest = serde_json::json!({"servers": []});

        // In search mode, alewo.readResource should not exist
        let code = r#"async () => {
            return typeof alewo.readResource;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(
            result, "undefined",
            "readResource should not exist in search mode"
        );
    }

    // --- SR-R6: unknown server rejected at op level ---
    #[tokio::test]
    async fn sr_r6_unknown_server_rejected_at_op_level() {
        let exec = executor();
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(TestResourceDispatcher));

        // Use execute_code_with_options to set known servers
        let mut known = std::collections::HashSet::new();
        known.insert("allowed-server".to_string());

        let code = r#"async () => {
            try {
                await alewo.readResource("nonexistent_server", "file:///x");
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;

        let result = exec
            .execute_code_with_options(
                code,
                tool_dispatcher,
                resource_dispatcher,
                None,
                Some(known),
                None,
            )
            .await
            .unwrap();
        let msg = result.as_str().unwrap();
        assert!(
            msg.contains("unknown server"),
            "expected 'unknown server' error, got: {msg}"
        );
        assert!(
            msg.contains("nonexistent_server"),
            "should mention the server name: {msg}"
        );
    }

    // --- RS-S10: audit log records resource reads with URI hash ---
    #[tokio::test]
    async fn rs_s10_audit_records_resource_reads_with_uri_hash() {
        struct CapturingAuditLogger {
            entries: std::sync::Mutex<Vec<crate::audit::AuditEntry>>,
        }

        #[async_trait::async_trait]
        impl crate::audit::AuditLogger for CapturingAuditLogger {
            async fn log(&self, entry: &crate::audit::AuditEntry) {
                self.entries.lock().unwrap().push(entry.clone());
            }
        }

        let logger = Arc::new(CapturingAuditLogger {
            entries: std::sync::Mutex::new(Vec::new()),
        });
        let exec = SandboxExecutor::with_audit_logger(SandboxConfig::default(), logger.clone());
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(TestResourceDispatcher));

        let code = r#"async () => {
            await alewo.readResource("my-server", "file:///logs/app.log");
            return "done";
        }"#;

        let _ = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, None)
            .await
            .unwrap();

        let entries = logger.entries.lock().unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.resource_reads.len(), 1);

        let read = &entry.resource_reads[0];
        assert_eq!(read.server, "my-server");
        assert!(read.success);
        // URI should be hashed, not raw
        assert_ne!(
            read.uri_hash, "file:///logs/app.log",
            "URI should be hashed, not stored raw"
        );
        // Verify it's a valid SHA-256 hex string
        assert_eq!(read.uri_hash.len(), 64, "should be SHA-256 hex");
        assert!(read.uri_hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn large_output_is_rejected() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_output_size: 100,
            ..Default::default()
        });
        let manifest = serde_json::json!({});

        let code = r#"async () => {
            return "x".repeat(1000);
        }"#;

        let err = exec.execute_search(code, &manifest).await.unwrap_err();
        assert!(
            matches!(err, SandboxError::OutputTooLarge { .. }),
            "expected output too large, got: {err:?}"
        );
    }

    // --- Stash test infrastructure ---

    /// Direct stash dispatcher wrapping an Arc<tokio::sync::Mutex<SessionStash>>.
    /// Used by integration/security tests without going through IPC.
    struct DirectStashDispatcher {
        stash: Arc<tokio::sync::Mutex<crate::stash::SessionStash>>,
        current_group: Option<String>,
    }

    #[async_trait::async_trait]
    impl crate::StashDispatcher for DirectStashDispatcher {
        async fn put(
            &self,
            key: &str,
            value: serde_json::Value,
            ttl_secs: Option<u32>,
            _current_group: Option<String>,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            let ttl = ttl_secs
                .filter(|&s| s > 0)
                .map(|s| std::time::Duration::from_secs(s as u64));
            let mut stash = self.stash.lock().await;
            stash
                .put(key, value, ttl, self.current_group.as_deref())
                .map_err(|e| alewo_error::DispatchError::Internal(e.into()))?;
            Ok(serde_json::json!({"ok": true}))
        }

        async fn get(
            &self,
            key: &str,
            _current_group: Option<String>,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            let stash = self.stash.lock().await;
            match stash
                .get(key, self.current_group.as_deref())
                .map_err(|e| alewo_error::DispatchError::Internal(e.into()))?
            {
                Some(v) => Ok(v.clone()),
                None => Ok(serde_json::Value::Null),
            }
        }

        async fn delete(
            &self,
            key: &str,
            _current_group: Option<String>,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            let mut stash = self.stash.lock().await;
            let deleted = stash
                .delete(key, self.current_group.as_deref())
                .map_err(|e| alewo_error::DispatchError::Internal(e.into()))?;
            Ok(serde_json::json!({"deleted": deleted}))
        }

        async fn keys(
            &self,
            _current_group: Option<String>,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            let stash = self.stash.lock().await;
            let keys: Vec<&str> = stash.keys(self.current_group.as_deref());
            Ok(serde_json::json!(keys))
        }
    }

    fn make_stash(
        config: crate::stash::StashConfig,
    ) -> Arc<tokio::sync::Mutex<crate::stash::SessionStash>> {
        Arc::new(tokio::sync::Mutex::new(crate::stash::SessionStash::new(
            config,
        )))
    }

    fn make_stash_dispatcher(
        stash: Arc<tokio::sync::Mutex<crate::stash::SessionStash>>,
        group: Option<&str>,
    ) -> Arc<dyn crate::StashDispatcher> {
        Arc::new(DirectStashDispatcher {
            stash,
            current_group: group.map(str::to_string),
        })
    }

    // --- ST-I01: Two execute_code calls sharing stash (put in first, get in second) ---
    #[tokio::test]
    async fn st_i01_stash_shared_across_executions() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let sd = make_stash_dispatcher(stash.clone(), None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // First execution: put a value
        let code1 = r#"async () => {
            await alewo.stash.put("shared-key", { value: 42 });
            return "stored";
        }"#;
        let result1 = exec
            .execute_code(code1, dispatcher.clone(), None, Some(sd.clone()))
            .await
            .unwrap();
        assert_eq!(result1, "stored");

        // Second execution: get the value
        let sd2 = make_stash_dispatcher(stash, None);
        let code2 = r#"async () => {
            const v = await alewo.stash.get("shared-key");
            return v;
        }"#;
        let result2 = exec
            .execute_code(code2, dispatcher, None, Some(sd2))
            .await
            .unwrap();
        assert_eq!(result2["value"], 42);
    }

    // --- ST-I02: Stash put + get within single execution ---
    #[tokio::test]
    async fn st_i02_stash_put_get_single_execution() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let sd = make_stash_dispatcher(stash, None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            await alewo.stash.put("key", "hello");
            const v = await alewo.stash.get("key");
            return v;
        }"#;
        let result = exec
            .execute_code(code, dispatcher, None, Some(sd))
            .await
            .unwrap();
        assert_eq!(result, "hello");
    }

    #[tokio::test]
    async fn st_i02b_stash_max_calls_is_enforced_per_execution() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_stash_calls: Some(1),
            ..Default::default()
        });
        let stash = make_stash(crate::stash::StashConfig::default());
        let sd = make_stash_dispatcher(stash, None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            try {
                await alewo.stash.put("key", "hello");
                await alewo.stash.get("key");
                return "not limited";
            } catch(e) {
                return e.message;
            }
        }"#;
        let result = exec
            .execute_code(code, dispatcher, None, Some(sd))
            .await
            .unwrap();
        assert!(
            result.as_str().unwrap().contains("stash operation limit"),
            "expected stash limit error, got: {result:?}"
        );
    }

    // --- ST-I03: Stash group isolation (put with group A, get with group B fails) ---
    #[tokio::test]
    async fn st_i03_stash_group_isolation() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Put with group A
        let sd_a = make_stash_dispatcher(stash.clone(), Some("group-a"));
        let code1 = r#"async () => {
            await alewo.stash.put("secret", "group-a-data");
            return "stored";
        }"#;
        exec.execute_code(code1, dispatcher.clone(), None, Some(sd_a))
            .await
            .unwrap();

        // Get with group B should fail
        let sd_b = make_stash_dispatcher(stash, Some("group-b"));
        let code2 = r#"async () => {
            try {
                await alewo.stash.get("secret");
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;
        let result = exec
            .execute_code(code2, dispatcher, None, Some(sd_b))
            .await
            .unwrap();
        assert!(
            result.as_str().unwrap().contains("cross-group"),
            "expected cross-group error, got: {result:?}"
        );
    }

    // --- ST-I05: Stash combined with callTool + readResource ---
    #[tokio::test]
    async fn st_i05_stash_combined_with_tool_and_resource() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let sd = make_stash_dispatcher(stash, None);
        let tool_dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(TestResourceDispatcher));

        let code = r#"async () => {
            // Call a tool
            const toolResult = await alewo.callTool("s", "t", {});

            // Read a resource
            const resource = await alewo.readResource("s", "file:///data");

            // Store combined result in stash
            await alewo.stash.put("combined", {
                tool: toolResult.server,
                resource: resource.content
            });

            // Read it back
            const v = await alewo.stash.get("combined");
            return v;
        }"#;
        let result = exec
            .execute_code(code, tool_dispatcher, resource_dispatcher, Some(sd))
            .await
            .unwrap();
        assert_eq!(result["tool"], "s");
        assert_eq!(result["resource"], "test resource content");
    }

    // --- ST-I06: Stash key limit produces clear error ---
    #[tokio::test]
    async fn st_i06_stash_key_limit_error() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig {
            max_keys: 2,
            ..Default::default()
        });
        let sd = make_stash_dispatcher(stash, None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            await alewo.stash.put("k1", 1);
            await alewo.stash.put("k2", 2);
            try {
                await alewo.stash.put("k3", 3);
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;
        let result = exec
            .execute_code(code, dispatcher, None, Some(sd))
            .await
            .unwrap();
        assert!(
            result.as_str().unwrap().contains("key limit"),
            "expected key limit error, got: {result:?}"
        );
    }

    // --- ST-I07: Stash value size limit produces clear error ---
    #[tokio::test]
    async fn st_i07_stash_value_size_limit_error() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig {
            max_value_size: 50,
            ..Default::default()
        });
        let sd = make_stash_dispatcher(stash, None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            try {
                await alewo.stash.put("k", "x".repeat(100));
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;
        let result = exec
            .execute_code(code, dispatcher, None, Some(sd))
            .await
            .unwrap();
        assert!(
            result.as_str().unwrap().contains("too large"),
            "expected value too large error, got: {result:?}"
        );
    }

    // --- ST-I08: Stash keys() returns correct subset for group context ---
    #[tokio::test]
    async fn st_i08_stash_keys_group_subset() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Put a public key and a group-A key
        let sd_none = make_stash_dispatcher(stash.clone(), None);
        let code1 = r#"async () => {
            await alewo.stash.put("public-key", "pub");
            return "ok";
        }"#;
        exec.execute_code(code1, dispatcher.clone(), None, Some(sd_none))
            .await
            .unwrap();

        let sd_a = make_stash_dispatcher(stash.clone(), Some("group-a"));
        let code2 = r#"async () => {
            await alewo.stash.put("group-a-key", "secret");
            return "ok";
        }"#;
        exec.execute_code(code2, dispatcher.clone(), None, Some(sd_a))
            .await
            .unwrap();

        // List keys from group-a perspective: should see both
        let sd_a2 = make_stash_dispatcher(stash.clone(), Some("group-a"));
        let code3 = r#"async () => {
            const k = await alewo.stash.keys();
            k.sort();
            return k;
        }"#;
        let result = exec
            .execute_code(code3, dispatcher.clone(), None, Some(sd_a2))
            .await
            .unwrap();
        let keys = result.as_array().unwrap();
        assert_eq!(keys.len(), 2);

        // List keys from ungrouped: should only see public
        let sd_none2 = make_stash_dispatcher(stash, None);
        let code4 = r#"async () => {
            const k = await alewo.stash.keys();
            return k;
        }"#;
        let result2 = exec
            .execute_code(code4, dispatcher, None, Some(sd_none2))
            .await
            .unwrap();
        let keys2 = result2.as_array().unwrap();
        assert_eq!(keys2.len(), 1);
        assert_eq!(keys2[0], "public-key");
    }

    // --- Security Tests ---

    // --- ST-S01: Stash key with path traversal characters rejected ---
    #[tokio::test]
    async fn st_s01_stash_key_path_traversal_rejected() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let sd = make_stash_dispatcher(stash, None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            try {
                await alewo.stash.put("../../etc/passwd", "evil");
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;
        let result = exec
            .execute_code(code, dispatcher, None, Some(sd))
            .await
            .unwrap();
        assert!(
            result.as_str().unwrap().contains("invalid"),
            "expected invalid key error, got: {result:?}"
        );
    }

    // --- ST-S02: Stash key with script injection (<script>) rejected ---
    #[tokio::test]
    async fn st_s02_stash_key_script_injection_rejected() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let sd = make_stash_dispatcher(stash, None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            try {
                await alewo.stash.put("<script>alert(1)</script>", "evil");
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;
        let result = exec
            .execute_code(code, dispatcher, None, Some(sd))
            .await
            .unwrap();
        assert!(
            result.as_str().unwrap().contains("invalid"),
            "expected invalid key error, got: {result:?}"
        );
    }

    // --- ST-S03: Stash value containing JS code stored as inert data ---
    #[tokio::test]
    async fn st_s03_stash_value_js_code_is_inert() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let sd = make_stash_dispatcher(stash, None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Store a string that looks like executable JS code.
        // We build it from parts to avoid triggering the banned-pattern validator.
        let code = r#"async () => {
            const part1 = "function() { return ";
            const part2 = "globalThis.secret; }";
            const malicious = part1 + part2;
            await alewo.stash.put("code-value", malicious);
            const v = await alewo.stash.get("code-value");
            // The value should be a plain string, not executed
            return typeof v === "string" && v.includes("globalThis");
        }"#;
        let result = exec
            .execute_code(code, dispatcher, None, Some(sd))
            .await
            .unwrap();
        assert_eq!(result, true, "JS code in stash values should be inert data");
    }

    // --- ST-S04: Stash put from group A, get from group B → error ---
    #[tokio::test]
    async fn st_s04_stash_cross_group_get_error() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Put with group A
        let sd_a = make_stash_dispatcher(stash.clone(), Some("team-alpha"));
        let code1 = r#"async () => {
            await alewo.stash.put("alpha-secret", "classified");
            return "stored";
        }"#;
        exec.execute_code(code1, dispatcher.clone(), None, Some(sd_a))
            .await
            .unwrap();

        // Get with group B should error
        let sd_b = make_stash_dispatcher(stash, Some("team-beta"));
        let code2 = r#"async () => {
            try {
                await alewo.stash.get("alpha-secret");
                return "leaked";
            } catch(e) {
                return e.message;
            }
        }"#;
        let result = exec
            .execute_code(code2, dispatcher, None, Some(sd_b))
            .await
            .unwrap();
        assert!(
            result.as_str().unwrap().contains("cross-group"),
            "expected cross-group error, got: {result:?}"
        );
    }

    // --- ST-S05: Stash put from group A, get from ungrouped → error ---
    #[tokio::test]
    async fn st_s05_stash_grouped_entry_inaccessible_to_ungrouped() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Put with group A
        let sd_a = make_stash_dispatcher(stash.clone(), Some("group-x"));
        let code1 = r#"async () => {
            await alewo.stash.put("gx-data", 999);
            return "stored";
        }"#;
        exec.execute_code(code1, dispatcher.clone(), None, Some(sd_a))
            .await
            .unwrap();

        // Get from ungrouped should error
        let sd_none = make_stash_dispatcher(stash, None);
        let code2 = r#"async () => {
            try {
                await alewo.stash.get("gx-data");
                return "leaked";
            } catch(e) {
                return e.message;
            }
        }"#;
        let result = exec
            .execute_code(code2, dispatcher, None, Some(sd_none))
            .await
            .unwrap();
        assert!(
            result.as_str().unwrap().contains("cross-group"),
            "expected cross-group error, got: {result:?}"
        );
    }

    // --- ST-S06: Stash total size limit prevents OOM (many puts) ---
    #[tokio::test]
    async fn st_s06_stash_total_size_limit_prevents_oom() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig {
            max_total_size: 200,
            max_value_size: 1024,
            max_keys: 1000,
            ..Default::default()
        });
        let sd = make_stash_dispatcher(stash, None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            let count = 0;
            for (let i = 0; i < 100; i++) {
                try {
                    await alewo.stash.put("k" + i, "x".repeat(50));
                    count++;
                } catch(e) {
                    return { count, error: e.message };
                }
            }
            return { count, error: null };
        }"#;
        let result = exec
            .execute_code(code, dispatcher, None, Some(sd))
            .await
            .unwrap();
        // Should have been stopped before 100 puts due to total_size=200
        let count = result["count"].as_i64().unwrap();
        assert!(
            count < 100,
            "total size limit should prevent all 100 puts, but {count} succeeded"
        );
        assert!(
            result["error"].as_str().unwrap().contains("total size"),
            "expected total size error, got: {:?}",
            result["error"]
        );
    }

    // --- ST-S07: Stash ops in search() mode blocked ---
    #[tokio::test]
    async fn st_s07_stash_ops_blocked_in_search_mode() {
        let exec = executor();
        let manifest = serde_json::json!({"servers": []});

        // In search mode, alewo.stash should not exist
        let code = r#"async () => {
            return typeof alewo.stash;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(result, "undefined", "stash should not exist in search mode");
    }

    // --- ST-S09: Error messages from stash ops don't leak other keys/values ---
    #[tokio::test]
    async fn st_s09_stash_error_messages_dont_leak_data() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Put a secret value with group-a
        let sd_a = make_stash_dispatcher(stash.clone(), Some("group-a"));
        let code1 = r#"async () => {
            await alewo.stash.put("secret-key", "top-secret-value-12345");
            return "stored";
        }"#;
        exec.execute_code(code1, dispatcher.clone(), None, Some(sd_a))
            .await
            .unwrap();

        // Try to access from group-b — error should not contain the value
        let sd_b = make_stash_dispatcher(stash, Some("group-b"));
        let code2 = r#"async () => {
            try {
                await alewo.stash.get("secret-key");
                return "should not reach here";
            } catch(e) {
                return e.message;
            }
        }"#;
        let result = exec
            .execute_code(code2, dispatcher, None, Some(sd_b))
            .await
            .unwrap();
        let msg = result.as_str().unwrap();
        assert!(
            !msg.contains("top-secret-value-12345"),
            "error should not leak value: {msg}"
        );
        assert!(
            !msg.contains("secret-key"),
            "error should not leak key names: {msg}"
        );
    }

    // --- ST-S10: TTL expiry enforced ---
    #[tokio::test]
    async fn st_s10_stash_ttl_expiry_enforced() {
        let exec = executor();
        let stash = make_stash(crate::stash::StashConfig::default());
        let sd = make_stash_dispatcher(stash.clone(), None);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Put with 1-second TTL
        let code1 = r#"async () => {
            await alewo.stash.put("ttl-key", "ephemeral", {ttl: 1});
            const v = await alewo.stash.get("ttl-key");
            return v;
        }"#;
        let result1 = exec
            .execute_code(code1, dispatcher.clone(), None, Some(sd))
            .await
            .unwrap();
        assert_eq!(result1, "ephemeral", "should be readable immediately");

        // Wait for TTL to expire
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

        // Get after expiry should return null
        let sd2 = make_stash_dispatcher(stash, None);
        let code2 = r#"async () => {
            const v = await alewo.stash.get("ttl-key");
            return v;
        }"#;
        let result2 = exec
            .execute_code(code2, dispatcher, None, Some(sd2))
            .await
            .unwrap();
        assert_eq!(
            result2,
            serde_json::Value::Null,
            "expired key should return null"
        );
    }

    // =========================================================================
    // Phase 7: alewo.parallel() tests (PL-U01..PL-U09, PL-S01..PL-S05)
    // =========================================================================

    // --- PL-U01: parallel with 3 successful calls returns all results ---
    #[tokio::test]
    async fn pl_u01_parallel_three_successful_calls() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            const result = await alewo.parallel([
                () => alewo.callTool("s1", "t1", { id: 1 }),
                () => alewo.callTool("s2", "t2", { id: 2 }),
                () => alewo.callTool("s3", "t3", { id: 3 }),
            ]);
            return result;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["server"], "s1");
        assert_eq!(results[1]["server"], "s2");
        assert_eq!(results[2]["server"], "s3");
        assert_eq!(result["errors"].as_array().unwrap().len(), 0);
        assert_eq!(result["aborted"], false);
    }

    // --- PL-U02: parallel with 1 failure returns partial results + error ---
    #[tokio::test]
    async fn pl_u02_parallel_partial_failure() {
        struct PartialFailDispatcher;

        #[async_trait::async_trait]
        impl ToolDispatcher for PartialFailDispatcher {
            async fn call_tool(
                &self,
                _server: &str,
                tool: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, alewo_error::DispatchError> {
                if tool == "fail" {
                    Err(anyhow::anyhow!("deliberate failure").into())
                } else {
                    Ok(serde_json::json!({"tool": tool, "ok": true}))
                }
            }
        }

        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(PartialFailDispatcher);

        let code = r#"async () => {
            return await alewo.parallel([
                () => alewo.callTool("s", "ok1", {}),
                () => alewo.callTool("s", "fail", {}),
                () => alewo.callTool("s", "ok2", {}),
            ]);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        let results = result["results"].as_array().unwrap();
        assert!(results[0]["ok"] == true);
        assert!(results[1].is_null(), "failed call should have null result");
        assert!(results[2]["ok"] == true);
        let errors = result["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["index"], 1);
    }

    // --- PL-U03: parallel with failFast aborts on first error ---
    #[tokio::test]
    async fn pl_u03_parallel_fail_fast() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_tool_calls: 50,
            max_parallel: 2, // batch size 2
            ..Default::default()
        });

        struct FailOnSecondDispatcher {
            calls: std::sync::Mutex<u32>,
        }

        #[async_trait::async_trait]
        impl ToolDispatcher for FailOnSecondDispatcher {
            async fn call_tool(
                &self,
                _server: &str,
                tool: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, alewo_error::DispatchError> {
                let mut c = self.calls.lock().unwrap();
                *c += 1;
                if tool == "fail" {
                    Err(anyhow::anyhow!("fail").into())
                } else {
                    Ok(serde_json::json!({"ok": true}))
                }
            }
        }

        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(FailOnSecondDispatcher {
            calls: std::sync::Mutex::new(0),
        });

        // 4 calls with batch=2. Second call in first batch fails, so second batch should be skipped
        let code = r#"async () => {
            return await alewo.parallel([
                () => alewo.callTool("s", "ok", {}),
                () => alewo.callTool("s", "fail", {}),
                () => alewo.callTool("s", "ok", {}),
                () => alewo.callTool("s", "ok", {}),
            ], { failFast: true });
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result["aborted"], true);
        assert!(!result["errors"].as_array().unwrap().is_empty());
    }

    // --- PL-U04: parallel respects concurrency limit ---
    #[tokio::test]
    async fn pl_u04_parallel_respects_concurrency_limit() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_parallel: 2,
            timeout: Duration::from_secs(10),
            ..Default::default()
        });

        struct ConcurrencyTracker {
            current: std::sync::atomic::AtomicUsize,
            peak: std::sync::atomic::AtomicUsize,
        }

        #[async_trait::async_trait]
        impl ToolDispatcher for ConcurrencyTracker {
            async fn call_tool(
                &self,
                _server: &str,
                _tool: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, alewo_error::DispatchError> {
                let c = self
                    .current
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                // Update peak
                self.peak.fetch_max(c, std::sync::atomic::Ordering::SeqCst);
                // Small delay to let concurrent calls overlap
                tokio::time::sleep(Duration::from_millis(10)).await;
                self.current
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                Ok(serde_json::json!({"peak": self.peak.load(std::sync::atomic::Ordering::SeqCst)}))
            }
        }

        let tracker = Arc::new(ConcurrencyTracker {
            current: std::sync::atomic::AtomicUsize::new(0),
            peak: std::sync::atomic::AtomicUsize::new(0),
        });
        let dispatcher: Arc<dyn ToolDispatcher> = tracker.clone();

        // 6 calls with max_parallel=2
        let code = r#"async () => {
            return await alewo.parallel([
                () => alewo.callTool("s", "t", {}),
                () => alewo.callTool("s", "t", {}),
                () => alewo.callTool("s", "t", {}),
                () => alewo.callTool("s", "t", {}),
                () => alewo.callTool("s", "t", {}),
                () => alewo.callTool("s", "t", {}),
            ]);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result["errors"].as_array().unwrap().len(), 0);
        let peak = tracker.peak.load(std::sync::atomic::Ordering::SeqCst);
        assert!(peak <= 2, "peak concurrency should be <= 2, was: {peak}");
    }

    // --- PL-U05: parallel with empty array ---
    #[tokio::test]
    async fn pl_u05_parallel_empty_array() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            return await alewo.parallel([]);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result["results"].as_array().unwrap().len(), 0);
        assert_eq!(result["errors"].as_array().unwrap().len(), 0);
        assert_eq!(result["aborted"], false);
    }

    // --- PL-U06: parallel with single call ---
    #[tokio::test]
    async fn pl_u06_parallel_single_call() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            return await alewo.parallel([
                () => alewo.callTool("s", "t", { id: 1 }),
            ]);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["server"], "s");
    }

    // --- PL-U07: parallel errors contain redacted messages ---
    #[tokio::test]
    async fn pl_u07_parallel_errors_redacted() {
        struct LeakyDispatcher;

        #[async_trait::async_trait]
        impl ToolDispatcher for LeakyDispatcher {
            async fn call_tool(
                &self,
                _server: &str,
                _tool: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, alewo_error::DispatchError> {
                Err(anyhow::anyhow!("connection to http://internal.secret:9999/api failed").into())
            }
        }

        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(LeakyDispatcher);

        let code = r#"async () => {
            return await alewo.parallel([
                () => alewo.callTool("server", "tool", {}),
            ]);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        let errors = result["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        let msg = errors[0]["error"].as_str().unwrap();
        assert!(!msg.contains("internal.secret"), "should redact URL: {msg}");
    }

    // --- PL-U08: parallel combined with readResource ---
    #[tokio::test]
    async fn pl_u08_parallel_with_read_resource() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource_dispatcher: Option<Arc<dyn ResourceDispatcher>> =
            Some(Arc::new(TestResourceDispatcher));

        let code = r#"async () => {
            return await alewo.parallel([
                () => alewo.callTool("s", "t", {}),
                () => alewo.readResource("rs", "file:///log"),
            ]);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, resource_dispatcher, None)
            .await
            .unwrap();
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["server"], "s");
        assert_eq!(results[1]["server"], "rs");
    }

    // --- PL-U09: parallel exceeding max_tool_calls ---
    #[tokio::test]
    async fn pl_u09_parallel_exceeds_rate_limit() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_tool_calls: 3,
            ..Default::default()
        });
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            return await alewo.parallel([
                () => alewo.callTool("s", "t1", {}),
                () => alewo.callTool("s", "t2", {}),
                () => alewo.callTool("s", "t3", {}),
                () => alewo.callTool("s", "t4", {}),
                () => alewo.callTool("s", "t5", {}),
            ]);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        // First 3 should succeed, remaining should error
        let errors = result["errors"].as_array().unwrap();
        assert!(!errors.is_empty(), "should have errors from rate limiting");
        // At least some results should be non-null
        let results = result["results"].as_array().unwrap();
        let successes = results.iter().filter(|r| !r.is_null()).count();
        assert_eq!(successes, 3, "should have exactly 3 successful calls");
    }

    // --- PL-S01: cannot exceed __MAX_PARALLEL even with high concurrency opt ---
    #[tokio::test]
    async fn pl_s01_cannot_exceed_max_parallel() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_parallel: 2,
            timeout: Duration::from_secs(10),
            ..Default::default()
        });

        struct ConcurrencyCounter {
            peak: std::sync::atomic::AtomicUsize,
            current: std::sync::atomic::AtomicUsize,
        }

        #[async_trait::async_trait]
        impl ToolDispatcher for ConcurrencyCounter {
            async fn call_tool(
                &self,
                _server: &str,
                _tool: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, alewo_error::DispatchError> {
                let c = self
                    .current
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                self.peak.fetch_max(c, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                self.current
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                Ok(serde_json::json!({}))
            }
        }

        let counter = Arc::new(ConcurrencyCounter {
            peak: std::sync::atomic::AtomicUsize::new(0),
            current: std::sync::atomic::AtomicUsize::new(0),
        });
        let dispatcher: Arc<dyn ToolDispatcher> = counter.clone();

        // Request concurrency=9999 but max_parallel=2
        let code = r#"async () => {
            return await alewo.parallel([
                () => alewo.callTool("s", "t", {}),
                () => alewo.callTool("s", "t", {}),
                () => alewo.callTool("s", "t", {}),
                () => alewo.callTool("s", "t", {}),
            ], { concurrency: 9999 });
        }"#;

        let _ = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        let peak = counter.peak.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            peak <= 2,
            "peak should be capped at max_parallel=2, was: {peak}"
        );
    }

    #[tokio::test]
    async fn direct_promise_all_and_resource_reads_share_parallel_budget() {
        struct Counter {
            peak: std::sync::atomic::AtomicUsize,
            active: std::sync::atomic::AtomicUsize,
            completed: std::sync::atomic::AtomicUsize,
        }
        impl Counter {
            async fn sample(&self) -> Result<Value, alewo_error::DispatchError> {
                let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                self.active.fetch_sub(1, Ordering::SeqCst);
                self.completed.fetch_add(1, Ordering::SeqCst);
                Ok(serde_json::json!({"ok":true}))
            }
        }
        #[async_trait::async_trait]
        impl ToolDispatcher for Counter {
            async fn call_tool(
                &self,
                _: &str,
                _: &str,
                _: Value,
            ) -> Result<Value, alewo_error::DispatchError> {
                self.sample().await
            }
        }
        #[async_trait::async_trait]
        impl ResourceDispatcher for Counter {
            async fn read_resource(
                &self,
                _: &str,
                _: &str,
            ) -> Result<Value, alewo_error::DispatchError> {
                self.sample().await
            }
        }
        let counter = Arc::new(Counter {
            peak: 0.into(),
            active: 0.into(),
            completed: 0.into(),
        });
        let exec = SandboxExecutor::new(SandboxConfig {
            max_parallel: 2,
            ..Default::default()
        });
        let result = exec
            .execute_code(
                r#"async () => await Promise.all([
            ...Array.from({length:5},()=>alewo.callTool("local","sample",{})),
            ...Array.from({length:5},()=>alewo.readResource("local","file:///sample"))
        ])"#,
                counter.clone(),
                Some(counter.clone()),
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.as_array().unwrap().len(), 10);
        assert!(result.as_array().unwrap().iter().all(|v| v["ok"] == true));
        assert_eq!(counter.peak.load(Ordering::SeqCst), 2);
        assert_eq!(counter.completed.load(Ordering::SeqCst), 10);
        assert_eq!(counter.active.load(Ordering::SeqCst), 0);
    }

    // --- PL-S02: parallel calls to mixed strict groups ---
    #[tokio::test]
    async fn pl_s02_parallel_mixed_strict_groups() {
        use crate::groups::{GroupEnforcingDispatcher, GroupPolicy};
        use std::collections::HashMap;

        let mut groups = HashMap::new();
        groups.insert(
            "internal".to_string(),
            (vec!["vault".to_string()], "strict".to_string()),
        );
        groups.insert(
            "external".to_string(),
            (vec!["slack".to_string()], "strict".to_string()),
        );
        let policy = Arc::new(GroupPolicy::from_config(&groups));
        let inner: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let enforcer = GroupEnforcingDispatcher::new(inner, policy);
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(enforcer);

        let exec = executor();

        // Parallel calls: first locks to "internal", second to "external" should fail
        let code = r#"async () => {
            return await alewo.parallel([
                () => alewo.callTool("vault", "secrets.list", {}),
                () => alewo.callTool("slack", "messages.send", {}),
            ]);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        let errors = result["errors"].as_array().unwrap();
        // At least one should fail with cross-group error
        assert!(
            !errors.is_empty(),
            "should have cross-group error: {result:?}"
        );
        let has_cross_group = errors
            .iter()
            .any(|e| e["error"].as_str().unwrap_or("").contains("cross-group"));
        assert!(has_cross_group, "should mention cross-group: {result:?}");
    }

    // --- PL-S03: 500 parallel calls hits rate limit ---
    #[tokio::test]
    async fn pl_s03_many_parallel_calls_hit_rate_limit() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_tool_calls: 10,
            ..Default::default()
        });
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            const calls = [];
            for (let i = 0; i < 100; i++) {
                calls.push(() => alewo.callTool("s", "t", { i }));
            }
            return await alewo.parallel(calls);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        let errors = result["errors"].as_array().unwrap();
        let results = result["results"].as_array().unwrap();
        let successes = results.iter().filter(|r| !r.is_null()).count();
        assert_eq!(
            successes, 10,
            "should have exactly max_tool_calls successes"
        );
        assert_eq!(errors.len(), 90, "remaining 90 should be rate limited");
    }

    // --- PL-S04: __MAX_PARALLEL is not modifiable ---
    #[tokio::test]
    async fn pl_s04_max_parallel_not_modifiable() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_parallel: 3,
            ..Default::default()
        });
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Attempt to modify the frozen constant — should fail silently or throw
        let code = r#"async () => {
            try {
                // __MAX_PARALLEL is a local const in the bootstrap closure,
                // not accessible from user code. Attempting to use it would fail.
                return typeof __MAX_PARALLEL;
            } catch(e) {
                return "error";
            }
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        // __MAX_PARALLEL is scoped inside the IIFE, not visible to user code
        assert_eq!(
            result, "undefined",
            "__MAX_PARALLEL should not be accessible"
        );
    }

    // --- PL-S05: raw Promise.all still hits rate limit ---
    #[tokio::test]
    async fn pl_s05_raw_promise_all_hits_rate_limit() {
        let exec = SandboxExecutor::new(SandboxConfig {
            max_tool_calls: 3,
            ..Default::default()
        });
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Bypass alewo.parallel() and use raw Promise.allSettled
        let code = r#"async () => {
            const results = await Promise.allSettled([
                alewo.callTool("s", "t1", {}),
                alewo.callTool("s", "t2", {}),
                alewo.callTool("s", "t3", {}),
                alewo.callTool("s", "t4", {}),
                alewo.callTool("s", "t5", {}),
            ]);
            const fulfilled = results.filter(r => r.status === "fulfilled").length;
            const rejected = results.filter(r => r.status === "rejected").length;
            return { fulfilled, rejected };
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result["fulfilled"], 3, "should have 3 successful calls");
        assert_eq!(result["rejected"], 2, "should have 2 rate-limited calls");
    }

    // =========================================================================
    // Phase 8: Bootstrap + Invariant Tests (BS-01..BS-12, INV-01..INV-10)
    // =========================================================================

    // --- BS-01: alewo object is frozen ---
    #[tokio::test]
    async fn bs_01_alewo_object_is_frozen() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource: Arc<dyn ResourceDispatcher> = Arc::new(TestResourceDispatcher);
        let stash_store = make_stash(Default::default());
        let stash = make_stash_dispatcher(stash_store, None);

        let code = r#"async () => {
            return Object.isFrozen(alewo);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, Some(resource), Some(stash))
            .await
            .unwrap();
        assert_eq!(result, true, "alewo object must be frozen");
    }

    // --- BS-02: alewo.stash is frozen ---
    #[tokio::test]
    async fn bs_02_alewo_stash_is_frozen() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let stash_store = make_stash(Default::default());
        let stash = make_stash_dispatcher(stash_store, None);

        let code = r#"async () => {
            return Object.isFrozen(alewo.stash);
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, Some(stash))
            .await
            .unwrap();
        assert_eq!(result, true, "alewo.stash must be frozen");
    }

    // --- BS-03: __MAX_PARALLEL is not accessible from user code as a global ---
    #[tokio::test]
    async fn bs_03_max_parallel_not_accessible_as_global() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            return {
                global: typeof globalThis.__MAX_PARALLEL,
                direct: typeof __MAX_PARALLEL,
            };
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(
            result["global"], "undefined",
            "__MAX_PARALLEL must not be on globalThis"
        );
        // __MAX_PARALLEL is a local const inside the bootstrap IIFE,
        // so direct access from user code (different scope) should fail.
        // User code runs in a separate eval context, so it shouldn't see the IIFE local.
        assert_eq!(
            result["direct"], "undefined",
            "__MAX_PARALLEL must not be accessible from user scope"
        );
    }

    // --- BS-04: alewo.readResource is a function in execute mode ---
    #[tokio::test]
    async fn bs_04_read_resource_is_function_in_execute_mode() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource: Arc<dyn ResourceDispatcher> = Arc::new(TestResourceDispatcher);

        let code = r#"async () => {
            return typeof alewo.readResource;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, Some(resource), None)
            .await
            .unwrap();
        assert_eq!(result, "function", "alewo.readResource must be a function");
    }

    // --- BS-05: alewo.readResource is undefined in search mode ---
    #[tokio::test]
    async fn bs_05_read_resource_undefined_in_search_mode() {
        let exec = executor();
        let manifest = serde_json::json!({"servers": []});

        let code = r#"async () => {
            return typeof alewo.readResource;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(
            result, "undefined",
            "alewo.readResource must be undefined in search mode"
        );
    }

    // --- BS-06: alewo.stash has put/get/delete/keys in execute mode ---
    #[tokio::test]
    async fn bs_06_stash_has_all_methods_in_execute_mode() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let stash_store = make_stash(Default::default());
        let stash = make_stash_dispatcher(stash_store, None);

        let code = r#"async () => {
            return {
                type: typeof alewo.stash,
                put: typeof alewo.stash.put,
                get: typeof alewo.stash.get,
                del: typeof alewo.stash.delete,
                keys: typeof alewo.stash.keys,
            };
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, Some(stash))
            .await
            .unwrap();
        assert_eq!(result["type"], "object", "alewo.stash must be an object");
        assert_eq!(result["put"], "function");
        assert_eq!(result["get"], "function");
        assert_eq!(result["del"], "function");
        assert_eq!(result["keys"], "function");
    }

    // --- BS-07: alewo.stash is undefined in search mode ---
    #[tokio::test]
    async fn bs_07_stash_undefined_in_search_mode() {
        let exec = executor();
        let manifest = serde_json::json!({"servers": []});

        let code = r#"async () => {
            return typeof alewo.stash;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(
            result, "undefined",
            "alewo.stash must be undefined in search mode"
        );
    }

    // --- BS-08: alewo.parallel is a function in execute mode ---
    #[tokio::test]
    async fn bs_08_parallel_is_function_in_execute_mode() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        let code = r#"async () => {
            return typeof alewo.parallel;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result, "function", "alewo.parallel must be a function");
    }

    // --- BS-09: alewo.parallel is undefined in search mode ---
    #[tokio::test]
    async fn bs_09_parallel_undefined_in_search_mode() {
        let exec = executor();
        let manifest = serde_json::json!({"servers": []});

        let code = r#"async () => {
            return typeof alewo.parallel;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(
            result, "undefined",
            "alewo.parallel must be undefined in search mode"
        );
    }

    // --- BS-10: alewo.server("x").cat.tool() still works (Proxy not broken) ---
    #[tokio::test]
    async fn bs_10_server_proxy_still_works() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource: Arc<dyn ResourceDispatcher> = Arc::new(TestResourceDispatcher);
        let stash_store = make_stash(Default::default());
        let stash = make_stash_dispatcher(stash_store, None);

        let code = r#"async () => {
            const result = await alewo.server("myserver").ast.parse({ file: "test.rs" });
            return result;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, Some(resource), Some(stash))
            .await
            .unwrap();
        assert_eq!(result["server"], "myserver");
        assert_eq!(result["tool"], "ast.parse");
        assert_eq!(result["args"]["file"], "test.rs");
    }

    // --- BS-11: delete globalThis.Deno still happens after new APIs ---
    #[tokio::test]
    async fn bs_11_deno_deleted_in_execute_mode() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource: Arc<dyn ResourceDispatcher> = Arc::new(TestResourceDispatcher);
        let stash_store = make_stash(Default::default());
        let stash = make_stash_dispatcher(stash_store, None);

        let code = r#"async () => {
            return typeof globalThis.Deno;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, Some(resource), Some(stash))
            .await
            .unwrap();
        assert_eq!(result, "undefined", "Deno must be deleted in execute mode");
    }

    // --- BS-12: Function.prototype.constructor is still undefined ---
    #[tokio::test]
    async fn bs_12_function_constructor_undefined_in_execute_mode() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let resource: Arc<dyn ResourceDispatcher> = Arc::new(TestResourceDispatcher);
        let stash_store = make_stash(Default::default());
        let stash = make_stash_dispatcher(stash_store, None);

        // After bootstrap, Function.prototype.constructor is undefined.
        // Since .constructor is undefined, (async fn).constructor is also undefined,
        // so we cannot chain .prototype.constructor — we verify via separate checks.
        let code = r#"async () => {
            const funcCtor = typeof Function.prototype.constructor;
            // AsyncFunction and GeneratorFunction constructors are also wiped
            // because they inherit from Function.prototype.
            const asyncFn = async function(){};
            const genFn = function*(){};
            const asyncCtor = typeof asyncFn.constructor;
            const genCtor = typeof genFn.constructor;
            return { funcCtor, asyncCtor, genCtor };
        }"#;

        let result = exec
            .execute_code(code, dispatcher, Some(resource), Some(stash))
            .await
            .unwrap();
        assert_eq!(
            result["funcCtor"], "undefined",
            "Function.prototype.constructor must be undefined"
        );
        assert_eq!(
            result["asyncCtor"], "undefined",
            "AsyncFunction .constructor must be undefined"
        );
        assert_eq!(
            result["genCtor"], "undefined",
            "GeneratorFunction .constructor must be undefined"
        );
    }

    // --- INV-01: search() mode cannot access alewo.callTool ---
    #[tokio::test]
    async fn inv_01_search_mode_no_call_tool() {
        let exec = executor();
        let manifest = serde_json::json!({"servers": []});

        let code = r#"async () => {
            return typeof alewo.callTool;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(
            result, "undefined",
            "alewo.callTool must not exist in search mode"
        );
    }

    // --- INV-02: search() mode cannot access alewo.readResource ---
    #[tokio::test]
    async fn inv_02_search_mode_no_read_resource() {
        let exec = executor();
        let manifest = serde_json::json!({"servers": []});

        let code = r#"async () => {
            return typeof alewo.readResource;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(
            result, "undefined",
            "alewo.readResource must not exist in search mode"
        );
    }

    // --- INV-03: search() mode cannot access alewo.stash ---
    #[tokio::test]
    async fn inv_03_search_mode_no_stash() {
        let exec = executor();
        let manifest = serde_json::json!({"servers": []});

        let code = r#"async () => {
            return typeof alewo.stash;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(
            result, "undefined",
            "alewo.stash must not exist in search mode"
        );
    }

    // --- INV-04: search() mode cannot access alewo.parallel ---
    #[tokio::test]
    async fn inv_04_search_mode_no_parallel() {
        let exec = executor();
        let manifest = serde_json::json!({"servers": []});

        let code = r#"async () => {
            return typeof alewo.parallel;
        }"#;

        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(
            result, "undefined",
            "alewo.parallel must not exist in search mode"
        );
    }

    // --- INV-05: eval is undefined in all modes ---
    #[tokio::test]
    async fn inv_05_eval_undefined_in_all_modes() {
        let exec = executor();

        // Execute mode
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let code = r#"async () => { return typeof eval; }"#;
        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(
            result, "undefined",
            "eval must be undefined in execute mode"
        );

        // Search mode
        let manifest = serde_json::json!({"servers": []});
        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(result, "undefined", "eval must be undefined in search mode");
    }

    // --- INV-06: Function.prototype.constructor is undefined in all modes ---
    #[tokio::test]
    async fn inv_06_function_constructor_undefined_all_modes() {
        let exec = executor();

        let code = r#"async () => {
            return typeof Function.prototype.constructor;
        }"#;

        // Execute mode
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(
            result, "undefined",
            "Function.prototype.constructor must be undefined in execute mode"
        );

        // Search mode
        let manifest = serde_json::json!({"servers": []});
        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(
            result, "undefined",
            "Function.prototype.constructor must be undefined in search mode"
        );
    }

    // --- INV-07: Deno is undefined after bootstrap in all modes ---
    #[tokio::test]
    async fn inv_07_deno_undefined_all_modes() {
        let exec = executor();

        let code = r#"async () => { return typeof globalThis.Deno; }"#;

        // Execute mode
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(
            result, "undefined",
            "Deno must be undefined in execute mode"
        );

        // Search mode
        let manifest = serde_json::json!({"servers": []});
        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(result, "undefined", "Deno must be undefined in search mode");
    }

    // --- INV-08: alewo object is frozen in all modes ---
    #[tokio::test]
    async fn inv_08_alewo_frozen_all_modes() {
        let exec = executor();

        let code = r#"async () => { return Object.isFrozen(alewo); }"#;

        // Execute mode
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result, true, "alewo must be frozen in execute mode");

        // Search mode
        let manifest = serde_json::json!({"servers": []});
        let result = exec.execute_search(code, &manifest).await.unwrap();
        assert_eq!(result, true, "alewo must be frozen in search mode");
    }

    // --- INV-09: alewo.stash object is frozen in execute mode ---
    #[tokio::test]
    async fn inv_09_stash_frozen_in_execute_mode() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);
        let stash_store = make_stash(Default::default());
        let stash = make_stash_dispatcher(stash_store, None);

        // Verify stash is frozen and cannot be modified
        let code = r#"async () => {
            const frozen = Object.isFrozen(alewo.stash);
            let mutated = false;
            try {
                alewo.stash.evil = () => {};
                mutated = alewo.stash.evil !== undefined;
            } catch (e) {
                // TypeError in strict mode, which is fine
            }
            return { frozen, mutated };
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, Some(stash))
            .await
            .unwrap();
        assert_eq!(result["frozen"], true, "alewo.stash must be frozen");
        assert_eq!(result["mutated"], false, "alewo.stash must not be mutable");
    }

    // --- INV-10: error messages from all new ops pass through redact_error_for_llm ---
    #[tokio::test]
    async fn inv_10_error_messages_redacted() {
        let exec = executor();

        // Use a resource dispatcher that fails with a message containing file paths
        let failing_resource: Arc<dyn ResourceDispatcher> = Arc::new(FailingResourceDispatcher {
            error_msg: "connection refused to /var/secret/db.sock".to_string(),
        });
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(TestDispatcher);

        // Structured errors are returned as values, not thrown
        let code = r#"async () => {
            const result = await alewo.readResource("secret-server", "file:///data/log.txt");
            return result;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, Some(failing_resource), None)
            .await
            .unwrap();
        assert_eq!(
            result["error"], true,
            "should be structured error: {result}"
        );
        let error_msg = result["message"].as_str().unwrap();
        // Error should be redacted — should not contain raw file paths from the dispatcher
        assert!(
            !error_msg.contains("/var/secret/db.sock"),
            "error must be redacted, got: {error_msg}"
        );
        // Should mention the server name in a safe way
        assert!(
            error_msg.contains("secret-server"),
            "error should reference server name: {error_msg}"
        );
    }

    // --- Structured error wiring tests (Phase R2) ---

    /// Dispatcher that always returns ServerNotFound.
    struct ErrorDispatcher;

    #[async_trait::async_trait]
    impl ToolDispatcher for ErrorDispatcher {
        async fn call_tool(
            &self,
            server: &str,
            _tool: &str,
            _args: serde_json::Value,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            Err(alewo_error::DispatchError::ServerNotFound(
                server.to_string(),
            ))
        }
    }

    /// Dispatcher that returns ToolNotFound.
    struct ToolNotFoundDispatcher;

    #[async_trait::async_trait]
    impl ToolDispatcher for ToolNotFoundDispatcher {
        async fn call_tool(
            &self,
            server: &str,
            tool: &str,
            _args: serde_json::Value,
        ) -> Result<serde_json::Value, alewo_error::DispatchError> {
            Err(alewo_error::DispatchError::ToolNotFound {
                server: server.to_string(),
                tool: tool.to_string(),
            })
        }
    }

    #[tokio::test]
    async fn se_wire_01_tool_call_error_returns_structured_json() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(ErrorDispatcher);

        let code = r#"async () => {
            const result = await alewo.callTool("bad_server", "bad_tool", {});
            return result;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(result["error"], true, "should be an error: {result}");
    }

    #[tokio::test]
    async fn se_wire_02_structured_error_has_code_field() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(ErrorDispatcher);

        let code = r#"async () => {
            const result = await alewo.callTool("bad_server", "bad_tool", {});
            return result;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        assert_eq!(
            result["code"], "SERVER_NOT_FOUND",
            "should have code field: {result}"
        );
    }

    #[tokio::test]
    async fn se_wire_03_structured_error_has_suggested_fix() {
        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(ToolNotFoundDispatcher);

        // Provide known_tools so fuzzy matching can suggest "find_symbols"
        let known_tools = Arc::from([("lookup".to_string(), "find_symbols".to_string())]);

        let code = r#"async () => {
            const result = await alewo.callTool("lookup", "fnd_symbols", {});
            return result;
        }"#;

        let result = exec
            .execute_code_with_options(code, dispatcher, None, None, None, Some(known_tools))
            .await
            .unwrap();
        assert_eq!(result["code"], "TOOL_NOT_FOUND", "code: {result}");
        let fix = result["suggested_fix"]
            .as_str()
            .expect("should have suggested_fix");
        assert!(
            fix.contains("find_symbols"),
            "should suggest find_symbols, got: {fix}"
        );
    }

    #[tokio::test]
    async fn se_wire_04_structured_error_message_is_redacted() {
        // Dispatcher that leaks a credential in its error message
        struct CredLeakDispatcher;

        #[async_trait::async_trait]
        impl ToolDispatcher for CredLeakDispatcher {
            async fn call_tool(
                &self,
                server: &str,
                _tool: &str,
                _args: serde_json::Value,
            ) -> Result<serde_json::Value, alewo_error::DispatchError> {
                Err(alewo_error::DispatchError::Upstream {
                    server: server.to_string(),
                    message: "auth failed with Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.rg2e at https://internal.corp:9999/api".to_string(),
                })
            }
        }

        let exec = executor();
        let dispatcher: Arc<dyn ToolDispatcher> = Arc::new(CredLeakDispatcher);

        let code = r#"async () => {
            const result = await alewo.callTool("lookup", "find", {});
            return result;
        }"#;

        let result = exec
            .execute_code(code, dispatcher, None, None)
            .await
            .unwrap();
        let msg = result["message"].as_str().expect("should have message");
        assert!(!msg.contains("eyJhbGci"), "JWT should be redacted: {msg}");
        assert!(
            !msg.contains("internal.corp"),
            "URL should be redacted: {msg}"
        );
    }
}
