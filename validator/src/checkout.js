import fs from "node:fs";
import path from "node:path";
import { childMkdir, childRemove, childWriteFile, runChild } from "./process.js";

const SAFE_PROJECT_ID = /^[a-z0-9][a-z0-9-]{0,62}$/;
const SAFE_VALIDATION_ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;
const SAFE_SHA = /^[0-9a-f]{40,64}$/;

export function validateValidationId(value) {
  if (typeof value !== "string" || !SAFE_VALIDATION_ID.test(value)) {
    throw new Error(`validation_id invalido: ${value}`);
  }
  return value;
}

export function resolveCheckoutSource(config, claim) {
  if (!SAFE_PROJECT_ID.test(config.projectId)) {
    throw new Error(`project_id invalido: ${config.projectId}`);
  }
  if (claim.checkout_source_relative === true) {
    const relative = String(claim.checkout_source ?? "");
    if (
      relative === "" ||
      path.isAbsolute(relative) ||
      relative.split(/[\\/]/).some((part) => part === ".." || part === ".")
    ) {
      throw new Error(`checkout_source relativo invalido: ${relative}`);
    }
    const base = path.resolve(config.sourceRoot);
    const resolved = path.resolve(base, relative);
    if (resolved !== base && !resolved.startsWith(`${base}${path.sep}`)) {
      throw new Error(`checkout_source escapou sourceRoot: ${relative}`);
    }
    return resolved;
  }
  const raw = claim.checkout_source ?? claim.repo_path;
  if (typeof raw !== "string" || raw === "" || !path.isAbsolute(raw)) {
    throw new Error(`checkout_source absoluto invalido: ${raw}`);
  }
  return path.resolve(raw);
}

export function gitEnv(config, homeDir, tmpDir, gitConfigPath) {
  return {
    PATH: config.phasePath,
    HOME: homeDir,
    TMPDIR: tmpDir,
    LANG: "C",
    LC_ALL: "C",
    GIT_TERMINAL_PROMPT: "0",
    GIT_CONFIG_NOSYSTEM: "1",
    // safe.directory precisa vir da config global para valer no
    // upload-pack/clone de repos do cache confiavel (root:root).
    GIT_CONFIG_GLOBAL: gitConfigPath,
    GIT_CONFIG_SYSTEM: "/dev/null",
  };
}

function gitFailure(label, result) {
  const detail = (result.stderr || result.stdout || "").trim().slice(0, 1500);
  const suffix = result.timedOut ? " (timeout)" : "";
  return new Error(
    `${label}${suffix}: ${detail || (result.code === null ? `sinal ${result.signal}` : `exit ${result.code}`)}`,
  );
}

/**
 * Clona o repo confiavel do control plane (cache do orchestrator) para o
 * volume privado do validator e faz checkout exato do head_sha da validacao.
 * O git roda como uid de fase, com config isolada e sem credenciais/rede.
 */
