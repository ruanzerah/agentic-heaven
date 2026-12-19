import fs from "node:fs";
import path from "node:path";
import {
  childMkdir,
  childRemove,
  childWriteFile,
  runChild,
} from "./process.js";
import {
  cleanupCheckout,
  prepareCheckout,
  validateValidationId,
} from "./checkout.js";
import {
  registerArtifact,
  registerScreenshots,
} from "./artifacts.js";

const PHASE_KINDS = new Set(["build", "lua", "server", "visual", "smoke"]);
const SAFE_ENV_KEY = /^[A-Za-z_][A-Za-z0-9_]*$/;

export function slugifyPhase(name, index) {
  let slug = String(name)
    .replace(/[^A-Za-z0-9._-]+/g, "-")
    .replace(/-+/g, "-")
    .replace(/^[.-]+|[.-]+$/g, "")
    .slice(0, 48);
  if (!slug || slug === "." || slug === "..") slug = "phase";
  return `${String(index + 1).padStart(2, "0")}-${slug}`;
}

export function validatePhases(raw) {
  if (!Array.isArray(raw) || raw.length === 0) {
    throw new Error("validation_config.phases vazio ou ausente");
  }
  if (raw.length > 20) {
    throw new Error("validation_config.phases excede 20 fases");
  }
  return raw.map((item, index) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) {
      throw new Error(`fase ${index + 1} invalida`);
    }
    const name = item.name;
    if (typeof name !== "string" || name.length === 0 || name.length > 128) {
      throw new Error(`fase ${index + 1} com name invalido`);
    }
    const kind = item.kind;
    if (!PHASE_KINDS.has(kind)) {
      throw new Error(`fase ${name} com kind invalido: ${kind}`);
    }
    let cmd;
    if (typeof item.cmd === "string") {
      if (item.cmd.trim() === "" || item.cmd.length > 8192) {
        throw new Error(`fase ${name} com cmd string invalido`);
      }
      cmd = item.cmd;
    } else if (Array.isArray(item.cmd)) {
      if (item.cmd.length === 0 || item.cmd.length > 64) {
        throw new Error(`fase ${name} com cmd array invalido`);
      }
      if (
        item.cmd.some(
          (part) => typeof part !== "string" || part === "" || part.length > 2048,
        )
      ) {
        throw new Error(`fase ${name} com argumento de cmd invalido`);
      }
      cmd = [...item.cmd];
    } else {
      throw new Error(`fase ${name} com cmd invalido`);
    }
    let cwd = ".";
    if (item.cwd !== undefined) {
      if (
        typeof item.cwd !== "string" ||
        item.cwd === "" ||
        item.cwd.length > 512 ||
        path.isAbsolute(item.cwd) ||
        item.cwd.split(/[\\/]/).some((part) => part === "..")
      ) {
        throw new Error(`fase ${name} com cwd invalido: ${item.cwd}`);
      }
      cwd = item.cwd;
    }
    let timeoutSecs;
    if (item.timeout_secs !== undefined) {
      if (
        !Number.isInteger(item.timeout_secs) ||
        item.timeout_secs < 1 ||
        item.timeout_secs > 7200
      ) {
        throw new Error(`fase ${name} com timeout_secs invalido`);
      }
      timeoutSecs = item.timeout_secs;
    }
    let env = {};
    if (item.env !== undefined) {
      if (!item.env || typeof item.env !== "object" || Array.isArray(item.env)) {
        throw new Error(`fase ${name} com env invalido`);
      }
      const entries = Object.entries(item.env);
      if (entries.length > 32) {
        throw new Error(`fase ${name} com env demais`);
      }
      for (const [key, value] of entries) {
        if (!SAFE_ENV_KEY.test(key)) {
          throw new Error(`fase ${name} com chave de env invalida: ${key}`);
        }
        if (typeof value !== "string" || value.length > 4096) {
          throw new Error(`fase ${name} com valor de env invalido: ${key}`);
        }
      }
      env = { ...item.env };
    }
    let screenshots;
    if (item.screenshots !== undefined) {
      if (typeof item.screenshots !== "boolean") {
        throw new Error(`fase ${name} com screenshots invalido`);
      }
      screenshots = item.screenshots;
    }
    return {
      name,
      kind,
      cmd,
      cwd,
      timeoutSecs,
      env,
      screenshots,
    };
  });
}

