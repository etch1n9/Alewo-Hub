//! Cached discovery and a shared, on-demand downstream connection.
use std::{
    io::Read,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use alewo_client::EAGER_CATALOG_BYTES;
use alewo_config::AlewoConfig;
use alewo_error::DispatchError;
use alewo_manifest::Manifest;
use alewo_sandbox::{ResourceDispatcher, ToolDispatcher};
use anyhow::{ensure, Context, Result};
use serde_json::Value;

use crate::common::{connect_with_budget, ConnectResult};

struct LiveBackend {
    result: ConnectResult,
    last_finished: Mutex<Instant>,
}

struct Lease(Arc<LiveBackend>);

impl Drop for Lease {
    fn drop(&mut self) {
        *self
            .0
            .last_finished
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
}

pub(crate) struct LazyBackend {
    config: AlewoConfig,
    idle: Duration,
    connection: tokio::sync::Mutex<Option<Arc<LiveBackend>>>,
}

pub(crate) fn from_catalog(
    name: &str,
    path: &Path,
    config: AlewoConfig,
    budget: &AtomicUsize,
    idle_secs: u64,
) -> Result<(ConnectResult, Arc<LazyBackend>)> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .with_context(|| format!("open package catalog for {name}"))?
        .take((EAGER_CATALOG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= EAGER_CATALOG_BYTES,
        "package catalog exceeds byte limit"
    );
    let manifest: Manifest = serde_json::from_slice(&bytes).context("invalid package catalog")?;
    ensure!(
        matches!(manifest.servers.as_slice(), [entry] if entry.name == name),
        "package catalog server ID mismatch"
    );
    let mut remaining = budget.load(Ordering::Acquire);
    loop {
        let next = remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| anyhow::anyhow!("package catalogs exceed catalog budget"))?;
        match budget.compare_exchange_weak(remaining, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(actual) => remaining = actual,
        }
    }
    let lazy = Arc::new(LazyBackend {
        config,
        idle: Duration::from_secs(idle_secs),
        connection: tokio::sync::Mutex::new(None),
    });
    let resource_dispatcher = (!manifest.servers[0].resources.is_empty())
        .then(|| -> Arc<dyn ResourceDispatcher> { lazy.clone() });
    let result = ConnectResult {
        dispatcher: lazy.clone(),
        resource_dispatcher,
        manifest,
        client_refs: Vec::new(),
        paged_catalogs: Default::default(),
        catalog_bytes: bytes.len(),
    };
    Ok((result, lazy))
}

impl LazyBackend {
    async fn start(&self, server: &str) -> Result<Lease, DispatchError> {
        let mut slot = self.connection.lock().await;
        if let Some(live) = slot.as_ref() {
            return Ok(Lease(live.clone()));
        }
        // Reuse the same transport setup, schemas, timeouts and reconnect wrappers.
        let result = connect_with_budget(
            &self.config,
            Arc::new(AtomicUsize::new(EAGER_CATALOG_BYTES)),
        )
        .await
        .map_err(|e| DispatchError::Upstream {
            server: server.to_owned(),
            message: format!("on-demand startup failed: {e}"),
        })?;
        let live = Arc::new(LiveBackend {
            result,
            last_finished: Mutex::new(Instant::now()),
        });
        *slot = Some(live.clone());
        Ok(Lease(live))
    }

    pub(crate) async fn reap_idle(&self) {
        // The timer must not delay reload when a call is establishing the connection.
        let Ok(mut slot) = self.connection.try_lock() else {
            return;
        };
        if slot.as_ref().is_some_and(|live| {
            Arc::strong_count(live) == 1
                && live
                    .last_finished
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .elapsed()
                    >= self.idle
        }) {
            if let Some(live) = slot.take().and_then(|entry| Arc::try_unwrap(entry).ok()) {
                live.result.disconnect().await;
            }
        }
    }
}

#[async_trait::async_trait]
impl ToolDispatcher for LazyBackend {
    async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, DispatchError> {
        let lease = self.start(server).await?;
        lease
            .0
            .result
            .dispatcher
            .call_tool(server, tool, args)
            .await
    }
}

#[async_trait::async_trait]
impl ResourceDispatcher for LazyBackend {
    async fn read_resource(&self, server: &str, uri: &str) -> Result<Value, DispatchError> {
        let lease = self.start(server).await?;
        let dispatcher = lease
            .0
            .result
            .resource_dispatcher
            .as_ref()
            .ok_or_else(|| DispatchError::ServerNotFound(server.to_owned()))?;
        dispatcher.read_resource(server, uri).await
    }
}
