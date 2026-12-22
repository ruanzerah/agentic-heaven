import path from "node:path";
import { fileURLToPath } from "node:url";
import { loadConfig } from "./config.js";
import { createLogger } from "./log.js";
import {
  McpClient,
  OwnerMcpClient,
  OWNER_MCP_TOOLS,
  WORKSPACE_OPERATOR_MCP_TOOLS,
} from "./mcp.js";
import { createOpenBotAdapter } from "./adapter.js";
import { createOpenBotServer } from "./server.js";
import { OpenBotError } from "./errors.js";

async function main() {
  const config = loadConfig(process.env);
  const logger = createLogger({
    level: config.logLevel,
    base: {
      component: "openbot",
      ...(config.workspaceMode ? {} : { project_id: config.projectId }),
    },
  });
  const token = config.workspaceMode ? config.workspaceToken : config.ownerToken;
  const rawClient = new McpClient({
    url: config.mcpUrl,
    token,
    timeoutMs: config.mcpTimeoutMs,
  });
  const ownerClient = new OwnerMcpClient({
    client: rawClient,
    allowed: config.workspaceMode ? WORKSPACE_OPERATOR_MCP_TOOLS : OWNER_MCP_TOOLS,
  });
  try {
    await ownerClient.initialize();
  } catch (error) {
    // OpenBot is only UI/client: if the control plane is down at boot, it
    // keeps serving /health and the UI reconnects (lazy initialize) on the
    // next call.
    logger.warn("control plane unavailable at OpenBot boot", {
      code: error?.code,
      error: String(error?.message ?? error).slice(0, 300),
    });
  }
  const adapter = createOpenBotAdapter({
    mcpClient: ownerClient,
    projectId: config.projectId,
    agentId: config.agentId,
    workspaceMode: config.workspaceMode,
  });
  const server = createOpenBotServer({
    adapter,
    accessToken: config.accessToken,
    logger,
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(config.port, config.bind, resolve);
  });
  logger.info("OpenBot listening", { bind: config.bind, port: config.port });
  let closing = false;
  const shutdown = () => {
    if (closing) return;
    closing = true;
    server.close(() => {
      logger.info("OpenBot stopped");
      process.exit(0);
    });
    setTimeout(() => process.exit(0), 3000).unref();
  };
  process.on("SIGTERM", shutdown);
  process.on("SIGINT", shutdown);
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
        msg: "openbot failed",
        error: error instanceof OpenBotError ? error.message : String(error?.message ?? error),
        code: error?.code,
      })}\n`,
    );
    process.exitCode = 1;
  });
}
