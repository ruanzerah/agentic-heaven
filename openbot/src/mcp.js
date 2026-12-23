import {
  McpRpcError,
  McpToolError,
  McpTransportError,
  OpenBotError,
} from "./errors.js";

const PROTOCOL_VERSION = "2025-03-26";
const CLIENT_INFO = { name: "agentic-heaven-openbot", version: "0.1.0" };

/// Closed surface for the owner/OpenBot token: approvals, manual ready gate,
/// chat as owner, status/artifacts. Never implements/reviews/administers.
export const OWNER_MCP_TOOLS = new Set([
  "list_projects",
  "get_project",
  "get_tickets",
  "update_ticket_status",
  "read_chat",
  "post_chat",
  "list_prs",
  "get_pr_diff",
  "wait_for_ci",
  "list_approvals",
  "decide_approval",
  "list_validations",
  "list_review_tasks",
  "list_merge_queue",
  "list_artifacts",
  "read_artifact",
  "list_decisions",
]);

/// Closed surface for a workspace operator token: owner domain tools plus
/// project registration/editing/archiving. Still never administers profiles,
/// tickets, reviews or merges.
export const WORKSPACE_OPERATOR_MCP_TOOLS = new Set([
  ...OWNER_MCP_TOOLS,
  "register_project",
  "update_project",
  "archive_project",
]);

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
    // The MCP server wraps non-object results (e.g. lists) in
    // structuredContent={result:[...]}; the content text preserves the
    // original value. Prefer content text and fall back to structuredContent.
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

function redactToken(text, token) {
  if (typeof text !== "string" || !token) return text;
  return text.split(token).join("[redacted]");
}

export class McpClient {
  constructor({ url, token, timeoutMs = 10_000, fetchImpl = globalThis.fetch }) {
    if (!url) throw new Error("McpClient requires url");
    if (!token) throw new Error("McpClient requires token");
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
        redactToken(
          `network failure in MCP (${payload.method}): ${error?.message ?? error}`,
          this.token,
        ),
        { cause: error },
      );
    }
    const text = await response.text();
    if (!response.ok) {
      throw new McpTransportError(
        `MCP responded HTTP ${response.status} in ${payload.method}`,
        { status: response.status },
      );
    }
    if (!expectResponse && text.trim() === "") return undefined;
    if (text.trim() === "") {
      throw new McpTransportError(
        `MCP responded with empty body in ${payload.method}`,
        { status: response.status },
      );
    }
    let body;
    try {
      body = JSON.parse(text);
    } catch (error) {
      throw new McpTransportError(
        `MCP returned invalid JSON in ${payload.method}`,
        { cause: error, status: response.status },
      );
    }
    if (body && typeof body === "object" && !Array.isArray(body) && body.error) {
      const err = body.error;
      throw new McpRpcError(
        Number(err.code),
        redactToken(
          typeof err.message === "string" ? err.message : "JSON-RPC error",
          this.token,
        ),
        { data: err.data },
      );
    }
    return body;
  }

  async #request(method, params) {
    const id = this.nextId++;
    const body = await this.#post({ jsonrpc: "2.0", id, method, params });
    if (!body || typeof body !== "object" || !("result" in body)) {
      throw new McpTransportError(`JSON-RPC response without result in ${method}`);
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
      throw new McpTransportError("MCP initialize returned no result");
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
      const rawMessage =
        payload && typeof payload.message === "string"
          ? payload.message
          : `tool ${name} failed`;
      const message = redactToken(rawMessage, this.token);
      throw new McpToolError(code, message, { data: payload });
    }
    return asStructuredResult(result);
  }
}

export class OwnerMcpClient {
  constructor({ client, allowed = OWNER_MCP_TOOLS }) {
    if (!client) throw new Error("OwnerMcpClient requires client");
    this.client = client;
    this.allowed = allowed;
  }

  async initialize() {
    return this.client.initialize();
  }

  async callTool(name, args = {}) {
    if (!this.allowed.has(name)) {
      throw new OpenBotError(`MCP tool not allowed for OpenBot: ${name}`, {
        code: "forbidden_tool",
        status: 403,
      });
    }
    return this.client.callTool(name, args);
  }
}
