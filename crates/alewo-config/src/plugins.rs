//! Local, operator-managed plugin registry. Plugins are ordinary MCP servers.
use crate::{AlewoConfig, ConfigError};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

fn invalid(message: impl Into<String>) -> ConfigError {
    ConfigError::Invalid(message.into())
}

fn check_id(id: &str) -> Result<(), ConfigError> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(invalid("invalid plugin identifier"));
    }
    Ok(())
}

/// Optional plugin metadata. Dependency preparation is owned by the plugin.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginMetadata {
    /// Plugin release identifier.
    pub version: Option<String>,
    /// Human-readable dependencies required by the plugin.
    #[serde(default)]
    pub dependencies: Vec<String>,
}

fn parse_metadata(source: &str) -> Result<(PluginMetadata, String), ConfigError> {
    let mut raw: toml::Value = toml::from_str(source)?;
    let table = raw
        .as_table_mut()
        .ok_or_else(|| invalid("expected a TOML table"))?;
    let metadata = match table.remove("plugin") {
        Some(value) => value.try_into::<PluginMetadata>()?,
        None => PluginMetadata::default(),
    };
    if let Some(version) = &metadata.version {
        if version.is_empty()
            || version.len() > 128
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
        {
            return Err(invalid("invalid plugin release identifier"));
        }
    }
    if table.len() != 1 || !table.contains_key("servers") {
        return Err(invalid(
            "plugin manifest must contain one [servers.<id>] table and optional [plugin] metadata",
        ));
    }
    let config_source = toml::to_string(&raw).map_err(|e| invalid(e.to_string()))?;
    Ok((metadata, config_source))
}

fn parse_manifest(source: &str) -> Result<(String, AlewoConfig), ConfigError> {
    let (_, config_source) = parse_metadata(source)?;
    let config = AlewoConfig::from_toml(&config_source)?;
    if config.servers.len() != 1 {
        return Err(invalid("plugin manifest must define exactly one server"));
    }
    let id = config
        .servers
        .keys()
        .next()
        .cloned()
        .ok_or_else(|| invalid("missing server"))?;
    check_id(&id)?;
    Ok((id, config))
}

fn create_private(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    // Atomic publication with no overwrite. All files remain in the registry.
    let parent = path
        .parent()
        .ok_or_else(|| invalid("missing registry parent"))?;
    fs::create_dir_all(parent)?;
    let scratch = tempfile::NamedTempFile::new_in(parent)?;
    let mut scratch = scratch;
    scratch.write_all(bytes)?;
    scratch.as_file().sync_all()?;
    scratch.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

/// Conventional MCP configuration discovery. Reading never starts a process.
pub fn discover_mcp(source: &Path) -> Result<Vec<(String, String)>, ConfigError> {
    let entries = read_mcp_entries(source)?;
    let mut result = Vec::new();
    for (id, spec) in entries {
        let kind = match import_spec(&id, &spec) {
            Ok((kind, _)) => kind,
            Err(_) => "unsupported".into(),
        };
        result.push((id, kind));
    }
    result.sort();
    Ok(result)
}

fn read_mcp_entries(
    source: &Path,
) -> Result<serde_json::Map<String, serde_json::Value>, ConfigError> {
    use std::io::Read;
    let mut bytes = Vec::new();
    fs::File::open(source)?
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(invalid("MCP config exceeds 4 MiB"));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| invalid("invalid MCP JSON configuration"))?;
    let map = value
        .get("mcpServers")
        .or_else(|| value.get("servers"))
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| invalid("missing mcpServers or servers object"))?;
    Ok(map.clone())
}

