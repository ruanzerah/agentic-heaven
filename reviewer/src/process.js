import fs from "node:fs";
import { spawn } from "node:child_process";

const SETPRIV_CANDIDATES = ["/usr/bin/setpriv", "/bin/setpriv"];
const BASE_PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

export function findSetpriv() {
  return SETPRIV_CANDIDATES.find((candidate) => fs.existsSync(candidate));
}

export function childProcessSpec(argv, config) {
  if (!Array.isArray(argv) || argv.length === 0) {
    throw new Error("empty argv");
  }
  for (const part of argv) {
    if (typeof part !== "string" || part.includes("\u0000")) {
      throw new Error("invalid argv");
    }
  }
  const isRoot = typeof process.getuid === "function" && process.getuid() === 0;
  if (isRoot) {
    const setpriv = findSetpriv();
    if (setpriv) {
      return {
        command: setpriv,
        args: [
          `--reuid=${config.childUid}`,
          `--regid=${config.childGid}`,
          "--clear-groups",
          "--",
          ...argv,
        ],
        spawnOptions: {},
      };
    }
    return {
      command: argv[0],
      args: argv.slice(1),
      spawnOptions: { uid: config.childUid, gid: config.childGid },
    };
  }
  return { command: argv[0], args: argv.slice(1), spawnOptions: {} };
}

function normalizeEnv(env) {
  const out = {};
  for (const [key, value] of Object.entries(env ?? {})) {
    if (value === undefined || value === null) continue;
    out[key] = String(value);
  }
  if (!out.PATH) out.PATH = BASE_PATH;
  return out;
}

/**
 * Runs the child process (uid/gid 10001 when the supervisor is root) with an
 * explicit environment built by the supervisor; never inherits process.env
 * (which contains the MCP token). Kill the whole group on timeout/exit.
 */
export function runChild({
  argv,
  cwd,
  env,
  config,
  timeoutMs = 120_000,
  maxBytes = 4 * 1024 * 1024,
  input,
  logger,
}) {
  const spec = childProcessSpec(argv, config);
  const childEnv = normalizeEnv(env);
  return new Promise((resolve, reject) => {
    let child;
    try {
      child = spawn(spec.command, spec.args, {
        cwd,
        env: childEnv,
        stdio: ["pipe", "pipe", "pipe"],
        detached: true,
        ...spec.spawnOptions,
      });
    } catch (error) {
      reject(error);
      return;
    }

    const stdoutChunks = [];
    const stderrChunks = [];
    const state = {
      stdoutBytes: 0,
      stderrBytes: 0,
      stdoutTruncated: false,
      stderrTruncated: false,
    };
    const append = (chunks, key, truncatedKey, chunk) => {
      if (state[key] >= maxBytes) {
        state[truncatedKey] = true;
        return;
      }
      const remaining = maxBytes - state[key];
      const slice = chunk.length > remaining ? chunk.subarray(0, remaining) : chunk;
      if (slice.length > 0) chunks.push(slice);
      state[key] += slice.length;
      if (chunk.length > remaining) state[truncatedKey] = true;
    };

    let timedOut = false;
    let killTimer;
    let settled = false;
    const timer = setTimeout(() => {
      timedOut = true;
      logger?.warn?.("reviewer child process exceeded timeout; terminating group", {
        timeoutMs,
      });
      try {
        process.kill(-child.pid, "SIGTERM");
      } catch {
        try {
          child.kill("SIGTERM");
        } catch {
          // process already exited
        }
      }
      killTimer = setTimeout(() => {
        try {
          process.kill(-child.pid, "SIGKILL");
        } catch {
          try {
            child.kill("SIGKILL");
          } catch {
            // process already exited
          }
        }
      }, 2000);
    }, timeoutMs);

    child.stdout.on("data", (chunk) => {
      append(stdoutChunks, "stdoutBytes", "stdoutTruncated", chunk);
    });
    child.stderr.on("data", (chunk) => {
      append(stderrChunks, "stderrBytes", "stderrTruncated", chunk);
    });
    child.stdin.on("error", () => {});
    if (input !== undefined) child.stdin.end(input);
    else child.stdin.end();
    child.on("error", (error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (killTimer) clearTimeout(killTimer);
      reject(new Error(`failed to execute reviewer child: ${error?.message ?? error}`, { cause: error }));
    });
    child.on("close", (code, signal) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (killTimer) clearTimeout(killTimer);
      try {
        process.kill(-child.pid, "SIGKILL");
      } catch {
        // group already empty
      }
      resolve({
        code: typeof code === "number" ? code : null,
        signal: signal ?? null,
        timedOut,
        stdout: Buffer.concat(stdoutChunks).toString("utf8"),
        stderr: Buffer.concat(stderrChunks).toString("utf8"),
        stdoutTruncated: state.stdoutTruncated,
        stderrTruncated: state.stderrTruncated,
      });
    });
  });
}
