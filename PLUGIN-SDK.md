# Plugin authoring contract

Alewo-Hub runs two kinds of plugin:

- **Conventional MCP servers** are installed as they are. The gateway hides their tool definitions from the model until needed and lets one script combine and filter calls. It cannot speed up the server itself or add structure to its results.
- **Alewo Native plugins** are MCP servers that follow stricter rules, so results are small and typed, repeated reads return only changes, and a retried action never runs twice. They remain usable in any MCP client.

## Alewo Native

Ask an AI client with the `/alewo-hub` command installed to build one, for example `/alewo-hub create-mcp control the presentation app on this computer`, or use the CLI:

```sh
./scripts/alewo-hub plugin new ~/plugins/notes --id notes --description "Read and edit my local notes."
./scripts/alewo-hub plugin check ~/plugins/notes
./scripts/alewo-hub plugin pack ~/plugins/notes
./scripts/alewo-hub plugin install ~/plugins/notes/dist/notes-0.1.0.zip
```

`new` writes a working example and `alewo_plugin.py`, an SDK that needs only Python 3.11 or newer. `check` starts the plugin and reports every broken rule, measures the read-only examples, and tests invalid input, parallel calls, memory growth and shutdown. `pack` refuses a plugin that fails the check or contains files that look like credentials. Installation enforces the static rules again.

| Rule | Checked |
| --- | --- |
| Names look like `category.verb` in lowercase | Yes |
| Input rejects unknown properties | Yes |
| Output is an object with declared properties, returned as `structuredContent` | Yes |
| Tools that return `items` accept `fields`, `limit` and `cursor` | Yes |
| Tools that change state require `request_id` | Yes |
| Stdout carries only protocol messages, and the process stops when stdin closes | Yes |
| Connections are reused and live data is collected in the background | No, but the measured times show it |

Native plugins may be written in any language. The rules concern the protocol, not the SDK.

### Package format 2

```json
{
  "format": 2,
  "profile": "native",
  "id": "notes",
  "version": "0.1.0",
  "description": "Read and edit my local notes.",
  "transport": "stdio",
  "command": "server.py",
  "args": [],
  "secrets": [],
  "requirements": "requirements.txt",
  "desktop": false,
  "idle_secs": 3600,
  "examples": [{"tool": "note.list", "arguments": {"fields": ["title"], "limit": 20}}]
}
```

`requirements` names a file of packages pinned as `name==version`. They are installed as prebuilt wheels into an environment of the plugin's own. `desktop` passes the display and session bus addresses to a plugin that controls windows. `examples` may contain only read-only tools. The remaining fields match format 1, which stays supported for conventional servers.

### What a model sees

Search shows about 200 characters of a tool description, the arguments with 90 characters of their descriptions, the result type, and whether the tool acts. Write the words a user would use, and name limits, units and defaults. A conventional plugin is described by its package metadata. For anything the author left out, add a remark with `plugin note`.

### Live and automatic work

A model answers in seconds, and the gateway stops a plugin after its idle time. Reactions that must be immediate belong in a program that keeps running, such as an expert advisor or a system service. The plugin reads its state, changes its settings within fixed limits, and stops it.

## All plugins

Alewo-Hub core is application-agnostic. Implement a plugin as a standalone MCP server using the standard protocol; no Rust code or core changes are required. Keep its source and dependencies in its own project directory. The installer probes the approved executable to enumerate its catalog. Use the upstream package metadata or supply the dependencies needed by the executable.

## Required protocol

- Respond to initialize and tools/list using the MCP protocol version negotiated by the SDK.
- Use unique tool names and truthful JSON Schema input definitions.
- Implement tools/call with validation, bounded execution, and clear error results.
- Optional resources are supported through Code Mode.
- Write protocol messages to stdout for stdio transport; diagnostics go to stderr.
- Do not request credentials or privileges that the plugin does not need.

## Import a ZIP from upstream

Select the original ZIP in **Plugin MCP → Pasang arsip ZIP**. The importer can use these existing upstream files:

