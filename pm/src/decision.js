import { PmError } from "./errors.js";

const ALLOWED_ACTION_TOOLS = new Set([
  "list_files",
  "read_file",
  "search_code",
  "create_ticket",
  "update_ticket",
  "update_ticket_status",
  "get_tickets",
  "list_prs",
  "list_approvals",
  "list_validations",
  "list_review_tasks",
  "list_merge_queue",
  "list_artifacts",
  "read_artifact",
]);

export function isAllowedActionTool(tool) {
  return ALLOWED_ACTION_TOOLS.has(tool);
}

function stripSingleFence(text) {
  const trimmed = text.trim();
  const match = trimmed.match(/^```(?:json)?[ \t]*\r?\n([\s\S]*?)\r?\n```$/i);
  if (match) return match[1].trim();
  return trimmed;
}

function plainObject(value) {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

const SUMMARY_CONTROL_CHARS = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/;

export function parsePmContent(
  content,
  { maxActions = 4, maxReplyChars = 8000 } = {},
) {
  if (typeof content !== "string" || content.trim() === "") {
    throw new PmError("model returned empty content", { code: "invalid_model_output" });
  }
  const text = stripSingleFence(content);
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (error) {
    throw new PmError(`model did not return valid JSON: ${error?.message ?? error}`, {
      code: "invalid_model_output",
      cause: error,
    });
  }
  if (!plainObject(parsed)) {
    throw new PmError("model response must be a JSON object", {
      code: "invalid_model_output",
    });
  }
  const unknownKeys = Object.keys(parsed).filter((key) => !["reply", "actions"].includes(key));
  if (unknownKeys.length > 0) {
    throw new PmError(`unknown fields in response: ${unknownKeys.join(", ")}`, {
      code: "invalid_model_output",
    });
  }
  const reply = parsed.reply === undefined ? "" : parsed.reply;
  if (typeof reply !== "string") {
    throw new PmError("reply must be a string", { code: "invalid_model_output" });
  }
  const replyText = reply.trim();
  if (replyText.length > maxReplyChars) {
    throw new PmError(`reply exceeds ${maxReplyChars} characters`, {
      code: "invalid_model_output",
    });
  }
  if (SUMMARY_CONTROL_CHARS.test(replyText)) {
    throw new PmError("reply contains control characters", {
      code: "invalid_model_output",
    });
  }
  const rawActions = parsed.actions === undefined ? [] : parsed.actions;
  if (!Array.isArray(rawActions)) {
    throw new PmError("actions must be an array", { code: "invalid_model_output" });
  }
  if (rawActions.length > maxActions) {
    throw new PmError(`actions exceeds the maximum of ${maxActions}`, {
      code: "invalid_model_output",
    });
  }
  const actions = rawActions.map((item, index) => {
    if (!plainObject(item)) {
      throw new PmError(`action ${index} must be an object`, { code: "invalid_model_output" });
    }
    const unknown = Object.keys(item).filter((key) => !["tool", "arguments"].includes(key));
    if (unknown.length > 0) {
      throw new PmError(`action ${index} has unknown fields: ${unknown.join(", ")}`, {
        code: "invalid_model_output",
      });
    }
    const tool = item.tool;
    if (typeof tool !== "string" || !ALLOWED_ACTION_TOOLS.has(tool)) {
      throw new PmError(`action ${index} has disallowed tool: ${String(tool)}`, {
        code: "invalid_model_output",
      });
    }
    const args = item.arguments === undefined ? {} : item.arguments;
    if (!plainObject(args)) {
      throw new PmError(`action ${index} arguments must be an object`, {
        code: "invalid_model_output",
      });
    }
    return { tool, arguments: args };
  });
  if (actions.length === 0 && replyText === "") {
    throw new PmError("empty final reply without actions", { code: "invalid_model_output" });
  }
  return { reply: replyText, actions };
}

export function parseChildOutput(stdout) {
  let parsed;
  try {
    parsed = JSON.parse(String(stdout ?? "").trim());
  } catch (error) {
    throw new PmError("pm child did not return valid JSON", {
      code: "child_output",
      cause: error,
    });
  }
  if (!plainObject(parsed) || parsed.ok !== true || typeof parsed.content !== "string") {
    throw new PmError("invalid pm child output", { code: "child_output" });
  }
  return parsed.content;
}
