import path from "node:path";
import { fileURLToPath } from "node:url";
import { loadConfig } from "./config.js";
import { createLogger } from "./log.js";
import { McpClient } from "./mcp.js";
import { isAuthError } from "./errors.js";
import { runValidation } from "./phases.js";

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

export async function runValidator({ config, logger, mcp, isStopped = () => false }) {
  let processed = 0;
  let failedRounds = 0;
  for (;;) {
    if (isStopped()) return { processed, stopped: true };
    try {
      const claim = await mcp.callTool("claim_validation", {
        project_id: config.projectId,
      });
      if (claim?.claimed === true) {
        processed += 1;
        failedRounds = 0;
        logger.info("validacao reivindicada", {
          validation_id: claim.validation?.validation_id,
          resumed: claim.resumed === true,
          head_sha: claim.head_sha,
          branch: claim.branch,
        });
        const result = await runValidation({
          config,
          claim,
          mcp,
          logger,
        });
        logger.info("validacao concluida", {
          validation_id: claim.validation?.validation_id,
          passed: result.passed,
          summary: result.summary,
        });
        if (config.once) return { processed, stopped: false };
        continue;
      }
      failedRounds = 0;
      if (config.once) return { processed, stopped: false };
    } catch (error) {
      failedRounds += 1;
      logger.error("erro no ciclo do validator", {
        error: error?.message ?? String(error),
        code: error?.code,
        auth_error: isAuthError(error),
        failed_rounds: failedRounds,
      });
      if (config.once) {
        throw error;
      }
      if (isAuthError(error)) {
        // Token invalido/escopado errado nao melhora em retry local; deixa o
        // container reiniciar/receber config nova sem loop quente.
        throw error;
      }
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
      component: "validator",
      project_id: config.projectId,
      agent_id: config.agentId,
    },
  });
  const mcp = new McpClient({
    url: config.mcpUrl,
    token: config.orchestratorToken,
    timeoutMs: config.mcpTimeoutMs,
  });
  await mcp.initialize();
  let stopped = false;
  const markStopped = () => {
    stopped = true;
  };
  process.on("SIGTERM", markStopped);
  process.on("SIGINT", markStopped);
  const outcome = await runValidator({
    config,
    logger,
    mcp,
    isStopped: () => stopped,
  });
  logger.info("validator encerrado", { processed: outcome.processed });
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
        msg: "validator falhou",
        error: error?.message ?? String(error),
        code: error?.code,
      })}\n`,
    );
    process.exitCode = 1;
  });
}
