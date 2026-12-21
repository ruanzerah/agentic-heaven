export class ValidatorError extends Error {
  constructor(message, { fatal = false, cause } = {}) {
    super(message, { cause });
    this.name = "ValidatorError";
    this.fatal = fatal;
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
    super(message);
    this.name = "McpToolError";
    this.code = code;
    this.data = data;
  }
}

export function errorCode(error) {
  if (error && typeof error.code === "string") return error.code;
  if (error && typeof error.data?.code === "string") return error.data.code;
  return undefined;
}

export function isAuthError(error) {
  if (error instanceof McpTransportError && error.status === 401) return true;
  if (error instanceof McpRpcError) {
    // Orchestrator authentication failure via JSON-RPC: -32001 with
    // data.code=unauthorized. Other RPC errors are transient/protocol errors.
    return error.code === -32001 || error.data?.code === "unauthorized";
  }
  // `forbidden`/`cross_project` are token role/scope authorization
  // (fatal); business rule rejections use invalid_state/validation_error.
  return (
    error instanceof McpToolError &&
    ["unauthorized", "forbidden", "cross_project"].includes(error.code)
  );
}
