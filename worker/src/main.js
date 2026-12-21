import fs from "node:fs";
import path from "node:path";
import { loadConfig } from "./config.js";
import { createLogger } from "./log.js";
import { McpClient } from "./mcp.js";
import { WorkerState } from "./state.js";
import { WorkerRunner } from "./runner.js";
import { WorkerError, isAuthError } from "./errors.js";

function prepareDataLayout(config) {
  // The supervisor's state.json lives in /data (root 0600) and cannot be
  // touched by the agent process (uid/gid 10001). The agent only uses
  // /data/agent (0700), pre-created in the image and owned by its uid/gid.
  fs.mkdirSync(config.dataDir, { recursive: true, mode: 0o750 });
  const isRoot = typeof process.getuid === "function" && process.getuid() === 0;
  if (!isRoot) return;
  fs.chmodSync(config.dataDir, 0o750);
  const agentDir = path.join(config.dataDir, "agent");
  fs.mkdirSync(agentDir, { recursive: true, mode: 0o700 });
  const stat = fs.statSync(agentDir);
  if (stat.uid !== config.childUid || stat.gid !== config.childGid) {
    throw new Error(
      `agent directory ${agentDir} is owned by ${stat.uid}:${stat.gid}; ` +
        `expected ${config.childUid}:${config.childGid}`,
    );
  }
  // The root supervisor does not have CAP_FOWNER/CHOWN: /data/agent is pre-created in
  // the image and owned by the agent uid/gid; we only validate that it is not
  // more open than 0700.
  if ((stat.mode & 0o077) !== 0) {
    throw new Error(
      `agent directory ${agentDir} has overly broad permissions (${(stat.mode & 0o777).toString(8)}); expected 700`,
    );
  }
}

async function main() {
  // Checkout files are readable by the infra group (orchestrator); private
  // data (state.json, home) uses stricter explicit modes.
  process.umask(0o007);
  let config;
  try {
    config = loadConfig(process.env);
  } catch (error) {
    process.stderr.write(
      `${JSON.stringify({
        ts: new Date().toISOString(),
        level: "error",
        msg: "invalid configuration",
        error: error?.message ?? String(error),
      })}\n`,
    );
    return 2;
  }
  try {
    prepareDataLayout(config);
  } catch (error) {
    process.stderr.write(
      `${JSON.stringify({
        ts: new Date().toISOString(),
        level: "error",
        msg: "invalid data layout",
        error: error?.message ?? String(error),
      })}\n`,
    );
    return 2;
  }
  const logger = createLogger({
    base: {
      project_id: config.projectId,
      worker_id: config.workerId,
      agent_id: config.agentId,
    },
  });
  const mcp = new McpClient({
    url: config.mcpUrl,
    token: config.orchestratorToken,
    timeoutMs: config.mcpTimeoutMs,
  });
  const state = new WorkerState(config.dataDir);
  const runner = new WorkerRunner({ config, mcp, state, logger });

  let shuttingDown = false;
  const requestShutdown = (signal) => {
    if (shuttingDown) return;
    shuttingDown = true;
    runner.signalShutdown();
    logger.info("shutdown signal received; finishing with state preserved", {
      signal,
    });
  };
  process.on("SIGTERM", () => requestShutdown("SIGTERM"));
  process.on("SIGINT", () => requestShutdown("SIGINT"));

  try {
    const code = await runner.run();
    return code;
  } catch (error) {
    if (isAuthError(error)) {
      logger.error("authentication rejected by the orchestrator", {
        error: error.message,
      });
    } else if (error instanceof WorkerError) {
      logger.error("worker failed", { error: error.message, fatal: error.fatal });
    } else {
      logger.error("worker failed", {
        error: error?.stack ?? error?.message ?? String(error),
      });
    }
    return 1;
  }
}

main()
  .then((code) => {
    process.exitCode = code;
  })
  .catch((error) => {
    process.stderr.write(
      `${JSON.stringify({
        ts: new Date().toISOString(),
        level: "error",
        msg: "unhandled error in worker",
        error: error?.stack ?? error?.message ?? String(error),
      })}\n`,
    );
    process.exitCode = 1;
  });
