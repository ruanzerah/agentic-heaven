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

export function stackEndpointEnv(stack, env = process.env) {
  const endpoints = stack?.endpoints;
  if (!Array.isArray(endpoints)) return {};
  const out = {};
  for (const endpoint of endpoints) {
    for (const key of [endpoint?.host_env, endpoint?.port_env]) {
      if (typeof key !== "string" || !STACK_ENV_KEY.test(key)) continue;
      if (STACK_ENV_RESERVED.has(key)) continue;
      if (STACK_ENV_RESERVED_PREFIX.test(key) || STACK_ENV_SECRET_MARKER.test(key)) continue;
      const value = env?.[key];
      if (typeof value === "string" && value.trim() !== "") out[key] = value;
    }
  }
  return out;
}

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
    throw new Error("validation_config.phases is empty or missing");
  }
  if (raw.length > 20) {
    throw new Error("validation_config.phases exceeds 20 phases");
  }
  return raw.map((item, index) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) {
      throw new Error(`phase ${index + 1} invalid`);
    }
    const name = item.name;
    if (typeof name !== "string" || name.length === 0 || name.length > 128) {
      throw new Error(`phase ${index + 1} has invalid name`);
    }
    const kind = item.kind;
    if (!PHASE_KINDS.has(kind)) {
      throw new Error(`phase ${name} has invalid kind: ${kind}`);
    }
    let cmd;
    if (typeof item.cmd === "string") {
      if (item.cmd.trim() === "" || item.cmd.length > 8192) {
        throw new Error(`phase ${name} has invalid cmd string`);
      }
      cmd = item.cmd;
    } else if (Array.isArray(item.cmd)) {
      if (item.cmd.length === 0 || item.cmd.length > 64) {
        throw new Error(`phase ${name} has invalid cmd array`);
      }
      if (
        item.cmd.some(
          (part) => typeof part !== "string" || part === "" || part.length > 2048,
        )
      ) {
        throw new Error(`phase ${name} has invalid cmd argument`);
      }
      cmd = [...item.cmd];
    } else {
      throw new Error(`phase ${name} has invalid cmd`);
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
        throw new Error(`phase ${name} has invalid cwd: ${item.cwd}`);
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
        throw new Error(`phase ${name} has invalid timeout_secs`);
      }
      timeoutSecs = item.timeout_secs;
    }
    let env = {};
    if (item.env !== undefined) {
      if (!item.env || typeof item.env !== "object" || Array.isArray(item.env)) {
        throw new Error(`phase ${name} has invalid env`);
      }
      const entries = Object.entries(item.env);
      if (entries.length > 32) {
        throw new Error(`phase ${name} has too many env entries`);
      }
      for (const [key, value] of entries) {
        if (!SAFE_ENV_KEY.test(key)) {
          throw new Error(`phase ${name} has invalid env key: ${key}`);
        }
        if (typeof value !== "string" || value.length > 4096) {
          throw new Error(`phase ${name} has invalid env value: ${key}`);
        }
      }
      env = { ...item.env };
    }
    let screenshots;
    if (item.screenshots !== undefined) {
      if (typeof item.screenshots !== "boolean") {
        throw new Error(`phase ${name} has invalid screenshots`);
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
    throw new Error(`phase cwd escaped checkout: ${cwd}`);
  }
  // Rejects repo symlink pointing outside the checkout (e.g. /etc or
  // /workspace-src) before running project commands.
  let realRoot;
  let realResolved;
  try {
    realRoot = fs.realpathSync(root);
    realResolved = fs.realpathSync(resolved);
  } catch (error) {
    throw new Error(`phase cwd inaccessible (${cwd}): ${error?.message ?? error}`);
  }
  if (realResolved !== realRoot && !realResolved.startsWith(`${realRoot}${path.sep}`)) {
    throw new Error(`phase cwd escaped checkout via symlink: ${cwd}`);
  }
  return realResolved;
}

function truncateToBytes(text, maxBytes) {
  if (Buffer.byteLength(text, "utf8") <= maxBytes) return { text, truncated: false };
  const marker = "\n...[truncated log]...\n";
  const budget = Math.max(0, maxBytes - Buffer.byteLength(marker));
  const buffer = Buffer.from(text, "utf8").subarray(0, budget);
  return { text: `${buffer.toString("utf8")}${marker}`, truncated: true };
}

