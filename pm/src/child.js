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
    fail("invalid request (JSON)");
  }
  if (!request || typeof request !== "object") fail("invalid request");
  const proxyUrl = String(request.proxy_url ?? "").replace(/\/+$/, "");
  if (!proxyUrl) fail("missing proxy_url");
  if (typeof request.model !== "string" || request.model.trim() === "") fail("missing model");
  if (!Array.isArray(request.messages) || request.messages.length === 0) {
    fail("missing messages");
  }
  for (const message of request.messages) {
    if (
      !message ||
      typeof message !== "object" ||
      typeof message.role !== "string" ||
      typeof message.content !== "string"
    ) {
      fail("invalid message");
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
      headers: {
        "content-type": "application/json", accept: "application/json",
        ...(process.env.MODEL_PROXY_TOKEN && { authorization: `Bearer ${process.env.MODEL_PROXY_TOKEN}` }),
      },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(Number(request.timeout_ms) || 180_000),
    });
  } catch (error) {
    if (process.env.MODEL_PROXY_TOKEN) fail("network failure at model-proxy");
    fail(`network failure at model-proxy: ${error?.message ?? error}`);
  }
  const text = await response.text();
  if (!response.ok) {
    if (process.env.MODEL_PROXY_TOKEN) fail(`model-proxy responded HTTP ${response.status}`);
    const snippet = text.replace(/\s+/g, " ").trim().slice(0, 500);
    fail(`model-proxy responded HTTP ${response.status}: ${snippet}`);
  }
  let data;
  try {
    data = JSON.parse(text);
  } catch {
    fail("model-proxy returned invalid JSON");
  }
  const content = extractContent(data);
  if (typeof content !== "string" || content.trim() === "") {
    fail("model-proxy returned no message content");
  }
  process.stdout.write(`${JSON.stringify({ ok: true, content })}\n`);
}

main().catch((error) => {
  fail(error?.message ?? String(error));
});
