// @prompt  Use the fluent server proxy API to call tools across servers
// @features alewo.server() proxy API
// @output  Combined results from multiple servers
// @servers lookup, github

async () => {
  // Fluent API: alewo.server("name").category.tool(args)
  const codeSearch = await alewo.server("lookup").symbols.find({
    pattern: "handleRequest",
    limit: 3,
  });

  // Chain to another server
  const issues = await alewo.server("github").issues.list({
    repo: "modelcontextprotocol/servers",
    state: "open",
    limit: 5,
  });

  return {
    symbols_found: codeSearch.symbols ? codeSearch.symbols.length : 0,
    open_issues: issues.issues ? issues.issues.length : 0,
  };
};
