#![warn(missing_docs)]

//! Alewo-Hub Code Mode MCP Gateway
//!
//! Give your agent every tool. Use 1,000 tokens.

mod cmd;
pub mod common;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

/// Alewo-Hub Code Mode MCP Gateway — collapses N servers x M tools into 2 tools.
#[derive(Parser)]
#[command(name = "alewo-hub", version, about = "Code Mode MCP Gateway")]
struct Cli {
    /// Path to config file (default: auto-detect).
    #[arg(long, short, global = true, env = "ALEWO_CONFIG")]
    config: Option<PathBuf>,

    /// Subcommand to execute.
    #[command(subcommand)]
    command: Option<Commands>,
}

/// Available subcommands.
#[derive(Subcommand)]
enum Commands {
    /// Start the MCP gateway server (default when no subcommand given).
    Serve,
    /// Serve MCP over authenticated Streamable HTTP on loopback.
    Http(cmd::http::HttpArgs),
    /// Validate configuration and connectivity.
    Doctor(cmd::doctor::DoctorArgs),
    /// Inspect the capability manifest from connected servers.
    Manifest(cmd::manifest::ManifestArgs),
    /// Execute a JavaScript file against configured servers.
    Run(cmd::run::RunArgs),
    /// Generate a starter configuration file.
    Init(cmd::init::InitArgs),
    /// Manage reviewed local MCP plugin manifests.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
}

#[derive(Subcommand)]
enum PluginCommand {
    /// List MCP servers declared in an existing client JSON config.
    Discover {
        /// Client configuration; otherwise detect known workspace MCP config files.
        #[arg(long)]
        source: Option<PathBuf>,
    },
    /// Import a selected MCP server from an existing client config.
    Add {
        id: String,
        #[arg(long)]
        source: Option<PathBuf>,
        /// Explicitly approve the imported server for execution.
        #[arg(long)]
        enable: bool,
    },
    /// Register a local manifest without enabling it.
    Install { manifest: PathBuf },
    /// Replace a disabled plugin manifest.
    Update { manifest: PathBuf },
    /// Explicitly enable a reviewed plugin.
    Enable { id: String },
    /// Disable a plugin.
    Disable { id: String },
    /// Remove a plugin registration.
    Uninstall { id: String },
    /// List installed plugins.
    List,
    /// Show plugin release and declared dependencies.
    Info { id: String },
}

