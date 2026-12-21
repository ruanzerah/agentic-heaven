import test from "node:test";
import assert from "node:assert/strict";
import { loadConfig } from "../src/config.js";
import { validateDecideArgs, createOpenBotAdapter } from "../src/adapter.js";
import { McpClient, OwnerMcpClient, OWNER_MCP_TOOLS } from "../src/mcp.js";
import { isAuthError, McpRpcError, McpToolError, McpTransportError } from "../src/errors.js";
import { OpenBotError } from "../src/errors.js";
import { startMockMcp, startOpenBot, getJson } from "./helpers.js";

const OWNER_TOKEN = "owner_secret_123";
const ACCESS_TOKEN = "openbot_access_456";

test("config exige OWNER_TOKEN e valida parametros", () => {
  const local = { ORCHESTRATOR_MCP_URL: "http://mcp", OWNER_TOKEN: "tok" };
  assert.equal(loadConfig(local).bind, "127.0.0.1");
  assert.throws(() => loadConfig({ ...local, OPENBOT_BIND: "0.0.0.0" }), /OPENBOT_ACCESS_TOKEN/);
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "http://mcp" }),
    /OWNER_TOKEN e obrigatorio/,
  );
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "http://mcp", OWNER_TOKEN: "tok", OPENBOT_PROJECT_ID: "../x" }),
    /OPENBOT_PROJECT_ID invalido/,
  );
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "not-a-url", OWNER_TOKEN: "tok" }),
    /ORCHESTRATOR_MCP_URL invalido/,
  );
  const config = loadConfig({
    ORCHESTRATOR_MCP_URL: "http://mcp",
    OWNER_TOKEN: "tok",
    OPENBOT_ACCESS_TOKEN: "acesso",
    OPENBOT_PORT: "9090",
  });
  assert.equal(config.ownerToken, "tok");
  assert.equal(config.accessToken, "acesso");
  assert.equal(config.projectId, "exodus");
  assert.equal(config.port, 9090);
});

test("superficie MCP owner e fechada e nao inclui tools de worker/admin", async () => {
  const client = new OwnerMcpClient({
    client: { callTool: async () => ({}) },
  });
  for (const forbidden of [
    "create_ticket",
    "claim_ticket",
    "open_pr",
    "claim_review",
    "process_merge_queue",
    "register_project",
    "update_ticket",
    "select_model",
  ]) {
    assert.equal(OWNER_MCP_TOOLS.has(forbidden), false, `${forbidden} nao deveria estar no owner`);
    await assert.rejects(
      () => client.callTool(forbidden, {}),
      (error) => error instanceof OpenBotError && error.code === "forbidden_tool",
    );
  }
  assert.equal(OWNER_MCP_TOOLS.has("decide_approval"), true);
  assert.equal(OWNER_MCP_TOOLS.has("update_ticket_status"), true);
  assert.equal(OWNER_MCP_TOOLS.has("read_artifact"), true);
});

test("validacao de decideApproval e de argumentos invalidos", () => {
  assert.deepEqual(
    validateDecideArgs({ approval_ids: ["AP-1", " AP-2 "], decision: "approve", note: " ok " }),
    { approvalIds: ["AP-1", "AP-2"], decision: "approve", note: "ok" },
  );
  assert.throws(() => validateDecideArgs({ approval_ids: [], decision: "approve" }), /approval_ids/);
  assert.throws(
    () => validateDecideArgs({ approval_ids: [1], decision: "approve" }),
    /approval_ids/,
  );
  assert.throws(
    () => validateDecideArgs({ approval_ids: ["AP-1"], decision: "cancel" }),
    /decision/,
  );
  assert.throws(
    () => validateDecideArgs({ approval_ids: ["AP-1"], decision: "approve", note: 42 }),
    /note/,
  );
});

