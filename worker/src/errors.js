export class WorkerError extends Error {
  constructor(message, options = {}) {
    super(message, options.cause ? { cause: options.cause } : undefined);
    this.name = "WorkerError";
    this.code = options.code ?? "worker_error";
    this.fatal = options.fatal === true;
  }
}

export class McpTransportError extends Error {
  constructor(message, options = {}) {
    super(message, options.cause ? { cause: options.cause } : undefined);
    this.name = "McpTransportError";
    this.code = options.code ?? "transport_error";
    this.status = options.status;
  }
}

export class McpRpcError extends Error {
  constructor(code, message, options = {}) {
    super(message);
    this.name = "McpRpcError";
    this.rpcCode = code;
    this.code = options.data?.code ?? (code === -32001 ? "unauthorized" : "rpc_error");
    this.data = options.data;
  }
}

export class McpToolError extends Error {
  constructor(code, message, options = {}) {
    super(message);
    this.name = "McpToolError";
    this.code = code || "tool_error";
    this.toolMessage = message;
    this.data = options.data;
  }
}

export const MCP_TOOL_ERROR_CODES = Object.freeze({
  NO_READY_TICKET: "no_ready_ticket",
  LEASE_ACTIVE: "lease_active",
  LEASE_EXPIRED: "lease_expired",
  NOT_FOUND: "not_found",
  FORBIDDEN: "forbidden",
  INVALID_STATE: "invalid_state",
  CONFLICT: "conflict",
  DEPENDENCY_PENDING: "dependency_pending",
});

export function errorCode(error) {
  if (error && typeof error === "object" && typeof error.code === "string") {
    return error.code;
  }
  return undefined;
}

export function isAuthError(error) {
  return (
    error instanceof McpRpcError &&
    (error.rpcCode === -32001 || error.code === "unauthorized")
  );
}

export function isTransientError(error) {
  if (error instanceof McpToolError) return false;
  if (error instanceof McpRpcError) return false;
  return true;
}

export function isRetryableTransport(error) {
  if (isAuthError(error)) return false;
  if (error instanceof McpToolError) return false;
  if (error instanceof McpRpcError) return true;
  return error?.name === "McpTransportError";
}

export function serializeError(error) {
  if (!error) return { name: "Error", message: "unknown error" };
  return {
    name: error.name ?? "Error",
    message: error.message ?? String(error),
    code: error.code,
    status: error.status,
    rpcCode: error.rpcCode,
    data: error.data,
    fatal: error.fatal,
  };
}

export function deserializeError(payload) {
  if (!payload || typeof payload !== "object") {
    return new Error("remote error without details");
  }
  const message = typeof payload.message === "string" ? payload.message : "remote error";
  if (payload.name === "McpToolError") {
    return new McpToolError(payload.code ?? "tool_error", message, { data: payload.data });
  }
  if (payload.name === "McpRpcError") {
    return new McpRpcError(Number(payload.rpcCode ?? -32603), message, {
      data: payload.data,
    });
  }
  if (payload.name === "McpTransportError") {
    return new McpTransportError(message, { status: payload.status });
  }
  if (payload.name === "WorkerError") {
    return new WorkerError(message, { code: payload.code, fatal: payload.fatal });
  }
  const error = new Error(message);
  error.name = payload.name ?? "Error";
  if (payload.code !== undefined) error.code = payload.code;
  return error;
}
