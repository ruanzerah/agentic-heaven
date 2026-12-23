import { OpenBotError } from "./errors.js";
import { OwnerMcpClient } from "./mcp.js";

const REGISTER_PROJECT_ID = /^[a-z0-9][a-z0-9-]{0,62}$/;

function validationError(message) {
  return new OpenBotError(message, { code: "validation_error", status: 400 });
}

function forbiddenTool(message) {
  return new OpenBotError(message, { code: "forbidden_tool", status: 403 });
}

function requireString(value, field, { min = 1, max = 20000 } = {}) {
  if (typeof value !== "string" || value.trim().length < min || value.length > max) {
    throw validationError(`${field} invalid`);
  }
  return value.trim();
}

function optionalString(value, field, { max = 200 } = {}) {
  if (value === undefined || value === null || value === "") return undefined;
  if (typeof value !== "string" || value.length > max) {
    throw validationError(`${field} invalid`);
  }
  return value;
}

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function requireProjectId(value) {
  if (typeof value !== "string" || value.trim() === "") {
    throw validationError("project_id is required");
  }
  const id = value.trim();
  // Registered project ids and MCP tool schemas use the strict pattern; keep
  // workspace routing in parity with the control plane and the Rust client.
  if (!REGISTER_PROJECT_ID.test(id)) throw validationError("project_id invalid");
  return id;
}

function requireRegistrationId(value) {
  if (typeof value !== "string" || !REGISTER_PROJECT_ID.test(value)) {
    throw validationError("project_id invalid");
  }
  return value;
}

const PROJECT_CREATE_FIELDS = new Set([
  "project_id",
  "repo_path",
  "ci_config",
  "smoke_test_cmd",
  "required_approvals",
  "ticket_ready_mode",
  "human_approval_required",
  "github_repo",
  "model_policy",
  "validation_config",
  "auto_merge",
]);
const PROJECT_UPDATE_FIELDS = new Set([
  "ci_config",
  "smoke_test_cmd",
  "required_approvals",
  "ticket_ready_mode",
  "human_approval_required",
  "github_repo",
  "model_policy",
  "validation_config",
  "auto_merge",
  "refresh_stack",
]);

function validateProjectField(key, value) {
  switch (key) {
    case "ci_config":
    case "model_policy":
    case "validation_config":
      if (!isPlainObject(value)) throw validationError(`${key} must be an object`);
      return value;
    case "smoke_test_cmd":
      if (typeof value !== "string" || value.length > 4096) {
        throw validationError("smoke_test_cmd invalid");
      }
      return value;
    case "required_approvals":
      if (!Number.isInteger(value) || value < 1 || value > 5) {
        throw validationError("required_approvals must be an integer 1..5");
      }
      return value;
    case "ticket_ready_mode":
      if (value !== "auto" && value !== "manual") {
        throw validationError('ticket_ready_mode must be "auto" or "manual"');
      }
      return value;
    case "human_approval_required":
    case "auto_merge":
    case "refresh_stack":
      if (typeof value !== "boolean") throw validationError(`${key} must be a boolean`);
      return value;
    case "github_repo":
      if (typeof value !== "string" || value.length > 200) {
        throw validationError("github_repo invalid");
      }
      return value;
    default:
      throw validationError(`unknown field: ${key}`);
  }
}

export function validateProjectCreateBody(body) {
  if (!isPlainObject(body)) throw validationError("body must be a JSON object");
  for (const key of Object.keys(body)) {
    if (!PROJECT_CREATE_FIELDS.has(key)) throw validationError(`unknown field: ${key}`);
  }
  const projectId = requireRegistrationId(body.project_id);
  if (
    typeof body.repo_path !== "string" ||
    body.repo_path.trim() === "" ||
    body.repo_path.length > 4096
  ) {
    throw validationError("repo_path invalid");
  }
  const args = {
    project_id: projectId,
    repo_path: body.repo_path.trim(),
    ci_config: body.ci_config === undefined ? {} : validateProjectField("ci_config", body.ci_config),
    smoke_test_cmd:
      body.smoke_test_cmd === undefined
        ? ""
        : validateProjectField("smoke_test_cmd", body.smoke_test_cmd).trim(),
    required_approvals:
      body.required_approvals === undefined
        ? 1
        : validateProjectField("required_approvals", body.required_approvals),
  };
  for (const key of [
    "ticket_ready_mode",
    "human_approval_required",
    "github_repo",
    "model_policy",
    "validation_config",
    "auto_merge",
  ]) {
    if (body[key] !== undefined) args[key] = validateProjectField(key, body[key]);
  }
  return args;
}

