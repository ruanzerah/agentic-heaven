import { runChild } from "./process.js";
import {
  appendToolResultMessage,
  buildChildRequest,
  buildMessages,
  truncateText,
} from "./prompt.js";
import { parseChildOutput, parsePmContent } from "./decision.js";
import { isAuthError, McpToolError, PmError } from "./errors.js";

const CHILD_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const MUTATION_TOOLS = new Set([
  "create_ticket",
  "update_ticket",
  "update_ticket_status",
]);
const STATUS_TOOLS = [
  ["tickets", "get_tickets", {}],
  ["prs", "list_prs", {}],
  ["approvals", "list_approvals", {}],
  ["validations", "list_validations", {}],
  ["review_tasks", "list_review_tasks", {}],
  ["merge_queue", "list_merge_queue", {}],
];

export function scrubSecret(text, secret) {
  let value = String(text ?? "");
  if (secret) value = value.split(secret).join("[redacted]");
  return value;
}

export function buildChildEnv(config) {
  return {
    PATH: CHILD_PATH,
    HOME: config.workDir,
    TMPDIR: "/tmp",
    LANG: "C",
    LC_ALL: "C",
    NODE_ENV: "production",
    MODEL_PROXY_URL: config.modelProxyUrl,
    ...(process.env.MODEL_PROXY_TOKEN && { MODEL_PROXY_TOKEN: process.env.MODEL_PROXY_TOKEN }),
  };
}

export async function callPmModel({ pending, config, logger }) {
  const request = buildChildRequest({ pending, config });
  const result = await runChild({
    argv: [process.execPath, config.childEntry],
    cwd: config.workDir,
    env: buildChildEnv(config),
    config,
    timeoutMs: config.requestTimeoutMs + 5000,
    maxBytes: 4 * 1024 * 1024,
    input: JSON.stringify(request),
    logger,
  });
  if (result.timedOut) {
    throw new PmError(`pm child exceeded timeout of ${config.requestTimeoutMs}ms`, {
      code: "child_timeout",
    });
  }
  if (result.code !== 0) {
    const detail = truncateText(
      scrubSecret(result.stderr || result.stdout, config.pmToken),
      1200,
    );
    throw new PmError(
      `pm child failed (exit=${result.code}${result.signal ? ` signal=${result.signal}` : ""}): ${detail || "no detail"}`,
      { code: "child_failed" },
    );
  }
  const content = parseChildOutput(result.stdout);
  return parsePmContent(content, {
    maxActions: config.maxActionsPerRound,
    maxReplyChars: config.maxReplyChars,
  });
}

function compactToolResult(result, maxChars) {
  let text;
  try {
    text = JSON.stringify(result);
  } catch {
    text = JSON.stringify({ error: "non-serializable result" });
  }
  return truncateText(text, maxChars);
}

async function loadProjectProfile(mcp, projectId, logger) {
  try {
    const projects = await mcp.callTool("list_projects", {});
    if (!Array.isArray(projects)) return null;
    const project = projects.find((item) => item?.project_id === projectId);
    return project?.effective_profile ?? null;
  } catch (error) {
    if (isAuthError(error)) throw error;
    logger?.warn("failed to load project profile for PM prompt", {
      code: error?.code,
      error: truncateText(error?.message ?? String(error), 300),
    });
    return null;
  }
}

async function initialStatus(mcp, projectId, logger) {
  const out = {};
  for (const [key, tool, baseArgs] of STATUS_TOOLS) {
    try {
      out[key] = await mcp.callTool(tool, { project_id: projectId, ...baseArgs });
    } catch (error) {
      if (isAuthError(error)) throw error;
      if (!(error instanceof McpToolError)) throw error;
      logger.warn("failed to load initial PM status", {
        tool,
        code: error.code,
        error: truncateText(error.message, 300),
      });
      out[key] = { error: { code: error.code, message: truncateText(error.message, 300) } };
    }
  }
  return out;
}

function compactTickets(tickets) {
  if (!Array.isArray(tickets)) return tickets;
  return tickets.slice(0, 200).map((ticket) => ({
    ticket_id: ticket.ticket_id,
    type: ticket.type,
    title: truncateText(ticket.title, 300),
    description: truncateText(ticket.description, 2000),
    acceptance_criteria: Array.isArray(ticket.acceptance_criteria)
      ? ticket.acceptance_criteria.slice(0, 50)
      : [],
    depends_on: Array.isArray(ticket.depends_on) ? ticket.depends_on.slice(0, 50) : [],
    target_files: Array.isArray(ticket.target_files) ? ticket.target_files.slice(0, 50) : [],
    difficulty: ticket.difficulty,
    priority: ticket.priority,
    status: ticket.status,
    assignee: ticket.assignee,
    attempts: ticket.attempts,
  }));
}