function resolvePhaseCwd(checkoutDir, cwd) {
  const root = path.resolve(checkoutDir);
  const resolved = path.resolve(root, cwd ?? ".");
  if (resolved !== root && !resolved.startsWith(`${root}${path.sep}`)) {
    throw new Error(`cwd da fase escapou do checkout: ${cwd}`);
  }
  // Rejeita symlink do repo apontando para fora do checkout (ex.: /etc ou
  // /workspace-src) antes de executar comandos do projeto.
  let realRoot;
  let realResolved;
  try {
    realRoot = fs.realpathSync(root);
    realResolved = fs.realpathSync(resolved);
  } catch (error) {
    throw new Error(`cwd da fase inacessivel (${cwd}): ${error?.message ?? error}`);
  }
  if (realResolved !== realRoot && !realResolved.startsWith(`${realRoot}${path.sep}`)) {
    throw new Error(`cwd da fase escapou do checkout via symlink: ${cwd}`);
  }
  return realResolved;
}

function truncateToBytes(text, maxBytes) {
  if (Buffer.byteLength(text, "utf8") <= maxBytes) return { text, truncated: false };
  const marker = "\n...[log truncado]...\n";
  const budget = Math.max(0, maxBytes - Buffer.byteLength(marker));
  const buffer = Buffer.from(text, "utf8").subarray(0, budget);
  return { text: `${buffer.toString("utf8")}${marker}`, truncated: true };
}

function buildPhaseEnv(config, checkout, phase, extra = {}) {
  const base = {
    PATH: config.phasePath,
    HOME: checkout.homeDir,
    TMPDIR: checkout.tmpDir,
    LANG: "C",
    LC_ALL: "C",
    TERM: "dumb",
    USER: "validator",
    LOGNAME: "validator",
    XDG_CACHE_HOME: checkout.xdgCache,
    XDG_CONFIG_HOME: checkout.xdgConfig,
    XDG_RUNTIME_DIR: checkout.xdgRuntime,
  };
  return { ...base, ...phase.env, ...extra };
}

function commandLine(phase) {
  return typeof phase.cmd === "string" ? phase.cmd : JSON.stringify(phase.cmd);
}

function phaseFailureSummary(result, timeoutSecs) {
  if (result.timedOut) return `timeout apos ${timeoutSecs}s`;
  if (result.signal) return `encerrado por sinal ${result.signal}`;
  return `exit=${result.code}`;
}

