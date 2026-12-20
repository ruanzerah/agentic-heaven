import { Type } from "@earendil-works/pi-ai";

// No MCP credentials or second agent loop. Delivery happens after Bolt exits.
export default function worker(pi) {
  const { proxy, alias, contextWindow, maxTokens } = JSON.parse(process.env.EXODUS_MODEL);
  pi.registerProvider("exodus", {
    baseUrl: proxy, apiKey: "local", api: "openai-completions",
    models: [{ id: alias, name: alias, reasoning: true, input: ["text"],
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow, maxTokens }],
  });
  pi.registerTool({
    name: "list_prs", label: "List PRs", description: "Lista PRs abertas do projeto.",
    parameters: Type.Object({}),
    async execute(_id, _args, _signal, _update, ctx) {
      const text = await ctx.ui.input("exodus:list_prs");
      if (!text) throw new Error("consulta recusada");
      return { content: [{ type: "text", text }], details: {} };
    },
  });
}
