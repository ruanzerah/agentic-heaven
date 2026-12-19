import {
  McpRpcError,
  McpToolError,
  McpTransportError,
  PmError,
} from "./errors.js";

const PROTOCOL_VERSION = "2025-03-26";
const CLIENT_INFO = { name: "infra-exodus-pm", version: "0.1.0" };

/// Superficie fechada do supervisor PM: exatamente as tools que o papel `pm`
/// pode chamar no orquestrador. Qualquer outra chamada e rejeitada antes de
/// sair do processo.
export const PM_MCP_TOOLS = new Set([
  "list_projects",
  "create_ticket",
  "get_tickets",
  "update_ticket",
  "update_ticket_status",
  "read_chat",
  "post_chat",
  "list_prs",
  "get_pr_diff",
  "wait_for_ci",
  "list_approvals",
  "list_validations",
  "list_review_tasks",
  "list_merge_queue",
  "list_artifacts",
  "read_artifact",
  "log_private_note",
  "list_decisions",
  "select_model",
  "list_files",
  "read_file",
  "search_code",
]);

export class PmMcpClient {
  constructor({ client, allowed = PM_MCP_TOOLS }) {
    if (!client) throw new Error("PmMcpClient exige client");
    this.client = client;
    this.allowed = allowed;
  }

  async initialize() {
    return this.client.initialize();
  }

  async callTool(name, args = {}) {
    if (!this.allowed.has(name)) {
      throw new PmError(`tool MCP nao permitida para o PM: ${name}`, {
        code: "forbidden_tool",
      });
    }
    return this.client.callTool(name, args);
  }
}

function extractErrorPayload(result) {
  if (!result || typeof result !== "object") return undefined;
  const first = Array.isArray(result.content) ? result.content[0] : undefined;
  if (first && typeof first.text === "string") {
    try {
      const parsed = JSON.parse(first.text);
      if (parsed && typeof parsed === "object") return parsed;
    } catch {
      return { message: first.text };
    }
  }
  return undefined;
}

function asStructuredResult(result) {
  if (result && typeof result === "object") {
    // O servidor MCP embrulha resultados nao-objeto (ex.: listas) em
    // structuredContent={result:[...]}; o texto de content preserva o valor
    // original. Prefira content text e caia para structuredContent.
    const first = Array.isArray(result.content) ? result.content[0] : undefined;
    if (first && typeof first.text === "string") {
      try {
        return JSON.parse(first.text);
      } catch {
        return first.text;
      }
    }
    if (result.structuredContent !== undefined) return result.structuredContent;
  }
  return undefined;
}

export class McpClient {
  constructor({ url, token, timeoutMs = 10_000, fetchImpl = globalThis.fetch }) {
    if (!url) throw new Error("McpClient exige url");
    if (!token) throw new Error("McpClient exige token");
    this.url = url;
    this.token = token;
    this.timeoutMs = timeoutMs;
    this.fetchImpl = fetchImpl;
    this.nextId = 1;
    this.initialized = false;
  }

  async #post(payload, { expectResponse = true } = {}) {
    let response;
    try {
      response = await this.fetchImpl(this.url, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          accept: "application/json",
          authorization: `Bearer ${this.token}`,
        },
        body: JSON.stringify(payload),
        signal: AbortSignal.timeout(this.timeoutMs),
      });
    } catch (error) {
      throw new McpTransportError(
        `falha de rede no MCP (${payload.method}): ${error?.message ?? error}`,
        { cause: error },
      );
    }
    const text = await response.text();
    if (!response.ok) {
      throw new McpTransportError(
        `MCP respondeu HTTP ${response.status} em ${payload.method}`,
        { status: response.status },
      );
    }
    if (!expectResponse && text.trim() === "") return undefined;
    if (text.trim() === "") {
      throw new McpTransportError(
        `MCP respondeu vazio em ${payload.method}`,
        { status: response.status },
      );
    }
    let body;
    try {
      body = JSON.parse(text);
    } catch (error) {
      throw new McpTransportError(
        `MCP retornou JSON invalido em ${payload.method}`,
        { cause: error, status: response.status },
      );
    }
    if (body && typeof body === "object" && !Array.isArray(body) && body.error) {
      const err = body.error;
      throw new McpRpcError(
        Number(err.code),
        typeof err.message === "string" ? err.message : "erro JSON-RPC",
        { data: err.data },
      );
    }
    return body;
  }

  async #request(method, params) {
    const id = this.nextId++;
    const body = await this.#post({ jsonrpc: "2.0", id, method, params });
    if (!body || typeof body !== "object" || !("result" in body)) {
      throw new McpTransportError(`resposta JSON-RPC sem result em ${method}`);
    }
    return body.result;
  }

  async #notify(method, params) {
    await this.#post(
      { jsonrpc: "2.0", method, ...(params === undefined ? {} : { params }) },
      { expectResponse: false },
    );
  }

  async initialize() {
    if (this.initialized) return;
    const result = await this.#request("initialize", {
      protocolVersion: PROTOCOL_VERSION,
      capabilities: {},
      clientInfo: CLIENT_INFO,
    });
    if (!result || typeof result !== "object") {
      throw new McpTransportError("initialize do MCP sem resultado");
    }
    this.initialized = true;
    await this.#notify("notifications/initialized", {});
  }

  async callTool(name, args = {}) {
    if (!this.initialized) await this.initialize();
    const result = await this.#request("tools/call", { name, arguments: args });
    if (result && typeof result === "object" && result.isError === true) {
      const payload = extractErrorPayload(result);
      const code =
        payload && typeof payload.code === "string"
          ? payload.code
          : "tool_error";
      const message =
        payload && typeof payload.message === "string"
          ? payload.message
          : `tool ${name} falhou`;
      throw new McpToolError(code, message, { data: payload });
    }
    return asStructuredResult(result);
  }
}
