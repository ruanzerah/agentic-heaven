import { createHash } from "node:crypto";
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
      "Commits all changes in the current checkout and opens (or reuses) the ticket's internal PR on the work branch. Optional arguments: title and description.",
    parameters: obj({
      title: opt(str({ description: "PR title (optional)" })),
      description: opt(str({ description: "PR description (optional)" })),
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
            logger?.warn("failed to persist pr_id in state", {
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
        return toolErrorOutput("open_pr failed", error);
      }
    },
  });

  const postChatTool = defineTool({
    name: "post_chat",
    description:
      "Posts a short message to the project channel as the current worker agent.",
    parameters: obj({
      message: str({ description: "Message for the project channel" }),
    }),
    replay: "safe",
    async execute(args, api) {
      try {
        const message = truncateText(String(args?.message ?? "").trim(), 20_000);
        if (!message) {
          return {
            output: [{ type: "text", text: JSON.stringify({ code: "invalid_args", message: "empty message" }) }],
            isError: true,
          };
        }
        const callId = typeof api?.callId === "string" ? api.callId : "";
        if (!callId) throw new Error("missing durable call id");
        const requestId = `q-chat:${createHash("sha256").update(callId).digest("hex")}`;
        const result = await mcp.callTool("post_chat", {
          project_id: job.project_id,
          sender: job.agent_id,
          message,
          request_id: requestId,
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
        return toolErrorOutput("post_chat failed", error);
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
