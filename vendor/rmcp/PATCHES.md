# Vendored MCP SDK changes

The source is based on rmcp 1.8.0 from crates.io. The original source revision is listed in `.cargo_vcs_info.json`. See [LICENSE](LICENSE) for its distribution terms.

This copy includes local changes to Streamable HTTP response handling, transport frame budgets, pending request cleanup, and response task reclamation.

## Modified upstream files

- `src/service.rs`
- `src/transport/async_rw.rs`
- `src/transport/child_process.rs`
- `src/transport/common/reqwest/streamable_http_client.rs`
- `src/transport/streamable_http_server/session/local.rs`
- `src/transport/streamable_http_server/tower.rs`
