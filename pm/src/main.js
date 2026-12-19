import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { loadConfig } from "./config.js";
import { createLogger } from "./log.js";
import { McpClient, PmMcpClient } from "./mcp.js";
import { isAuthError, PmError } from "./errors.js";
import { buildPendingTurn, finalizeFailedTurn, runPmTurn } from "./pm.js";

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

export function stateFilePath(config) {
  return path.join(config.stateDir, "pm-state.json");
}

export function loadState(config) {
  fs.mkdirSync(config.stateDir, { recursive: true, mode: 0o700 });
  const file = stateFilePath(config);
  if (!fs.existsSync(file)) {
    return { version: 1, last_message_id: 0, pending: null };
  }
  let parsed;
  try {
    parsed = JSON.parse(fs.readFileSync(file, "utf8"));
  } catch (error) {
    throw new PmError(`estado do PM invalido em ${file}: ${error?.message ?? error}`, {
      code: "invalid_state",
    });
  }
  const last = Number(parsed?.last_message_id ?? 0);
  if (!Number.isInteger(last) || last < 0) {
    throw new PmError("last_message_id invalido no estado do PM", { code: "invalid_state" });
  }
  return {
    version: 1,
    last_message_id: last,
    pending: parsed?.pending && typeof parsed.pending === "object" ? parsed.pending : null,
  };
}

export function saveState(config, state) {
  fs.mkdirSync(config.stateDir, { recursive: true, mode: 0o700 });
  const file = stateFilePath(config);
  const tmp = `${file}.tmp-${process.pid}`;
  fs.writeFileSync(tmp, `${JSON.stringify(state, null, 2)}\n`, { mode: 0o600 });
  fs.renameSync(tmp, file);
}

export async function runPm({ config, logger, mcp, isStopped = () => false }) {
  const state = loadState(config);
  const persist = () => saveState(config, state);
  let processed = 0;
  let failedRounds = 0;
  let lastOutcome = null;

  for (;;) {
    if (isStopped()) return { processed, stopped: true, last_outcome: lastOutcome };
    try {
      if (!state.pending) {
        const messages = await mcp.callTool("read_chat", {
          project_id: config.projectId,
          since_id: state.last_message_id,
        });
        const list = Array.isArray(messages) ? messages : [];
        if (list.length === 0) {
          failedRounds = 0;
          if (config.once) return { processed, stopped: false, last_outcome: lastOutcome };
        } else {
          const owner = list.find(
            (m) =>
              m &&
              m.sender === "owner" &&
              Number.isInteger(m.message_id) &&
              m.message_id > state.last_message_id,
          );
          if (!owner) {
            const maxId = list.reduce(
              (max, m) =>
                Number.isInteger(m?.message_id) && m.message_id > max ? m.message_id : max,
              state.last_message_id,
            );
            if (maxId > state.last_message_id) {
              state.last_message_id = maxId;
              persist();
            }
            failedRounds = 0;
            if (config.once) return { processed, stopped: false, last_outcome: lastOutcome };
          } else {
            state.pending = await buildPendingTurn({
              owner,
              chatBatch: list,
              config,
              mcp,
              logger,
            });
            persist();
            logger.info("mensagem do dono recebida", {
              message_id: owner.message_id,
              chars: String(owner.message ?? "").length,
            });
          }
        }
      }

      if (state.pending) {
        logger.info("executando turno do PM", {
          message_id: state.pending.message_id,
          attempt: Number(state.pending.attempts ?? 0) + 1,
          resumed:
            Number(state.pending.round ?? 0) > 0 ||
            Number(state.pending.action_seq ?? 0) > 0 ||
            (Array.isArray(state.pending.staged_actions) &&
              state.pending.staged_actions.length > 0) ||
            state.pending.staged_reply != null,
        });
        lastOutcome = await runPmTurn({ state, config, mcp, logger, persist });
        processed += 1;
        state.last_message_id = Math.max(state.last_message_id, state.pending.message_id);
        state.pending = null;
        persist();
        failedRounds = 0;
        logger.info("turno do PM processado", {
          message_id: lastOutcome.message_id,
          status: lastOutcome.status,
          actions_executed: lastOutcome.actions_executed,
          chat_message_id: lastOutcome.chat_message_id,
        });
        if (config.once) return { processed, stopped: false, last_outcome: lastOutcome };
      }
    } catch (error) {
      if (isAuthError(error)) throw error;
      failedRounds += 1;
      logger.error("erro no ciclo do PM", {
        error: String(error?.message ?? error).slice(0, 600),
        code: error?.code,
        failed_rounds: failedRounds,
      });
      if (state.pending) {
        const attempts = Number(state.pending.attempts ?? 0) + 1;
        state.pending.attempts = attempts;
        if (attempts >= config.maxAttempts) {
          lastOutcome = await finalizeFailedTurn({
            pending: state.pending,
            config,
            mcp,
            logger,
            error,
          });
          state.last_message_id = Math.max(state.last_message_id, state.pending.message_id);
          state.pending = null;
          persist();
          failedRounds = 0;
          if (config.once) return { processed, stopped: false, last_outcome: lastOutcome };
        } else {
          state.pending.model_decision = null;
          persist();
          if (config.once) continue;
        }
      } else if (config.once) {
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
      component: "pm",
      project_id: config.projectId,
      agent_id: config.agentId,
    },
  });
  const rawClient = new McpClient({
    url: config.mcpUrl,
    token: config.pmToken,
    timeoutMs: config.mcpTimeoutMs,
  });
  const mcp = new PmMcpClient({ client: rawClient });
  await mcp.initialize();
  let stopped = false;
  const markStopped = () => {
    stopped = true;
  };
  process.on("SIGTERM", markStopped);
  process.on("SIGINT", markStopped);
  const outcome = await runPm({
    config,
    logger,
    mcp,
    isStopped: () => stopped,
  });
  logger.info("pm encerrado", { processed: outcome.processed });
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
        msg: "pm falhou",
        error: error?.message ?? String(error),
        code: error?.code,
      })}\n`,
    );
    process.exitCode = 1;
  });
}
