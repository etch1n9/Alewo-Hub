//! `alewo-hub serve` — start the MCP gateway server.
//!
//! This is the default command when no subcommand is specified.

use std::path::PathBuf;
use std::sync::Arc;

use alewo_manifest::Manifest;
use alewo_sandbox::audit::TracingAuditLogger;
use alewo_sandbox::groups::GroupPolicy;
use alewo_sandbox::ExecutionMode;
use alewo_server::AlewoServer;
use anyhow::Result;
use rmcp::ServiceExt;

use crate::common;

/// Return memory freed by a catalog load or an expired result to the system.
/// The allocator otherwise keeps these pages for the lifetime of the gateway.
fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: malloc_trim is thread-safe and only releases unused heap pages.
        unsafe { malloc_trim(0) };
    }
}

type Notes = Arc<std::collections::BTreeMap<String, alewo_manifest::PluginNotes>>;

/// Reload the complete backend generation, not just its advertised schemas.
async fn reload(
    server: &AlewoServer,
    path: &Option<PathBuf>,
    active: &mut alewo_config::AlewoConfig,
    notes: &mut Notes,
    force: bool,
    cache: &mut common::BackendCache,
) -> Result<()> {
    let next = common::load_config(path.as_ref())?;
    let next_notes: Notes = Arc::new(common::load_notes(path.as_ref(), &next));
    if !force && next == *active && next_notes == *notes {
        return Ok(());
    }
    if next.sandbox != active.sandbox
        || next.groups != active.groups
        || next.manifest != active.manifest
    {
        anyhow::bail!("sandbox, group policy and refresh settings require a restart");
    }
    // Group definitions are fixed at startup, including their access policy.
    if !active.groups.is_empty() && next.servers != active.servers {
        anyhow::bail!("server changes with group policies require a restart");
    }
    cache.retain_config(&next);
    if force && next == *active {
        cache.clear();
    }
    let mut retained = cache.snapshot();
    retained.manifest.notes = next_notes.clone();
    server.replace_with_catalogs(
        retained.manifest,
        retained.dispatcher,
        retained.resource_dispatcher,
        retained.paged_catalogs,
    );
    cache.connect_missing(&next).await?;
    let mut result = cache.snapshot();
    result.manifest.notes = next_notes.clone();
    server.replace_with_catalogs(
        result.manifest,
        result.dispatcher,
        result.resource_dispatcher,
        result.paged_catalogs,
    );
    *active = next;
    *notes = next_notes;
    release_free_memory();
    tracing::info!("backend generation replaced");
    Ok(())
}

/// Execute the serve command (start the MCP gateway).
pub async fn execute(config_path: Option<PathBuf>) -> Result<()> {
    run(config_path, None).await
}

/// Start the same gateway with an authenticated loopback HTTP endpoint.
pub async fn execute_http(config_path: Option<PathBuf>, args: super::http::HttpArgs) -> Result<()> {
    run(
        config_path,
        Some(super::http::HttpEndpoint::bind(args).await?),
    )
    .await
}

