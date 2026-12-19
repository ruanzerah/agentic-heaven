import { fileURLToPath } from "node:url";

const SAFE_PROJECT_ID = /^[a-z0-9][a-z0-9-]{0,62}$/;
const SAFE_AGENT_ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;
const SAFE_SCREEN = /^[0-9]{3,4}x[0-9]{3,4}x24$/;
const DEFAULT_VISUAL_HARNESS = fileURLToPath(
  new URL("../bin/visual-harness.sh", import.meta.url),
);
const DEFAULT_SCREENSHOT_HELPER = fileURLToPath(
  new URL("../bin/validator-screenshot", import.meta.url),
);

function optional(env, key) {
  const value = env[key];
  if (value === undefined || value === null) return undefined;
  const text = String(value).trim();
  return text === "" ? undefined : text;
}

function parseIntInRange(key, raw, fallback, min, max) {
  if (raw === undefined) return fallback;
  if (!/^[0-9]+$/.test(raw)) {
    throw new Error(`${key} invalido: ${raw}`);
  }
  const value = Number.parseInt(raw, 10);
  if (!Number.isSafeInteger(value) || value < min || value > max) {
    throw new Error(`${key} fora do intervalo ${min}..${max}: ${raw}`);
  }
  return value;
}

function requireUrl(key, raw) {
  if (!raw) throw new Error(`${key} e obrigatorio`);
  let parsed;
  try {
    parsed = new URL(raw);
  } catch {
    throw new Error(`${key} invalido: ${raw}`);
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error(`${key} deve usar http/https: ${raw}`);
  }
  return raw;
}

export function loadConfig(env = process.env) {
  const mcpUrl = requireUrl(
    "ORCHESTRATOR_MCP_URL",
    optional(env, "ORCHESTRATOR_MCP_URL"),
  );
  const token = optional(env, "ORCHESTRATOR_TOKEN");
  if (!token) throw new Error("ORCHESTRATOR_TOKEN e obrigatorio");
  if (/\s/.test(token)) throw new Error("ORCHESTRATOR_TOKEN invalido");

  const projectId = optional(env, "VALIDATOR_PROJECT_ID") ?? "exodus";
  if (!SAFE_PROJECT_ID.test(projectId)) {
    throw new Error(`VALIDATOR_PROJECT_ID invalido: ${projectId}`);
  }
  const agentId = optional(env, "VALIDATOR_AGENT_ID") ?? "validator-1";
  if (!SAFE_AGENT_ID.test(agentId)) {
    throw new Error(`VALIDATOR_AGENT_ID invalido: ${agentId}`);
  }

  // Raiz do volume do control plane montada read-only no recipient (cache
  // git confiavel em repos/<project>). O validator nunca le/worktree do
  // worker; clona o cache em seu proprio workDir.
  const sourceRoot =
    optional(env, "VALIDATOR_SOURCE_ROOT") ??
    optional(env, "VALIDATOR_WORKSPACE_ROOT") ??
    "/workspace";
  const workDir = optional(env, "VALIDATOR_WORK_DIR") ?? "/work";
  const artifactsDir = optional(env, "VALIDATOR_ARTIFACTS_DIR") ?? "/artifacts";
  const visualHarness =
    optional(env, "VALIDATOR_VISUAL_HARNESS") ?? DEFAULT_VISUAL_HARNESS;
  const screenshotHelper =
    optional(env, "VALIDATOR_SCREENSHOT_HELPER") ?? DEFAULT_SCREENSHOT_HELPER;
  const visualScreen = optional(env, "VALIDATOR_VISUAL_SCREEN") ?? "1280x800x24";
  if (!SAFE_SCREEN.test(visualScreen)) {
    throw new Error(`VALIDATOR_VISUAL_SCREEN invalido: ${visualScreen}`);
  }
  const phasePath =
    optional(env, "VALIDATOR_PHASE_PATH") ??
    "/app/bin:/opt/validator/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
  const childUid = parseIntInRange(
    "VALIDATOR_CHILD_UID",
    optional(env, "VALIDATOR_CHILD_UID"),
    10001,
    1,
    65535,
  );
  const childGid = parseIntInRange(
    "VALIDATOR_CHILD_GID",
    optional(env, "VALIDATOR_CHILD_GID"),
    10001,
    1,
    65535,
  );

  return {
    mcpUrl,
    orchestratorToken: token,
    projectId,
    agentId,
    sourceRoot,
    workDir,
    artifactsDir,
    visualHarness,
    screenshotHelper,
    visualScreen,
    phasePath,
    childUid,
    childGid,
    visualWmCmd: optional(env, "VALIDATOR_WM_CMD") ?? "",
    visualWmSettleSecs: parseIntInRange(
      "VALIDATOR_WM_SETTLE_SECS",
      optional(env, "VALIDATOR_WM_SETTLE_SECS"),
      1,
      0,
      60,
    ),
    once: ["1", "true", "yes"].includes(
      String(optional(env, "VALIDATOR_ONCE") ?? "").toLowerCase(),
    ),
    pollMs: parseIntInRange(
      "VALIDATOR_POLL_MS",
      optional(env, "VALIDATOR_POLL_MS"),
      2000,
      50,
      3_600_000,
    ),
    mcpTimeoutMs: parseIntInRange(
      "VALIDATOR_MCP_TIMEOUT_MS",
      optional(env, "VALIDATOR_MCP_TIMEOUT_MS"),
      10_000,
      100,
      600_000,
    ),
    gitTimeoutSecs: parseIntInRange(
      "VALIDATOR_GIT_TIMEOUT_SECS",
      optional(env, "VALIDATOR_GIT_TIMEOUT_SECS"),
      300,
      10,
      7200,
    ),
    defaultPhaseTimeoutSecs: parseIntInRange(
      "VALIDATOR_DEFAULT_PHASE_TIMEOUT_SECS",
      optional(env, "VALIDATOR_DEFAULT_PHASE_TIMEOUT_SECS"),
      900,
      1,
      7200,
    ),
    maxLogBytes: parseIntInRange(
      "VALIDATOR_MAX_LOG_BYTES",
      optional(env, "VALIDATOR_MAX_LOG_BYTES"),
      2 * 1024 * 1024,
      1024,
      64 * 1024 * 1024,
    ),
    logLevel: optional(env, "VALIDATOR_LOG_LEVEL") ?? "info",
  };
}
