# Alewo-Hub operator guide

Alewo-Hub runs on the server device and uses ordinary MCP servers as plugins. See [LICENSE](LICENSE) for distribution terms.

## Interactive CLI setup

On Linux with Python 3.11 or newer, launch the keyboard-driven wizard from the project directory.

```sh
./scripts/alewo-hub
```

The device running the installer hosts the Alewo-Hub server. The wizard starts the gateway on that device's loopback interface, at `http://127.0.0.1:7777/mcp` (also reachable using `localhost` over IPv4). If port 7777 is occupied, the installer prints the endpoint on a free port. Existing installations keep their configured port. The installer goes directly to its final menu once the gateway is ready. The wizard uses existing gateway binaries when available. From a source checkout it builds the gateway and worker with Rust/Cargo when they are absent.

State lives under `~/.local/share/alewo-hub` by default. Use `--home` for an independent installation. The installer configures the server. To connect a client on the same device, use `./scripts/alewo-hub manage` and choose **Sambungkan klien**. The local connector configuration preserves existing entries.

At the end of the first installation the installer offers **Make Online** and **Close**. Opening the installer again shows **Reinstall/Repair**, **Make Online**, and **Close**. Repair verifies the gateway and worker, restores missing or damaged installer files, and preserves valid configuration, credentials, and plugin data. If the token file cannot be recovered, repair issues a new token. Update the client connection in that case.

**Make Online** asks you to set a password the first time. The server stores a salted scrypt hash in its private state directory. It starts the primary HTTPS connector using its built-in automatic transport. If QUIC fails before the connector tries HTTP/2, the installer retries with direct HTTP/2. If a direct connection still cannot be established and an HTTP proxy is configured for HTTPS traffic, the installer retries registration and edge transport through that proxy with TLS verification. A direct failure during registration skips the redundant HTTP/2 edge retry. If the primary connector cannot start or verify the endpoint, the installer tries the fallback automatically. The installer can use an existing connector from PATH or a verified local copy. On Linux it obtains the primary connector by trying the published binary, the release asset API, then extracting the official Debian package when `dpkg-deb` is available. Downloaded candidates must match the pinned release checksums before installation. The installer displays an HTTPS URL after discovery and an authenticated MCP session succeed. If Tunnel.to declines the anonymous allocation, the wizard can save a CLI token from a free Tunnel.to account and retry immediately. The token file is private and later tunnel launches reuse it. Clients authorize with the Alewo-Hub password.

On the client device, add the displayed HTTPS URL as a Streamable HTTP connector. Choose **Authorize** in the client (for example, `codex mcp login <name>`), then enter your Alewo-Hub password in the browser. The client exchanges the authorization code using PKCE and manages its credentials. The online flow supports native clients with dynamic registration and loopback callbacks. The server saves authorized clients, hashed credentials, and refresh-token revocations in private state. The client can continue without re-entering the password after restarting the gateway, as long as the same endpoint is available and its credentials are still valid. The gateway can restore a saved MCP session ID and its initialization handshake, but in-flight calls and in-memory values are lost when the process stops. Active clients renew their credentials through refresh. If the tunnel URL changes, update the registered endpoint and authorize the new URL.

**Close** exits the installer. The gateway and active connector continue running on the server device. Running Make Online again reuses a healthy tunnel. Reinstall/Repair closes the previous tunnel and requests a different public URL if Make Online has been selected. The installer prints the new URL after verification. Update the connector and authorize the new URL using the existing password. `./scripts/alewo-hub stop` stops both processes. On an older installation, run **Reinstall/Repair** once to enable restart recovery. Authorizations from versions that kept credentials only in memory need one new login.

Run `./scripts/alewo-hub manage` for plugin management and client registration. To install a package, open **Plugin MCP**, choose **Pasang arsip ZIP**, enter the path and review the package plan. The wizard verifies the reviewed archive checksum again before launching it. If the package declares secrets, the installer prompts privately.

