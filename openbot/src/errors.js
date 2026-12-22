export class OpenBotError extends Error {
  constructor(message, { code, status, cause } = {}) {
    super(message, { cause });
    this.name = "OpenBotError";
    this.code = code ?? "openbot_error";
    this.status = status ?? 400;
  }
}

export class McpTransportError extends Error {
  constructor(message, { status, cause } = {}) {
    super(message, { cause });
    this.name = "McpTransportError";
    this.status = status;
  }
}

export class McpRpcError extends Error {
  constructor(code, message, { data } = {}) {
    super(message);
    this.name = "McpRpcError";
    this.code = code;
    this.data = data;
  }
}

export class McpToolError extends Error {
  constructor(code, message, { data } = {}) {
    super(message, { cause: undefined });
    this.name = "McpToolError";
    this.code = code;
    this.data = data;
  }
}

export function isAuthError(error) {
  if (error instanceof McpTransportError && error.status === 401) return true;
  if (error instanceof McpRpcError) {
    // Orchestrator authentication failure via JSON-RPC: -32001 with
    // data.code=unauthorized. Other RPC errors are transient/protocol errors.
    return error.code === -32001 || error.data?.code === "unauthorized";
  }
  // Invalid token/no permission: 401. Tool `forbidden`/`cross_project`
  // (role/scope) is treated as a tool error -> 403 in the HTTP server.
  return error instanceof McpToolError && error.code === "unauthorized";
}
