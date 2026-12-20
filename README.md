# Alewo-Hub

One address for all your MCP servers. The model sees two tools, however many are installed.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/workflow-dark.svg">
  <img alt="The client describes a need to search and receives matching tools with their arguments. It sends one script to execute, which calls the plugins. Their full data is filtered inside Alewo-Hub, and only the answer returns to the client." src="assets/workflow-light.svg">
</picture>

## Fewer tokens

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/tokens-dark.svg">
  <img alt="With 4,500 tools the model reads 807 tokens through Alewo-Hub instead of 2,007,019. One complete task with a 38-tool browser plugin costs 1,012 tokens through Alewo-Hub, 3,094 directly with a script, and 8,361 directly when the model reads the page." src="assets/tokens-light.svg">
</picture>

## Less memory

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/memory-dark.svg">
  <img alt="The gateway uses 41 MiB with 4,500 tools and 68 MiB with 9,000. A plugin starts on its first call, is shared by all clients, and stops after one hour without use." src="assets/memory-light.svg">
</picture>

## Advantages

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/advantages-dark.svg">
  <img alt="One address for every client, everyday search in English and Indonesian, fewer round trips, sandboxed scripts, online access with your own password, and existing MCP servers as plugins. Exact tool lookup takes 0.3 ms, search in 4,500 tools 11 ms and a sandboxed call 18 ms. 900 automated tests passed." src="assets/advantages-light.svg">
</picture>

## Adding a plugin

Alewo-Hub starts without plugins. You choose what to add.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/add-plugin-dark.svg">
  <img alt="A plugin is built from a description with create-mcp or taken from an existing MCP server as a ZIP. Alewo-Hub shows the plan, you approve it, and search explains the installed plugin to every client." src="assets/add-plugin-light.svg">
</picture>

## Start

```sh
./install.sh
```

Linux with Python 3.11 or newer. `alewo-hub doctor` checks an installation.

After the installation, one command starts everything and one stops it:

```sh
./start-server.sh   # gateway, Claude Code and Codex connected, public HTTPS endpoint printed
./stop-server.sh    # closes the public endpoint and the gateway
```

[Operator guide](ALEWO-HUB.md) · [Plugin SDK](PLUGIN-SDK.md) · [Architecture](ARCHITECTURE.md) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md)

## License

Modified by Alewo. Distributed under the [Functional Source License 1.1 ALv2](LICENSE). See [NOTICE](NOTICE) for its origin.
