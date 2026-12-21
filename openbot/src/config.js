import { fileURLToPath } from "node:url";

const SAFE_PROJECT_ID = /^[a-z0-9][a-z0-9._-]{0,62}$/;
const SAFE_AGENT_ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;

function optional(env, key) {
  const value = env[key];
  if (value === undefined || value === null) return undefined;
  const text = String(value).trim();
  return text === "" ? undefined : text;
}

function parseIntInRange(key, raw, fallback, min, max) {
  if (raw === undefined) return fallback;
  if (!/^[0-9]+$/.test(raw)) throw new Error(`${key} invalido: ${raw}`);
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
  const token = optional(env, "OWNER_TOKEN");
  if (!token) throw new Error("OWNER_TOKEN e obrigatorio");
  if (/\s/.test(token)) throw new Error("OWNER_TOKEN invalido");
  const projectId = optional(env, "OPENBOT_PROJECT_ID") ?? "exodus";
  if (!SAFE_PROJECT_ID.test(projectId)) {
    throw new Error(`OPENBOT_PROJECT_ID invalido: ${projectId}`);
  }
  const agentId = optional(env, "OPENBOT_OWNER_AGENT_ID") ?? "owner";
  if (!SAFE_AGENT_ID.test(agentId)) {
    throw new Error(`OPENBOT_OWNER_AGENT_ID invalido: ${agentId}`);
  }
  const accessToken = optional(env, "OPENBOT_ACCESS_TOKEN");
  const bind = optional(env, "OPENBOT_BIND") ?? "127.0.0.1";
  if (!accessToken && !["127.0.0.1", "::1"].includes(bind)) {
    throw new Error("OPENBOT_ACCESS_TOKEN obrigatório fora de loopback");
  }
  if (accessToken && /\s/.test(accessToken)) {
    throw new Error("OPENBOT_ACCESS_TOKEN invalido");
  }
  return {
    mcpUrl,
    ownerToken: token,
    projectId,
    agentId,
    accessToken,
    bind,
    port: parseIntInRange(
      "OPENBOT_PORT",
      optional(env, "OPENBOT_PORT"),
      8080,
      1,
      65535,
    ),
    mcpTimeoutMs: parseIntInRange(
      "OPENBOT_MCP_TIMEOUT_MS",
      optional(env, "OPENBOT_MCP_TIMEOUT_MS"),
      10_000,
      100,
      600_000,
    ),
    logLevel: optional(env, "OPENBOT_LOG_LEVEL") ?? "info",
  };
}