### Start and stop everything

`./start-server.sh` starts the gateway, connects the clients installed on this device with their local token, opens the public endpoint and prints its URL after verification. Running it again keeps a working endpoint. Local clients need no password. Remote clients use the online password you chose; it is stored only as a hash on the server device. The public URL changes when a new tunnel is opened, for example after a reboot. `./stop-server.sh` stops both.

In a chat, `/alewo-hub start` and `/alewo-hub stop` do the same (`$alewo-hub start` in Codex). `client-skill claude codex` installs or updates these commands.

### Connect a client

| Use | Endpoint | Connect |
|---|---|---|
| Same device | `http://127.0.0.1:7777/mcp` by default | Run `./scripts/alewo-hub manage` and select **Sambungkan klien**. |
| Another device | The HTTPS URL shown by **Make Online** | Add the URL to your client, choose **Authorize**, and enter your Alewo-Hub password in the browser. |

For command-line clients on another device, set `ALEWO_HUB_URL` to the HTTPS endpoint displayed by the installer, then run the command for your client:

```sh
claude mcp add --scope user --transport http alewo-hub "$ALEWO_HUB_URL"
codex mcp add alewo-hub --url "$ALEWO_HUB_URL"
```

If the client needs a separate login, use `claude mcp login alewo-hub` or `codex mcp login alewo-hub`. **Close** leaves the gateway and active tunnel running. Use `./scripts/alewo-hub status` to check them or `./scripts/alewo-hub stop` to stop both. For a standalone installation, `alewo-hub doctor` checks the configuration.

### Release packaging

The shell and PowerShell binary downloaders accept `ALEWO_HUB_RELEASE_REPO=owner/name`.
The Linux release archive includes the same interactive installer and the native binaries. Extract it and open `./install.sh` inside the extracted folder. npm publication derives the release repository from the publishing checkout. The Homebrew and Scoop manifests are release templates. Replace the repository and per-asset checksum placeholders with values from the Alewo-Hub release before publishing them.

### Scripted operation

The explicit subcommands remain available for automation. For example, `setup --port 7777` creates the gateway through a scripted entry point, and `status` checks the loopback endpoint. Other Streamable HTTP MCP clients on this device can use the printed URL and bearer header. The setup writes a VS Code template for user settings.

Stdio clients can continue to launch `alewo-hub --config /absolute/path/to/alewo.toml serve`. The transport exposes Search and Execute, with the same downstream routing and sandbox implementation used by HTTP.

## Create a plugin

Conventional MCP servers work unchanged. For something new, describe it to Claude Code or Codex:

```text
/alewo-hub create-mcp read my calendar and find free time
```

