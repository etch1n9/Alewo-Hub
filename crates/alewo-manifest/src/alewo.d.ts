/**
 * Alewo-Hub Code Mode Gateway — TypeScript Definitions
 *
 * These type definitions describe the APIs available inside the V8 sandbox.
 * Code submitted to `execute()` and `search()` runs in this environment.
 *
 * **Truncation:** Results exceeding 24,000 bytes are truncated.
 * Large successful results are returned as pages with _result_id, _next_offset and _encoding.
 * Retrieve remaining pages with search query "@result ID OFFSET". Array items are complete; UTF-8 JSON text fragments must be concatenated before parsing. Errors may be truncated.
 */

/** Result of calling a tool on a downstream MCP server. */
type ToolResult = Record<string, unknown>;

/** Result of reading a resource from a downstream MCP server. */
type ResourceResult = Record<string, unknown>;

/** Options for alewo.stash.put(). */
interface StashPutOptions {
  /** Time-to-live in seconds. Omit for default TTL. */
  ttl?: number;
}

/** A call for alewo.parallel(), which also accepts the plain async function. */
interface ParallelCall {
  /** The async function to execute. */
  fn: () => Promise<unknown>;
}

/** Outcome of alewo.parallel(). */
interface ParallelOutcome {
  /** One entry per call in the same order; null where the call failed. */
  results: unknown[];
  errors: { index: number; error: string }[];
  /** True when failFast stopped the remaining calls. */
  aborted: boolean;
}

/** Options for alewo.parallel(). */
interface ParallelOptions {
  /** Maximum concurrent calls (capped at server-configured limit). */
  concurrency?: number;
  /** Stop starting new calls after the first failure. */
  failFast?: boolean;
}

/** Session-scoped key-value store. */
interface AlewoStash {
  /**
   * Store a value.
   * @example await alewo.stash.put("cache-key", {data: [1,2,3]}, {ttl: 3600})
   */
  put(key: string, value: unknown, options?: StashPutOptions): Promise<{ ok: boolean }>;

  /**
   * Retrieve a value. Returns null if not found or expired.
   * @example const val = await alewo.stash.get("cache-key")
   */
  get(key: string): Promise<unknown | null>;

  /**
   * Delete a value. Returns whether the key existed.
   * @example await alewo.stash.delete("cache-key")
   */
  delete(key: string): Promise<{ deleted: boolean }>;

  /**
   * List all keys in the current scope.
   * @example const keys = await alewo.stash.keys()
   */
  keys(): Promise<string[]>;
}

/** The alewo global API object available in the sandbox. */
interface Alewo {
  /**
   * Call a tool on a downstream MCP server.
   * @param server - Server name (e.g., "lookup")
   * @param tool - Tool name (e.g., "find_symbols")
   * @param args - Tool arguments object
   * @example const result = await alewo.callTool("lookup", "find_symbols", { pattern: "main" })
   */
  callTool(server: string, tool: string, args?: Record<string, unknown>): Promise<ToolResult>;

  /**
   * Get a server proxy for fluent tool invocation.
   * Access tools via server.category.tool(args).
   * @param name - Server name
   * @example const result = await alewo.server("lookup").ast.parse({ file: "main.rs" })
   */
  server(name: string): Record<string, Record<string, (args?: Record<string, unknown>) => Promise<ToolResult>>>;

  /**
   * Read a resource from a downstream MCP server.
   * @param server - Server name
   * @param uri - Resource URI
   * @example const content = await alewo.readResource("postgres", "file:///logs/app.log")
   */
  readResource(server: string, uri: string): Promise<ResourceResult>;

  /** Session-scoped key-value store. */
  stash: AlewoStash;

  /**
   * Execute multiple async calls with bounded concurrency.
   * @param calls - Array of call descriptors
   * @param options - Concurrency options
   * @example
   * const { results, errors } = await alewo.parallel(
   *   [() => alewo.callTool("s", "t1", {}),
   *    () => alewo.callTool("s", "t2", {})],
   *   { concurrency: 4 }
   * )
   */
  parallel(calls: (ParallelCall | (() => Promise<unknown>))[], options?: ParallelOptions): Promise<ParallelOutcome>;
}

/** Tool definition in the capability manifest. */
interface ManifestTool {
  name: string;
  description: string;
  input_schema?: Record<string, unknown>;
}

/** Category of tools within a server. */
interface ManifestCategory {
  name: string;
  description: string;
  tools: ManifestTool[];
}

/** A connected MCP server in the manifest. */
interface ManifestServer {
  name: string;
  description: string;
  /** Categories keyed by name. Use Object.entries() to iterate. */
  categories: Record<string, ManifestCategory>;
}

/** The capability manifest — available as globalThis.manifest in search(). */
interface Manifest {
  servers: ManifestServer[];
}

declare const alewo: Alewo;
declare const manifest: Manifest;
