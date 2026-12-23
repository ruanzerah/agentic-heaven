import fs from "node:fs";
import path from "node:path";
import { createLogger } from "./log.js";
import { DurableWorkerSession } from "./durable.js";
import { buildSystemPrompt } from "./prompt.js";
import { createWorkerToolsExtension } from "./tools.js";
import { prepareCheckoutForJob } from "./checkout.js";
import { commitForPullRequest } from "./pr.js";
import { deserializeError, serializeError, McpToolError } from "./errors.js";

const DURABLE_FIELDS = [
  "conversation_id",
  "active_kind",
  "active_request_id",
  "continues",
  "last_submission_id",
];
const ALLOWED_CHILD_TOOLS = new Set(["open_pr", "list_prs", "post_chat"]);

process.umask(0o007);

let inputBuffer = "";
let closing = false;
let abortRequested = false;
let config;
let logger;
let currentJob;
let session;
let checkoutDir;
let home;
let agentDir;
let contextPath;
let mcpSeq = 1;
const pendingMcp = new Map();

function send(message) {
  if (!process.stdout.writable || process.stdout.destroyed) return;
  try {
    process.stdout.write(`${JSON.stringify(message)}\n`);
  } catch {
    // parent disappeared; shutdown is handled at the end of stdin/stdout
  }
}

function atomicWriteJson(filePath, value) {
  const dir = path.dirname(filePath);
  const tmpPath = path.join(
    dir,
    `.ctx.${process.pid}.${Date.now()}.${Math.random().toString(16).slice(2)}.tmp`,
  );
  const data = `${JSON.stringify(value, null, 2)}\n`;
  let fd;
  try {
    fd = fs.openSync(tmpPath, "wx", 0o600);
    fs.writeFileSync(fd, data, "utf8");
    fs.fsyncSync(fd);
    fs.closeSync(fd);
    fd = undefined;
    fs.renameSync(tmpPath, filePath);
  } catch (error) {
    if (fd !== undefined) {
      try {
        fs.closeSync(fd);
      } catch {
        // ignore
      }
    }
    try {
      fs.unlinkSync(tmpPath);
    } catch {
      // ignore
    }
    throw error;
  }
}

function contextPayload(job) {
  const payload = { durable_task_id: job.durable_task_id };
  for (const field of DURABLE_FIELDS) {
    if (job[field] !== undefined) payload[field] = job[field];
  }
  return payload;
}

function loadLocalContext(durableTaskId) {
  if (!fs.existsSync(contextPath)) return null;
  try {
    const parsed = JSON.parse(fs.readFileSync(contextPath, "utf8"));
    if (parsed && parsed.durable_task_id === durableTaskId) return parsed;
  } catch {
    // corrupted local context is ignored; the conversation is recreated
  }
  return null;
}

function persistContext(job) {
  try {
    atomicWriteJson(contextPath, contextPayload(job));
  } catch (error) {
    logger?.warn("failed to persist local agent context", {
      ticket_id: job?.ticket_id,
      error: error?.message ?? String(error),
    });
  }
}

function updateJob(patch) {
  if (!currentJob) return undefined;
  if (!patch || Object.keys(patch).length === 0) return currentJob;
  currentJob = { ...currentJob, ...patch };
  persistContext(currentJob);
  // PR identity comes from the supervisor's MCP response.
  const durable = Object.fromEntries(Object.entries(patch).filter(([key]) => DURABLE_FIELDS.includes(key)));
  if (Object.keys(durable).length) send({ type: "job_patch", patch: durable });
  return currentJob;
}

const childMcp = {
  async callTool(name, args = {}) {
    if (!ALLOWED_CHILD_TOOLS.has(name)) {
      throw new McpToolError(
        "forbidden",
        `tool ${name} is not allowed in the agent process`,
      );
    }
    if (!currentJob) {
      throw new McpToolError("invalid_state", "agent has no active job to call MCP");
    }
    const id = mcpSeq++;
    return await new Promise((resolve, reject) => {
      pendingMcp.set(id, { resolve, reject });
      send({ type: "mcp_call", id, name, args });
    });
  },
};

function handleMcpResponse(message) {
  const pending = pendingMcp.get(message.id);
  if (!pending) return;
  pendingMcp.delete(message.id);
  if (message.ok) pending.resolve(message.result);
  else pending.reject(deserializeError(message.error));
}