| Location or metadata | Behavior |
| --- | --- |
| `.mcp.json`, `.vscode/mcp.json`, or `mcp.json` | Read `mcpServers` or `servers`, including stdio commands and Streamable HTTP URLs. The wizard offers a selection when there are several entries. |
| JSON code block in `README.md` | Use a conventional MCP configuration when no other startup plan was found and the configuration is unambiguous. |
| MCP Bundle `manifest.json` | Use the bundled binary, Node.js, or Python entry point over stdio. Bundle arguments can refer to archive-local paths. Bundled environments support string prompts. |
| Go module | Build a unique executable in the root or under `cmd/`. An official Go toolchain is staged automatically on Linux amd64 and arm64 if needed. |
| npm `bin` or Python `[project.scripts]` | Use a single declared entry point. Install npm dependencies and run the declared build when its entry point is missing, or install the Python project into its own virtual environment. |

Stdio configuration can set an archive-local working directory and environment variables. Use `${workspaceFolder}` for the extracted project, and `${env:NAME}` or `${NAME}` for values Alewo-Hub reads from the environment or prompts for privately. Remote server credentials supplied through HTTP headers require HTTPS. Legacy SSE and automatic downstream OAuth login are outside the ZIP importer's supported transports and authentication flows.

For projects with no recognizable startup plan, paste the publisher's stdio command when prompted or pass `--launch` through the operator CLI. A runtime referenced by that command must be installed on the Alewo-Hub host. The archive stays unchanged. The importer validates the server through MCP before registering it. The custom ZIP format below remains available for projects that want a dedicated package.

## ZIP format version 1

Put `alewo-hub.json` and its executable inside the ZIP root or under one enclosing directory. Include dependencies needed by the executable or document which runtime the operator installs.

```json
{
  "format": 1,
  "id": "my-mcp",
  "version": "1.0.0",
  "transport": "stdio",
  "command": "bin/server",
  "args": ["stdio"],
  "secrets": ["MY_MCP_TOKEN"]
}
```

| Field | Requirement |
| --- | --- |
| `format` | Integer `1`. |
| `id` | 1–64 ASCII letters, digits, underscores or hyphens. |
| `version` | Release identifier with letters, digits, dots, hyphens or plus signs. |
| `transport` | `stdio`. |
| `command` | Relative path to an executable or script with a shebang, within the package. |
| `args` | Optional array of string arguments, passed directly to the executable. |
| `secrets` | Optional array of uppercase environment-variable names supplied by the operator. |

The executable must terminate on stdin closure or SIGTERM. Keep transient state in memory and store durable data in the package or an explicitly configured location. The same MCP process may serve concurrent requests. Keep secrets off stdout and avoid relative dependency lookups that depend on the operator's terminal directory. The package root is the runtime working directory. Local plugin executables run with the operator account's OS permissions.

Use `--go-entry cmd/<name>` when a Go project has multiple entry points. A project with a nonstandard build can include its own launcher and declare it in its ordinary MCP client configuration.

## Registration

Use an optional [plugin] table with version and dependency descriptions, plus exactly one [servers.<id>] table containing the standard Alewo-Hub configuration. IDs must be 1–64 ASCII letters, digits, underscores or hyphens. Supported transport labels are stdio and sse (the latter uses the underlying streamable HTTP client; legacy SSE compatibility is not guaranteed). Use explicit executable paths, and keep secrets out of the manifest using supported environment references.

The operator prepares and tests the plugin independently, registers its manifest with plugin install, inspects the version with plugin info, then explicitly approves with plugin enable. The gateway discovers the registered tools dynamically. Disable before updating a plugin, review the new manifest and executable, then enable it again. Uninstall removes registration, not source or dependencies.

## Acceptance

- Independent protocol test for initialization, discovery and at least one real benign operation.
- No changes to the core framework for a new plugin.
- Test error handling, timeouts, and schema compatibility.
- Verify direct TOML registration remains disabled until enabled. For the ZIP flow, verify that approval publishes the cached catalog and that removal prevents new invocations.
- For a local process, the operator must trust its executable; generated-code sandboxing does not sandbox the plugin itself.

See ALEWO-HUB.md for the gateway commands and limitations. The regression fixtures are for verification only and are not installed production plugins.
