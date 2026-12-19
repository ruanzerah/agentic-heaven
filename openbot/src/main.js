import path from "node:path";
import { fileURLToPath } from "node:url";
import { loadConfig } from "./config.js";
import { createLogger } from "./log.js";
import { McpClient, OwnerMcpClient } from "./mcp.js";
import { createOpenBotAdapter } from "./adapter.js";
import { createOpenBotServer } from "./server.js";
import { OpenBotError } from "./errors.js";

async function main() {
  const config = loadConfig(process.env);
  const logger = createLogger({
    level: config.logLevel,
    base: { component: "openbot", project_id: config.projectId },
  });
  const rawClient = new McpClient({
    url: config.mcpUrl,
    token: config.ownerToken,
    timeoutMs: config.mcpTimeoutMs,
  });
  const ownerClient = new OwnerMcpClient({ client: rawClient });
  try {
    await ownerClient.initialize();
  } catch (error) {
    // O OpenBot e apenas UI/cliente: se o control plane estiver fora no boot,
    // continua servindo /health e a UI e reconecta (lazy initialize) na
    // proxima chamada.
    logger.warn("control plane indisponivel no boot do OpenBot", {
      code: error?.code,
      error: String(error?.message ?? error).slice(0, 300),
    });
  }
  const adapter = createOpenBotAdapter({
    mcpClient: ownerClient,
    projectId: config.projectId,
    agentId: config.agentId,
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
  logger.info("OpenBot ouvindo", { bind: config.bind, port: config.port });
  let closing = false;
  const shutdown = () => {
    if (closing) return;
    closing = true;
    server.close(() => {
      logger.info("OpenBot encerrado");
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
        msg: "openbot falhou",
        error: error instanceof OpenBotError ? error.message : String(error?.message ?? error),
        code: error?.code,
      })}\n`,
    );
    process.exitCode = 1;
  });
}
