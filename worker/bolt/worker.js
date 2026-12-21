import { Type } from "@earendil-works/pi-ai";
import { resolveConfinedPath } from "./paths.js";
import { confineCodemodeCode } from "./budget.js";

const FILE_TOOLS = new Set(["read", "write", "edit"]);
const SEARCH_TOOLS = new Set(["ls", "find", "grep"]);
// Code Mode passa pelo mesmo hook a cada chamada aninhada. Ferramentas de
// projeto, inclusive recursos MCP, podem ter efeitos mesmo quando anunciam leitura.
const AFTER_SUBMISSION = new Set([
  "read", ...SEARCH_TOOLS, "codemode", "list_prs", "post_chat", "open_pr",
]);

// MCP credentials and publication stay in the supervisor.
export default function worker(pi) {
  let submitted = false;
  const { proxy, alias, contextWindow, maxTokens } = JSON.parse(process.env.EXODUS_MODEL);
  pi.registerProvider("exodus", {
    baseUrl: proxy, apiKey: "local", api: "openai-completions",
    models: [{ id: alias, name: alias, reasoning: true, input: ["text"],
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow, maxTokens }],
  });
  // Context files do Pi sobem a arvore de diretorios (e o diretorio global).
  // O agente so pode ver o proprio checkout; remove instrucoes de fora.
  pi.on("before_agent_start", (event, ctx) => {
    const options = event.systemPromptOptions;
    if (!options) return;
    try {
      // SYSTEM.md/APPEND_SYSTEM.md (projeto ou globais) nao podem substituir
      // nem acrescentar o prompt; a politica do supervisor permanece unica.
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
      // Fail-safe: em erro inesperado, nenhuma instrucao externa e enviada.
      options.contextFiles = [];
      options.skills = [];
      options.customPrompt = undefined;
      options.appendSystemPrompt = "";
      options.forceSystemPrompt = undefined;
    }
  });
  // A selecao de ferramentas nao confina caminhos: sem este filtro, read/
  // write/edit aceitam caminhos absolutos, `..` e symlinks fora do checkout.
  // O supervisor entrega apenas o checkout; qualquer escape e bloqueado antes
  // da execucao (fail-safe: erro no filtro tambem bloqueia).
  pi.on("tool_call", async (event, ctx) => {
    if (submitted && !AFTER_SUBMISSION.has(event.toolName)) {
      return { block: true, reason: "checkout fechado para entrega da PR" };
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
        // A ferramenta abre exatamente o caminho canonico validado, sem
        // reatravessar os symlinks/.. que o modelo enviou.
        event.input.path = resolved;
        return undefined;
      }
    } catch {
      // Cai no bloqueio abaixo.
    }
    return {
      block: true,
      reason: `caminho fora do checkout do job: ${String(target).slice(0, 200)}`,
    };
  });
  pi.registerTool({
    name: "open_pr", label: "Abrir PR",
    description: "Finaliza as edições e abre ou reutiliza a PR do ticket. Depois disso o checkout fica somente para leitura.",
    parameters: Type.Object({ title: Type.Optional(Type.String()), description: Type.Optional(Type.String()) }),
    executionMode: "sequential",
    async execute(_id, { title, description }, _signal, _update, ctx) {
      submitted = true;
      const text = await ctx.ui.input("exodus:open_pr", JSON.stringify({ title, description }));
      if (!text) throw new Error("entrega sem confirmação");
      return { content: [{ type: "text", text }], details: {} };
    },
  });
  pi.registerTool({
    name: "post_chat", label: "Chat", description: "Publica uma mensagem no canal do projeto como o worker atual.",
    parameters: Type.Object({ message: Type.String() }),
    async execute(_id, { message }, _signal, _update, ctx) {
      if (!message.trim()) throw new Error("mensagem vazia");
      const text = await ctx.ui.input("exodus:post_chat", message);
      if (!text) throw new Error("envio recusado");
      return { content: [{ type: "text", text }], details: {} };
    },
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