export async function prepareCheckout({ config, claim, logger }) {
  const validationId = validateValidationId(
    claim.validation?.validation_id ?? claim.validation_id,
  );
  const expected = String(
    claim.head_sha ?? claim.validation?.head_sha ?? "",
  ).toLowerCase();
  if (!SAFE_SHA.test(expected)) {
    throw new Error(`head_sha invalido para checkout: ${claim.head_sha}`);
  }
  const branch = String(claim.branch ?? "");
  if (branch === "" || branch.includes("..") || branch.startsWith("/")) {
    throw new Error(`branch invalida para checkout: ${branch}`);
  }
  const sourceRepo = resolveCheckoutSource(config, claim);
  let stat;
  try {
    stat = fs.statSync(sourceRepo);
  } catch (error) {
    throw new Error(`repo confiavel ausente: ${sourceRepo} (${error?.message ?? error})`);
  }
  if (!stat.isDirectory()) {
    throw new Error(`repo confiavel nao e diretorio: ${sourceRepo}`);
  }

  const baseDir = path.join(
    path.resolve(config.workDir),
    config.projectId,
    validationId,
  );
  // Recomeca limpo (retomada pos-crash nao reaproveita checkout pela metade).
  await childRemove(config, baseDir, { root: config.workDir, logger });
  await childMkdir(config, baseDir, logger);
  const homeDir = path.join(baseDir, "home");
  const tmpDir = path.join(baseDir, "tmp");
  const xdgCache = path.join(baseDir, "xdg-cache");
  const xdgConfig = path.join(baseDir, "xdg-config");
  const xdgRuntime = path.join(baseDir, "xdg-runtime");
  for (const dir of [homeDir, tmpDir, xdgCache, xdgConfig, xdgRuntime]) {
    await childMkdir(config, dir, logger);
  }
  const gitConfigPath = path.join(homeDir, ".gitconfig");
  await childWriteFile(
    config,
    gitConfigPath,
    "[safe]\n\tdirectory = *\n[core]\n\tattributesFile = /dev/null\n",
    logger,
  );
  const checkoutDir = path.join(baseDir, "checkout");
  const env = gitEnv(config, homeDir, tmpDir, gitConfigPath);
  const gitTimeoutMs = config.gitTimeoutSecs * 1000;

  const clone = await runChild({
    argv: [
      "git",
      "clone",
      "--no-local",
      "--no-checkout",
      "--no-tags",
      "--",
      sourceRepo,
      checkoutDir,
    ],
    cwd: baseDir,
    env,
    config,
    timeoutMs: gitTimeoutMs,
    maxBytes: 1024 * 1024,
    logger,
  });
  if (clone.code !== 0 || clone.timedOut) {
    throw gitFailure("falha ao clonar repo confiavel", clone);
  }

  const co = await runChild({
    argv: [
      "git",
      "-C",
      checkoutDir,
      "-c",
      "core.hooksPath=/dev/null",
      "-c",
      "core.autocrlf=false",
      "checkout",
      "--detach",
      "--force",
      expected,
    ],
    cwd: baseDir,
    env,
    config,
    timeoutMs: gitTimeoutMs,
    maxBytes: 1024 * 1024,
    logger,
  });
  if (co.code !== 0 || co.timedOut) {
    throw gitFailure("falha ao fazer checkout do head_sha da validacao", co);
  }

  const head = await runChild({
    argv: ["git", "-C", checkoutDir, "rev-parse", "HEAD"],
    cwd: baseDir,
    env,
    config,
    timeoutMs: 30_000,
    maxBytes: 64 * 1024,
    logger,
  });
  if (head.code !== 0 || head.timedOut) {
    throw gitFailure("falha ao verificar HEAD do checkout", head);
  }
  const actual = head.stdout.trim().toLowerCase();
  if (actual !== expected) {
    throw new Error(
      `checkout de validacao nao corresponde ao head_sha observado (${expected}); HEAD=${actual}`,
    );
  }

  // Remove o remote local: fases nao precisam (nem devem) buscar do cache.
  await runChild({
    argv: ["git", "-C", checkoutDir, "remote", "remove", "origin"],
    cwd: baseDir,
    env,
    config,
    timeoutMs: 30_000,
    maxBytes: 64 * 1024,
    logger,
  });

  return {
    baseDir,
    checkoutDir,
    homeDir,
    tmpDir,
    xdgCache,
    xdgConfig,
    xdgRuntime,
    sourceRepo,
    headSha: expected,
  };
}

export async function cleanupCheckout({ config, checkout, logger }) {
  if (!checkout?.baseDir) return;
  try {
    await childRemove(config, checkout.baseDir, {
      root: config.workDir,
      logger,
    });
    // Remove o diretorio do projeto apenas se ficou vazio (rmdir falha se
    // outra validacao do mesmo projeto estiver rodando em paralelo).
    const projectDir = path.dirname(checkout.baseDir);
    const workRoot = path.resolve(config.workDir);
    if (
      projectDir !== workRoot &&
      projectDir.startsWith(`${workRoot}${path.sep}`)
    ) {
      await runChild({
        argv: ["/bin/rmdir", "--", projectDir],
        cwd: "/",
        env: {
          PATH: "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
          LANG: "C",
          LC_ALL: "C",
        },
        config,
        timeoutMs: 30_000,
        logger,
      });
    }
  } catch (error) {
    logger?.warn?.("falha ao limpar checkout de validacao", {
      error: error?.message ?? String(error),
      base_dir: checkout.baseDir,
    });
  }
}
