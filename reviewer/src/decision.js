import { ReviewerError } from "./errors.js";

const ALLOWED_DECISIONS = new Set(["approve", "request_changes"]);
const CONTROL_CHARS = /[\u0000-\u001f\u007f]/;
const ISSUE_CONTROL_CHARS = /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/;

function stripSingleFence(text) {
  const trimmed = text.trim();
  const match = trimmed.match(/^```(?:json)?[ \t]*\r?\n([\s\S]*?)\r?\n```$/i);
  if (match) return match[1].trim();
  return trimmed;
}

function plainObject(value) {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

export function parseDecisionContent(content, { maxComments = 100, maxIssueChars = 4000 } = {}) {
  if (typeof content !== "string" || content.trim() === "") {
    throw new ReviewerError("model returned empty content", { code: "invalid_model_output" });
  }
  const text = stripSingleFence(content);
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (error) {
    throw new ReviewerError(`model did not return valid JSON: ${error?.message ?? error}`, {
      code: "invalid_model_output",
      cause: error,
    });
  }
  if (!plainObject(parsed)) {
    throw new ReviewerError("model decision must be a JSON object", {
      code: "invalid_model_output",
    });
  }
  const unknownKeys = Object.keys(parsed).filter(
    (key) => !["decision", "summary", "comments"].includes(key),
  );
  if (unknownKeys.length > 0) {
    throw new ReviewerError(`unknown fields in decision: ${unknownKeys.join(", ")}`, {
      code: "invalid_model_output",
    });
  }
  const decision = parsed.decision;
  if (typeof decision !== "string" || !ALLOWED_DECISIONS.has(decision)) {
    throw new ReviewerError('decision must be "approve" or "request_changes"', {
      code: "invalid_model_output",
    });
  }
  let summary = "";
  if (parsed.summary !== undefined) {
    if (typeof parsed.summary !== "string") {
      throw new ReviewerError("summary must be a string", { code: "invalid_model_output" });
    }
    summary = parsed.summary.trim();
    if (summary.length > 4000) {
      throw new ReviewerError("summary exceeds 4000 characters", { code: "invalid_model_output" });
    }
    if (CONTROL_CHARS.test(summary)) {
      throw new ReviewerError("summary contains control characters", {
        code: "invalid_model_output",
      });
    }
  }
  if (!Array.isArray(parsed.comments)) {
    throw new ReviewerError("comments must be an array", { code: "invalid_model_output" });
  }
  if (parsed.comments.length > maxComments) {
    throw new ReviewerError(`comments exceeds the maximum of ${maxComments}`, {
      code: "invalid_model_output",
    });
  }
  const comments = parsed.comments.map((item, index) => {
    if (!plainObject(item)) {
      throw new ReviewerError(`comment ${index} must be an object`, {
        code: "invalid_model_output",
      });
    }
    const keys = Object.keys(item);
    const unknown = keys.filter((key) => !["file", "line", "issue"].includes(key));
    if (unknown.length > 0) {
      throw new ReviewerError(`comment ${index} has unknown fields: ${unknown.join(", ")}`, {
        code: "invalid_model_output",
      });
    }
    const file = item.file;
    if (
      typeof file !== "string" ||
      file.trim() === "" ||
      file.length > 512 ||
      CONTROL_CHARS.test(file)
    ) {
      throw new ReviewerError(`comment ${index} has invalid file`, {
        code: "invalid_model_output",
      });
    }
    const line = item.line;
    if (!Number.isInteger(line) || line < 1 || line > 10_000_000) {
      throw new ReviewerError(`comment ${index} has invalid line`, {
        code: "invalid_model_output",
      });
    }
    const issue = item.issue;
    if (
      typeof issue !== "string" ||
      issue.trim() === "" ||
      issue.length > maxIssueChars ||
      ISSUE_CONTROL_CHARS.test(issue)
    ) {
      throw new ReviewerError(`comment ${index} has invalid issue`, {
        code: "invalid_model_output",
      });
    }
    return { file: file.trim(), line, issue: issue.trim() };
  });
  if (decision === "request_changes" && comments.length === 0) {
    throw new ReviewerError("request_changes requires at least one comment", {
      code: "invalid_model_output",
    });
  }
  return { decision, summary, comments };
}

export function parseChildOutput(stdout) {
  let parsed;
  try {
    parsed = JSON.parse(String(stdout ?? "").trim());
  } catch (error) {
    throw new ReviewerError("reviewer child did not return valid JSON", {
      code: "child_output",
      cause: error,
    });
  }
  if (!plainObject(parsed) || parsed.ok !== true || typeof parsed.content !== "string") {
    throw new ReviewerError("invalid reviewer child output", { code: "child_output" });
  }
  return parsed.content;
}
