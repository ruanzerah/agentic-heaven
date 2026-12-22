export default function parity(pi) {
  pi.registerProvider("fixture", {
    baseUrl: "http://127.0.0.1:1/v1", apiKey: "fixture", api: "openai-completions",
    models: [{ id: "local", name: "local", reasoning: true, input: ["text"],
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow: 65536, maxTokens: 4096 }],
  });
  pi.on("session_start", (_event, ctx) => ctx.ui.notify("started", "info"));
  pi.registerCommand("lab-id", {
    description: "Echo the local fixture argument without inference",
    handler: async (args, ctx) => ctx.ui.notify(`command:${args}`, "info"),
  });
}
