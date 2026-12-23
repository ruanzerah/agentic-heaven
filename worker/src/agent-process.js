import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import {
  McpToolError,
  WorkerError,
  deserializeError,
  serializeError,
} from "./errors.js";

const CHILD_ENTRY = fileURLToPath(new URL("./agent-child.js", import.meta.url));
const ALLOWED_CHILD_TOOLS = new Set(["open_pr", "list_prs", "post_chat"]);
// Only the project's inference credential, display and development database.
// The child never inherits MCP, proxy admin or provider credentials.
const AGENT_ENV_PASSTHROUGH = [
  "MODEL_PROXY_TOKEN",
  "DISPLAY",
  "WORKER_DB_HOST",
  "WORKER_DB_PORT",
  "WORKER_DB_NAME",
  "WORKER_DB_USER",
  "WORKER_DB_PASSWORD",
];
const ALLOWED_JOB_PATCH = new Set([
  "conversation_id",
  "active_kind",
  "active_request_id",
  "continues",
  "last_submission_id",
  "pr_id",
]);
const STACK_ENV_KEY = /^[A-Z][A-Z0-9_]{0,63}$/;
const STACK_ENV_RESERVED_PREFIX = /^(ORCHESTRATOR_|MODEL_PROXY_|GITHUB_|VALIDATOR_|OPENBOT_|REVIEWER_)/;
const STACK_ENV_SECRET_MARKER = /(PASSWORD|PASSWD|SECRET|TOKEN|CREDENTIAL|API_KEY|PRIVATE_KEY)/;
const STACK_ENV_RESERVED = new Set([
  "NODE_PATH",
  "NPM_CONFIG_CACHE",
  "NPM_CONFIG_PREFIX",
  "NPM_CONFIG_USERCONFIG",
  "NPM_CONFIG_GLOBALCONFIG",
  "PI_CODING_AGENT_DIR",
  "XDG_CACHE_HOME",
  "XDG_CONFIG_HOME",
  "XDG_DATA_HOME",
  "XDG_STATE_HOME",
  "PATH",
  "HOME",
  "DISPLAY",
  "PROJECT_ID",
  "WORKER_ID",
  "AGENT_ID",
  "NODE_ENV",
  "NODE_OPTIONS",
  "LD_PRELOAD",
  "LD_LIBRARY_PATH",
]);

function stackEndpointEnvKeys(project) {
  const endpoints = project?.stack?.endpoints;
  if (!Array.isArray(endpoints)) return [];
  const keys = new Set();
  for (const endpoint of endpoints) {
    for (const key of [endpoint?.host_env, endpoint?.port_env]) {
      if (typeof key !== "string" || !STACK_ENV_KEY.test(key)) continue;
      if (STACK_ENV_RESERVED.has(key)) continue;
      if (STACK_ENV_RESERVED_PREFIX.test(key) || STACK_ENV_SECRET_MARKER.test(key)) continue;
      keys.add(key);
    }
  }
  return [...keys];
}

function buildChildConfig(config) {
  return {
    projectId: config.projectId,
    workerId: config.workerId,
    agentId: config.agentId,
    workspaceRoot: config.workspaceRoot,
    sharedRoot: config.sharedRoot,
    sourceRepo: config.sourceRepo,
    dataDir: config.dataDir,
    modelProxyUrl: config.modelProxyUrl,
    maxTurns: config.maxTurns,
    modelContextWindow: config.modelContextWindow,
    modelMaxTokens: config.modelMaxTokens,
    baseBranch: config.baseBranch,
  };
}

