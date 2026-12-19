import { OpenBotError } from "./errors.js";
import { OwnerMcpClient } from "./mcp.js";

function requireString(value, field, { min = 1, max = 20000 } = {}) {
  if (typeof value !== "string" || value.trim().length < min || value.length > max) {
    throw new OpenBotError(`${field} invalido`, { code: "validation_error", status: 400 });
  }
  return value.trim();
}

function optionalString(value, field, { max = 200 } = {}) {
  if (value === undefined || value === null || value === "") return undefined;
  if (typeof value !== "string" || value.length > max) {
    throw new OpenBotError(`${field} invalido`, { code: "validation_error", status: 400 });
  }
  return value;
}

/**
 * Adaptador entre a UI mobile (OpenBot) e o control plane MCP. O OpenBot e
 * apenas cliente: nao guarda estado de dominio, nao processa PRs e nao e
 * necessario para tickets/git/control plane continuarem funcionando.
 */
export function validateDecideArgs(args = {}) {
  const approvalIds = args.approval_ids;
  if (
    !Array.isArray(approvalIds) ||
    approvalIds.length === 0 ||
    approvalIds.length > 100 ||
    !approvalIds.every((id) => typeof id === "string" && id.trim() !== "" && id.length <= 64)
  ) {
    throw new OpenBotError("approval_ids invalido", { code: "validation_error", status: 400 });
  }
  const decision = args.decision;
  if (decision !== "approve" && decision !== "reject") {
    throw new OpenBotError('decision deve ser "approve" ou "reject"', {
      code: "validation_error",
      status: 400,
    });
  }
  let note = "";
  if (args.note !== undefined && args.note !== null) {
    if (typeof args.note !== "string" || args.note.length > 4000) {
      throw new OpenBotError("note invalido", { code: "validation_error", status: 400 });
    }
    note = args.note.trim();
  }
  return { approvalIds: approvalIds.map((id) => id.trim()), decision, note };
}

export function createOpenBotAdapter({ mcpClient, projectId, agentId = "owner" }) {
  const mcp = mcpClient instanceof OwnerMcpClient ? mcpClient : new OwnerMcpClient({ client: mcpClient });

  async function call(name, args = {}) {
    return mcp.callTool(name, { project_id: projectId, ...args });
  }

  return {
    projectId,
    agentId,
    async getStatus() {
      const [tickets, prs, approvals, validations, reviewTasks, mergeQueue] =
        await Promise.all([
          call("get_tickets"),
          call("list_prs"),
          call("list_approvals", { status: "pending" }),
          call("list_validations"),
          call("list_review_tasks"),
          call("list_merge_queue"),
        ]);
      const openPrs = Array.isArray(prs) ? prs.filter((pr) => pr.status === "open") : [];
      return {
        project_id: projectId,
        counts: {
          tickets: Array.isArray(tickets) ? tickets.length : 0,
          open_prs: openPrs.length,
          pending_approvals: Array.isArray(approvals) ? approvals.length : 0,
          validations: Array.isArray(validations) ? validations.length : 0,
          review_tasks: Array.isArray(reviewTasks) ? reviewTasks.length : 0,
          merge_queue: Array.isArray(mergeQueue) ? mergeQueue.length : 0,
        },
        tickets: Array.isArray(tickets) ? tickets : [],
        prs: Array.isArray(prs) ? prs : [],
        pending_approvals: Array.isArray(approvals) ? approvals : [],
        validations: Array.isArray(validations) ? validations : [],
        review_tasks: Array.isArray(reviewTasks) ? reviewTasks : [],
        merge_queue: Array.isArray(mergeQueue) ? mergeQueue : [],
      };
    },
    async getTickets(filter) {
      const args = {};
      if (filter && typeof filter === "object") {
        for (const key of ["status", "assignee", "id"]) {
          const value = optionalString(filter[key], key, { max: 128 });
          if (value) args[key] = value;
        }
      }
      const result = await mcp.callTool("get_tickets", {
        project_id: projectId,
        ...(Object.keys(args).length ? { filter: args } : {}),
      });
      return Array.isArray(result) ? result : [];
    },
    async getPrs(status) {
      const value = optionalString(status, "status", { max: 32 });
      return call("list_prs", value ? { status: value } : {});
    },
    async getPrDiff(prId) {
      return call("get_pr_diff", { pr_id: requireString(prId, "pr_id", { max: 64 }) });
    },
    async getChat(sinceId = 0) {
      const since = Number(sinceId);
      if (!Number.isInteger(since) || since < 0) {
        throw new OpenBotError("since_id invalido", { code: "validation_error", status: 400 });
      }
      const result = await call("read_chat", { since_id: since });
      return Array.isArray(result) ? result : [];
    },
    async sendChat(message, { requestId } = {}) {
      const text = requireString(message, "message", { max: 20000 });
      const reqId = optionalString(requestId, "request_id", { max: 200 });
      const result = await call("post_chat", {
        sender: "owner",
        message: text,
        ...(reqId ? { request_id: reqId } : {}),
      });
      return result;
    },
    async listApprovals(status) {
      const value = optionalString(status, "status", { max: 32 });
      const result = await call("list_approvals", value ? { status: value } : {});
      return Array.isArray(result) ? result : [];
    },
    async decideApprovals(args) {
      const { approvalIds, decision, note } = validateDecideArgs(args);
      return call("decide_approval", {
        approval_ids: approvalIds,
        decision,
        note,
      });
    },
    async promoteTicket(ticketId, reason = "") {
      const id = requireString(ticketId, "ticket_id", { max: 64 });
      if (typeof reason !== "string" || reason.length > 4000) {
        throw new OpenBotError("reason invalido", { code: "validation_error", status: 400 });
      }
      return call("update_ticket_status", {
        ticket_id: id,
        status: "ready",
        reason: reason.trim(),
      });
    },
    async listArtifacts(filters = {}) {
      const args = {};
      for (const key of ["ticket_id", "pr_id", "validation_id", "kind"]) {
        const value = optionalString(filters[key], key, { max: 128 });
        if (value) args[key] = value;
      }
      const result = await call("list_artifacts", args);
      return Array.isArray(result) ? result : [];
    },
    async readArtifact(artifactId) {
      const id = requireString(artifactId, "artifact_id", { max: 64 });
      return call("read_artifact", { artifact_id: id });
    },
  };
}
