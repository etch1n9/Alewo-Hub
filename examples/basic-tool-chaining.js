// @prompt  Chain two tool calls: find symbols then get details
// @features alewo.callTool, manifest
// @output  JSON array of symbol details
// @servers lookup (or any server with find_symbols/get_symbol tools)

async () => {
  // Step 1: Find all exported functions
  const symbols = await alewo.callTool("lookup", "find_symbols", {
    pattern: "export function",
    limit: 5,
  });

  // Step 2: Get details for each symbol found
  const details = [];
  for (const sym of symbols.symbols || []) {
    const detail = await alewo.callTool("lookup", "get_symbol", {
      name: sym.name,
      file: sym.file,
    });
    details.push(detail);
  }

  return details;
};
