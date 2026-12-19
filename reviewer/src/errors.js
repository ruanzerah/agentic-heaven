export class ReviewerError extends Error {
  constructor(message, { code, cause } = {}) {
    super(message, { cause });
    this.name = "ReviewerError";
    if (code) this.code = code;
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
  return (
    (error instanceof McpTransportError && error.status === 401) ||
    (error instanceof McpToolError && error.code === "unauthorized") ||
    (error instanceof McpToolError && error.code === "forbidden")
  );
}
