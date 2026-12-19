#!/usr/bin/env node
function fail(message) {
  process.stderr.write(`${message}\n`);
  process.exit(1);
}

async function readStdin() {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  return Buffer.concat(chunks).toString("utf8");
}

function extractContent(data) {
  const message = data?.choices?.[0]?.message;
  if (!message) return null;
  if (typeof message.content === "string") return message.content;
  if (Array.isArray(message.content)) {
    return message.content
      .map((part) => (part && typeof part.text === "string" ? part.text : ""))
      .join("");
  }
  return null;
}

async function main() {
  const raw = await readStdin();
  let request;
  try {
    request = JSON.parse(raw);
  } catch {
    fail("requisicao invalida (JSON)");
  }
  if (!request || typeof request !== "object") fail("requisicao invalida");
  const proxyUrl = String(request.proxy_url ?? "").replace(/\/+$/, "");
  if (!proxyUrl) fail("proxy_url ausente");
  if (typeof request.model !== "string" || request.model.trim() === "") fail("model ausente");
  if (!Array.isArray(request.messages) || request.messages.length === 0) {
    fail("messages ausente");
  }
  for (const message of request.messages) {
    if (
      !message ||
      typeof message !== "object" ||
      typeof message.role !== "string" ||
      typeof message.content !== "string"
    ) {
      fail("mensagem invalida");
    }
  }
  const endpoint = `${proxyUrl}/chat/completions`;
  const body = {
    model: request.model,
    messages: request.messages,
    max_tokens: request.max_tokens,
    reasoning_effort: request.effort || "high",
    stream: false,
  };
  let response;
  try {
    response = await fetch(endpoint, {
      method: "POST",
      headers: { "content-type": "application/json", accept: "application/json" },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(Number(request.timeout_ms) || 180_000),
    });
  } catch (error) {
    fail(`falha de rede no model-proxy: ${error?.message ?? error}`);
  }
  const text = await response.text();
  if (!response.ok) {
    const snippet = text.replace(/\s+/g, " ").trim().slice(0, 500);
    fail(`model-proxy respondeu HTTP ${response.status}: ${snippet}`);
  }
  let data;
  try {
    data = JSON.parse(text);
  } catch {
    fail("model-proxy retornou JSON invalido");
  }
  const content = extractContent(data);
  if (typeof content !== "string" || content.trim() === "") {
    fail("model-proxy retornou sem conteudo de mensagem");
  }
  process.stdout.write(`${JSON.stringify({ ok: true, content })}\n`);
}

main().catch((error) => {
  fail(error?.message ?? String(error));
});
