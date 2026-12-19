import { createModels, createProvider } from "@earendil-works/pi-ai";
import { openAICompletionsApi } from "@earendil-works/pi-ai/api/openai-completions.lazy";

export function createProxyModels({
  proxyUrl,
  alias,
  contextWindow = 128_000,
  maxTokens = 16_384,
}) {
  if (!alias || typeof alias !== "string") {
    throw new Error("model alias ausente");
  }
  const model = {
    id: alias,
    name: alias,
    api: "openai-completions",
    provider: "model-proxy",
    baseUrl: proxyUrl,
    reasoning: true,
    input: ["text"],
    cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    contextWindow,
    maxTokens,
  };
  const provider = createProvider({
    id: "model-proxy",
    name: "Model Proxy",
    auth: {
      apiKey: {
        name: "Model proxy",
        resolve: async () => ({ auth: { apiKey: "local" } }),
      },
    },
    models: [model],
    api: openAICompletionsApi(),
  });
  const models = createModels();
  models.setProvider(provider);
  return models;
}
