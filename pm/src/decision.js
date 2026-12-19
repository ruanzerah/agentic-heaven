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
    throw new PmError("modelo retornou conteudo vazio", { code: "invalid_model_output" });
  }
  const text = stripSingleFence(content);
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (error) {
    throw new PmError(`modelo nao retornou JSON valido: ${error?.message ?? error}`, {
      code: "invalid_model_output",
      cause: error,
    });
  }
  if (!plainObject(parsed)) {
    throw new PmError("resposta do modelo deve ser um objeto JSON", {
      code: "invalid_model_output",
    });
  }
  const unknownKeys = Object.keys(parsed).filter((key) => !["reply", "actions"].includes(key));
  if (unknownKeys.length > 0) {
    throw new PmError(`campos desconhecidos na resposta: ${unknownKeys.join(", ")}`, {
      code: "invalid_model_output",
    });
  }
  const reply = parsed.reply === undefined ? "" : parsed.reply;
  if (typeof reply !== "string") {
    throw new PmError("reply deve ser string", { code: "invalid_model_output" });
  }
  const replyText = reply.trim();
  if (replyText.length > maxReplyChars) {
    throw new PmError(`reply excede ${maxReplyChars} caracteres`, {
      code: "invalid_model_output",
    });
  }
  if (SUMMARY_CONTROL_CHARS.test(replyText)) {
    throw new PmError("reply contem caracteres de controle", {
      code: "invalid_model_output",
    });
  }
  const rawActions = parsed.actions === undefined ? [] : parsed.actions;
  if (!Array.isArray(rawActions)) {
    throw new PmError("actions deve ser um array", { code: "invalid_model_output" });
  }
  if (rawActions.length > maxActions) {
    throw new PmError(`actions excede o maximo de ${maxActions}`, {
      code: "invalid_model_output",
    });
  }
  const actions = rawActions.map((item, index) => {
    if (!plainObject(item)) {
      throw new PmError(`action ${index} deve ser objeto`, { code: "invalid_model_output" });
    }
    const unknown = Object.keys(item).filter((key) => !["tool", "arguments"].includes(key));
    if (unknown.length > 0) {
      throw new PmError(`action ${index} com campos desconhecidos: ${unknown.join(", ")}`, {
        code: "invalid_model_output",
      });
    }
    const tool = item.tool;
    if (typeof tool !== "string" || !ALLOWED_ACTION_TOOLS.has(tool)) {
      throw new PmError(`action ${index} com tool nao permitida: ${String(tool)}`, {
        code: "invalid_model_output",
      });
    }
    const args = item.arguments === undefined ? {} : item.arguments;
    if (!plainObject(args)) {
      throw new PmError(`action ${index} arguments deve ser objeto`, {
        code: "invalid_model_output",
      });
    }
    return { tool, arguments: args };
  });
  if (actions.length === 0 && replyText === "") {
    throw new PmError("reply final vazio sem actions", { code: "invalid_model_output" });
  }
  return { reply: replyText, actions };
}

export function parseChildOutput(stdout) {
  let parsed;
  try {
    parsed = JSON.parse(String(stdout ?? "").trim());
  } catch (error) {
    throw new PmError("filho do pm nao retornou JSON valido", {
      code: "child_output",
      cause: error,
    });
  }
  if (!plainObject(parsed) || parsed.ok !== true || typeof parsed.content !== "string") {
    throw new PmError("saida do filho do pm invalida", { code: "child_output" });
  }
  return parsed.content;
}
