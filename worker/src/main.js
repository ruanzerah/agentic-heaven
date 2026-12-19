import fs from "node:fs";
import path from "node:path";
import { loadConfig } from "./config.js";
import { createLogger } from "./log.js";
import { McpClient } from "./mcp.js";
import { WorkerState } from "./state.js";
import { WorkerRunner } from "./runner.js";
import { WorkerError, isAuthError } from "./errors.js";

function prepareDataLayout(config) {
  // O state.json do supervisor fica em /data (root 0600) e nao pode ser
  // tocado pelo processo do agente (uid/gid 10001). O agente usa somente
  // /data/agent (0700), pre-criado na imagem e pertencente ao uid/gid dele.
  fs.mkdirSync(config.dataDir, { recursive: true, mode: 0o750 });
  const isRoot = typeof process.getuid === "function" && process.getuid() === 0;
  if (!isRoot) return;
  fs.chmodSync(config.dataDir, 0o750);
  const agentDir = path.join(config.dataDir, "agent");
  fs.mkdirSync(agentDir, { recursive: true, mode: 0o700 });
  const stat = fs.statSync(agentDir);
  if (stat.uid !== config.childUid || stat.gid !== config.childGid) {
    throw new Error(
      `diretorio do agente ${agentDir} pertence a ${stat.uid}:${stat.gid}; ` +
        `esperado ${config.childUid}:${config.childGid}`,
    );
  }
  // O supervisor root nao tem CAP_FOWNER/CHOWN: /data/agent e pre-criado na
  // imagem pertencente ao uid/gid do agente; apenas validamos que nao esta
  // mais aberto que 0700.
  if ((stat.mode & 0o077) !== 0) {
    throw new Error(
      `diretorio do agente ${agentDir} com permissoes amplas (${(stat.mode & 0o777).toString(8)}); esperado 700`,
    );
  }
}

async function main() {
  // Arquivos do checkout ficam legiveis pelo grupo infra (orchestrator); dados
  // privados (state.json, home) usam modos explicitos mais restritos.
  process.umask(0o007);
  let config;
  try {
    config = loadConfig(process.env);
  } catch (error) {
    process.stderr.write(
      `${JSON.stringify({
        ts: new Date().toISOString(),
        level: "error",
        msg: "configuracao invalida",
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
        msg: "layout de dados invalido",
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
    logger.info("sinal de encerramento recebido; finalizando com estado preservado", {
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
      logger.error("autenticacao rejeitada no orquestrador", {
        error: error.message,
      });
    } else if (error instanceof WorkerError) {
      logger.error("worker falhou", { error: error.message, fatal: error.fatal });
    } else {
      logger.error("worker falhou", {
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
        msg: "erro nao tratado no worker",
        error: error?.stack ?? error?.message ?? String(error),
      })}\n`,
    );
    process.exitCode = 1;
  });
