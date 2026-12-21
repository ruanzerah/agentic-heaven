export const CODEMODE_TIMEOUT_MS = 60_000;
const OPTIONS_PREFIX = "// @options:";

// O Code Mode embutido le o prazo da primeira linha `// @options` e, sem ela,
// vale o DEFAULT_TIMEOUT_MS de 300 s do pi-codemode. Forca o mesmo prazo de
// 60 s do BoundedSandbox do Q, preservando um `max_output_tokens` valido.
// A linha original e removida: o parser rejeita `@options` fora da linha 1.
export function confineCodemodeCode(code) {
  const source = typeof code === "string" ? code : "";
  const newline = source.indexOf("\n");
  const firstLine = (newline === -1 ? source : source.slice(0, newline)).replace(/\r$/, "");
  let body = source;
  let maxOutputTokens;
  if (firstLine.trimStart().startsWith(OPTIONS_PREFIX)) {
    body = newline === -1 ? "" : source.slice(newline + 1);
    try {
      const parsed = JSON.parse(firstLine.trimStart().slice(OPTIONS_PREFIX.length).trim());
      if (Number.isSafeInteger(parsed?.max_output_tokens) && parsed.max_output_tokens >= 0) {
        maxOutputTokens = parsed.max_output_tokens;
      }
    } catch {
      // Opcoes invalidas: o prazo do supervisor substitui a linha original.
    }
  }
  const options = { timeout_ms: CODEMODE_TIMEOUT_MS };
  if (maxOutputTokens !== undefined) options.max_output_tokens = maxOutputTokens;
  return `${OPTIONS_PREFIX} ${JSON.stringify(options)}\n${body}`;
}