export function buildChildEnv(config, project) {
  const env = {
    PATH: process.env.PATH || "/usr/local/bin:/usr/bin:/bin",
    HOME: path.join(config.dataDir, "agent", "home"),
    LANG: process.env.LANG || "C.UTF-8",
    LC_ALL: process.env.LC_ALL || "C.UTF-8",
    TERM: process.env.TERM || "dumb",
    GIT_TERMINAL_PROMPT: "0",
    GIT_CONFIG_NOSYSTEM: "1",
    NODE_ENV: "production",
  };
  if (process.env.WORKER_LOG_LEVEL) {
    env.WORKER_LOG_LEVEL = process.env.WORKER_LOG_LEVEL;
  }
  const keys = new Set([...AGENT_ENV_PASSTHROUGH, ...stackEndpointEnvKeys(project)]);
  for (const key of keys) {
    const value = process.env[key];
    if (typeof value === "string" && value.trim() !== "") {
      env[key] = value;
    }
  }
  return env;
}

function delay(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function filterPatch(patch) {
  if (!patch || typeof patch !== "object" || Array.isArray(patch)) return null;
  const clean = {};
  for (const [key, value] of Object.entries(patch)) {
    if (ALLOWED_JOB_PATCH.has(key)) clean[key] = value;
  }
  return Object.keys(clean).length > 0 ? clean : null;
}

/**
 * Agent child process (Pi Durable + tools). Runs without the
 * orchestrator token in environment/memory; privileged MCP calls go through
 * this parent process via pipe, and in the container the child runs with uid/gid
 * 10001 (infra group) while the root supervisor has no DAC/PTRACE.
 */
export class AgentProcess {
  constructor({
    config,
    job,
    project,
    fresh = false,
    mcp,
    logger,
    onJobPatch,
    onPrOpened,
  }) {
    this.config = config;
    this.job = job;
    this.project = project;
    this.fresh = fresh;
    this.mcp = mcp;
    this.logger = logger;
    this.onJobPatch = onJobPatch;
    this.onPrOpened = onPrOpened;
    this.child = undefined;
    this.exited = false;
    this.closed = false;
    this.stdoutBuffer = "";
    this.pendingOpen = undefined;
    this.pendingRun = undefined;
    this.exitInfo = undefined;
    this.exitPromise = undefined;
  }

  #send(message) {
    const child = this.child;
    if (!child || !child.stdin || child.stdin.destroyed) {
      throw new WorkerError("agent process unavailable", {
        code: "agent_unavailable",
      });
    }
    child.stdin.write(`${JSON.stringify(message)}\n`);
  }

  #trySend(message) {
    try {
      this.#send(message);
    } catch {
      // child process already exited; waiters are rejected on the exit event
    }
  }

  #spawn() {
    const options = {
      stdio: ["pipe", "pipe", "inherit"],
      env: buildChildEnv(this.config, this.project),
      cwd: process.cwd(),
    };
    let command = process.execPath;
    let args = [CHILD_ENTRY];
    const isRoot = typeof process.getuid === "function" && process.getuid() === 0;
    if (isRoot) {
      // setpriv (util-linux, present in the node:bookworm-slim image) clears
      // supplementary groups inherited from root in addition to switching uid/gid. Fallback
      // to spawn uid/gid if setpriv does not exist on the local host.
      const setpriv = ["/usr/bin/setpriv", "/bin/setpriv"].find((candidate) =>
        fs.existsSync(candidate),
      );
      if (setpriv) {
        command = setpriv;
        args = [
          `--reuid=${this.config.childUid}`,
          `--regid=${this.config.childGid}`,
          "--clear-groups",
          "--",
          process.execPath,
          CHILD_ENTRY,
        ];
      } else {
        options.uid = this.config.childUid;
        options.gid = this.config.childGid;
      }
    } else if (
      this.config.childUid !== process.getuid() ||
      this.config.childGid !== process.getgid()
    ) {
      this.logger?.debug(
        "not root, cannot drop uid for agent process; running locally with current uid",
        { uid: process.getuid(), expected_uid: this.config.childUid },
      );
    }

    const child = spawn(command, args, options);
    this.child = child;
    child.stdin.on("error", () => {});
    this.exitPromise = new Promise((resolve) => {
      child.on("exit", (code, signal) => {
        this.exited = true;
        this.exitInfo = { code, signal };
        const error = new WorkerError(
          `agent process exited unexpectedly (code=${code} signal=${signal})`,
          { code: "agent_exited" },
        );
        if (this.pendingOpen) {
          const pending = this.pendingOpen;
          this.pendingOpen = undefined;
          pending.reject(error);
        }
        if (this.pendingRun) {
          const pending = this.pendingRun;
          this.pendingRun = undefined;
          pending.reject(error);
        }
        resolve(this.exitInfo);
      });
    });
    child.on("error", (error) => {
      this.exited = true;
      const wrapped = new WorkerError(
        `failed to start agent process: ${error?.message ?? error}`,
        { code: "agent_spawn_failed" },
      );
      if (this.pendingOpen) {
        const pending = this.pendingOpen;
        this.pendingOpen = undefined;
        pending.reject(wrapped);
      }
      if (this.pendingRun) {
        const pending = this.pendingRun;
        this.pendingRun = undefined;
        pending.reject(wrapped);
      }
      if (!this.exitInfo) {
        this.exitInfo = { code: null, signal: null, error: wrapped };
        if (this.exitPromise) this.exitPromise = Promise.resolve(this.exitInfo);
        else this.exitPromise = Promise.resolve(this.exitInfo);
      }
    });
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => this.#onStdout(chunk));
  }

  #onStdout(chunk) {
    this.stdoutBuffer += chunk;
    let idx;
    while ((idx = this.stdoutBuffer.indexOf("\n")) !== -1) {
      const line = this.stdoutBuffer.slice(0, idx).trim();
      this.stdoutBuffer = this.stdoutBuffer.slice(idx + 1);
      if (!line) continue;
      let message;
      try {
        message = JSON.parse(line);
      } catch {
        this.logger?.warn("invalid message from agent process", {
          line: line.slice(0, 200),
        });
        continue;
      }
      void this.#handleChildMessage(message);
    }
  }

  async #handleChildMessage(message) {
    if (!message || typeof message !== "object") return;
    switch (message.type) {
      case "opened": {
        this.logger?.debug("agent process opened", {
          ticket_id: this.job.ticket_id,
          checkout_dir: message.checkoutDir,
          reused: message.reused,
        });
        if (this.pendingOpen) {
          const pending = this.pendingOpen;
          this.pendingOpen = undefined;
          pending.resolve({
            checkoutDir: message.checkoutDir,
            reused: message.reused,
          });
        }
        return;
      }
      case "open_error": {
        const error = deserializeError(message.error);
        if (this.pendingOpen) {
          const pending = this.pendingOpen;
          this.pendingOpen = undefined;
          pending.reject(error);
        } else {
          this.logger?.error("agent process failed to open", {
            ticket_id: this.job.ticket_id,
            error: error.message,
          });
        }
        return;
      }
      case "job_patch": {
        const patch = filterPatch(message.patch);
        if (patch) {
          try {
            this.onJobPatch?.(patch);
          } catch (error) {
            this.logger?.warn("failed to persist agent patch in state", {
              ticket_id: this.job.ticket_id,
              error: error?.message ?? String(error),
            });
          }
        }
        return;
      }
      case "mcp_call":
        await this.#handleMcpCall(message);
        return;
      case "result": {
        const result = { ...(message.result ?? {}) };
        if (result.commitError) {
          result.commitError = deserializeError(result.commitError);
        }
        if (this.pendingRun) {
          const pending = this.pendingRun;
          this.pendingRun = undefined;
          pending.resolve(result);
        }
        return;
      }
      case "result_error": {
        const error = deserializeError(message.error);
        if (this.pendingRun) {
          const pending = this.pendingRun;
          this.pendingRun = undefined;
          pending.reject(error);
        }
        return;
      }
      default:
        return;
    }
  }

  async #handleMcpCall(message) {
    try {
      if (!ALLOWED_CHILD_TOOLS.has(message.name)) {
        throw new McpToolError(
          "forbidden",
          `tool ${message.name} is not allowed`,
        );
      }
      const raw =
        message.args && typeof message.args === "object" && !Array.isArray(message.args)
          ? message.args
          : {};
      let args;
      if (message.name === "open_pr") {
        // The supervisor does not trust ticket/branch from the
        // model process: always binds to the current job/claim.
        args = {
          project_id: this.config.projectId,
          ticket_id: this.job.ticket_id,
          branch: this.job.branch,
        };
        if (typeof raw.title === "string") args.title = raw.title;
        if (typeof raw.description === "string") args.description = raw.description;
      } else if (message.name === "list_prs") {
        args = { project_id: this.config.projectId };
        if (typeof raw.status === "string" && raw.status.length <= 32) {
          args.status = raw.status;
        }
      } else if (message.name === "post_chat") {
        args = {
          project_id: this.config.projectId,
          sender: this.config.agentId,
          message: typeof raw.message === "string" ? raw.message : "",
        };
      } else {
        throw new McpToolError(
          "forbidden",
          `tool ${message.name} is not allowed`,
        );
      }
      const result = await this.mcp.callTool(message.name, args);
      if (message.name === "open_pr" && result && typeof result === "object") {
        try {
          this.onPrOpened?.(result);
        } catch (error) {
          this.logger?.warn("failed to persist pr_id in state", {
            ticket_id: this.job.ticket_id,
            error: error?.message ?? String(error),
          });
        }
      }
      this.#trySend({
        type: "mcp_response",
        id: message.id,
        ok: true,
        result,
      });
    } catch (error) {
      this.#trySend({
        type: "mcp_response",
        id: message.id,
        ok: false,
        error: serializeError(error),
      });
    }
  }

  async open() {
    if (this.pendingOpen || this.exited) {
      if (this.exited) {
        throw new WorkerError("agent process already exited", {
          code: "agent_exited",
        });
      }
    }
    this.#spawn();
    return await new Promise((resolve, reject) => {
      this.pendingOpen = { resolve, reject };
      try {
        this.#send({
          type: "open",
          config: buildChildConfig(this.config),
          job: this.job,
          project: {
            project_id: this.project?.project_id ?? this.config.projectId,
            repo_path: this.project?.repo_path ?? "",
            effective_profile: this.project?.effective_profile ?? null,
            stack: this.project?.stack ?? null,
          },
          fresh: this.fresh === true,
        });
      } catch (error) {
        this.pendingOpen = undefined;
        reject(error);
      }
    });
  }

  async run() {
    if (this.exited) {
      throw new WorkerError("agent process exited before running", {
        code: "agent_exited",
      });
    }
    return await new Promise((resolve, reject) => {
      this.pendingRun = { resolve, reject };
      try {
        this.#send({ type: "run" });
      } catch (error) {
        this.pendingRun = undefined;
        reject(error);
      }
    });
  }

  async abort() {
    if (this.exited || this.closed) return;
    this.#trySend({ type: "abort" });
  }

  async close() {
    if (this.closed) return;
    this.closed = true;
    const child = this.child;
    if (!child) return;
    const closeError = new WorkerError("agent process closed by the supervisor", {
      code: "agent_closed",
    });
    if (this.pendingOpen) {
      const pending = this.pendingOpen;
      this.pendingOpen = undefined;
      pending.reject(closeError);
    }
    if (this.pendingRun) {
      const pending = this.pendingRun;
      this.pendingRun = undefined;
      pending.reject(closeError);
    }
    if (!this.exited) {
      this.#trySend({ type: "close" });
      try {
        child.stdin?.end();
      } catch {
        // ignore
      }
      const exited = await Promise.race([
        this.exitPromise,
        delay(3000).then(() => "timeout"),
      ]);
      if (exited === "timeout" && !this.exited) {
        try {
          child.kill("SIGTERM");
        } catch {
          // ignore
        }
        await Promise.race([this.exitPromise, delay(1500)]);
      }
      if (!this.exited) {
        try {
          child.kill("SIGKILL");
        } catch {
          // ignore
        }
        await Promise.race([this.exitPromise, delay(1000)]);
      }
    }
    try {
      child.stdin?.destroy();
    } catch {
      // ignore
    }
    child.stdout?.removeAllListeners();
  }
}