export function validateProjectUpdateBody(projectId, body) {
  const id = requireRegistrationId(projectId);
  if (!isPlainObject(body)) throw validationError("body must be a JSON object");
  const args = { project_id: id };
  let count = 0;
  for (const [key, value] of Object.entries(body)) {
    if (!PROJECT_UPDATE_FIELDS.has(key)) throw validationError(`unknown field: ${key}`);
    if (value === undefined) continue;
    args[key] = validateProjectField(key, value);
    count += 1;
  }
  if (count === 0) throw validationError("provide at least one field to update");
  return args;
}

/**
 * Adapter between the mobile UI (OpenBot) and the MCP control plane. OpenBot
 * is only a client: it does not keep domain state, does not process PRs, and
 * is not required for tickets/git/control plane to keep working.
 */
export function validateDecideArgs(args = {}) {
  const approvalIds = args.approval_ids;
  if (
    !Array.isArray(approvalIds) ||
    approvalIds.length === 0 ||
    approvalIds.length > 100 ||
    !approvalIds.every((id) => typeof id === "string" && id.trim() !== "" && id.length <= 64)
  ) {
    throw validationError("invalid approval_ids");
  }
  const decision = args.decision;
  if (decision !== "approve" && decision !== "reject") {
    throw validationError('decision must be "approve" or "reject"');
  }
  let note = "";
  if (args.note !== undefined && args.note !== null) {
    if (typeof args.note !== "string" || args.note.length > 4000) {
      throw validationError("invalid note");
    }
    note = args.note.trim();
  }
  return { approvalIds: approvalIds.map((id) => id.trim()), decision, note };
}

