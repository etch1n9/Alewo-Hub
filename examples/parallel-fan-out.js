// @prompt  Fan out multiple independent tool calls in parallel
// @features alewo.parallel()
// @output  Combined results from parallel execution
// @servers lookup

async () => {
  // alewo.parallel() runs async functions concurrently up to the configured limit.
  // Failed calls leave null in results and are described in errors.
  const { results, errors } = await alewo.parallel([
    { fn: () => alewo.callTool("lookup", "find_symbols", { pattern: "class", limit: 5 }) },
    { fn: () => alewo.callTool("lookup", "find_symbols", { pattern: "interface", limit: 5 }) },
    { fn: () => alewo.callTool("lookup", "find_symbols", { pattern: "enum", limit: 5 }) },
  ], { concurrency: 3 });

  return {
    classes: results[0],
    interfaces: results[1],
    enums: results[2],
    errors,
  };
};