/**
 * Builds the turn (clean context) from a new owner message.
 * The pending state is persisted before any model call to allow resume after
 * a crash without re-reading the same message as a new turn.
 */
export async function buildPendingTurn({ owner, chatBatch, config, mcp, logger }) {
  const [status, profile] = await Promise.all([
    initialStatus(mcp, config.projectId, logger),
    loadProjectProfile(mcp, config.projectId, logger),
  ]);
  const chat = (Array.isArray(chatBatch) ? chatBatch : [])
    .slice(-config.chatHistoryLimit)
    .map((m) => ({
      message_id: m.message_id,
      sender: m.sender,
      message: truncateText(m.message, 4000),
      created_at: m.created_at,
    }));
  const context = {
    project_id: config.projectId,
    agent_id: config.agentId,
    owner_message: {
      message_id: owner.message_id,
      sender: owner.sender,
      message: truncateText(owner.message, 8000),
      created_at: owner.created_at,
    },
    chat,
    tickets: compactTickets(status.tickets),
    prs: Array.isArray(status.prs) ? status.prs.slice(0, 100) : status.prs,
    approvals: Array.isArray(status.approvals)
      ? status.approvals.slice(0, 100)
      : status.approvals,
    validations: Array.isArray(status.validations)
      ? status.validations.slice(0, 100)
      : status.validations,
    review_tasks: Array.isArray(status.review_tasks)
      ? status.review_tasks.slice(0, 100)
      : status.review_tasks,
    merge_queue: Array.isArray(status.merge_queue)
      ? status.merge_queue.slice(0, 100)
      : status.merge_queue,
  };
  const contextText = truncateText(JSON.stringify(context), config.maxContextChars);
  const profilePrompt =
    typeof profile?.prompts?.pm === "string" ? profile.prompts.pm.trim() : "";
  const requestShape = {
    max_actions: config.maxActionsPerRound,
    ...(profilePrompt ? { profile_prompt: profilePrompt } : {}),
  };
  return {
    kind: "owner_chat",
    message_id: owner.message_id,
    owner_message: {
      message_id: owner.message_id,
      sender: owner.sender,
      message: owner.message,
      created_at: owner.created_at,
    },
    messages: buildMessages(requestShape, contextText),
    round: 0,
    action_seq: 0,
    attempts: 0,
    model_decision: null,
    staged_actions: [],
    staged_reply: null,
  };
}

async function ensureModelDecision({ pending, config, mcp, logger, persist }) {
  if (pending.model_decision && pending.model_decision.model_alias) {
    return;
  }
  const attempts = Number(pending.attempts ?? 0);
  const decision = await mcp.callTool("select_model", {
    project_id: config.projectId,
    role: "pm",
    stage: "plan",
    attempts,
    failures: attempts,
  });
  if (!decision || typeof decision !== "object" || typeof decision.model_alias !== "string") {
    throw new PmError("select_model did not return model_alias", {
      code: "invalid_model_decision",
    });
  }
  pending.model_decision = {
    role: decision.role ?? "pm",
    stage: decision.stage ?? "plan",
    model_alias: decision.model_alias,
    effort: decision.effort ?? "high",
    rule_applied: decision.rule_applied,
    reason: decision.reason ?? decision.reasoning,
  };
  persist();
  logger.info("PM model decision recorded", {
    message_id: pending.message_id,
    model_alias: pending.model_decision.model_alias,
    effort: pending.model_decision.effort,
    rule_applied: pending.model_decision.rule_applied,
  });
}

async function executeAction({ action, pending, config, mcp, logger }) {
  const tool = action.tool;
  const args = { ...action.arguments, project_id: config.projectId };
  if (MUTATION_TOOLS.has(tool)) {
    const seq = Number(pending.action_seq ?? 0);
    args.request_id = `pm:${pending.message_id}:act-${seq}`;
  }
  try {
    const result = await mcp.callTool(tool, args);
    return { tool, ok: true, result };
  } catch (error) {
    if (isAuthError(error)) throw error;
    if (error instanceof McpToolError || error?.code === "forbidden_tool") {
      logger.warn("PM action rejected by orchestrator", {
        message_id: pending.message_id,
        tool,
        code: error.code,
        error: truncateText(scrubSecret(error.message, config.pmToken), 300),
      });
      return {
        tool,
        ok: false,
        error: { code: error.code ?? "tool_error", message: truncateText(error.message, 1200) },
      };
    }
    throw error;
  }
}

