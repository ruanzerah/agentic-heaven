import path from "node:path";

const PROJECT_ID_PATTERN = /^[a-z0-9][a-z0-9._-]{0,62}$/;
const AGENT_ID_PATTERN = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;
const TICKET_ID_MAX = 64;
const THINKING_LEVELS = new Set([
  "off",
  "minimal",
  "low",
  "medium",
  "high",
  "xhigh",
  "max",
]);

function required(env, key) {
  const value = env[key];
  if (typeof value !== "string" || value.trim() === "") {
    throw new Error(`variavel de ambiente obrigatoria ausente: ${key}`);
  }
  return value.trim();
}

function optional(env, key) {
  const value = env[key];
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  return trimmed === "" ? undefined : trimmed;
}

function parseBool(value) {
  if (value === undefined) return false;
  const normalized = value.toLowerCase();
  if (["1", "true", "yes", "on"].includes(normalized)) return true;
  if (["0", "false", "no", "off"].includes(normalized)) return false;
  throw new Error(`valor booleano invalido: ${value}`);
}

function parseIntInRange(name, value, fallback, min, max) {
  if (value === undefined) return fallback;
  if (!/^-?\d+$/.test(value)) {
    throw new Error(`${name} deve ser inteiro: ${value}`);
  }
  const parsed = Number.parseInt(value, 10);
  if (parsed < min || parsed > max) {
    throw new Error(`${name} fora do intervalo [${min}, ${max}]: ${parsed}`);
  }
  return parsed;
}

function parseUrl(name, raw) {
  let url;
  try {
    url = new URL(raw);
  } catch {
    throw new Error(`${name} invalida: ${raw}`);
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new Error(`${name} deve usar http/https: ${raw}`);
  }
  if (url.username || url.password) {
    throw new Error(`${name} nao pode conter credenciais`);
  }
  return url;
}

export function normalizeModelProxyUrl(raw) {
  const url = parseUrl("MODEL_PROXY_URL", raw);
  if (url.search || url.hash) {
    throw new Error("MODEL_PROXY_URL nao pode conter query ou fragmento");
  }
  let pathname = url.pathname.replace(/\/+$/, "");
  if (pathname === "") pathname = "/v1";
  else if (!pathname.endsWith("/v1")) pathname = `${pathname}/v1`;
  url.pathname = pathname;
  return url.toString().replace(/\/$/, "");
}

export function validateProjectId(value) {
  if (!PROJECT_ID_PATTERN.test(value)) {
    throw new Error(`PROJECT_ID invalido: ${value}`);
  }
  return value;
}

export function validateAgentId(value) {
  if (!AGENT_ID_PATTERN.test(value)) {
    throw new Error(`AGENT_ID invalido: ${value}`);
  }
  return value;
}

export function validateWorkerId(value) {
  if (typeof value !== "string" || value.length === 0 || value.length > 128) {
    throw new Error("WORKER_ID invalido");
  }
  return value;
}

export function normalizeThinkingLevel(value) {
  if (typeof value !== "string") return "off";
  const normalized = value.trim().toLowerCase();
  return THINKING_LEVELS.has(normalized) ? normalized : "off";
}

export function loadConfig(env = process.env) {
  const projectId = validateProjectId(required(env, "PROJECT_ID"));
  const workerId = validateWorkerId(required(env, "WORKER_ID"));
  const agentId = validateAgentId(required(env, "AGENT_ID"));
  const orchestratorToken = required(env, "ORCHESTRATOR_TOKEN");

  const mcpUrl = parseUrl(
    "ORCHESTRATOR_MCP_URL",
    optional(env, "ORCHESTRATOR_MCP_URL") ?? "http://orchestrator:8765/mcp",
  ).toString();
  const modelProxyUrl = normalizeModelProxyUrl(
    optional(env, "MODEL_PROXY_URL") ?? "http://model-proxy:4000/v1",
  );

  const workspaceRoot = path.resolve(
    optional(env, "WORKER_WORKSPACE_ROOT") ?? "/workspace",
  );
  // Volume de entrega compartilhado somente com o control plane.
  // Fora do Compose, a raiz unica continua sendo o padrao.
  const sharedRoot = path.resolve(
    optional(env, "WORKER_SHARED_ROOT") ?? workspaceRoot,
  );
  const sourceRepo = optional(env, "WORKER_SOURCE_REPO");
  const dataDir = path.resolve(optional(env, "WORKER_DATA_DIR") ?? "/data");

  const once = parseBool(optional(env, "WORKER_ONCE"));
  const ticketId = optional(env, "WORKER_TICKET_ID");
  if (ticketId !== undefined && ticketId.length > TICKET_ID_MAX) {
    throw new Error(`WORKER_TICKET_ID excede ${TICKET_ID_MAX} caracteres`);
  }

  const leaseSeconds = parseIntInRange(
    "WORKER_LEASE_SECONDS",
    optional(env, "WORKER_LEASE_SECONDS"),
    300,
    30,
    3600,
  );
  const defaultRenew = Math.max(
    1000,
    Math.min(60_000, Math.floor((leaseSeconds * 1000) / 3)),
  );
  const renewIntervalMs = parseIntInRange(
    "WORKER_RENEW_INTERVAL_MS",
    optional(env, "WORKER_RENEW_INTERVAL_MS"),
    defaultRenew,
    50,
    leaseSeconds * 1000,
  );
  const idlePollMs = parseIntInRange(
    "WORKER_IDLE_POLL_MS",
    optional(env, "WORKER_IDLE_POLL_MS"),
    5000,
    10,
    3_600_000,
  );
  const mcpTimeoutMs = parseIntInRange(
    "WORKER_MCP_TIMEOUT_MS",
    optional(env, "WORKER_MCP_TIMEOUT_MS"),
    30_000,
    100,
    600_000,
  );
  const maxTurns = parseIntInRange(
    "WORKER_MAX_TURNS",
    optional(env, "WORKER_MAX_TURNS"),
    80,
    1,
    1000,
  );
  const modelContextWindow = parseIntInRange(
    "WORKER_MODEL_CONTEXT_WINDOW",
    optional(env, "WORKER_MODEL_CONTEXT_WINDOW"),
    128_000,
    1024,
    10_000_000,
  );
  const modelMaxTokens = parseIntInRange(
    "WORKER_MODEL_MAX_TOKENS",
    optional(env, "WORKER_MODEL_MAX_TOKENS"),
    16_384,
    128,
    1_000_000,
  );
  const childUid = parseIntInRange(
    "WORKER_CHILD_UID",
    optional(env, "WORKER_CHILD_UID"),
    10001,
    1,
    2_000_000_000,
  );
  const childGid = parseIntInRange(
    "WORKER_CHILD_GID",
    optional(env, "WORKER_CHILD_GID"),
    10001,
    1,
    2_000_000_000,
  );

  return {
    projectId,
    workerId,
    agentId,
    orchestratorToken,
    mcpUrl,
    modelProxyUrl,
    workspaceRoot,
    sharedRoot,
    sourceRepo,
    dataDir,
    once,
    ticketId,
    leaseSeconds,
    renewIntervalMs,
    idlePollMs,
    mcpTimeoutMs,
    maxTurns,
    modelContextWindow,
    modelMaxTokens,
    childUid,
    childGid,
    baseBranch: "main",
  };
}
