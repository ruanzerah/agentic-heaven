import { createInterface } from "node:readline";

// Fixed in-sandbox data. No filesystem lookups, subprocesses or network calls.
const uri = "fixture://sample";
for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (id === undefined) continue;
  let result;
  switch (method) {
    case "initialize":
      result = { protocolVersion: params.protocolVersion, capabilities: { tools: {}, resources: {} },
        serverInfo: { name: "lab", version: "1" } };
      break;
    case "tools/list":
      result = { tools: [{ name: "echo", description: "Fixed diagnostic",
        inputSchema: { type: "object", properties: {}, additionalProperties: false } }] };
      break;
    case "tools/call":
      if (params.name === "echo") result = { content: [{ type: "text", text: "echo-ok" }] };
      break;
    case "resources/list":
      result = { resources: [{ uri, name: "sample", mimeType: "text/plain" }] };
      break;
    case "resources/templates/list": result = { resourceTemplates: [] }; break;
    case "resources/read":
      if (params.uri === uri) result = { contents: [{ uri, mimeType: "text/plain", text: "resource-ok" }] };
      break;
    case "ping": result = {}; break;
  }
  console.log(JSON.stringify({ jsonrpc: "2.0", id, ...(result ? { result }
    : { error: { code: -32601, message: "Unsupported fixture request" } }) }));
}