The command builds an [Alewo Native plugin](PLUGIN-SDK.md#alewo-native), checks it, and asks before installing it. Codex uses `$alewo-hub` instead of `/alewo-hub`. Install the command with `./scripts/alewo-hub client-skill claude codex`.

## Commands

`/alewo-hub` accepts the same words as the CLI.

| Command | Purpose |
|---|---|
| `status`, `doctor`, `logs` | See whether everything works, and why not |
| `tools [words]`, `run '<script>'` | Find and call installed tools |
| `plugin new`, `check`, `pack` | Develop a native plugin |
| `plugin notes <id>`, `plugin note <id> <tool> "<text>"` | See what search cannot explain about a plugin, and add a short remark to a tool |
| `plugin install`, `update`, `list`, `info`, `enable`, `disable`, `uninstall` | Manage plugins. A failed update keeps the previous version. |
| `online`, `offline` | Open or close password-protected public access |
| `password`, `revoke` | Change the password, or sign out every remote client |
| `up` | Start the gateway, connect Claude Code and Codex on this device, and open public access. `./start-server.sh` runs it. |
| `start`, `stop` | Control the gateway. `stop` also closes public access. `./stop-server.sh` runs it. |

In a chat, `/alewo-hub do <task>` carries out a task with the installed plugins.

## Import a ZIP from an automation script

```sh
./scripts/alewo-hub plugin install ./my-mcp.zip
./scripts/alewo-hub plugin list
./scripts/alewo-hub plugin disable my-mcp
./scripts/alewo-hub plugin uninstall my-mcp
```

The importer uses an original upstream ZIP or a ZIP of an unmodified checkout. It accepts conventional MCP JSON configuration for stdio and Streamable HTTP, MCP Bundles, and supported source entry points for Go, Node.js and Python. The wizard lets the operator select among multiple servers or paste the publisher's stdio command when it cannot infer one. It verifies the archive checksum between review and installation, prompts privately for environment references, and validates the MCP handshake and catalog before registering a server. See [PLUGIN-SDK.md](PLUGIN-SDK.md).

For a preview that never launches the plugin, append `--inspect`. An approved noninteractive import uses `--yes --expect-sha256 <reviewed digest>`. After a successful probe the installer records the catalog and enables the plugin. Managed packages eligible for deletion are reclaimed at uninstall or during the next operator plugin command after their process exits. The registry's lower-level TOML operations can also manage external executables.

The client skills installed by setup support `/alewo-hub plugin install /absolute/path.zip` in Claude Code and `$alewo-hub plugin install /absolute/path.zip` in Codex. They inspect the package first and run the operator CLI with the reviewed archive checksum. The operator CLI manages executable packages on this device.

## Plugin runtime

Search reads the cached catalog with the plugin process stopped. Execute starts it on the first tool call (or first resource read) and concurrent calls share the connection. The default idle deadline is one hour after the last in-flight call completes. The installer accepts `--idle-secs` to change it. The supervisor closes the stdio process group on expiry and the next call reconnects. Ordinary child processes are reclaimed with the plugin. Data the plugin writes to its package or a configured persistent location stays on disk when the process sleeps. Reinstall a changed package to update its approved catalog.

## Plugin contract
A plugin manifest is a TOML file with exactly one `[servers.<id>]` section, using the Alewo-Hub transport schema, plus an optional `[plugin]` table with a version string and dependency descriptions. The server implements MCP initialization, tools/list and tools/call (resources optional). Use an absolute executable path for stdio plugins or the configured HTTP transport for remote plugins. The plugin owns its dependencies; the gateway never runs package installers automatically. Review plugin executables and manifests before approval. Local stdio plugins are trusted processes running with the user's OS permissions; the V8 sandbox isolates generated code, not the plugin process itself.

```sh
alewo-hub --config alewo.toml plugin install path/to/plugin.toml
alewo-hub --config alewo.toml plugin list
alewo-hub --config alewo.toml plugin info plugin-id
alewo-hub --config alewo.toml plugin enable plugin-id
alewo-hub --config alewo.toml plugin disable plugin-id
alewo-hub --config alewo.toml plugin update path/to/plugin.toml
alewo-hub --config alewo.toml plugin uninstall plugin-id
```
For conventional JSON MCP configs, use `plugin discover [--source PATH]` and `plugin add ID [--source PATH] [--enable]`. Automatic detection checks .mcp.json, .vscode/mcp.json and .cursor/mcp.json beside the gateway config. Use --source to disambiguate or select another JSON file. Discovery reads declarations without launching servers. Unsupported settings are rejected, and literal environment/header values require a reviewed manifest.

Installation registers a disabled manifest. Enable pins a copy of the reviewed manifest. No plugin is enabled by default. The registry is under plugins/installed and plugins/enabled next to the configuration. Uninstall removes registration only, not source code. Update is allowed only while disabled; enable again to approve the replacement. Version is a release identifier, not a dependency solver. Dependency declarations are informational; prepare dependencies separately.

## Hot reload
The gateway polls resolved configuration every two seconds. Changed and removed backends are removed from the newly published routing snapshot; unchanged backend connections and dispatcher wrappers are reused. New connections are then discovered and published. Running calls retain their original generation until completion; disabling a plugin does not cancel work already dispatched. A failed configuration/connection clears the active catalog and retries. Code Mode changes to sandbox, refresh settings and group policies require a restart; changing servers with configured groups also requires a restart. Explicit refresh in Code Mode reconnects all backends.

## Optimizations
Native discovery uses the Rust catalog directly. Plain words return up to 10 ranked tools per page (follow next_query); the first four include their arguments, result type and whether they change something. Common English and Indonesian synonyms are understood. An empty query lists the plugins, a plugin ID lists its tools, and a server/tool path returns the full schema. `plugin note` adds a remark that is shown with one tool. JavaScript search remains available via code; the compact JSON catalog is cached lazily and, in child-process mode, sent to a disposable read-only worker. This reclaims worker memory after each call at a latency cost. Successful small output is compact JSON. Oversized successful output is paged within 24,000 bytes without changing values. Arrays use complete records if each fits; other values use explicitly marked UTF-8 JSON text fragments that must be concatenated before parsing. Follow _next_offset using search query @result ID OFFSET. The in-memory result store is limited to eight entries and 128 MiB of retained serialized data shared across backend generations by default (at least 16 MiB when a smaller sandbox output budget is selected); entries expire after five minutes and are reclaimed on access or during periodic gateway maintenance. Expiry or a backend reload invalidates result IDs. Capacity eviction reclaims completed streams and unfinished results that have not been read for 60 seconds. When results still being read occupy all capacity, the gateway rejects new oversized results and keeps already admitted pages available. Executions and catalog pages wait for a free slot for a bounded time before reporting a concurrency limit. Redacted diagnostics use the same recoverable paging format as successful results. Native keyword pagination is not a pinned snapshot across backend updates. New benchmark runs write raw measurements under `logs/`. The token traversal benchmark measures serialized MCP data and protocol overhead.

## Large catalogs (experimental, discovery-only)
Set paged_catalog=true on an approved server to avoid eagerly loading all its schemas. Use search query @catalog to enumerate paged providers, and @catalog followed by a JSON object with server and optional cursor to request a page. Follow the upstream nextCursor. If the output is itself paged, finish retrieving its result fragments before advancing the upstream cursor. Native counts explicitly exclude paged tool inventories. Paged providers cannot currently be invoked. No automatic conversion of an executable plugin to a read-only provider occurs.
Eager catalogs share a 24 MiB serialized-tool budget across all configured eager connections; additional per-page and traversal limits apply. This is not a total process memory cap. 

## Tests and measurements
Run the Rust regression suite and the MCP lifecycle tests:
```sh
cargo test --locked -p alewo-config -p alewo-manifest -p alewo-server -p alewo-hub
cargo build --locked -p alewo-hub -p alewo-sandbox-worker -p alewo-test-server
python3 tests/universal/install_http.py
# With Claude Code and Codex installed:
python3 tests/universal/installer_wizard.py
# With Go installed:
python3 tests/universal/go_source_zip.py
python3 tests/universal/lifecycle.py
python3 tests/universal/paged_lifecycle.py
python3 tests/universal/lazy_soak.py 120
python3 tests/universal/interrupted_install.py
python3 tests/universal/codex_start.py
python3 tests/universal/native_plugin.py
```
The lifecycle test verifies unchanged backend process identity when another backend is added or removed. The lazy soak checks process reclamation and persistent plugin data across a gateway restart. The tests use local fixtures, not application-specific production plugins.

Version 1.1.0 on a 4-core desktop in normal use, with other applications open. Times are medians.

| Check | 4,500 tools | 9,000 tools |
|---|---|---|
| Tokens before the first question, through the gateway | 807 | 807 |
| The same with every tool definition loaded directly | 2,007,019 | 4,023,034 |
| Gateway memory after start | 41 MiB | 68 MiB |
| Exact schema lookup | 0.33 ms | 0.33 ms |
| Keyword search | 11 ms | 20 ms |
| Sandboxed call | 18 ms | 17 ms |
| Calls per second, 4 in parallel | 105 | 103 |

Every schema returned by the gateway matched its source exactly. The catalog counts as one plugin. Each further plugin adds one line to the first message, within a fixed limit.

Under sustained load, 120 rounds of mixed searches, calls and large results with 4,500 tools, gateway memory rose from 74 MiB to about 84 MiB within six rounds, and stayed between 82 and 103 MiB after that.

One task was also compared, with a conventional browser plugin of 38 tools: find the five cheapest products in stock on a page with 300 products. All three ways gave the same correct answer.

| Way | Tool definitions | Task | Time |
|---|---|---|---|
| Plugin directly, reading the page | 2,917 tokens | 5,444 tokens | 42 ms |
| Plugin directly, with a page script | 2,917 tokens | 177 tokens | 29 ms |
| Through Alewo-Hub | 807 tokens | 205 tokens | 65 ms |

The gateway saves tokens and round trips to the model. It adds some milliseconds to each call and does not make the plugin itself faster.

Reproduce the measurements with a release build:

```sh
python3 -m venv .venv && .venv/bin/pip install tiktoken==0.14.0
.venv/bin/python benchmarks/generate_2m.py
.venv/bin/python benchmarks/readiness.py target/release/alewo-hub
```

For the reference Filesystem server, install its dependencies in a disposable directory, then run the loopback round trip or sustained workload.

```sh
npm install --prefix .build-tmp/reference --save-exact --ignore-scripts @modelcontextprotocol/server-filesystem@2.4.3
python3 tests/universal/reference_local.py .build-tmp/reference/node_modules --soak-seconds 240
python3 -m venv .build-tmp/reference-venv
.build-tmp/reference-venv/bin/pip install tiktoken==0.14.0
.build-tmp/reference-venv/bin/python tests/universal/reference_local.py .build-tmp/reference/node_modules --bulk-tokens 1000000000 --crash-plugin
```

The bulk test counts the verified contents of real reads, including repeated reads of the same files. The catalog traversal counts verified tool metadata pages. Both tests measure the MCP workload without sending it to an LLM.

## Data budgets
Default incoming stdio and HTTP JSON/SSE message budget: 128 MiB. Stdio plugins may set max_stdio_frame_mib to a smaller value. Default CLI output and resource budgets: 128 MiB; IPC: 129 MiB including internal envelope. Sandbox settings max_output_size_mb and max_resource_size_mb may be lowered, and a smaller max_ipc_message_size_mb reduces implicit data budgets. The independent V8 heap, generated code, tool-argument, catalog, stash and concurrency budgets continue to apply. All tool and resource calls share the per-execution max_parallel limit, including Promise.all; implicit parallel and pool defaults respect max_concurrent. JSON wire bytes include protocol overhead; available data and decoded memory are not identical. HTTP requests negotiate identity encoding; compressed responses are rejected rather than implicitly inflated. Public eager-tool metadata (title, output schema, annotations, execution and icons) is retained in mcp_metadata; protocol-private metadata is excluded from that projection.

## Remaining limitations
The ZIP importer requires a supported launch configuration or entry point. Runtime and dependency requirements vary by archive format. The local arithmetic timing test covers gateway and plugin round trips. No application-specific production plugin is bundled. The upstream license remains in effect. Lossless paging is scoped to the JSON value received by the formatter. The sandbox wire bridge preserves signed and unsigned 64-bit integers outside the JavaScript safe-integer range as BigInt; ordinary JavaScript Number arithmetic retains its native precision limits. Resource results above their configured size budget are explicitly rejected rather than truncated. Upstream client conversion does not transparently preserve all MCP result metadata. Code Mode result retention limits still apply.
