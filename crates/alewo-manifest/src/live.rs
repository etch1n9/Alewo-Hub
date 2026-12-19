//! Lock-free live manifest for dynamic tool discovery.
//!
//! [`LiveManifest`] wraps [`arc_swap::ArcSwap`] to provide lock-free reads
//! and atomic swaps. Background tasks can call [`update()`](LiveManifest::update)
//! to refresh the manifest without blocking concurrent `search()` or `execute()`.

use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwap;

use crate::Manifest;

/// Shared `(server, tool)` names of one manifest generation.
pub type ToolNames = Arc<[(String, String)]>;

/// A live, atomically-swappable manifest.
///
/// Readers call [`current()`](Self::current) for a lock-free snapshot.
/// Writers call [`update()`](Self::update) for an atomic swap.
///
/// ```
/// use alewo_manifest::{Manifest, LiveManifest};
/// let live = LiveManifest::new(Manifest::new());
/// let snapshot = live.current();
/// assert_eq!(snapshot.total_servers(), 0);
/// ```
#[derive(Clone)]
pub struct LiveManifest {
    inner: Arc<ArcSwap<Snapshot>>,
}

struct Snapshot {
    manifest: Arc<Manifest>,
    tool_names: OnceLock<ToolNames>,
    json: OnceLock<Result<Arc<serde_json::Value>, String>>,
    raw: OnceLock<Result<Arc<serde_json::value::RawValue>, String>>,
}

impl Snapshot {
    fn new(manifest: Manifest) -> Self {
        Self {
            manifest: Arc::new(manifest),
            tool_names: OnceLock::new(),
            json: OnceLock::new(),
            raw: OnceLock::new(),
        }
    }
}

impl LiveManifest {
    /// Create a new live manifest with the given initial value.
    pub fn new(manifest: Manifest) -> Self {
        Self {
            inner: Arc::new(ArcSwap::from_pointee(Snapshot::new(manifest))),
        }
    }

    /// Get a lock-free snapshot of the current manifest.
    ///
    /// This is wait-free and never blocks, even if another thread is
    /// updating the manifest concurrently.
    pub fn current(&self) -> Arc<Manifest> {
        self.inner.load_full().manifest.clone()
    }

    /// Atomically replace the manifest with a new version.
    ///
    /// All subsequent calls to [`current()`](Self::current) will see the
    /// new manifest. Readers holding an older `Arc<Manifest>` are unaffected.
    pub fn update(&self, new_manifest: Manifest) {
        self.inner.store(Arc::new(Snapshot::new(new_manifest)));
    }

    /// Cached tool names, shared by every execution of this generation.
    pub fn current_tool_names(&self) -> ToolNames {
        let snapshot = self.inner.load_full();
        snapshot
            .tool_names
            .get_or_init(|| {
                let servers = snapshot.manifest.servers.iter();
                servers
                    .flat_map(|server| {
                        let categories = server.categories.values();
                        categories.flat_map(|category| {
                            let tools = category.tools.iter();
                            tools.map(|tool| (server.name.clone(), tool.name.clone()))
                        })
                    })
                    .collect()
            })
            .clone()
    }

    /// Cached JSON representation of the same manifest generation.
    pub fn current_json(&self) -> Result<Arc<serde_json::Value>, String> {
        let snapshot = self.inner.load_full();
        snapshot
            .json
            .get_or_init(|| {
                snapshot
                    .manifest
                    .to_json()
                    .map(Arc::new)
                    .map_err(|e| e.to_string())
            })
            .clone()
    }

    /// Cached compact serialized catalog, without a second JSON object tree.
    pub fn current_raw_json(&self) -> Result<Arc<serde_json::value::RawValue>, String> {
        let snapshot = self.inner.load_full();
        snapshot
            .raw
            .get_or_init(|| {
                serde_json::value::to_raw_value(&snapshot.manifest)
                    .map(Arc::from)
                    .map_err(|e| e.to_string())
            })
            .clone()
    }

    /// Load a clone of the inner `Arc` pointer (for passing to subsystems
    /// that need their own reference).
    pub fn load_arc(&self) -> Arc<Manifest> {
        self.inner.load_full().manifest.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ManifestBuilder, ServerBuilder};