function buildPhaseEnv(config, checkout, phase, extra = {}, stackEnv = {}) {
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
    ...stackEnv,
  };
  return { ...base, ...phase.env, ...extra };
}

function commandLine(phase) {
  return typeof phase.cmd === "string" ? phase.cmd : JSON.stringify(phase.cmd);
}

function phaseFailureSummary(result, timeoutSecs) {
  if (result.timedOut) return `timeout after ${timeoutSecs}s`;
  if (result.signal) return `terminated by signal ${result.signal}`;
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
  stackEnv,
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
  const env = buildPhaseEnv(config, checkout, phaseDef, extraEnv, stackEnv);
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
  logger?.info?.("running validation phase", {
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
    `=== validation ${base.validationId} / phase ${phaseDef.name} (${phaseDef.kind}) ===`,
    `head_sha: ${base.headSha}`,
    `branch: ${base.branch}`,
    `cwd: ${cwd}`,
    `command: ${commandLine(phaseDef)}`,
    `start: ${startedAt.toISOString()}`,
    `end: ${finishedAt.toISOString()}`,
    `duration_ms: ${durationMs}`,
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
      logger?.error?.("failed to register screenshots", {
        phase: phaseDef.name,
        error: error?.message ?? String(error),
      });
    }
    for (const artifact of screenshotsRegistered) {
      artifactIds.push(artifact.artifact_id);
    }
    if (screenshots && passed && screenshotsRegistered.length === 0) {
      passed = false;
      logger?.warn?.("visual phase without screenshots", { phase: phaseDef.name });
    }
  }

  let summary;
  if (passed) {
    summary = `ok (${durationMs}ms${visual ? `, ${screenshotsRegistered.length} screenshot(s)` : ""})`;
  } else if (result.timedOut || result.signal || result.code !== 0) {
    summary = `failure: ${phaseFailureSummary(result, timeoutSecs)}`;
  } else {
    summary = "failure: missing visual evidence or invalid screenshot";
  }
  if (screenshots && screenshotsRegistered.length === 0) {
    summary = `${summary}; no valid screenshot`;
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
 * Runs an already claimed validation (claim_validation):
 * 1. clones the trusted cache into private /work and checks out the exact head_sha;
 * 2. runs deterministic phases in order (build/lua/server/visual/smoke),
 *    collecting logs and screenshots as artifacts;
 * 3. registers the final report and record_validation pass/fail.
 */
export async function runValidation({ config, claim, mcp, logger }) {
  const validation = claim?.validation ?? {};
  validateValidationId(validation.validation_id);
  if (validation.project_id !== config.projectId) {
    throw new Error(
      `validation from a different project: ${validation.project_id} != ${config.projectId}`,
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
    const summary = `invalid validation configuration: ${error?.message ?? error}`;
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
      logger?.error?.("failed to register invalid config report", {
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
  const stackEnv = stackEndpointEnv(claim?.stack);

  let checkout = null;
  let failureSummary = "";
  try {
    try {
      checkout = await prepareCheckout({ config, claim, logger });
    } catch (error) {
      failureSummary = `trusted checkout failure: ${error?.message ?? error}`;
      logger?.error?.("validation checkout failed", {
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
          summary: "checkout failed",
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
        logger?.error?.("failed to register post-checkout-error report", {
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
          stackEnv,
          logger,
        });
        entries[index] = outcome.entry;
      } catch (error) {
        const summary = `error running phase: ${error?.message ?? error}`;
        logger?.error?.("internal error in phase", {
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
        failureSummary = `phase ${phaseDef.name} failed: ${entries[index].summary ?? ""}`;
        for (let rest = index + 1; rest < entries.length; rest += 1) {
          entries[rest] = {
            name: phaseDefs[rest].name,
            status: "skip",
            summary: "previous phase failed",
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
          `phase ${phaseDef.name} passed`,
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
    ? `${entries.length}/${entries.length} phases pass: ${entries.map((entry) => entry.name).join(", ")}`
    : failureSummary || "validation failed";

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
    summary = `failed to register validation report: ${error?.message ?? error}`;
    logger?.error?.("failed to register final report", {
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