// Fail explicitly on unsupported options rather than silently changing how
// an existing server is launched. No automatic env-secret copying.
fn import_spec(id: &str, spec: &serde_json::Value) -> Result<(String, String), ConfigError> {
    check_id(id)?;
    let obj = spec
        .as_object()
        .ok_or_else(|| invalid("MCP server must be an object"))?;
    let allowed = ["type", "command", "args", "url", "env", "headers"];
    if obj.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(invalid(
            "unsupported MCP configuration options; use a reviewed manifest",
        ));
    }
    let kind = match obj.get("type") {
        Some(value) => value
            .as_str()
            .ok_or_else(|| invalid("type must be a string"))?,
        None if obj.contains_key("command") => "stdio",
        None => "http",
    };
    let mut table = toml::Table::new();
    let transport = match kind {
        "stdio"
            if obj.contains_key("command")
                && !obj.contains_key("url")
                && !obj.contains_key("headers") =>
        {
            "stdio"
        }
        "http" | "streamable-http" | "sse"
            if obj.contains_key("url")
                && !obj.contains_key("command")
                && !obj.contains_key("args")
                && !obj.contains_key("env") =>
        {
            "sse"
        }
        _ => return Err(invalid("unsupported or ambiguous MCP transport")),
    };
    table.insert("transport".into(), toml::Value::String(transport.into()));
    for key in ["command", "url"] {
        if let Some(value) = obj.get(key) {
            let value = value
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| invalid("invalid MCP connection string"))?;
            table.insert(key.into(), toml::Value::String(value.into()));
        }
    }
    if let Some(args) = obj.get("args") {
        let args = args
            .as_array()
            .ok_or_else(|| invalid("args must be an array"))?;
        let items = args
            .iter()
            .map(|v| {
                v.as_str()
                    .map(|s| toml::Value::String(s.into()))
                    .ok_or_else(|| invalid("args must contain strings"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        table.insert("args".into(), toml::Value::Array(items));
    }
    for key in ["env", "headers"] {
        if let Some(values) = obj.get(key) {
            let values = values
                .as_object()
                .ok_or_else(|| invalid("env/headers must be objects"))?;
            let mut converted = toml::Table::new();
            for (name, value) in values {
                let value = value
                    .as_str()
                    .ok_or_else(|| invalid("env/headers must contain strings"))?;
                // Only import references, never copy literal credentials/settings from another client.
                if !value.starts_with("${") || !value.ends_with('}') {
                    return Err(invalid(
                        "literal env/header values require a reviewed manifest",
                    ));
                }
                let var = &value[2..value.len() - 1];
                if var.is_empty() || !var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    return Err(invalid("unsupported environment reference"));
                }
                converted.insert(name.clone(), toml::Value::String(value.into()));
            }
            table.insert(key.into(), toml::Value::Table(converted));
        }
    }
    let mut servers = toml::Table::new();
    servers.insert(id.into(), toml::Value::Table(table));
    let mut root = toml::Table::new();
    root.insert("servers".into(), toml::Value::Table(servers));
    let manifest =
        toml::to_string(&root).map_err(|_| invalid("cannot serialize plugin manifest"))?;
    parse_manifest(&manifest)?;
    Ok((transport.into(), manifest))
}

/// A registry scoped to the directory containing the gateway config.
pub struct PluginRegistry {
    root: PathBuf,
}

impl PluginRegistry {
    /// Locate the registry beside the base configuration.
    pub fn beside(config: &Path) -> Self {
        Self {
            root: config
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("plugins"),
        }
    }

    fn installed(&self, id: &str) -> PathBuf {
        self.root.join("installed").join(format!("{id}.toml"))
    }
    fn enabled(&self, id: &str) -> PathBuf {
        self.root.join("enabled").join(id)
    }

    /// Import one explicitly selected conventional server as a disabled plugin.
    pub fn import_mcp(&self, source: &Path, id: &str) -> Result<(), ConfigError> {
        let entries = read_mcp_entries(source)?;
        let spec = entries
            .get(id)
            .ok_or_else(|| invalid("MCP server not found"))?;
        let (_, manifest) = import_spec(id, spec)?;
        create_private(&self.installed(id), manifest.as_bytes())
    }

    /// Register a reviewed local manifest without enabling it.
    pub fn install(&self, source: &Path) -> Result<String, ConfigError> {
        let content = fs::read_to_string(source)?;
        let (id, _) = parse_manifest(&content)?;
        create_private(&self.installed(&id), content.as_bytes())?;
        Ok(id)
    }

    /// Replace a registered manifest while disabled; approval must be renewed.
    pub fn update(&self, source: &Path) -> Result<String, ConfigError> {
        let content = fs::read_to_string(source)?;
        let (id, _) = parse_manifest(&content)?;
        let path = self.installed(&id);
        if !path.is_file() {
            return Err(invalid("plugin is not installed"));
        }
        if self.enabled(&id).exists() {
            return Err(invalid("disable plugin before updating"));
        }
        let parent = path
            .parent()
            .ok_or_else(|| invalid("missing registry parent"))?;
        let mut scratch = tempfile::NamedTempFile::new_in(parent)?;
        scratch.write_all(content.as_bytes())?;
        scratch.as_file().sync_all()?;
        scratch.persist(&path).map_err(|e| e.error)?;
        Ok(id)
    }

    /// Explicitly approve an installed plugin for use by the gateway.
    pub fn enable(&self, id: &str) -> Result<(), ConfigError> {
        check_id(id)?;
        let content = fs::read_to_string(self.installed(id))?;
        let (name, _) = parse_manifest(&content)?;
        if name != id {
            return Err(invalid("plugin name mismatch"));
        }
        if !self.enabled(id).exists() {
            // Pin the reviewed manifest; subsequent edits require re-approval.
            create_private(&self.enabled(id), content.as_bytes())?;
        }
        Ok(())
    }

    /// Remove approval for a plugin, without removing its manifest.
    pub fn disable(&self, id: &str) -> Result<(), ConfigError> {
        check_id(id)?;
        match fs::remove_file(self.enabled(id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Remove a disabled plugin registration (not the plugin's source files).
    pub fn uninstall(&self, id: &str) -> Result<(), ConfigError> {
        self.disable(id)?;
        fs::remove_file(self.installed(id))?;
        Ok(())
    }

    /// Return installed plugin identifiers and approval state.
    pub fn list(&self) -> Result<Vec<(String, bool)>, ConfigError> {
        let dir = self.root.join("installed");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut result = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.extension().and_then(|x| x.to_str()) != Some("toml") {
                continue;
            }
            let (id, _) = parse_manifest(&fs::read_to_string(&path)?)?;
            if self.installed(&id) != path {
                return Err(invalid("plugin filename mismatch"));
            }
            result.push((id.clone(), self.enabled(&id).is_file()));
        }
        result.sort();
        Ok(result)
    }

    /// Inspect release metadata of an installed plugin.
    pub fn metadata(&self, id: &str) -> Result<PluginMetadata, ConfigError> {
        check_id(id)?;
        let (metadata, _) = parse_metadata(&fs::read_to_string(self.installed(id))?)?;
        Ok(metadata)
    }

    /// Merge only approved manifests. Never replace a base server silently.
    pub fn merge(&self, mut base: AlewoConfig) -> Result<AlewoConfig, ConfigError> {
        for (id, enabled) in self.list()? {
            if !enabled {
                continue;
            }
            let content = fs::read_to_string(self.enabled(&id))?;
            let (name, _) = parse_manifest(&content)?;
            if name != id {
                return Err(invalid("approved plugin name mismatch"));
            }
            let (_, config_source) = parse_metadata(&content)?;
            let mut plugin = AlewoConfig::from_toml_with_env(&config_source)?;
            let server = plugin
                .servers
                .remove(&id)
                .ok_or_else(|| invalid("missing plugin server"))?;
            if base.servers.contains_key(&id) {
                return Err(invalid(format!("duplicate server: {id}")));
            }
            base.servers.insert(id, server);
        }
        base.validate()?;
        Ok(base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_and_import_conventional_config_without_launching() {
        let dir = tempfile::tempdir().unwrap();
        let registry = PluginRegistry::beside(&dir.path().join("alewo.toml"));
        let src = dir.path().join(".mcp.json");
        fs::write(&src,r#"{"mcpServers":{
            "local":{"command":"/nonexistent/test-only","args":["mcp"]},
            "unsupported":{"type":"stdio","command":"echo","cwd":"/tmp"},
            "literal":{"command":"echo","env":{"API_KEY":"not-copied"}},
            "remote":{"type":"http","url":"https://example.com/mcp","headers":{"Authorization":"${TOKEN}"}}
        }}"#).unwrap();
        assert_eq!(
            discover_mcp(&src).unwrap(),
            vec![
                ("literal".into(), "unsupported".into()),
                ("local".into(), "stdio".into()),
                ("remote".into(), "sse".into()),
                ("unsupported".into(), "unsupported".into())
            ]
        );
        assert!(registry.list().unwrap().is_empty());
        assert!(registry.import_mcp(&src, "literal").is_err());
        assert!(registry.import_mcp(&src, "unsupported").is_err());
        registry.import_mcp(&src, "local").unwrap();
        assert!(registry.import_mcp(&src, "local").is_err());
        assert_eq!(registry.list().unwrap(), vec![("local".into(), false)]);
        registry.enable("local").unwrap();
        let config = registry.merge(AlewoConfig::from_toml("").unwrap()).unwrap();
        assert_eq!(
            config.servers["local"].command.as_deref(),
            Some("/nonexistent/test-only")
        );
        assert_eq!(config.servers["local"].args, vec!["mcp"]);
    }

    #[test]
    fn accepts_vscode_shape_and_rejects_invalid_transport() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("mcp.json");
        fs::write(&src,r#"{"servers":{"a":{"type":"stdio","command":"echo"},"bad":{"type":"http","command":"echo","url":"http://localhost"}}}"#).unwrap();
        assert_eq!(
            discover_mcp(&src).unwrap(),
            vec![
                ("a".into(), "stdio".into()),
                ("bad".into(), "unsupported".into())
            ]
        );
    }

    #[test]
    fn lifecycle_and_explicit_approval() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("alewo.toml");
        let registry = PluginRegistry::beside(&base);
        let input = dir.path().join("source.toml");
        fs::write(
            &input,
            "[servers.data]\ntransport='stdio'\ncommand='python3'\n",
        )
        .unwrap();
        assert_eq!(registry.install(&input).unwrap(), "data");
        assert!(registry
            .merge(AlewoConfig::from_toml("").unwrap())
            .unwrap()
            .servers
            .is_empty());
        registry.enable("data").unwrap();
        assert!(registry
            .merge(AlewoConfig::from_toml("").unwrap())
            .unwrap()
            .servers
            .contains_key("data"));
        assert!(registry
            .merge(
                AlewoConfig::from_toml("[servers.data]\ntransport='stdio'\ncommand='python3'")
                    .unwrap()
            )
            .is_err());
        registry.disable("data").unwrap();
        assert!(registry
            .merge(AlewoConfig::from_toml("").unwrap())
            .unwrap()
            .servers
            .is_empty());
        registry.uninstall("data").unwrap();
        assert!(registry.list().unwrap().is_empty());
        assert!(input.exists());
    }

    #[test]
    fn rejects_non_plugin_fields_and_invalid_ids() {
        assert!(parse_manifest(
            "[servers.x]\ntransport='stdio'\ncommand='python3'\n[sandbox]\ntimeout_secs=10"
        )
        .is_err());
        assert!(check_id("../outside").is_err());
        assert!(check_id("a/b").is_err());
    }

    #[test]
    fn versioned_update_requires_new_approval() {
        let dir = tempfile::tempdir().unwrap();
        let registry = PluginRegistry::beside(&dir.path().join("alewo.toml"));
        let src = dir.path().join("plugin.toml");
        fs::write(&src, "[plugin]\nversion='1.0.0'\ndependencies=['Python 3']\n[servers.data]\ntransport='stdio'\ncommand='python3'").unwrap();
        registry.install(&src).unwrap();
        assert_eq!(
            registry.metadata("data").unwrap().version.as_deref(),
            Some("1.0.0")
        );
        registry.enable("data").unwrap();
        let text = fs::read_to_string(&src).unwrap().replace("1.0.0", "1.1.0");
        fs::write(&src, text).unwrap();
        assert!(registry.update(&src).is_err());
        registry.disable("data").unwrap();
        registry.update(&src).unwrap();
        assert_eq!(
            registry.metadata("data").unwrap().version.as_deref(),
            Some("1.1.0")
        );
        assert!(registry
            .merge(AlewoConfig::from_toml("").unwrap())
            .unwrap()
            .servers
            .is_empty());
        registry.enable("data").unwrap();
        assert!(registry
            .merge(AlewoConfig::from_toml("").unwrap())
            .unwrap()
            .servers
            .contains_key("data"));
    }

    #[test]
    fn approval_pins_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let registry = PluginRegistry::beside(&dir.path().join("alewo.toml"));
        let src = dir.path().join("plugin.toml");
        fs::write(&src, "[servers.data]\ntransport='stdio'\ncommand='python3'").unwrap();
        registry.install(&src).unwrap();
        registry.enable("data").unwrap();
        fs::write(
            registry.installed("data"),
            "[servers.data]\ntransport='stdio'\ncommand='python'",
        )
        .unwrap();
        let cfg = registry.merge(AlewoConfig::from_toml("").unwrap()).unwrap();
        assert_eq!(cfg.servers["data"].command.as_deref(), Some("python3"));
    }
}
