import { createServer } from "node:http";
import { once } from "node:events";
import { existsSync } from "node:fs";
import { Type } from "@earendil-works/pi-ai";

const contentText = value => typeof value === "string" ? value
  : Array.isArray(value) ? value.map(part => part?.text ?? "").join("") : "";

// Each bwrap instance has its own loopback and /tmp. No credentials or remote models.
export default async function fixture(pi) {
  if (existsSync("/mcp.mjs")) {
    pi.registerMcpServer("lab", { command: "/usr/bin/node", args: ["/mcp.mjs"], exposure: "direct" });
  }
  pi.registerTool({
    name: "lab_diagnostic", label: "Diagnostic", description: "Local diagnostic",
    parameters: Type.Object({}), exposure: "deferred",
    async execute() {
      return { content: [{ type: "text", text: "discovered-ok" }], details: {} };
    },
  });
  const server = createServer(async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    const { messages, tools } = JSON.parse(body);
    const label = contentText(messages.find(m => m.role === "user")?.content);
    if (!["alpha", "beta", "crash", "bridge", "context", "mcp", "repeat"].includes(label)) return res.writeHead(400).end();
    const toolNames = tools.map(t => t.function.name);
    const mcpTools = ["mcp__lab__echo", "list_mcp_resources", "list_mcp_resource_templates", "read_mcp_resource"];
    const hasAllMcp = mcpTools.every(name => toolNames.includes(name));
    const hasAnyMcp = mcpTools.some(name => toolNames.includes(name));
    if (label === "mcp" ? !hasAllMcp : hasAnyMcp) {
      return res.writeHead(400).end(`unexpected MCP exposure for ${label}: ${JSON.stringify(toolNames)}`);
    }
    if (label === "context") {
      const system = contentText(messages.find(m => m.role === "system")?.content);
      const required = ['path="/trial/AGENTS.md"', "LAB_CONTEXT_MARKER", "<name>sample</name>",
        "Lab project skill marker", "<location>/trial/.pi/skills/sample/SKILL.md</location>"];
      const missing = required.filter(marker => !system.includes(marker));
      if (missing.length || system.includes("BODY_MARKER")) {
        return res.writeHead(400).end(`unexpected context prompt: missing=${JSON.stringify(missing)} body=${system.includes("BODY_MARKER")}`);
      }
    }
    const path = "sample.txt";
    const calls = label === "context" ? [] : label === "repeat" ? [
      ["codemode", { code: 'return "constant-ok"' }],
      ["codemode", { code: 'return "constant-ok"' }],
      ["codemode", { code: 'await tools.write({path:"sample.txt",content:"read-ok\\n"});return await tools.read({path:"sample.txt"})' }],
    ] : label === "mcp" ? [
      ["mcp__lab__echo", {}],
      ["list_mcp_resources", { server: "lab" }],
      ["read_mcp_resource", { server: "lab", uri: "fixture://sample" }],
    ] : label === "bridge" ? [["lab_effect", {}]] : label === "crash"
      ? [["bash", { command: "printf once >> /trial/effect && echo effect-written && sleep 60" }]]
      : [
          ["write", { path, content: "initial\n" }],
          ["edit", { path, edits: [{ oldText: "initial", newText: `done-${label}` }] }],
          ["read", { path }],
          ["find", { pattern: "*.txt" }],
          ["ls", { path: "." }],
          ["grep", { pattern: "done-", path }],
          ["bash", { command: "cat sample.txt" }],
          ["tool_search", { query: "diagnostic" }],
          ["lab_diagnostic", {}],
          ["codemode", { code: 'return await tools.read({path:"sample.txt"})' }],
        ];
    const index = messages.filter(m => m.role === "tool").length;
    const exposed = tools.some(t => t.function.name === "lab_diagnostic");
    if (exposed !== (index >= 8)) {
      return res.writeHead(400).end(`unexpected tool exposure: turn=${index}, result=${JSON.stringify(messages.at(-1)).slice(0,300)}`);
    }
    const id = `chatcmpl-${index}`;
    res.writeHead(200, { "Content-Type": "text/event-stream" });
    function emit(delta, finish_reason = null) {
      const data = { id, object: "chat.completion.chunk", created: 1, model: "local",
        choices: [{ index: 0, delta, finish_reason }] };
      res.write(`data: ${JSON.stringify(data)}\n\n`);
    }
    emit({ role: "assistant" });
    if (calls[index]) {
      const [name, args] = calls[index];
      emit({ tool_calls: [{ index: 0, id: `call_${index}`, type: "function",
        function: { name, arguments: JSON.stringify(args) } }] });
      emit({}, "tool_calls");
    } else {
      emit({ content: "Done: " });
      emit({ content: label });
      emit({}, "stop");
    }
    res.end("data: [DONE]\n\n");
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  pi.registerProvider("fixture", {
    baseUrl: `http://127.0.0.1:${server.address().port}/v1`, apiKey: "fixture",
    api: "openai-completions",
    models: [{ id: "local", name: "local", reasoning: false, input: ["text"],
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow: 65536, maxTokens: 4096 }],
  });
  pi.on("agent_end", (_event, ctx) => {
    const { user, system } = process.cpuUsage();
    ctx.ui.notify(`rss:${process.memoryUsage().rss}`, "info");
    ctx.ui.notify(`cpu:${Math.round((user + system) / 1000)}`, "info");
  });
}
