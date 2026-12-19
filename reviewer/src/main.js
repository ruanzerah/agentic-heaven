import path from "node:path";
import { fileURLToPath } from "node:url";
import { loadConfig } from "./config.js";
import { createLogger } from "./log.js";
import { McpClient } from "./mcp.js";
import { isAuthError } from "./errors.js";
import { reviewClaimedTask } from "./review.js";

function sleep(ms, isStopped) {
  return new Promise((resolve) => {
    const started = Date.now();
    const tick = () => {
      if (isStopped() || Date.now() - started >= ms) {
        resolve();
        return;
      }
      setTimeout(tick, Math.min(200, ms));
    };
    tick();
  });
}

export async function runReviewer({ config, logger, mcp, isStopped = () => false }) {
  let processed = 0;
  let failedRounds = 0;
  let lastOutcome = null;
  for (;;) {
    if (isStopped()) return { processed, stopped: true, last_outcome: lastOutcome };
    try {
      const claim = await mcp.callTool("claim_review", {
        project_id: config.projectId,
      });
      if (claim?.claimed === true) {
        processed += 1;
        failedRounds = 0;
        logger.info("revisao reivindicada", {
          review_task_id: claim.task?.review_task_id,
          pr_id: claim.pr?.pr_id,
          resumed: claim.resumed === true,
          attempt: claim.task?.attempt,
          head_sha: claim.head_sha,
        });
        lastOutcome = await reviewClaimedTask({ claim, config, mcp, logger });
        if (lastOutcome.status === "released") {
          failedRounds += 1;
        }
        logger.info("revisao processada", {
          review_task_id: lastOutcome.review_task_id,
          pr_id: lastOutcome.pr_id,
          status: lastOutcome.status,
          decision: lastOutcome.decision,
          review_id: lastOutcome.review_id,
          release_status: lastOutcome.release_status,
        });
        if (config.once) return { processed, stopped: false, last_outcome: lastOutcome };
        if (lastOutcome.status === "released") {
          const delay = config.pollMs * Math.min(4, Math.max(1, failedRounds));
          await sleep(delay, isStopped);
        }
        continue;
      }
      failedRounds = 0;
      if (config.once) return { processed, stopped: false, last_outcome: lastOutcome };
    } catch (error) {
      failedRounds += 1;
      logger.error("erro no ciclo do reviewer", {
        error: error?.message ?? String(error),
        code: error?.code,
        auth_error: isAuthError(error),
        failed_rounds: failedRounds,
      });
      if (config.once || isAuthError(error)) throw error;
    }
    const delay = config.pollMs * Math.min(4, Math.max(1, failedRounds));
    await sleep(delay, isStopped);
  }
}

async function main() {
  const config = loadConfig(process.env);
  const logger = createLogger({
    level: config.logLevel,
    base: {
      component: "reviewer",
      project_id: config.projectId,
      agent_id: config.agentId,
    },
  });
  const mcp = new McpClient({
    url: config.mcpUrl,
    token: config.reviewerToken,
    timeoutMs: config.mcpTimeoutMs,
  });
  await mcp.initialize();
  let stopped = false;
  const markStopped = () => {
    stopped = true;
  };
  process.on("SIGTERM", markStopped);
  process.on("SIGINT", markStopped);
  const outcome = await runReviewer({
    config,
    logger,
    mcp,
    isStopped: () => stopped,
  });
  logger.info("reviewer encerrado", { processed: outcome.processed });
}

const isEntry =
  process.argv[1] &&
  path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isEntry) {
  main().catch((error) => {
    process.stderr.write(
      `${JSON.stringify({
        ts: new Date().toISOString(),
        level: "error",
        msg: "reviewer falhou",
        error: error?.message ?? String(error),
        code: error?.code,
      })}\n`,
    );
    process.exitCode = 1;
  });
}
