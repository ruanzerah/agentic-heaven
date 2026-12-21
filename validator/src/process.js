import fs from "node:fs";
import path from "node:path";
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

function normalizeEnv(env, fallbackPath = BASE_PATH) {
  const out = {};
  for (const [key, value] of Object.entries(env ?? {})) {
    if (value === undefined || value === null) continue;
    out[key] = String(value);
  }
  if (!out.PATH) out.PATH = fallbackPath;
  return out;
}

/**
 * Runs a command as the phase uid/gid (10001) when the supervisor is root,
 * with an explicit environment (never inherits the supervisor's process.env, which holds
 * the MCP token). Kills the entire process group on timeout.
 */
export function runChild({
  argv,
  cwd,
  env,
  config,
  timeoutMs = 120_000,
  maxBytes = 2 * 1024 * 1024,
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
      logger?.warn?.("child command exceeded timeout; terminating group", {
        argv: argv.slice(0, 4),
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
    if (input !== undefined) {
      child.stdin.end(input);
    } else {
      child.stdin.end();
    }
    child.on("error", (error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (killTimer) clearTimeout(killTimer);
      reject(new Error(`failed to execute ${argv[0]}: ${error?.message ?? error}`, { cause: error }));
    });
    child.on("close", (code, signal) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (killTimer) clearTimeout(killTimer);
      // The main command may have exited leaving descendants in the group
      // (e.g. `sleep 999 >/dev/null 2>&1 & exit 0`). The group is always cleaned
      // at the end of the phase to avoid leaking processes between validations.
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

/** Creates a directory (and parents) as the phase uid. */
export async function childMkdir(config, dir, logger) {
  const result = await runChild({
    argv: ["/bin/mkdir", "-p", "--", dir],
    cwd: "/",
    env: { PATH: BASE_PATH, LANG: "C", LC_ALL: "C" },
    config,
    timeoutMs: 30_000,
    logger,
  });
  if (result.code !== 0) {
    throw new Error(`mkdir failed (${dir}): ${result.stderr.trim() || result.code}`);
  }
  return result;
}

/** Recursively removes as the phase uid (avoids root without DAC_OVERRIDE on foreign dirs). */
export async function childRemove(config, target, { root, logger }) {
  if (!root) throw new Error("childRemove requires root");
  const base = path.resolve(root);
  const abs = path.resolve(target);
  if (abs === base || !abs.startsWith(`${base}${path.sep}`)) {
    throw new Error(`childRemove rejected target outside ${base}: ${target}`);
  }
  const result = await runChild({
    argv: ["/bin/rm", "-rf", "--", abs],
    cwd: "/",
    env: { PATH: BASE_PATH, LANG: "C", LC_ALL: "C" },
    config,
    timeoutMs: 120_000,
    logger,
  });
  if (result.code !== 0) {
    throw new Error(`rm failed (${abs}): ${result.stderr.trim() || result.code}`);
  }
}

/** Writes a file as the phase uid with umask 022 (readable by the root supervisor). */
export async function childWriteFile(config, filePath, content, logger) {
  const result = await runChild({
    argv: [
      "/bin/sh",
      "-c",
      'set -eu; umask 022; cat > "$1"',
      "validator-write",
      filePath,
    ],
    cwd: "/",
    env: { PATH: BASE_PATH, LANG: "C", LC_ALL: "C" },
    config,
    input: content,
    timeoutMs: 60_000,
    logger,
  });
  if (result.code !== 0) {
    throw new Error(`write failed (${filePath}): ${result.stderr.trim() || result.code}`);
  }
}
