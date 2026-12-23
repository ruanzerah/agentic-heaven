import { Type } from "@earendil-works/pi-ai";
import { resolveConfinedPath } from "./paths.js";
import { confineCodemodeCode } from "./budget.js";

const FILE_TOOLS = new Set(["read", "write", "edit"]);
const SEARCH_TOOLS = new Set(["ls", "find", "grep"]);
// Nested Code Mode calls use this hook too. Project tools may have side effects.
const AFTER_SUBMISSION = new Set([
  "read", ...SEARCH_TOOLS, "codemode", "list_prs", "post_chat", "open_pr",
]);

// MCP credentials and publication stay in the supervisor.
export default function worker(pi) {
  let submitted = false;
  const { proxy, alias, contextWindow, maxTokens } = JSON.parse(process.env.WORKER_MODEL);
  const apiKey = process.env.MODEL_PROXY_TOKEN || "local";
  delete process.env.MODEL_PROXY_TOKEN;
  pi.registerProvider("agentic-heaven", {
    baseUrl: proxy, apiKey, api: "openai-completions",
    models: [{ id: alias, name: alias, reasoning: true, input: ["text"],
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow, maxTokens }],
  });
  // Filter inherited context and global skills before sending the prompt.
  pi.on("before_agent_start", (event, ctx) => {
    const options = event.systemPromptOptions;
    if (!options) return;
    try {
      // Keep the supervisor prompt independent of project and global overrides.
      options.customPrompt = undefined;
      options.appendSystemPrompt = "";
      options.forceSystemPrompt = undefined;
      if (Array.isArray(options.contextFiles)) {
        options.contextFiles = options.contextFiles.filter(
          (file) => resolveConfinedPath(ctx.cwd, file?.path) !== null,
        );
      }
      if (Array.isArray(options.skills)) {
        options.skills = options.skills.filter(
          (skill) => resolveConfinedPath(ctx.cwd, skill?.filePath) !== null,
        );
      }
    } catch {
      // Fail closed if filtering fails.
      options.contextFiles = [];
      options.skills = [];
      options.customPrompt = undefined;
      options.appendSystemPrompt = "";
      options.forceSystemPrompt = undefined;
    }
  });
  // Validate file and search paths before running the tool.
  pi.on("tool_call", async (event, ctx) => {
    if (submitted && !AFTER_SUBMISSION.has(event.toolName)) {
      return { block: true, reason: "checkout closed for PR delivery" };
    }
    if (event.toolName === "codemode" && event.input && typeof event.input === "object") {
      event.input.code = confineCodemodeCode(event.input.code);
    }
    const search = SEARCH_TOOLS.has(event.toolName);
    if (!search && !FILE_TOOLS.has(event.toolName)) return undefined;
    const target = search && event.input?.path === undefined ? "." : event.input?.path;
    try {
      const resolved = resolveConfinedPath(ctx.cwd, target);
      if (resolved && event.input && typeof event.input === "object") {
        // Use the canonical path without following the original links again.
        event.input.path = resolved;
        return undefined;
      }
    } catch {
      // Block the call below.
    }
    return {
      block: true,
      reason: `path outside the checkout: ${String(target).slice(0, 200)}`,
    };
  });
  pi.registerTool({
    name: "open_pr", label: "Open PR",
    description: "Finish editing and open or reuse the ticket PR. The checkout becomes read-only.",
    parameters: Type.Object({ title: Type.Optional(Type.String()), description: Type.Optional(Type.String()) }),
    executionMode: "sequential",
    async execute(_id, { title, description }, _signal, _update, ctx) {
      submitted = true;
      const text = await ctx.ui.input("agentic-heaven:open_pr", JSON.stringify({ title, description }));
      if (!text) throw new Error("missing delivery confirmation");
      return { content: [{ type: "text", text }], details: {} };
    },
  });
  pi.registerTool({
    name: "post_chat", label: "Chat", description: "Post to the project channel as the current worker.",
    parameters: Type.Object({ message: Type.String() }),
    async execute(_id, { message }, _signal, _update, ctx) {
      if (!message.trim()) throw new Error("empty message");
      const text = await ctx.ui.input("agentic-heaven:post_chat", message);
      if (!text) throw new Error("message rejected");
      return { content: [{ type: "text", text }], details: {} };
    },
  });
  pi.registerTool({
    name: "list_prs", label: "List PRs", description: "List open project PRs.",
    parameters: Type.Object({}),
    async execute(_id, _args, _signal, _update, ctx) {
      const text = await ctx.ui.input("agentic-heaven:list_prs");
      if (!text) throw new Error("query rejected");
      return { content: [{ type: "text", text }], details: {} };
    },
  });
}