    #[test]
    fn dm_01_new_creates_with_initial_value() {
        let live = LiveManifest::new(Manifest::new());
        assert_eq!(live.current().total_servers(), 0);
    }

    #[test]
    fn dm_02_update_swaps_atomically() {
        let live = LiveManifest::new(Manifest::new());
        assert_eq!(live.current().total_servers(), 0);

        let new_manifest = ManifestBuilder::new()
            .add_server(ServerBuilder::new("test", "Test server").build())
            .build();
        live.update(new_manifest);

        assert_eq!(live.current().total_servers(), 1);
        assert_eq!(live.current().servers[0].name, "test");
    }

    #[test]
    fn dm_03_old_snapshot_unaffected_by_update() {
        let live = LiveManifest::new(Manifest::new());
        let old_snapshot = live.current();

        let new_manifest = ManifestBuilder::new()
            .add_server(ServerBuilder::new("new", "New server").build())
            .build();
        live.update(new_manifest);

        // Old snapshot still sees 0 servers
        assert_eq!(old_snapshot.total_servers(), 0);
        // New snapshot sees 1 server
        assert_eq!(live.current().total_servers(), 1);
    }

    #[test]
    fn dm_04_clone_shares_same_underlying_data() {
        let live = LiveManifest::new(Manifest::new());
        let cloned = live.clone();

        let new_manifest = ManifestBuilder::new()
            .add_server(ServerBuilder::new("shared", "Shared server").build())
            .build();
        live.update(new_manifest);

        // Cloned reference sees the update
        assert_eq!(cloned.current().total_servers(), 1);
    }

    #[test]
    fn dm_05_concurrent_reads_during_update() {
        let live = LiveManifest::new(Manifest::new());

        // Simulate concurrent reads by taking multiple snapshots
        let snap1 = live.current();
        let snap2 = live.current();

        live.update(
            ManifestBuilder::new()
                .add_server(ServerBuilder::new("s", "S").build())
                .build(),
        );

        let snap3 = live.current();

        // Pre-update snapshots: 0 servers
        assert_eq!(snap1.total_servers(), 0);
        assert_eq!(snap2.total_servers(), 0);
        // Post-update snapshot: 1 server
        assert_eq!(snap3.total_servers(), 1);
    }

    #[test]
    fn dm_06_multiple_updates_last_wins() {
        let live = LiveManifest::new(Manifest::new());

        for i in 0..5 {
            let m = ManifestBuilder::new()
                .add_server(ServerBuilder::new(format!("s{i}"), "desc").build())
                .build();
            live.update(m);
        }

        assert_eq!(live.current().total_servers(), 1);
        assert_eq!(live.current().servers[0].name, "s4");
    }

    #[test]
    fn cached_json_reuses_generation_and_refreshes() {
        let live = LiveManifest::new(Manifest::new());
        let first = live.current_json().unwrap();
        assert!(Arc::ptr_eq(&first, &live.current_json().unwrap()));
        live.update(
            ManifestBuilder::new()
                .add_server(ServerBuilder::new("new", "data").build())
                .build(),
        );
        let second = live.current_json().unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(first["servers"].as_array().unwrap().len(), 0);
        assert_eq!(second["servers"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn tool_names_are_shared_within_a_generation_and_refreshed_after_update() {
        let catalog = |tool: &str| {
            let tools = vec![crate::McpTool {
                mcp_metadata: None,
                name: tool.into(),
                description: None,
                input_schema: None,
            }];
            ManifestBuilder::new()
                .add_server(crate::server_entry_from_tools("data", "", tools))
                .build()
        };
        let live = LiveManifest::new(catalog("math.sum"));
        let first = live.current_tool_names();
        assert!(Arc::ptr_eq(&first, &live.current_tool_names()));
        assert_eq!(*first, [("data".to_string(), "sum".to_string())]);
        live.update(catalog("math.mean"));
        assert_eq!(live.current_tool_names()[0].1, "mean");
    }

    #[test]
    fn dm_07_load_arc_returns_same_as_current() {
        let live = LiveManifest::new(
            ManifestBuilder::new()
                .add_server(ServerBuilder::new("x", "X").build())
                .build(),
        );
        let arc1 = live.current();
        let arc2 = live.load_arc();
        assert_eq!(arc1.total_servers(), arc2.total_servers());
    }
}
