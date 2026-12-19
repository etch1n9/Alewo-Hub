# Security

## Reporting Vulnerabilities

Use GitHub private vulnerability reporting if it is available for this repository, or contact the maintainers privately. Include the affected version, configuration, impact, and enough detail to reproduce the issue. Remove credentials and private data from the report.

## Threat Model

### Trust Boundaries

```
  LLM (untrusted code author)
       │
       ▼
  Alewo-Hub Gateway (trust boundary 1: AST + V8 sandbox)
       │
       ▼
  Downstream MCP Servers (trust boundary 2: credential isolation)
       │
       ▼
  Backend APIs (databases, SaaS, etc.)
```

### Attacker Profiles

| Profile | Goal | Mitigations |
|---------|------|------------|
| Malicious LLM output | Escape sandbox, exfiltrate data | AST validator, V8 isolation, no fs/net/env, error redaction |
| Prompt injection via tool results | Hijack LLM behavior via poisoned tool output | Manifest sanitization, content size limits, typed errors |
| Cross-server data exfiltration | Move data between isolated server groups | Group isolation (strict mode), stash group scoping |
| Denial of service | Exhaust resources | Timeouts, heap caps, concurrency limits, circuit breakers |
| Credential theft | Extract API tokens from config | Opaque bindings, env var expansion (never in sandbox), worker env clearing |

### Data Exfiltration Analysis

The sandbox has **no direct exfiltration channels**:
- No filesystem access (no `fs`, `Deno.readFile`, etc.)
- No network access (no `fetch`, `XMLHttpRequest`, `WebSocket`)
- No environment access (no `process.env`, `Deno.env`)
- No module loading (no `import()`, `require()`, `eval()`)
- Return values go only to the MCP client (the LLM) — not to external endpoints

The only data flow is: **sandbox → alewo.callTool() → downstream server → response → sandbox → return to LLM**. Group isolation policies can restrict which servers participate in a single execution.

### Non-Protections

Alewo-Hub does NOT protect against:
- A compromised downstream MCP server returning malicious data
- The LLM itself deciding to misuse legitimate tool calls
- Side-channel attacks on the V8 engine (Spectre, etc.)
- Physical access to the host machine

## Defense-in-Depth Layers

| # | Layer | What It Prevents | Default |
|---|-------|-----------------|-------------------|
| 1 | AST Validator | import/require/eval/Deno/process before V8 runs | Yes |
| 2 | V8 Bootstrap | eval/Function constructor removal at runtime | Yes |
| 3 | V8 Isolate | No fs/net/env, fresh per call, memory-isolated | Yes |
| 4 | API Boundary | Opaque bindings, arg validation, rate limits | Yes |
| 5 | Manifest Sanitization | Tool metadata sanitized before exposure | Yes |
| 6 | Typed Errors | Structured errors with fuzzy matching | Yes |
| 7 | Content Size Limits | OOM prevention for text/binary responses | Yes |
| 8 | Resource Validation | URI scheme blocklist, path traversal, null bytes | Yes |
| 9 | Session Stash | Key validation, size limits, TTL, group isolation | Yes |
| 10 | Parallel Execution | Bounded concurrency, shared rate limit | Yes |
| 11 | Error Redaction | URLs, IPs, paths, credentials stripped from errors | Yes |
| 12 | Resource Limits | Timeout, heap cap, output size, concurrency cap | Yes |
| 13 | Header Security | Sensitive headers stripped on plain HTTP | Yes |
| 14 | Per-Server Timeouts | Individual timeout per downstream server | Yes |
| 15 | Circuit Breakers | Cascade failure prevention | Yes |
| 16 | Server Groups | Cross-server data flow isolation | Opt-in |
| 17 | Process Isolation | Child process, clean env, kill-on-timeout | Yes |
| 18 | Worker Pool | Health checks, idle reaping, typed IPC errors | Yes |
| 19 | Binary Security | Absolute paths, permission checks, no PATH fallback | Yes |
| 20 | IPC Protocol | Length-delimited JSON, size limits, desync prevention | Yes |
| 21 | Audit Logging | Code hash, tool calls, duration, outcome logging | Yes |

## Execution and access boundaries

Generated JavaScript runs with an AST validator, V8 isolation, and a restricted tool interface. Child-process execution adds process-level isolation. Installed MCP plugins run as trusted programs under the gateway owner's operating-system account.

The public endpoint uses browser password authorization with OAuth PKCE. The gateway stores a salted password hash and hashed authorization grants in its private state directory. Treat the selected relay as a trusted intermediary for public traffic and keep the server state directory private.

Unauthenticated requests are limited per remote address, as reported by the tunnel edge, and in total. Abandoned registrations are evicted before they can fill the table. The sign-in page names the application that asks for access: enter the password only when you started the connection yourself. `alewo-hub revoke` signs out every remote client, and `alewo-hub password` also changes the password.

A signed-in remote client can use every enabled plugin with the permissions of the gateway owner. Use a long, unique password, and run `alewo-hub offline` when public access is not needed.

## Configuration Hardening Checklist

- [ ] Keep `execution_mode = "child_process"` for process-level isolation
- [ ] Set `chmod 600 alewo.toml` to protect secrets
- [ ] Enable `circuit_breaker = true` on all servers
- [ ] Configure server groups with `isolation = "strict"` for sensitive servers
- [ ] Set reasonable `timeout_secs` on all servers (15-60s)
- [ ] Configure stash limits (`max_keys`, `max_total_size_mb`) to prevent abuse
- [ ] Enable worker pool for production (`[sandbox.pool] enabled = true`)
- [ ] Set `max_concurrent` to limit parallel sandbox executions
- [ ] Review `alewo.toml.example.production` for a complete hardened config

## Security Testing

Run the full security test suite:

```bash
# All tests including security integration tests
cargo test --workspace

# AST validator bypass tests specifically
cargo test -p alewo-sandbox ast_

# Security integration tests (child process mode)
cargo test -p alewo-sandbox --test security_integration

# Example validation (ensures examples don't contain banned patterns)
cargo test -p alewo-sandbox --test example_validation
```

## Known Limitations

- **V8 engine vulnerabilities**: Alewo-Hub inherits any V8 security issues. Keep `deno_core` updated.
- **Process isolation is not an OS sandbox**: Workers run as the invoking user. Environment clearing and separate processes reduce exposure, but a compromised V8 engine is not constrained by filesystem or network policies at the operating-system level. Use a restricted account or container when stronger host isolation is needed.
- **Timing side channels**: No protection against timing-based information leakage between tool calls.
- **Resource exhaustion**: While limits exist, a determined attacker with many concurrent sessions could still cause load. Rate limiting at the MCP client level is recommended.
- **No sandboxing of downstream servers**: Alewo-Hub trusts that downstream MCP servers behave correctly. A compromised server could return malicious data.