export function createOpenBotAdapter({
  mcpClient,
  projectId,
  agentId = "owner",
  workspaceMode = false,
}) {
  const mcp = mcpClient instanceof OwnerMcpClient ? mcpClient : new OwnerMcpClient({ client: mcpClient });
  const ws = workspaceMode === true;

  function resolveDomainProjectId(explicit) {
    if (ws) return requireProjectId(explicit);
    return projectId;
  }

  async function call(name, pid, args = {}) {
    return mcp.callTool(name, { ...args, project_id: pid });
  }

  function requireWorkspace(tool) {
    if (!ws) throw forbiddenTool(`tool ${tool} requires workspace mode`);
  }

  return {
    projectId,
    agentId,
    workspaceMode: ws,

    async getStatus(projectIdArg) {
      const pid = resolveDomainProjectId(projectIdArg);
      const [tickets, prs, approvals, validations, reviewTasks, mergeQueue, project] =
        await Promise.all([
          call("get_tickets", pid),
          call("list_prs", pid),
          call("list_approvals", pid, { status: "pending" }),
          call("list_validations", pid),
          call("list_review_tasks", pid),
          call("list_merge_queue", pid),
          call("get_project", pid),
        ]);
      const openPrs = Array.isArray(prs) ? prs.filter((pr) => pr.status === "open") : [];
      return {
        project_id: pid,
        workspace_mode: ws,
        project: {
          project_id:
            typeof project?.project_id === "string" ? project.project_id : pid,
          status: typeof project?.status === "string" ? project.status : "unknown",
        },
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

    async getTickets(filterOrProjectId, maybeFilter) {
      const pid = resolveDomainProjectId(ws ? filterOrProjectId : undefined);
      const filter = ws ? maybeFilter : filterOrProjectId;
      const args = {};
      if (filter && typeof filter === "object") {
        for (const key of ["status", "assignee", "id"]) {
          const value = optionalString(filter[key], key, { max: 128 });
          if (value) args[key] = value;
        }
      }
      const result = await call(
        "get_tickets",
        pid,
        Object.keys(args).length ? { filter: args } : {},
      );
      return Array.isArray(result) ? result : [];
    },

    async getPrs(statusOrProjectId, maybeStatus) {
      const pid = resolveDomainProjectId(ws ? statusOrProjectId : undefined);
      const value = optionalString(ws ? maybeStatus : statusOrProjectId, "status", { max: 32 });
      return call("list_prs", pid, value ? { status: value } : {});
    },

    async getPrDiff(prIdOrProjectId, maybePrId) {
      const pid = resolveDomainProjectId(ws ? prIdOrProjectId : undefined);
      const prId = ws ? maybePrId : prIdOrProjectId;
      return call("get_pr_diff", pid, { pr_id: requireString(prId, "pr_id", { max: 64 }) });
    },

    async getChat(sinceIdOrProjectId, maybeSinceId) {
      const pid = resolveDomainProjectId(ws ? sinceIdOrProjectId : undefined);
      const since = Number(ws ? (maybeSinceId ?? 0) : sinceIdOrProjectId);
      if (!Number.isInteger(since) || since < 0) {
        throw validationError("invalid since_id");
      }
      const result = await call("read_chat", pid, { since_id: since });
      return Array.isArray(result) ? result : [];
    },

    async sendChat(first, second, third) {
      const pid = resolveDomainProjectId(ws ? first : undefined);
      const message = ws ? second : first;
      const options = (ws ? third : second) ?? {};
      const text = requireString(message, "message", { max: 20000 });
      const reqId = optionalString(options.requestId, "request_id", { max: 200 });
      const result = await call("post_chat", pid, {
        sender: "owner",
        message: text,
        ...(reqId ? { request_id: reqId } : {}),
      });
      return result;
    },

    async listApprovals(statusOrProjectId, maybeStatus) {
      const pid = resolveDomainProjectId(ws ? statusOrProjectId : undefined);
      const value = optionalString(ws ? maybeStatus : statusOrProjectId, "status", { max: 32 });
      const result = await call("list_approvals", pid, value ? { status: value } : {});
      return Array.isArray(result) ? result : [];
    },

    async decideApprovals(argsOrProjectId, maybeArgs) {
      const pid = resolveDomainProjectId(ws ? argsOrProjectId : undefined);
      const args = ws ? maybeArgs : argsOrProjectId;
      const { approvalIds, decision, note } = validateDecideArgs(args);
      return call("decide_approval", pid, {
        approval_ids: approvalIds,
        decision,
        note,
      });
    },

    async promoteTicket(first, second, third) {
      const pid = resolveDomainProjectId(ws ? first : undefined);
      const ticketId = ws ? second : first;
      const reason = (ws ? third : second) ?? "";
      const id = requireString(ticketId, "ticket_id", { max: 64 });
      if (typeof reason !== "string" || reason.length > 4000) {
        throw validationError("invalid reason");
      }
      return call("update_ticket_status", pid, {
        ticket_id: id,
        status: "ready",
        reason: reason.trim(),
      });
    },

    async listArtifacts(filtersOrProjectId, maybeFilters) {
      const pid = resolveDomainProjectId(ws ? filtersOrProjectId : undefined);
      const filters = (ws ? maybeFilters : filtersOrProjectId) ?? {};
      const args = {};
      for (const key of ["ticket_id", "pr_id", "validation_id", "kind"]) {
        const value = optionalString(filters[key], key, { max: 128 });
        if (value) args[key] = value;
      }
      const result = await call("list_artifacts", pid, args);
      return Array.isArray(result) ? result : [];
    },

    async readArtifact(artifactIdOrProjectId, maybeArtifactId) {
      const pid = resolveDomainProjectId(ws ? artifactIdOrProjectId : undefined);
      const artifactId = ws ? maybeArtifactId : artifactIdOrProjectId;
      const id = requireString(artifactId, "artifact_id", { max: 64 });
      return call("read_artifact", pid, { artifact_id: id });
    },

    async listProjects(status) {
      let value = status;
      if (typeof value === "string") value = value.trim();
      if (value === "") value = undefined;
      if (value !== undefined && value !== null && value !== "active" && value !== "archived") {
        throw validationError('status must be "active" or "archived"');
      }
      const result = await mcp.callTool("list_projects", value ? { status: value } : {});
      return Array.isArray(result) ? result : [];
    },

    async getProject(projectIdArg) {
      const pid = ws ? requireProjectId(projectIdArg) : projectId;
      return call("get_project", pid);
    },

    async createProject(body) {
      requireWorkspace("register_project");
      const args = validateProjectCreateBody(body);
      const result = await mcp.callTool("register_project", args);
      return result;
    },

    async updateProject(projectIdArg, body) {
      requireWorkspace("update_project");
      const args = validateProjectUpdateBody(projectIdArg, body);
      const result = await mcp.callTool("update_project", args);
      return result;
    },

    async archiveProject(projectIdArg, confirmProjectId) {
      requireWorkspace("archive_project");
      const projectId = requireRegistrationId(projectIdArg);
      if (typeof confirmProjectId !== "string" || confirmProjectId !== projectId) {
        throw validationError("confirm_project_id must exactly match project_id");
      }
      const result = await mcp.callTool("archive_project", {
        project_id: projectId,
        confirm_project_id: projectId,
      });
      return result;
    },
  };
}