/**
 * Runs the pending turn until obtaining a final response (without actions)
 * and posts the reply to the channel as `pm`. Each action is persisted before
 * the next; mutations use a deterministic request_id (`pm:<msg>:act-<seq>`)
 * for idempotent replay after crash/restart.
 */
export async function runPmTurn({ state, config, mcp, logger, persist }) {
  const pending = state.pending;
  if (!pending) throw new PmError("runPmTurn without pending turn");
  await ensureModelDecision({ pending, config, mcp, logger, persist });

  const maxRounds = config.maxTools;
  for (;;) {
    if (Number(pending.round ?? 0) >= maxRounds) {
      throw new PmError(`limit of ${maxRounds} tool rounds exceeded`, {
        code: "max_tool_rounds",
      });
    }
    // Resume: actions/reply already decided by the model are persisted before
    // execution and re-executed with the same arguments/request_id, without
    // calling the model again (which could diverge from the mutation already applied).
    let stagedReply = pending.staged_reply ?? null;
    let stagedActions = Array.isArray(pending.staged_actions) ? pending.staged_actions : [];
    const resumed = stagedReply !== null || stagedActions.length > 0;
    if (!resumed) {
      persist();
      const parsed = await callPmModel({ pending, config, logger });
      logger.info("PM model response obtained", {
        message_id: pending.message_id,
        round: pending.round,
        actions: parsed.actions.length,
        reply_chars: parsed.reply.length,
        model_alias: pending.model_decision?.model_alias,
        effort: pending.model_decision?.effort,
      });
      if (parsed.actions.length === 0) {
        pending.staged_reply = parsed.reply;
        pending.staged_actions = [];
        persist();
      } else {
        pending.staged_reply = null;
        pending.staged_actions = parsed.actions.map((action) => ({
          tool: action.tool,
          arguments: action.arguments,
        }));
        persist();
      }
      stagedReply = pending.staged_reply ?? null;
      stagedActions = pending.staged_actions;
    }
    if (stagedReply !== null) {
      const posted = await mcp.callTool("post_chat", {
        project_id: config.projectId,
        sender: "pm",
        message: stagedReply,
        request_id: `pm:${pending.message_id}:reply`,
      });
      return {
        status: "replied",
        message_id: pending.message_id,
        reply: stagedReply,
        chat_message_id: posted?.message_id,
        actions_executed: pending.action_seq,
      };
    }
    while (stagedActions.length > 0) {
      const action = stagedActions[0];
      const outcome = await executeAction({ action, pending, config, mcp, logger });
      const text = compactToolResult(
        outcome.ok
          ? { tool: outcome.tool, ok: true, result: outcome.result }
          : { tool: outcome.tool, ok: false, error: outcome.error },
        config.maxToolResultChars,
      );
      pending.messages = appendToolResultMessage(
        pending.messages,
        text,
        config.maxToolResultChars,
      );
      pending.action_seq = Number(pending.action_seq ?? 0) + 1;
      stagedActions.shift();
      pending.staged_actions = stagedActions;
      persist();
    }
    pending.staged_actions = [];
    pending.round = Number(pending.round ?? 0) + 1;
    persist();
  }
}

export async function finalizeFailedTurn({ pending, config, mcp, logger, error }) {
  const reason = truncateText(scrubSecret(error?.message ?? String(error), config.pmToken), 900);
  logger.error("PM turn failed permanently", {
    message_id: pending.message_id,
    attempts: pending.attempts,
    code: error?.code,
    error: reason,
  });
  const reply =
    "I could not process your message right now. Try again in a moment or rephrase your request.";
  let posted = null;
  try {
    posted = await mcp.callTool("post_chat", {
      project_id: config.projectId,
      sender: "pm",
      message: reply,
      request_id: `pm:${pending.message_id}:failure`,
    });
  } catch (postError) {
    if (isAuthError(postError)) throw postError;
    logger.error("failed to post PM failure notice", {
      message_id: pending.message_id,
      code: postError?.code,
      error: truncateText(scrubSecret(postError?.message ?? String(postError), config.pmToken), 300),
    });
  }
  return {
    status: "failed",
    message_id: pending.message_id,
    attempts: pending.attempts,
    error: reason,
    chat_message_id: posted?.message_id,
  };
}
