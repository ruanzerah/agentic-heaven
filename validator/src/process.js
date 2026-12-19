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
    throw new Error("argv vazio");
  }
  for (const part of argv) {
    if (typeof part !== "string" || part.includes("\u0000")) {
      throw new Error("argv invalido");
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
 * Roda um comando como uid/gid de fase (10001) quando o supervisor e root,
 * com ambiente explicito (nunca herda process.env do supervisor, que guarda o
 * token MCP). Mata o grupo de processos inteiro em timeout.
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
      logger?.warn?.("comando filho excedeu timeout; encerrando grupo", {
        argv: argv.slice(0, 4),
        timeoutMs,
      });
      try {
        process.kill(-child.pid, "SIGTERM");
      } catch {
        try {
          child.kill("SIGTERM");
        } catch {
          // processo ja saiu
        }
      }
      killTimer = setTimeout(() => {
        try {
          process.kill(-child.pid, "SIGKILL");
        } catch {
          try {
            child.kill("SIGKILL");
          } catch {
            // processo ja saiu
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
      reject(new Error(`falha ao executar ${argv[0]}: ${error?.message ?? error}`, { cause: error }));
    });
    child.on("close", (code, signal) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (killTimer) clearTimeout(killTimer);
      // O comando principal pode ter saido deixando descendentes no grupo
      // (ex.: `sleep 999 >/dev/null 2>&1 & exit 0`). O grupo e sempre limpo
      // ao final da fase para nao vazar processos entre validacoes.
      try {
        process.kill(-child.pid, "SIGKILL");
      } catch {
        // grupo ja vazio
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

/** Cria diretorio (e pais) como uid de fase. */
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
    throw new Error(`mkdir falhou (${dir}): ${result.stderr.trim() || result.code}`);
  }
  return result;
}

/** Remove recursivamente como uid de fase (evita root sem DAC_OVERRIDE em dirs alheios). */
export async function childRemove(config, target, { root, logger }) {
  if (!root) throw new Error("childRemove exige root");
  const base = path.resolve(root);
  const abs = path.resolve(target);
  if (abs === base || !abs.startsWith(`${base}${path.sep}`)) {
    throw new Error(`childRemove recusou alvo fora de ${base}: ${target}`);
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
    throw new Error(`rm falhou (${abs}): ${result.stderr.trim() || result.code}`);
  }
}

/** Grava arquivo como uid de fase com umask 022 (legivel pelo supervisor root). */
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
    throw new Error(`escrita falhou (${filePath}): ${result.stderr.trim() || result.code}`);
  }
}