fn mcp_sources(config: &std::path::Path, explicit: Option<PathBuf>) -> Vec<PathBuf> {
    if let Some(source) = explicit {
        return vec![source];
    }
    let root = config.parent().unwrap_or_else(|| std::path::Path::new("."));
    [".mcp.json", ".vscode/mcp.json", ".cursor/mcp.json"]
        .iter()
        .map(|name| root.join(name))
        .filter(|path| path.is_file())
        .collect()
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    tracing::info!("{}", common::feature_status_line());

    match cli.command {
        None | Some(Commands::Serve) => cmd::serve::execute(cli.config).await,
        Some(Commands::Http(args)) => cmd::serve::execute_http(cli.config, args).await,
        Some(Commands::Doctor(args)) => cmd::doctor::execute(&args, cli.config).await,
        Some(Commands::Manifest(args)) => cmd::manifest::execute(&args, cli.config).await,
        Some(Commands::Run(args)) => cmd::run::execute(&args, cli.config).await,
        Some(Commands::Init(args)) => cmd::init::execute(&args).await,
        Some(Commands::Plugin { command }) => {
            let path = cli
                .config
                .or_else(common::find_config_file)
                .unwrap_or_else(|| PathBuf::from("alewo.toml"));
            let registry = alewo_config::plugins::PluginRegistry::beside(&path);
            match command {
                PluginCommand::Discover { source } => {
                    let installed = registry.list()?;
                    let sources = mcp_sources(&path, source);
                    for source in sources {
                        for (id, kind) in alewo_config::plugins::discover_mcp(&source)? {
                            let status = installed.iter().find(|(name, _)| name == &id).map_or(
                                "available",
                                |(_, enabled)| if *enabled { "enabled" } else { "disabled" },
                            );
                            println!("{id}\t{kind}\t{status}\t{}", source.display());
                        }
                    }
                }
                PluginCommand::Add { id, source, enable } => {
                    let candidates = mcp_sources(&path, source);
                    let mut matches = Vec::new();
                    for candidate in candidates {
                        if alewo_config::plugins::discover_mcp(&candidate)?
                            .iter()
                            .any(|(name, _)| name == &id)
                        {
                            matches.push(candidate);
                        }
                    }
                    anyhow::ensure!(
                        matches.len() == 1,
                        "MCP server must occur in exactly one source; select it with --source"
                    );
                    if path.is_file() {
                        let base = alewo_config::AlewoConfig::from_file_with_env(&path)?;
                        anyhow::ensure!(
                            !base.servers.contains_key(&id),
                            "server already configured in base gateway"
                        );
                    }
                    registry.import_mcp(&matches[0], &id)?;
                    if enable {
                        registry.enable(&id)?;
                    }
                    println!(
                        "added ({}) : {id}",
                        if enable { "enabled" } else { "disabled" }
                    );
                }
                PluginCommand::Install { manifest } => {
                    println!("installed (disabled): {}", registry.install(&manifest)?)
                }
                PluginCommand::Update { manifest } => {
                    println!("updated (disabled): {}", registry.update(&manifest)?);
                }
                PluginCommand::Enable { id } => {
                    registry.enable(&id)?;
                    println!("enabled: {id}");
                }
                PluginCommand::Disable { id } => {
                    registry.disable(&id)?;
                    println!("disabled: {id}");
                }
                PluginCommand::Uninstall { id } => {
                    registry.uninstall(&id)?;
                    println!("uninstalled: {id}");
                }
                PluginCommand::Info { id } => {
                    let meta = registry.metadata(&id)?;
                    println!(
                        "{}",
                        serde_json::json!({"id": id, "version": meta.version, "dependencies": meta.dependencies})
                    );
                }
                PluginCommand::List => {
                    for (id, enabled) in registry.list()? {
                        println!("{id}\t{}", if enabled { "enabled" } else { "disabled" });
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn cli_s01_no_args_is_none() {
        let cli = Cli::try_parse_from(["alewo-hub"]).unwrap();
        assert!(cli.command.is_none());
    }

    #[test]
    fn cli_s02_version_flag() {
        let result = Cli::try_parse_from(["alewo-hub", "--version"]);
        // clap exits with an error (DisplayVersion) on --version
        assert!(result.is_err());
    }

    #[test]
    fn cli_s03_help_flag() {
        let result = Cli::try_parse_from(["alewo-hub", "--help"]);
        // clap exits with an error (DisplayHelp) on --help
        assert!(result.is_err());
    }

    #[test]
    fn cli_s04_serve_explicit() {
        let cli = Cli::try_parse_from(["alewo-hub", "serve"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Serve)));
    }

    #[test]
    fn cli_s05_unknown_errors() {
        let result = Cli::try_parse_from(["alewo-hub", "nonexistent"]);
        assert!(result.is_err());
    }

    #[test]
    fn cli_s06_config_flag() {
        let cli = Cli::try_parse_from(["alewo-hub", "--config", "/tmp/alewo.toml"]).unwrap();
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/alewo.toml")));
    }

    #[test]
    fn cli_s07_doctor_subcommand() {
        let cli = Cli::try_parse_from(["alewo-hub", "doctor"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Doctor(_))));
    }

    #[test]
    fn cli_s08_doctor_json_flag() {
        let cli = Cli::try_parse_from(["alewo-hub", "doctor", "--json"]).unwrap();
        if let Some(Commands::Doctor(args)) = cli.command {
            assert!(args.json);
        } else {
            panic!("expected Doctor command");
        }
    }

    #[test]
    fn cli_s09_manifest_subcommand() {
        let cli = Cli::try_parse_from(["alewo-hub", "manifest"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Manifest(_))));
    }

    #[test]
    fn cli_s10_run_subcommand() {
        let cli = Cli::try_parse_from(["alewo-hub", "run", "test.js"]).unwrap();
        if let Some(Commands::Run(args)) = cli.command {
            assert_eq!(args.file, PathBuf::from("test.js"));
        } else {
            panic!("expected Run command");
        }
    }

    #[test]
    fn cli_s11_init_subcommand() {
        let cli = Cli::try_parse_from(["alewo-hub", "init"]).unwrap();
        assert!(matches!(cli.command, Some(Commands::Init(_))));
    }

    #[test]
    fn ver_01_cargo_pkg_version() {
        use clap::CommandFactory;
        assert_eq!(
            Cli::command().get_version(),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }
}