test("HTTP exige token de acesso do OpenBot quando configurado", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({
    mcpUrl: mcp.url,
    token: OWNER_TOKEN,
    accessToken: ACCESS_TOKEN,
  });
  try {
    const health = await getJson(openbot.baseUrl, "/health");
    assert.equal(health.status, 200);
    assert.equal(health.data.ok, true);

    const noAuth = await getJson(openbot.baseUrl, "/api/status");
    assert.equal(noAuth.status, 401);
    assert.equal(noAuth.data.error.code, "unauthorized");

    const wrong = await getJson(openbot.baseUrl, "/api/status", { token: "errado" });
    assert.equal(wrong.status, 401);

    const ok = await getJson(openbot.baseUrl, "/api/status", { token: ACCESS_TOKEN });
    assert.equal(ok.status, 200);
    assert.equal(ok.data.counts.tickets, 2);
    assert.equal(ok.data.counts.open_prs, 1);
    assert.equal(ok.data.counts.pending_approvals, 1);

    const viaHeader = await fetch(`${openbot.baseUrl}/api/artifacts/ART-1/content`, {
      headers: { authorization: `Bearer ${ACCESS_TOKEN}` },
    });
    assert.equal(viaHeader.status, 200);
    assert.equal(viaHeader.headers.get("content-type"), "image/png");
    assert.equal(viaHeader.headers.get("x-content-type-options"), "nosniff");
    const bytes = Buffer.from(await viaHeader.arrayBuffer());
    assert.deepEqual([...bytes], [0x89, 0x50, 0x4e, 0x47]);

    // Token nao e aceito em query string (evita vazamento em logs/historico).
    const viaQuery = await fetch(
      `${openbot.baseUrl}/api/artifacts/ART-1/content?token=${ACCESS_TOKEN}`,
    );
    assert.equal(viaQuery.status, 401);

    const html = await fetch(`${openbot.baseUrl}/`);
    assert.equal(html.status, 200);
    const body = await html.text();
    assert.match(body, /Exodus OpenBot/);
    assert.match(body, /OPENBOT_ACCESS_TOKEN/);
    assert.doesNotMatch(body, /(?:localStorage|sessionStorage)\.(?:getItem|setItem)/);
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("chat do operador envia como owner e le mensagens incrementais", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const empty = await getJson(openbot.baseUrl, "/api/chat?since_id=0");
    assert.equal(empty.status, 200);
    assert.deepEqual(empty.data, []);

    const sent = await getJson(openbot.baseUrl, "/api/chat", {
      method: "POST",
      body: { message: "Crie um ticket de teste", request_id: "openbot:req:1" },
    });
    assert.equal(sent.status, 200);
    assert.equal(sent.data.sender, "owner");
    assert.equal(sent.data.message, "Crie um ticket de teste");
    const postCall = mcp.calls("post_chat")[0];
    assert.equal(postCall.args.sender, "owner");
    assert.equal(postCall.args.project_id, "exodus");
    assert.equal(postCall.args.request_id, "openbot:req:1");

    const list = await getJson(openbot.baseUrl, "/api/chat?since_id=0");
    assert.equal(list.status, 200);
    assert.equal(list.data.length, 1);
    assert.equal(list.data[0].sender, "owner");

    const since = await getJson(openbot.baseUrl, "/api/chat?since_id=1");
    assert.deepEqual(since.data, []);

    const bad = await getJson(openbot.baseUrl, "/api/chat", {
      method: "POST",
      body: { message: "" },
    });
    assert.equal(bad.status, 400);
    assert.equal(bad.data.error.code, "validation_error");

    const badSince = await getJson(openbot.baseUrl, "/api/chat?since_id=-1");
    assert.equal(badSince.status, 400);
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("aprovacoes: lista, aprova/rejeita em lote e propaga estado invalido", async () => {
  const mcp = await startMockMcp({
    token: OWNER_TOKEN,
    approvals: [
      {
        approval_id: "AP-1",
        project_id: "exodus",
        pr_id: 12,
        head_sha: "abcdef1234567890",
        kind: "pr_merge",
        summary: "PR #12",
        status: "pending",
        created_at: "2026-12-19T00:00:00Z",
      },
      {
        approval_id: "AP-2",
        project_id: "exodus",
        pr_id: 13,
        head_sha: "1234567890abcdef",
        kind: "pr_merge",
        summary: "PR #13",
        status: "pending",
        created_at: "2026-12-19T00:00:00Z",
      },
    ],
  });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const pending = await getJson(openbot.baseUrl, "/api/approvals?status=pending");
    assert.equal(pending.status, 200);
    assert.equal(pending.data.length, 2);

    const decided = await getJson(openbot.baseUrl, "/api/approvals/decide", {
      method: "POST",
      body: { approval_ids: ["AP-1"], decision: "approve", note: "ok pelo celular" },
    });
    assert.equal(decided.status, 200);
    assert.equal(decided.data.decided.length, 1);
    assert.equal(mcp.state.approvals[0].status, "approved");
    assert.equal(mcp.state.approvals[0].note, "ok pelo celular");

    const rejected = await getJson(openbot.baseUrl, "/api/approvals/decide", {
      method: "POST",
      body: { approval_ids: ["AP-2"], decision: "reject", note: "falta teste" },
    });
    assert.equal(rejected.status, 200);
    assert.equal(mcp.state.approvals[1].status, "rejected");

    const again = await getJson(openbot.baseUrl, "/api/approvals/decide", {
      method: "POST",
      body: { approval_ids: ["AP-1"], decision: "approve" },
    });
    assert.equal(again.status, 409);
    assert.equal(again.data.error.code, "invalid_state");

    const invalid = await getJson(openbot.baseUrl, "/api/approvals/decide", {
      method: "POST",
      body: { approval_ids: ["AP-1"], decision: "talvez" },
    });
    assert.equal(invalid.status, 400);
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("gate manual: operador promove backlog para ready e rejeita outro status", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const tickets = await getJson(openbot.baseUrl, "/api/tickets?status=backlog");
    assert.equal(tickets.status, 200);
    assert.equal(tickets.data.length, 1);
    assert.equal(tickets.data[0].ticket_id, "T-0001");

    const promoted = await getJson(openbot.baseUrl, "/api/tickets/T-0001/ready", {
      method: "POST",
      body: { reason: "pronto para worker" },
    });
    assert.equal(promoted.status, 200);
    assert.equal(promoted.data.status, "ready");
    const call = mcp.calls("update_ticket_status")[0];
    assert.equal(call.args.status, "ready");
    assert.equal(call.args.ticket_id, "T-0001");
    assert.equal(call.args.project_id, "exodus");

    const missing = await getJson(openbot.baseUrl, "/api/tickets/T-9999/ready", {
      method: "POST",
      body: {},
    });
    assert.equal(missing.status, 404);
    assert.equal(missing.data.error.code, "not_found");
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("artefatos servem prints (base64) e logs (utf8) com mime correto", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const list = await getJson(openbot.baseUrl, "/api/artifacts?kind=screenshot");
    assert.equal(list.status, 200);
    assert.equal(list.data.length, 2);
    assert.deepEqual(mcp.calls("list_artifacts")[0].args, {
      project_id: "exodus",
      kind: "screenshot",
    });

    const detail = await getJson(openbot.baseUrl, "/api/artifacts/ART-2");
    assert.equal(detail.status, 200);
    assert.equal(detail.data.content, "linha 01\n");

    const image = await fetch(`${openbot.baseUrl}/api/artifacts/ART-1/content`);
    assert.equal(image.status, 200);
    assert.equal(image.headers.get("content-type"), "image/png");
    assert.equal(image.headers.get("x-artifact-encoding"), "base64");
    assert.deepEqual([...Buffer.from(await image.arrayBuffer())], [0x89, 0x50, 0x4e, 0x47]);

    const log = await fetch(`${openbot.baseUrl}/api/artifacts/ART-2/content`);
    assert.equal(log.status, 200);
    assert.equal(await log.text(), "linha 01\n");

    const missing = await getJson(openbot.baseUrl, "/api/artifacts/ART-9");
    assert.equal(missing.status, 404);
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("control plane indisponivel vira 502 sem derrubar o OpenBot", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    await mcp.close();
    const status = await getJson(openbot.baseUrl, "/api/status");
    assert.equal(status.status, 502);
    assert.equal(status.data.error.code, "control_plane_unavailable");

    const chat = await getJson(openbot.baseUrl, "/api/chat");
    assert.equal(chat.status, 502);

    const health = await getJson(openbot.baseUrl, "/health");
    assert.equal(health.status, 200);

    const unknown = await getJson(openbot.baseUrl, "/api/nao-existe");
    assert.equal(unknown.status, 404);
  } finally {
    await openbot.close();
  }
});

test("OpenBot sobe sem control plane no boot e conecta quando disponivel", async () => {
  const net = await import("node:net");
  const probe = net.createServer();
  await new Promise((resolve) => probe.listen(0, "127.0.0.1", resolve));
  const { port } = probe.address();
  await new Promise((resolve) => probe.close(resolve));
  const openbot = await startOpenBot({
    mcpUrl: `http://127.0.0.1:${port}/mcp`,
    token: OWNER_TOKEN,
  });
  let mcp;
  try {
    const health = await getJson(openbot.baseUrl, "/health");
    assert.equal(health.status, 200);
    const ui = await fetch(`${openbot.baseUrl}/`);
    assert.equal(ui.status, 200);
    assert.match(await ui.text(), /<html/i);
    const down = await getJson(openbot.baseUrl, "/api/status");
    assert.equal(down.status, 502);
    assert.equal(down.data.error.code, "control_plane_unavailable");
    mcp = await startMockMcp({ token: OWNER_TOKEN, port });
    const status = await getJson(openbot.baseUrl, "/api/status");
    assert.equal(status.status, 200);
    assert.equal(status.data.counts.tickets, 2);
  } finally {
    await openbot.close();
    if (mcp) await mcp.close();
  }
});

test("token owner invalido no control plane vira 401 e nao vaza credencial", async () => {
  const mcp = await startMockMcp({ token: null });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: "token_errado_123" });
  try {
    mcp.state.expectedToken = "token_certo_xyz";
    const status = await getJson(openbot.baseUrl, "/api/status");
    assert.equal(status.status, 401);
    assert.equal(status.data.error.code, "unauthorized");
    assert.ok(!JSON.stringify(status.data).includes("token_certo_xyz"));
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("token owner invalido via JSON-RPC -32001 vira 401", async () => {
  const mcp = await startMockMcp({ token: null, rpcAuthError: true });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: "token_errado_rpc" });
  try {
    mcp.state.expectedToken = "token_certo_xyz";
    mcp.state.rpcAuthError = true;
    const status = await getJson(openbot.baseUrl, "/api/status");
    assert.equal(status.status, 401);
    assert.equal(status.data.error.code, "unauthorized");
    assert.ok(!JSON.stringify(status.data).includes("token_certo_xyz"));
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("McpClient prefere content text para listas embrulhadas em structuredContent", async () => {
  const client = new McpClient({
    url: "http://mock/mcp",
    token: "tok",
    fetchImpl: async (_url, { body }) => {
      const req = JSON.parse(body);
      const payload =
        req.method === "initialize"
          ? { protocolVersion: "2025-03-26", capabilities: {} }
          : {
              content: [{ type: "text", text: JSON.stringify([{ ticket_id: "T-1" }]) }],
              structuredContent: { result: [{ ticket_id: "T-1" }] },
              isError: false,
            };
      return new Response(JSON.stringify({ jsonrpc: "2.0", id: req.id, result: payload }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    },
  });
  const tickets = await client.callTool("get_tickets", {});
  assert.ok(Array.isArray(tickets));
  assert.equal(tickets[0].ticket_id, "T-1");
});

test("isAuthError reconhece RPC -32001 e nao trata forbidden de tool como auth", () => {
  assert.equal(
    isAuthError(new McpRpcError(-32001, "token invalido", { data: { code: "unauthorized" } })),
    true,
  );
  assert.equal(isAuthError(new McpRpcError(-32603, "erro interno")), false);
  assert.equal(isAuthError(new McpTransportError("http", { status: 401 })), true);
  assert.equal(isAuthError(new McpToolError("forbidden", "gate manual")), false);
  assert.equal(isAuthError(new McpToolError("unauthorized", "token")), true);
});
