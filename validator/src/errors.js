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
    // Falha de autenticacao do orchestrator via JSON-RPC: -32001 com
    // data.code=unauthorized. Outros erros RPC sao transitorios/de protocolo.
    return error.code === -32001 || error.data?.code === "unauthorized";
  }
  // `forbidden` de tool e regra de negocio/escopo (ex.: gate manual de ready)
  // e deve voltar ao chamador como erro de tool, nao encerrar o runner.
  return error instanceof McpToolError && error.code === "unauthorized";
}