async function runPhase({
  config,
  phase,
  phaseDef,
  index,
  checkout,
  phaseArtifactDir,
  artifactsRoot,
  mcp,
  base,
  logger,
}) {
  const visual = phaseDef.kind === "visual";
  const screenshots = visual && phaseDef.screenshots !== false;
  const screenshotDir = path.join(phaseArtifactDir, "screenshots");
  await childMkdir(config, phaseArtifactDir, logger);
  if (visual) await childMkdir(config, screenshotDir, logger);

  const cwd = resolvePhaseCwd(checkout.checkoutDir, phaseDef.cwd);
  const timeoutSecs =
    phaseDef.timeoutSecs ?? config.defaultPhaseTimeoutSecs;
  const timeoutMs = timeoutSecs * 1000;
  const extraEnv = visual
    ? {
        VALIDATOR_SCREENSHOTS: screenshots ? "1" : "0",
        VALIDATOR_SCREENSHOT_DIR: screenshotDir,
        VALIDATOR_SCREENSHOT_HELPER: config.screenshotHelper,
        VALIDATOR_WM_CMD: config.visualWmCmd,
        VALIDATOR_WM_SETTLE_SECS: String(config.visualWmSettleSecs),
        VALIDATOR_VISUAL_SCREEN: config.visualScreen,
      }
    : {};
  const env = buildPhaseEnv(config, checkout, phaseDef, extraEnv);
  let argv;
  if (visual) {
    const scenario =
      typeof phaseDef.cmd === "string"
        ? ["/bin/bash", "-c", phaseDef.cmd]
        : phaseDef.cmd;
    argv = ["/bin/bash", config.visualHarness, "--", ...scenario];
  } else {
    argv =
      typeof phaseDef.cmd === "string"
        ? ["/bin/bash", "-c", phaseDef.cmd]
        : phaseDef.cmd;
  }

  const startedAt = new Date();
  logger?.info?.("executando fase de validacao", {
    validation_id: base.validationId,
    phase: phaseDef.name,
    kind: phaseDef.kind,
    index,
  });
  const result = await runChild({
    argv,
    cwd,
    env,
    config,
    timeoutMs,
    maxBytes: config.maxLogBytes,
    logger,
  });
  const finishedAt = new Date();
  const durationMs = finishedAt.getTime() - startedAt.getTime();
  let passed = result.code === 0 && !result.timedOut && !result.signal;

  const logBody = [
    `=== validacao ${base.validationId} / fase ${phaseDef.name} (${phaseDef.kind}) ===`,
    `head_sha: ${base.headSha}`,
    `branch: ${base.branch}`,
    `cwd: ${cwd}`,
    `comando: ${commandLine(phaseDef)}`,
    `inicio: ${startedAt.toISOString()}`,
    `fim: ${finishedAt.toISOString()}`,
    `duracao_ms: ${durationMs}`,
    `timeout_secs: ${timeoutSecs}`,
    `exit_code: ${result.code}`,
    `signal: ${result.signal ?? ""}`,
    `timed_out: ${result.timedOut}`,
    `truncated: ${result.stdoutTruncated || result.stderrTruncated}`,
    "--- stdout ---",
    result.stdout,
    "--- stderr ---",
    result.stderr,
    "",
  ].join("\n");
  const boundedLog = truncateToBytes(logBody, config.maxLogBytes);
  const logPath = path.join(phaseArtifactDir, "phase.log");
  await childWriteFile(config, logPath, boundedLog.text, logger);
  const logArtifact = await registerArtifact(mcp, base, {
    kind: "log",
    path: logPath,
    mime: "text/plain",
    metadata: {
      phase: phaseDef.name,
      kind: phaseDef.kind,
      exit_code: result.code,
      signal: result.signal,
      timed_out: result.timedOut,
      duration_ms: durationMs,
      truncated: boundedLog.truncated || result.stdoutTruncated || result.stderrTruncated,
    },
  });
  const artifactIds = [logArtifact.artifact_id];

  let screenshotsRegistered = [];
  if (visual) {
    try {
      screenshotsRegistered = await registerScreenshots({
        mcp,
        base,
        screenshotDir,
        phaseName: phaseDef.name,
        logger,
      });
    } catch (error) {
      passed = false;
      logger?.error?.("falha ao registrar screenshots", {
        phase: phaseDef.name,
        error: error?.message ?? String(error),
      });
    }
    for (const artifact of screenshotsRegistered) {
      artifactIds.push(artifact.artifact_id);
    }
    if (screenshots && passed && screenshotsRegistered.length === 0) {
      passed = false;
      logger?.warn?.("fase visual sem screenshots", { phase: phaseDef.name });
    }
  }

  let summary;
  if (passed) {
    summary = `ok (${durationMs}ms${visual ? `, ${screenshotsRegistered.length} screenshot(s)` : ""})`;
  } else if (result.timedOut || result.signal || result.code !== 0) {
    summary = `falha: ${phaseFailureSummary(result, timeoutSecs)}`;
  } else {
    summary = "falha: evidencia visual ausente ou screenshot invalido";
  }
  if (screenshots && screenshotsRegistered.length === 0) {
    summary = `${summary}; nenhum screenshot valido`;
  }

  return {
    entry: {
      name: phaseDef.name,
      status: passed ? "pass" : "fail",
      summary: summary.slice(0, 4000),
      artifacts: artifactIds,
    },
    artifactIds,
  };
}