async fn run(config_path: Option<PathBuf>, http: Option<super::http::HttpEndpoint>) -> Result<()> {
    let mut config = common::load_config(config_path.as_ref())?;
    let sandbox_config = common::build_sandbox_config(&config.sandbox);

    // Connect to downstream servers and build manifest
    let mut cache = common::BackendCache::new();
    cache.connect_missing(&config).await?;
    let mut result = cache.snapshot();
    let mut notes: Notes = Arc::new(common::load_notes(config_path.as_ref(), &config));
    result.manifest.notes = notes.clone();

    tracing::info!(
        servers = result.manifest.total_servers(),
        tools = result.manifest.total_tools(),
        has_resources = result.resource_dispatcher.is_some(),
        "Alewo-Hub Code Mode Gateway starting"
    );

    // Build group policy if groups are configured
    let group_policy = if !config.groups.is_empty() {
        let groups = common::build_group_map(&config);
        Some(GroupPolicy::from_config(&groups))
    } else {
        None
    };

    // Build stash config from overrides (defaults if not configured)
    let stash_overrides = config.sandbox.stash.clone().unwrap_or_default();
    let stash_config = common::build_stash_config(&stash_overrides);

    // Build optional worker pool
    let pool = if let Some(ref pool_config) = config.sandbox.pool {
        if pool_config.enabled == Some(true)
            && sandbox_config.execution_mode == ExecutionMode::ChildProcess
        {
            let pc = common::build_pool_config(pool_config, sandbox_config.max_concurrent);
            tracing::info!(
                min = pc.min_workers,
                max = pc.max_workers,
                max_uses = pc.max_uses,
                "worker pool enabled"
            );
            Some(Arc::new(alewo_sandbox::pool::WorkerPool::new(pc)))
        } else {
            None
        }
    } else {
        None
    };

    let audit_logger = Arc::new(TracingAuditLogger);
    let executor = if let Some(ref pool) = pool {
        alewo_sandbox::executor::SandboxExecutor::with_audit_logger(sandbox_config, audit_logger)
            .with_pool(pool.clone())
    } else {
        alewo_sandbox::executor::SandboxExecutor::with_audit_logger(sandbox_config, audit_logger)
    };

    drop(result.client_refs);
    let server = AlewoServer::new_with_executor(
        executor,
        Manifest::new(),
        Arc::new(alewo_client::RouterDispatcher::new()),
        None,
    )
    .with_stash(stash_config.clone());
    server.replace_with_catalogs(
        result.manifest,
        result.dispatcher,
        result.resource_dispatcher,
        result.paged_catalogs,
    );
    let server = if let Some(policy) = group_policy {
        server.with_group_policy(policy)
    } else {
        server
    };

    release_free_memory();

    // Keep a clone of the handler; all clones share an atomic backend generation.
    let server_for_client = server.clone();
    let stop = tokio_util::sync::CancellationToken::new();
    let transport_stop = stop.clone();
    let waiting = async move {
        if let Some(endpoint) = http {
            endpoint
                .serve(server_for_client, stash_config, transport_stop)
                .await?;
        } else {
            server_for_client
                .serve(rmcp::transport::io::stdio())
                .await?
                .waiting()
                .await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    let mut poll = tokio::time::interval(std::time::Duration::from_secs(2));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let refresh_secs = config.manifest.refresh_interval_secs.unwrap_or(0);
    let mut last_refresh = std::time::Instant::now();
    let mut recovery_needed = false;

    #[cfg(unix)]
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let terminating = async {
        #[cfg(unix)]
        {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sigterm) => tokio::select! {
                    _ = sigterm.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                },
                Err(_) => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    tokio::pin!(waiting, terminating);

    loop {
        let sighup_fut = async {
            #[cfg(unix)]
            {
                sighup.recv().await;
            }
            #[cfg(not(unix))]
            {
                std::future::pending::<()>().await;
            }
        };
        let force = tokio::select! {
            result = &mut waiting => { result?; break; }
            _ = &mut terminating => { break; }
            _ = sighup_fut => true,
            _ = poll.tick() => refresh_secs > 0 && last_refresh.elapsed().as_secs() >= refresh_secs,
        };
        if server.reap_expired().await {
            release_free_memory();
        }
        cache.reap_idle().await;
        if let Some(pool) = &pool {
            pool.reap_idle().await;
        }
        match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            reload(
                &server,
                &config_path,
                &mut config,
                &mut notes,
                force || recovery_needed,
                &mut cache,
            ),
        )
        .await
        {
            Ok(Ok(())) => {
                if force {
                    last_refresh = std::time::Instant::now();
                }
                recovery_needed = false;
            }
            Ok(Err(e)) => {
                // Fail closed: a removed plugin must not remain available when
                // a different backend fails to reconnect.
                tracing::warn!(error = %e, "reload failed; gateway backends disabled until a successful refresh");
                recovery_needed = true;
                cache.clear();
                server.replace_backends(
                    Manifest::new(),
                    Arc::new(alewo_client::RouterDispatcher::new()),
                    None,
                );
            }
            Err(_) => {
                tracing::warn!("reload timed out; gateway backends disabled");
                recovery_needed = true;
                cache.clear();
                server.replace_backends(
                    Manifest::new(),
                    Arc::new(alewo_client::RouterDispatcher::new()),
                    None,
                );
            }
        }
    }

    stop.cancel();
    // Shut down worker pool if active
    if let Some(pool) = pool {
        pool.shutdown().await;
    }

    Ok(())
}
