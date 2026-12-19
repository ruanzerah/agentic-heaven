import { fileURLToPath } from "node:url";

const SAFE_PROJECT_ID = /^[a-z0-9][a-z0-9._-]{0,62}$/;
const SAFE_AGENT_ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;
const DEFAULT_CHILD_ENTRY = fileURLToPath(new URL("./child.js", import.meta.url));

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

function parseBool(raw, fallback = false) {
  if (raw === undefined) return fallback;
  return ["1", "true", "yes", "on"].includes(raw.toLowerCase());
}

export function normalizeModelProxyUrl(raw) {
  if (!raw) throw new Error("MODEL_PROXY_URL e obrigatorio");
  let url;
  try {
    url = new URL(raw);
  } catch {
    throw new Error(`MODEL_PROXY_URL invalido: ${raw}`);
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new Error(`MODEL_PROXY_URL deve usar http/https: ${raw}`);
  }
  if (url.username || url.password) {
    throw new Error("MODEL_PROXY_URL nao pode conter credenciais");
  }
  if (url.search || url.hash) {
    throw new Error("MODEL_PROXY_URL nao pode conter query ou fragmento");
  }
  let pathname = url.pathname.replace(/\/+$/, "");
  if (pathname === "") pathname = "/v1";
  else if (!pathname.endsWith("/v1")) pathname = `${pathname}/v1`;
  url.pathname = pathname;
  return url.toString().replace(/\/$/, "");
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
  const token = optional(env, "REVIEWER_TOKEN");
  if (!token) throw new Error("REVIEWER_TOKEN e obrigatorio");
  if (/\s/.test(token)) throw new Error("REVIEWER_TOKEN invalido");

  const projectId = optional(env, "REVIEWER_PROJECT_ID") ?? "exodus";
  if (!SAFE_PROJECT_ID.test(projectId)) {
    throw new Error(`REVIEWER_PROJECT_ID invalido: ${projectId}`);
  }
  const agentId = optional(env, "REVIEWER_AGENT_ID") ?? "reviewer-1";
  if (!SAFE_AGENT_ID.test(agentId)) {
    throw new Error(`REVIEWER_AGENT_ID invalido: ${agentId}`);
  }
  const modelProxyUrl = normalizeModelProxyUrl(
    optional(env, "MODEL_PROXY_URL") ?? "http://model-proxy:4000/v1",
  );
  const workDir = optional(env, "REVIEWER_WORK_DIR") ?? "/work";
  const childUid = parseIntInRange(
    "REVIEWER_CHILD_UID",
    optional(env, "REVIEWER_CHILD_UID"),
    10001,
    1,
    65535,
  );
  const childGid = parseIntInRange(
    "REVIEWER_CHILD_GID",
    optional(env, "REVIEWER_CHILD_GID"),
    10001,
    1,
    65535,
  );
  const once = parseBool(optional(env, "REVIEWER_ONCE"));

  return {
    mcpUrl,
    reviewerToken: token,
    projectId,
    agentId,
    modelProxyUrl,
    workDir,
    childUid,
    childGid,
    childEntry: optional(env, "REVIEWER_CHILD_ENTRY") ?? DEFAULT_CHILD_ENTRY,
    once,
    pollMs: parseIntInRange(
      "REVIEWER_POLL_MS",
      optional(env, "REVIEWER_POLL_MS"),
      2000,
      50,
      3_600_000,
    ),
    mcpTimeoutMs: parseIntInRange(
      "REVIEWER_MCP_TIMEOUT_MS",
      optional(env, "REVIEWER_MCP_TIMEOUT_MS"),
      10_000,
      100,
      600_000,
    ),
    requestTimeoutMs: parseIntInRange(
      "REVIEWER_REQUEST_TIMEOUT_MS",
      optional(env, "REVIEWER_REQUEST_TIMEOUT_MS"),
      180_000,
      1000,
      1_800_000,
    ),
    modelMaxTokens: parseIntInRange(
      "REVIEWER_MAX_TOKENS",
      optional(env, "REVIEWER_MAX_TOKENS"),
      4096,
      128,
      128_000,
    ),
    maxDiffChars: parseIntInRange(
      "REVIEWER_MAX_DIFF_CHARS",
      optional(env, "REVIEWER_MAX_DIFF_CHARS"),
      60_000,
      1000,
      2_000_000,
    ),
    maxContextChars: parseIntInRange(
      "REVIEWER_MAX_CONTEXT_CHARS",
      optional(env, "REVIEWER_MAX_CONTEXT_CHARS"),
      200_000,
      2000,
      4_000_000,
    ),
    maxComments: parseIntInRange(
      "REVIEWER_MAX_COMMENTS",
      optional(env, "REVIEWER_MAX_COMMENTS"),
      100,
      1,
      500,
    ),
    maxIssueChars: parseIntInRange(
      "REVIEWER_MAX_COMMENT_ISSUE_CHARS",
      optional(env, "REVIEWER_MAX_COMMENT_ISSUE_CHARS"),
      4000,
      100,
      20_000,
    ),
    maxAttempts: parseIntInRange(
      "REVIEWER_MAX_ATTEMPTS",
      optional(env, "REVIEWER_MAX_ATTEMPTS"),
      3,
      1,
      20,
    ),
    logLevel: optional(env, "REVIEWER_LOG_LEVEL") ?? "info",
  };
}
