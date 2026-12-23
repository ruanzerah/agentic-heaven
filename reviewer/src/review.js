import { runChild } from "./process.js";
import { buildChildRequest } from "./prompt.js";
import { parseChildOutput, parseDecisionContent } from "./decision.js";
import { isAuthError, McpToolError, ReviewerError } from "./errors.js";

const CHILD_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

function scrubSecret(text, secret) {
  let value = String(text ?? "");
  if (secret) value = value.split(secret).join("[redacted]");
  return value;
}

/**
 * Environment for the child that calls the model-proxy: closed list, without
 * MCP token, without provider/GitHub/admin keys, and without inheriting process.env.
 */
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

export function truncateText(text, max = 1500) {
  const value = String(text ?? "").replace(/\s+/g, " ").trim();
  return value.length > max ? `${value.slice(0, max)}...` : value;
}

export async function callReviewModel({ claim, config, logger }) {
  const request = buildChildRequest(claim, config);
  const env = buildChildEnv(config);
  const result = await runChild({
    argv: [process.execPath, config.childEntry],
    cwd: config.workDir,
    env,
    config,
    timeoutMs: config.requestTimeoutMs + 5000,
    maxBytes: 2 * 1024 * 1024,
    input: JSON.stringify(request),
    logger,
  });
  if (result.timedOut) {
    throw new ReviewerError(`reviewer child exceeded timeout of ${config.requestTimeoutMs}ms`, {
      code: "child_timeout",
    });
  }
  if (result.code !== 0) {
    const detail = truncateText(
      scrubSecret(result.stderr || result.stdout, config.reviewerToken),
      1200,
    );
    throw new ReviewerError(
      `reviewer child failed (exit=${result.code}${result.signal ? ` signal=${result.signal}` : ""}): ${detail || "no detail"}`,
      { code: "child_failed" },
    );
  }
  const content = parseChildOutput(result.stdout);
  return parseDecisionContent(content, {
    maxComments: config.maxComments,
    maxIssueChars: config.maxIssueChars,
  });
}

export function buildReviewArgs({ claim, config, parsed }) {
  const taskId = claim.task?.review_task_id ?? "";
  return {
    project_id: config.projectId,
    pr_id: claim.pr?.pr_id,
    reviewer_id: config.agentId,
    decision: parsed.decision,
    comments: parsed.comments,
    review_task_id: taskId,
  };
}

export async function runReviewTask({ claim, config, mcp, logger }) {
  const taskId = claim.task?.review_task_id ?? "";
  const prId = claim.pr?.pr_id ?? "";
  logger.info("running independent review", {
    review_task_id: taskId,
    pr_id: prId,
    head_sha: claim.head_sha,
    attempt: claim.task?.attempt,
    resumed: claim.resumed === true,
    model_alias: claim.model_decision?.model_alias,
    effort: claim.model_decision?.effort,
  });
  const parsed = await callReviewModel({ claim, config, logger });
  logger.info("model decision obtained", {
    review_task_id: taskId,
    pr_id: prId,
    decision: parsed.decision,
    comments: parsed.comments.length,
  });
  const args = buildReviewArgs({ claim, config, parsed });
  let review;
  try {
    review = await mcp.callTool("review_pr", args);
  } catch (error) {
    if (
      error instanceof McpToolError &&
      ["stale", "not_found", "invalid_state"].includes(error.code)
    ) {
      logger.warn("review_pr not applicable (task/PR stale or state changed)", {
        review_task_id: taskId,
        pr_id: prId,
        code: error.code,
        error: truncateText(scrubSecret(error.message, config.reviewerToken), 300),
      });
      return { status: "skipped", code: error.code, review_task_id: taskId, pr_id: prId };
    }
    throw error;
  }
  return {
    status: "reviewed",
    review_task_id: taskId,
    pr_id: prId,
    decision: parsed.decision,
    comments: parsed.comments.length,
    review_id: review?.review_id,
    review,
  };
}

async function releaseOnFailure({ claim, config, mcp, logger, error }) {
  const taskId = claim.task?.review_task_id ?? "";
  const attempt = Number(claim.task?.attempt ?? 1);
  const status = attempt >= config.maxAttempts ? "failed" : "pending";
  const reason = truncateText(scrubSecret(error?.message ?? String(error), config.reviewerToken), 900);
  logger.warn("review failed; releasing task", {
    review_task_id: taskId,
    attempt,
    max_attempts: config.maxAttempts,
    release_status: status,
    error: reason,
  });
  let released = null;
  try {
    released = await mcp.callTool("release_review", {
      project_id: config.projectId,
      review_task_id: taskId,
      status,
      reason,
    });
  } catch (releaseError) {
    logger.error("failed to release review task after error", {
      review_task_id: taskId,
      code: releaseError?.code,
      error: truncateText(scrubSecret(releaseError?.message ?? String(releaseError), config.reviewerToken), 300),
    });
    if (isAuthError(releaseError)) throw releaseError;
  }
  return {
    status: "released",
    release_status: status,
    review_task_id: taskId,
    pr_id: claim.pr?.pr_id ?? "",
    error: reason,
    released,
  };
}

/**
 * Runs a claimed review. Authentication/scope errors are fatal;
 * model/parse/execution failures return the task to the queue (pending) and,
 * upon reaching REVIEWER_MAX_ATTEMPTS, finish as failed.
 */
export async function reviewClaimedTask({ claim, config, mcp, logger }) {
  try {
    return await runReviewTask({ claim, config, mcp, logger });
  } catch (error) {
    if (isAuthError(error)) throw error;
    return releaseOnFailure({ claim, config, mcp, logger, error });
  }
}
