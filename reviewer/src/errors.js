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
  if (error instanceof McpTransportError && error.status === 401) return true;
  if (error instanceof McpRpcError) {
    // Falha de autenticacao do orchestrator via JSON-RPC: -32001 com
    // data.code=unauthorized. Outros erros RPC sao transitorios/de protocolo.
    return error.code === -32001 || error.data?.code === "unauthorized";
  }
  // `forbidden`/`cross_project` sao autorizacao de papel/escopo do token
  // (fatal); rejeicoes de regra de negocio usam invalid_state/validation_error.
  return (
    error instanceof McpToolError &&
    ["unauthorized", "forbidden", "cross_project"].includes(error.code)
  );
}