function phaseEntryPayload(entries) {
  return entries.map((entry) => {
    const out = {
      name: entry.name,
      status: entry.status,
    };
    if (entry.summary) out.summary = String(entry.summary).slice(0, 4000);
    if (Array.isArray(entry.artifacts) && entry.artifacts.length > 0) {
      out.artifacts = entry.artifacts.slice(0, 100).map((id) => String(id).slice(0, 200));
    }
    return out;
  });
}

async function recordValidation(mcp, base, status, entries, summary) {
  return mcp.callTool("record_validation", {
    project_id: base.projectId,
    validation_id: base.validationId,
    status,
    phases: phaseEntryPayload(entries),
    summary: String(summary ?? "").slice(0, 8000),
  });
}

async function writeAndRegisterReport({
  config,
  mcp,
  base,
  artifactsRoot,
  report,
  logger,
}) {
  const reportPath = path.join(artifactsRoot, "validation-report.json");
  await childWriteFile(
    config,
    reportPath,
    `${JSON.stringify(report, null, 2)}\n`,
    logger,
  );
  return registerArtifact(mcp, base, {
    kind: "report",
    path: reportPath,
    mime: "application/json",
    metadata: {
      status: report.status,
      head_sha: report.head_sha,
      phases: Array.isArray(report.phases) ? report.phases.length : 0,
    },
  });
}

/**
 * Executa uma validacao ja reivindicada (claim_validation):
 * 1. clona o cache confiavel no /work privado e faz checkout exato do head_sha;
 * 2. roda fases deterministas na ordem (build/lua/server/visual/smoke),
 *    coletando logs e screenshots como artefatos;
 * 3. registra relatorio final e record_validation pass/fail.
 */
