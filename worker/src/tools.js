import { defineExtension, defineTool, section } from "@earendil-works/pi-durable";
import { obj, opt, str } from "@earendil-works/pi-schema";
import { ensurePullRequest, buildPrPayload } from "./pr.js";
import { truncateText } from "./prompt.js";
import { errorCode } from "./errors.js";

function toolErrorOutput(prefix, error) {
  const code = errorCode(error);
  const message = error?.message ?? String(error);
  const text = JSON.stringify({ code: code ?? "tool_error", message: `${prefix}: ${message}` });
  return { output: [{ type: "text", text }], isError: true };
}

export function createWorkerToolsExtension({
  mcp,
  job,
  checkoutDir,
  home,
  workspaceRoot,
  sharedRoot = workspaceRoot,
  projectId,
  systemPrompt,
  onPrOpened,
  logger,
}) {
  const openPrTool = defineTool({
    name: "open_pr",
    description:
      "Commita todas as mudancas do checkout atual e abre (ou reutiliza) a PR interna do ticket na branch de trabalho. Argumentos opcionais: title e description.",
    parameters: obj({
      title: opt(str({ description: "Titulo da PR (opcional)" })),
      description: opt(str({ description: "Descricao da PR (opcional)" })),
    }),
    executionMode: "sequential",
    async execute(args) {
      try {
        const result = await ensurePullRequest({
          mcp,
          job,
          checkoutDir,
          home,
          sharedRoot,
          projectId,
          title: typeof args?.title === "string" ? args.title : undefined,
          description:
            typeof args?.description === "string" ? args.description : undefined,
          logger,
        });
        if (onPrOpened && result?.pr) {
          try {
            onPrOpened(result.pr);
          } catch (error) {
            logger?.warn("falha ao persistir pr_id no state", {
              ticket_id: job.ticket_id,
              error: error.message,
            });
          }
        }
        const payload = {
          status: result.status,
          pr_id: result.pr?.pr_id,
          pr_url: result.pr?.github_pr_url ?? null,
          branch: job.branch,
          ticket_id: job.ticket_id,
        };
        return {
          output: [{ type: "text", text: JSON.stringify(payload) }],
          details: payload,
        };
      } catch (error) {
        return toolErrorOutput("open_pr falhou", error);
      }
    },
  });

  const postChatTool = defineTool({
    name: "post_chat",
    description:
      "Publica uma mensagem curta no canal do projeto como o agente worker atual.",
    parameters: obj({
      message: str({ description: "Mensagem para o canal do projeto" }),
    }),
    async execute(args) {
      try {
        const message = truncateText(String(args?.message ?? "").trim(), 20_000);
        if (!message) {
          return {
            output: [{ type: "text", text: JSON.stringify({ code: "invalid_args", message: "message vazio" }) }],
            isError: true,
          };
        }
        const result = await mcp.callTool("post_chat", {
          project_id: job.project_id,
          sender: job.agent_id,
          message,
        });
        const payload = {
          sent: true,
          message_id: result?.message_id ?? null,
          sender: job.agent_id,
        };
        return {
          output: [{ type: "text", text: JSON.stringify(payload) }],
          details: payload,
        };
      } catch (error) {
        return toolErrorOutput("post_chat falhou", error);
      }
    },
  });

  return defineExtension({
    name: "worker-tools",
    sections: [section("worker", () => systemPrompt)],
    tools: [openPrTool, postChatTool],
  });
}

export function createDefaultPrDescription(job) {
  return buildPrPayload(job.ticket, "").description;
}
