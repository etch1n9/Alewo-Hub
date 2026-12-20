# Changelog

All notable changes to Alewo-Hub will be documented in this file.

## [Unreleased]

### Added

- `start-server.sh` and `stop-server.sh`, with the command `up`: one step starts the gateway, connects Claude Code and Codex on this device and opens the public endpoint. A gateway running without public access is restarted.
- `/alewo-hub start` does the same from Claude Code and Codex, and `/alewo-hub stop` closes everything.

## [1.1.0] - 2026-12-19

### Added

- Alewo Native plugins: package format 2, a dependency-free Python SDK, and `plugin new`, `check` and `pack`. Conventional MCP servers are installed as before.
- `/alewo-hub create-mcp <description>` and `/alewo-hub do <task>`, plus commands for tools, plugins, diagnosis and public access.
- `plugin update` replaces a plugin. The installed version keeps working until the new one has been built and started, and stays if that fails.
- `doctor`, `logs`, `tools`, `run`, `online`, `offline`, `password` and `revoke`.

- Search understands everyday wording in English and Indonesian, ranks the results, and shows the arguments of the best tools, so most calls need one search. An empty query lists the plugins, and a plugin ID lists its tools.
- The first message to a client says what each plugin is for, within a fixed size. Before, a model saw only the number of tools and looked for other ways to do the task.
- `plugin note` adds a short remark to a tool, shown with it in search to local and remote clients. `plugin notes` reports what is still unclear.

### Changed

- The framework no longer contains rules for particular plugins. Every plugin, whatever its source, is installed through the same general formats.
- A search path is `server/tool`, the two names used by `alewo.callTool`. The older `server/category/tool` still works as a query. `description_truncated` is gone; shortened text ends with an ellipsis.

### Fixed

- A plugin that ignored the request to stop could keep running if its supervisor was killed at the same moment. A guard process now stops it and its children. Installed plugins receive the new supervisor with the next plugin command.
- Searches such as "open a web page" found nothing unless every word appeared in a description.
- The instructions and type definitions described the result of `alewo.parallel` as an array. It is an object with `results`, `errors` and `aborted`.
- The description of a native plugin was dropped during installation.
- `setup` finds the binaries of an extracted release.
- New installations allow one script 60 seconds and 200 calls. Five seconds was too short for plugins that start a browser or load pages.
- Going online no longer fails on networks whose resolver remembers that a new public name did not exist yet. The name is checked through DNS over HTTPS.
- `status`, `plugin list`, `offline` and `stop` no longer wait for a running plugin installation. Other commands say that they cannot run yet.
- A failed tool call reports its message once. Advice to check the parameters appears only when the failure concerns them.

### Security

- Registrations and wrong passwords are limited per remote address. One sender can no longer block sign-in for everybody else, and abandoned registrations make room for new ones.
- The sign-in page names the application that asks for access.
- The gateway and the tunnel connector receive only the environment variables they need. Shell variables, which often hold credentials, are no longer inherited.
- The gateway log is readable only by its owner.
- Released binaries no longer contain the folder names of the person who built them.
- Update `serde_json`, `rustls`, `rustls-webpki`, `url`, `tokio`, `rustix` and `webpki-root-certs` to releases without known vulnerabilities.

## [1.0.0] - 2026-12-19

### Changed

- The JavaScript API object is `alewo` (`alewo.callTool`, `alewo.parallel`, `alewo.readResource`, `alewo.stash`), the configuration file is `alewo.toml`, environment variables use the `ALEWO_` prefix, and crates use the `alewo-` prefix. Earlier names are not accepted.
- New installations reuse warm sandbox workers during activity and keep none while idle.

### Performance

- Tool schemas are stored as compact JSON text, and memory freed by a catalog load or an expired result is returned to the system. With 4,500 tools the gateway uses 41 MiB instead of 117 MiB.
- Tool names are shared by all executions of a catalog generation instead of being copied for every call.

### Fixed

- Bursts above the concurrency limit wait for a free slot, up to the execution timeout, instead of failing immediately.
- Unfinished results that nobody has read for 60 seconds no longer block new large results.
- Connecting Codex from the installer waits up to three minutes for a cold start instead of failing after 12 seconds.