export async function runValidation({ config, claim, mcp, logger }) {
  const validation = claim?.validation ?? {};
  validateValidationId(validation.validation_id);
  if (validation.project_id !== config.projectId) {
    throw new Error(
      `validacao de projeto diferente: ${validation.project_id} != ${config.projectId}`,
    );
  }
  const base = {
    projectId: config.projectId,
    validationId: validation.validation_id,
    ticketId: validation.ticket_id,
    prId: validation.pr_id,
    headSha: String(claim.head_sha ?? validation.head_sha ?? ""),
    branch: String(claim.branch ?? ""),
  };
  const artifactsRoot = path.join(
    path.resolve(config.artifactsDir),
    config.projectId,
    base.validationId,
  );
  await childRemove(config, artifactsRoot, {
    root: config.artifactsDir,
    logger,
  });
  await childMkdir(config, artifactsRoot, logger);

  let phaseDefs;
  try {
    phaseDefs = validatePhases(claim.validation_config?.phases);
  } catch (error) {
    const summary = `configuracao de validacao invalida: ${error?.message ?? error}`;
    const entries = [
      {
        name: "config",
        status: "fail",
        summary: summary.slice(0, 4000),
        artifacts: [],
      },
    ];
    const report = {
      validation_id: base.validationId,
      head_sha: base.headSha,
      branch: base.branch,
      status: "fail",
      summary,
      phases: entries,
    };
    try {
      const reportArtifact = await writeAndRegisterReport({
        config,
        mcp,
        base,
        artifactsRoot,
        report,
        logger,
      });
      entries[0].artifacts = [reportArtifact.artifact_id];
    } catch (reportError) {
      logger?.error?.("falha ao registrar relatorio de config invalida", {
        error: reportError?.message ?? String(reportError),
      });
    }
    await recordValidation(mcp, base, "fail", entries, summary);
    return { passed: false, summary, phases: entries };
  }

  const entries = phaseDefs.map((phase) => ({
    name: phase.name,
    status: "pending",
  }));

  let checkout = null;
  let failureSummary = "";
  try {
    try {
      checkout = await prepareCheckout({ config, claim, logger });
    } catch (error) {
      failureSummary = `falha no checkout confiavel: ${error?.message ?? error}`;
      logger?.error?.("falha no checkout da validacao", {
        validation_id: base.validationId,
        error: error?.message ?? String(error),
      });
      const logPath = path.join(artifactsRoot, "checkout.log");
      const bounded = truncateToBytes(`${failureSummary}\n`, config.maxLogBytes);
      await childWriteFile(config, logPath, bounded.text, logger);
      const artifact = await registerArtifact(mcp, base, {
        kind: "log",
        path: logPath,
        mime: "text/plain",
        metadata: { phase: "checkout", error: failureSummary.slice(0, 2000) },
      });
      const failEntries = [
        {
          name: "checkout",
          status: "fail",
          summary: failureSummary.slice(0, 4000),
          artifacts: [artifact.artifact_id],
        },
        ...entries.map((entry) => ({
          name: entry.name,
          status: "skip",
          summary: "checkout falhou",
        })),
      ];
      const report = {
        validation_id: base.validationId,
        head_sha: base.headSha,
        branch: base.branch,
        status: "fail",
        summary: failureSummary,
        phases: failEntries,
      };
      try {
        const reportArtifact = await writeAndRegisterReport({
          config,
          mcp,
          base,
          artifactsRoot,
          report,
          logger,
        });
        reportArtifactId = reportArtifact.artifact_id;
      } catch (reportError) {
        logger?.error?.("falha ao registrar relatorio pos-erro de checkout", {
          error: reportError?.message ?? String(reportError),
        });
      }
      await recordValidation(mcp, base, "fail", failEntries, failureSummary);
      return { passed: false, summary: failureSummary, phases: failEntries };
    }

    for (let index = 0; index < phaseDefs.length; index += 1) {
      const phaseDef = phaseDefs[index];
      const phaseArtifactDir = path.join(
        artifactsRoot,
        slugifyPhase(phaseDef.name, index),
      );
      let outcome;
      try {
        outcome = await runPhase({
          config,
          phase: phaseDef,
          phaseDef,
          index,
          checkout,
          phaseArtifactDir,
          artifactsRoot,
          mcp,
          base,
          logger,
        });
        entries[index] = outcome.entry;
      } catch (error) {
        const summary = `erro ao executar fase: ${error?.message ?? error}`;
        logger?.error?.("erro interno na fase", {
          validation_id: base.validationId,
          phase: phaseDef.name,
          error: error?.message ?? String(error),
        });
        entries[index] = {
          name: phaseDef.name,
          status: "fail",
          summary: summary.slice(0, 4000),
          artifacts: [],
        };
      }
      if (entries[index].status !== "pass") {
        failureSummary = `falha na fase ${phaseDef.name}: ${entries[index].summary ?? ""}`;
        for (let rest = index + 1; rest < entries.length; rest += 1) {
          entries[rest] = {
            name: phaseDefs[rest].name,
            status: "skip",
            summary: "fase anterior falhou",
          };
        }
        break;
      }
      if (index < phaseDefs.length - 1) {
        await recordValidation(
          mcp,
          base,
          "running",
          entries,
          `fase ${phaseDef.name} passou`,
        );
      }
    }
  } finally {
    if (checkout) {
      await cleanupCheckout({ config, checkout, logger });
    }
  }

  const allPass = entries.length > 0 && entries.every((entry) => entry.status === "pass");
  let status = allPass ? "pass" : "fail";
  let summary = allPass
    ? `${entries.length}/${entries.length} fases pass: ${entries.map((entry) => entry.name).join(", ")}`
    : failureSummary || "validacao falhou";

  const report = {
    validation_id: base.validationId,
    head_sha: base.headSha,
    branch: base.branch,
    status,
    summary,
    phases: entries,
    generated_at: new Date().toISOString(),
  };
  let reportArtifact = null;
  try {
    reportArtifact = await writeAndRegisterReport({
      config,
      mcp,
      base,
      artifactsRoot,
      report,
      logger,
    });
  } catch (error) {
    status = "fail";
    summary = `falha ao registrar relatorio de validacao: ${error?.message ?? error}`;
    logger?.error?.("falha ao registrar relatorio final", {
      validation_id: base.validationId,
      error: error?.message ?? String(error),
    });
  }

  await recordValidation(mcp, base, status, entries, summary);
  return {
    passed: status === "pass",
    summary,
    phases: entries,
    report_artifact: reportArtifact?.artifact_id ?? null,
  };
}