async function handleOpen(message) {
  try {
    config = message.config;
    agentDir = path.join(config.dataDir, "agent");
    contextPath = path.join(agentDir, "job-context.json");
    home = path.join(agentDir, "home");
    fs.mkdirSync(agentDir, { recursive: true, mode: 0o700 });
    fs.mkdirSync(home, { recursive: true, mode: 0o700 });
    process.env.HOME = home;
    // Agent's global git config: the source repo may belong to another uid
    // (root/orchestrator) and the local clone uses git-upload-pack, which only honors
    // safe.directory from protected (global) config; sharedRepository
    // keeps the checkout readable by the infra group (orchestrator).
    const gitconfigPath = path.join(home, ".gitconfig");
    fs.writeFileSync(
      gitconfigPath,
      "[safe]\n\tdirectory = *\n[core]\n\tsharedRepository = group\n",
      { mode: 0o600 },
    );
    try {
      fs.chmodSync(gitconfigPath, 0o600);
    } catch {
      // file already belongs to the agent
    }

    logger = createLogger({
      base: {
        project_id: config.projectId,
        worker_id: config.workerId,
        agent_id: config.agentId,
      },
    });

    let job = { ...message.job };
    const local = loadLocalContext(job.durable_task_id);
    if (local) {
      for (const field of DURABLE_FIELDS) {
        if (local[field] !== undefined) job[field] = local[field];
      }
    }
    currentJob = job;
    persistContext(currentJob);

    const prepared = await prepareCheckoutForJob(currentJob, {
      fresh: message.fresh === true,
      config,
      project: message.project,
      home,
      logger,
    });
    checkoutDir = prepared.checkoutDir;
    logger.info("checkout ready", {
      ticket_id: currentJob.ticket_id,
      branch: currentJob.branch,
      checkout_dir: checkoutDir,
      reused: prepared.reused,
    });

    const systemPrompt = buildSystemPrompt(
      currentJob,
      message.project?.effective_profile ?? null,
      message.project?.stack ?? null,
    );
    const extension = createWorkerToolsExtension({
      mcp: childMcp,
      job: currentJob,
      checkoutDir,
      home,
      sharedRoot: config.sharedRoot,
      projectId: config.projectId,
      systemPrompt,
      onPrOpened: (pr) => {
        if (pr?.pr_id) updateJob({ pr_id: pr.pr_id });
      },
      logger,
    });

    session = new DurableWorkerSession({
      // The child can only write to /data/agent (0700 uid/gid 10001); the
      // supervisor's state.json remains in /data (root 0600).
      config: { ...config, dataDir: agentDir },
      job: currentJob,
      checkoutDir,
      toolsExtension: extension,
      logger,
      getJob: () => currentJob,
      updateJob,
      shouldAbort: () => abortRequested || closing,
    });
    await session.open();
    send({
      type: "opened",
      checkoutDir,
      reused: prepared.reused,
      conversation_id: currentJob.conversation_id,
    });
  } catch (error) {
    send({ type: "open_error", error: serializeError(error) });
  }
}

async function handleRun() {
  try {
    if (!session) {
      send({
        type: "result_error",
        error: serializeError(new Error("run received before open")),
      });
      return;
    }
    const result = await session.run();
    if (result.status === "done") {
      let commitHead;
      try {
        commitHead = await commitForPullRequest({
          checkoutDir,
          home,
          sharedRoot: config.sharedRoot,
          projectId: config.projectId,
          job: currentJob,
          finalAnswer: result.answer,
          logger,
        });
      } catch (error) {
        send({
          type: "result",
          result: {
            status: "done",
            answer: result.answer,
            continues: result.continues,
            commitError: serializeError(error),
          },
        });
        return;
      }
      send({
        type: "result",
        result: {
          status: "done",
          answer: result.answer,
          continues: result.continues,
          commitHead,
        },
      });
      return;
    }
    if (result.status === "failed") {
      send({
        type: "result",
        result: {
          status: "failed",
          continues: result.continues,
          settled: {
            reason: result.settled?.reason,
            detail: result.settled?.detail,
          },
        },
      });
      return;
    }
    send({
      type: "result",
      result: { status: result.status ?? "failed", continues: result.continues },
    });
  } catch (error) {
    send({ type: "result_error", error: serializeError(error) });
  }
}

async function handleAbort() {
  abortRequested = true;
  try {
    await session?.abort();
  } catch (error) {
    logger?.warn("failed to abort durable conversation", {
      error: error?.message ?? String(error),
    });
  }
}

async function handleClose() {
  closing = true;
  abortRequested = true;
  const forceExit = setTimeout(() => process.exit(0), 5000);
  forceExit.unref?.();
  try {
    await session?.close();
  } finally {
    clearTimeout(forceExit);
    process.exit(0);
  }
}

function handleProtocolMessage(message) {
  if (!message || typeof message !== "object") return;
  switch (message.type) {
    case "open":
      void handleOpen(message);
      break;
    case "run":
      void handleRun();
      break;
    case "abort":
      void handleAbort();
      break;
    case "close":
      void handleClose();
      break;
    case "mcp_response":
      handleMcpResponse(message);
      break;
    default:
      break;
  }
}

async function shutdownOnParentLoss() {
  if (closing) return;
  closing = true;
  abortRequested = true;
  // Do not let a pending tool/submission hold an orphan process if the
  // supervisor disappears (SIGKILL): abort and force exit after a few seconds.
  const forceExit = setTimeout(() => process.exit(1), 3000);
  forceExit.unref?.();
  try {
    await session?.abort();
  } catch {
    // ignore
  }
  try {
    await session?.close();
  } catch {
    // ignore
  }
  clearTimeout(forceExit);
  process.exit(1);
}

process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  inputBuffer += chunk;
  let idx;
  while ((idx = inputBuffer.indexOf("\n")) !== -1) {
    const line = inputBuffer.slice(0, idx).trim();
    inputBuffer = inputBuffer.slice(idx + 1);
    if (!line) continue;
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      continue;
    }
    handleProtocolMessage(message);
  }
});
process.stdin.on("end", () => {
  void shutdownOnParentLoss();
});
process.stdin.on("close", () => {
  void shutdownOnParentLoss();
});
process.stdout.on("error", () => {
  void shutdownOnParentLoss();
});
process.on("SIGTERM", () => {
  void shutdownOnParentLoss();
});
process.on("SIGINT", () => {
  void shutdownOnParentLoss();
});
