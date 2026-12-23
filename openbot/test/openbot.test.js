import test from "node:test";
import assert from "node:assert/strict";
import { loadConfig } from "../src/config.js";
import { validateDecideArgs, createOpenBotAdapter } from "../src/adapter.js";
import {
  McpClient,
  OwnerMcpClient,
  OWNER_MCP_TOOLS,
  WORKSPACE_OPERATOR_MCP_TOOLS,
} from "../src/mcp.js";
import { isAuthError, McpRpcError, McpToolError, McpTransportError } from "../src/errors.js";
import { OpenBotError } from "../src/errors.js";
import { startMockMcp, startOpenBot, getJson } from "./helpers.js";

const OWNER_TOKEN = "owner_secret_123";
const WORKSPACE_TOKEN = "workspace_secret_789";
const ACCESS_TOKEN = "openbot_access_456";

function assertNoTokenStorage(html) {
  assert.match(html, /localStorage\.removeItem\("openbot_token"\)/);
  assert.doesNotMatch(html, /sessionStorage\.(?:getItem|setItem)/);
  const calls = [
    ...html.matchAll(/(?:localStorage|sessionStorage)\.(getItem|setItem)\(([^)]*)\)/g),
  ];
  for (const call of calls) {
    assert.match(
      call[2],
      /SELECTED_PROJECT_KEY|openbot\.selectedProjectId/,
      `unexpected browser storage access: ${call[0]}`,
    );
  }
  assert.doesNotMatch(html, /localStorage\.setItem\([^)]*token/i);
  assert.doesNotMatch(html, /localStorage\.setItem\([^)]*(?:OWNER_TOKEN|WORKSPACE_TOKEN)/);
}

test("config requires OWNER_TOKEN and validates parameters", () => {
  const local = { ORCHESTRATOR_MCP_URL: "http://mcp", OWNER_TOKEN: "tok" };
  assert.equal(loadConfig(local).bind, "127.0.0.1");
  assert.throws(() => loadConfig({ ...local, OPENBOT_BIND: "0.0.0.0" }), /OPENBOT_ACCESS_TOKEN/);
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "http://mcp" }),
    /OWNER_TOKEN is required/,
  );
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "http://mcp", OWNER_TOKEN: "tok", OPENBOT_PROJECT_ID: "../x" }),
    /OPENBOT_PROJECT_ID invalid/,
  );
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "not-a-url", OWNER_TOKEN: "tok" }),
    /ORCHESTRATOR_MCP_URL invalid/,
  );
  const config = loadConfig({
    ORCHESTRATOR_MCP_URL: "http://mcp",
    OWNER_TOKEN: "tok",
    OPENBOT_ACCESS_TOKEN: "acesso",
    OPENBOT_PORT: "9090",
  });
  assert.equal(config.ownerToken, "tok");
  assert.equal(config.accessToken, "acesso");
  assert.equal(config.projectId, "default");
  assert.equal(config.port, 9090);
});

test("owner MCP surface is closed and does not include worker/admin tools", async () => {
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
    assert.equal(OWNER_MCP_TOOLS.has(forbidden), false, `${forbidden} should not be in owner`);
    await assert.rejects(
      () => client.callTool(forbidden, {}),
      (error) => error instanceof OpenBotError && error.code === "forbidden_tool",
    );
  }
  assert.equal(OWNER_MCP_TOOLS.has("decide_approval"), true);
  assert.equal(OWNER_MCP_TOOLS.has("update_ticket_status"), true);
  assert.equal(OWNER_MCP_TOOLS.has("read_artifact"), true);
});

test("decideApproval validation and invalid arguments", () => {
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

test("HTTP requires the OpenBot access token when configured", async () => {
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
    assert.equal(ok.data.project_id, "default");
    assert.equal(ok.data.workspace_mode, false);
    assert.deepEqual(ok.data.project, { project_id: "default", status: "active" });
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

    // Token is not accepted in the query string (avoids leaking into logs/history).
    const viaQuery = await fetch(
      `${openbot.baseUrl}/api/artifacts/ART-1/content?token=${ACCESS_TOKEN}`,
    );
    assert.equal(viaQuery.status, 401);

    const html = await fetch(`${openbot.baseUrl}/`);
    assert.equal(html.status, 200);
    const body = await html.text();
    assert.match(body, /Agentic Heaven OpenBot/);
    assert.match(body, /OPENBOT_ACCESS_TOKEN/);
    assertNoTokenStorage(body);
    assert.match(body, /data-view="projects"/);
    assert.match(body, /id="active-project"/);
    assert.match(body, /Active project:/);
    assert.match(body, /role="status"/);
    assert.match(body, /aria-live="polite"/);
    assert.match(body, /role="alert"/);
    assert.match(body, /<dialog/);
    assert.ok(!body.includes(ACCESS_TOKEN));
    assert.ok(!body.includes(OWNER_TOKEN));
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("operator chat posts as owner and reads incremental messages", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const empty = await getJson(openbot.baseUrl, "/api/chat?since_id=0");
    assert.equal(empty.status, 200);
    assert.deepEqual(empty.data, []);

    const sent = await getJson(openbot.baseUrl, "/api/chat", {
      method: "POST",
      body: { message: "Create a test ticket", request_id: "openbot:req:1" },
    });
    assert.equal(sent.status, 200);
    assert.equal(sent.data.sender, "owner");
    assert.equal(sent.data.message, "Create a test ticket");
    const postCall = mcp.calls("post_chat")[0];
    assert.equal(postCall.args.sender, "owner");
    assert.equal(postCall.args.project_id, "default");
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

test("approvals: lists, approves/rejects in batch, and propagates invalid state", async () => {
  const mcp = await startMockMcp({
    token: OWNER_TOKEN,
    approvals: [
      {
        approval_id: "AP-1",
        project_id: "default",
        pr_id: 12,
        head_sha: "abcdef1234567890",
        kind: "pr_merge",
        summary: "PR #12",
        status: "pending",
        created_at: "2026-12-19T00:00:00Z",
      },
      {
        approval_id: "AP-2",
        project_id: "default",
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
      body: { approval_ids: ["AP-1"], decision: "approve", note: "ok from phone" },
    });
    assert.equal(decided.status, 200);
    assert.equal(decided.data.decided.length, 1);
    assert.equal(mcp.state.approvals[0].status, "approved");
    assert.equal(mcp.state.approvals[0].note, "ok from phone");

    const rejected = await getJson(openbot.baseUrl, "/api/approvals/decide", {
      method: "POST",
      body: { approval_ids: ["AP-2"], decision: "reject", note: "missing test" },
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

test("manual gate: operator promotes backlog to ready and rejects another status", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const tickets = await getJson(openbot.baseUrl, "/api/tickets?status=backlog");
    assert.equal(tickets.status, 200);
    assert.equal(tickets.data.length, 1);
    assert.equal(tickets.data[0].ticket_id, "T-0001");

    const promoted = await getJson(openbot.baseUrl, "/api/tickets/T-0001/ready", {
      method: "POST",
      body: { reason: "ready for worker" },
    });
    assert.equal(promoted.status, 200);
    assert.equal(promoted.data.status, "ready");
    const call = mcp.calls("update_ticket_status")[0];
    assert.equal(call.args.status, "ready");
    assert.equal(call.args.ticket_id, "T-0001");
    assert.equal(call.args.project_id, "default");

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

test("artifacts serve screenshots (base64) and logs (utf8) with correct mime", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const list = await getJson(openbot.baseUrl, "/api/artifacts?kind=screenshot");
    assert.equal(list.status, 200);
    assert.equal(list.data.length, 2);
    assert.deepEqual(mcp.calls("list_artifacts")[0].args, {
      project_id: "default",
      kind: "screenshot",
    });

    const detail = await getJson(openbot.baseUrl, "/api/artifacts/ART-2");
    assert.equal(detail.status, 200);
    assert.equal(detail.data.content, "line 01\n");

    const image = await fetch(`${openbot.baseUrl}/api/artifacts/ART-1/content`);
    assert.equal(image.status, 200);
    assert.equal(image.headers.get("content-type"), "image/png");
    assert.equal(image.headers.get("x-artifact-encoding"), "base64");
    assert.deepEqual([...Buffer.from(await image.arrayBuffer())], [0x89, 0x50, 0x4e, 0x47]);

    const log = await fetch(`${openbot.baseUrl}/api/artifacts/ART-2/content`);
    assert.equal(log.status, 200);
    assert.equal(await log.text(), "line 01\n");

    const missing = await getJson(openbot.baseUrl, "/api/artifacts/ART-9");
    assert.equal(missing.status, 404);
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("unavailable control plane becomes 502 without crashing OpenBot", async () => {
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

    const unknown = await getJson(openbot.baseUrl, "/api/does-not-exist");
    assert.equal(unknown.status, 404);
  } finally {
    await openbot.close();
  }
});

test("OpenBot starts without control plane at boot and connects when available", async () => {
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

test("invalid owner token in control plane becomes 401 and does not leak credentials", async () => {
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

test("invalid owner token via JSON-RPC -32001 becomes 401", async () => {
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

test("McpClient prefers content text for lists wrapped in structuredContent", async () => {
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

test("isAuthError recognizes RPC -32001 and does not treat tool forbidden as auth", () => {
  assert.equal(
    isAuthError(new McpRpcError(-32001, "invalid token", { data: { code: "unauthorized" } })),
    true,
  );
  assert.equal(isAuthError(new McpRpcError(-32603, "internal error")), false);
  assert.equal(isAuthError(new McpTransportError("http", { status: 401 })), true);
  assert.equal(isAuthError(new McpToolError("forbidden", "manual gate")), false);
  assert.equal(isAuthError(new McpToolError("profile_forbidden", "profile")), false);
  assert.equal(isAuthError(new McpToolError("unauthorized", "token")), true);
});

test("profile_forbidden tool denial maps to HTTP 403", async () => {
  const mcp = await startMockMcp({
    token: OWNER_TOKEN,
    toolError: { code: "profile_forbidden", message: "profile denies tool" },
  });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const response = await getJson(openbot.baseUrl, "/api/tickets?status=ready");
    assert.equal(response.status, 403);
    assert.equal(response.data.error.code, "profile_forbidden");
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("config supports workspace mode and rejects malformed workspace token", () => {
  const legacy = loadConfig({ ORCHESTRATOR_MCP_URL: "http://mcp", OWNER_TOKEN: "tok" });
  assert.equal(legacy.workspaceMode, false);
  assert.equal(legacy.workspaceToken, undefined);
  assert.equal(legacy.projectId, "default");

  const workspace = loadConfig({
    ORCHESTRATOR_MCP_URL: "http://mcp",
    OPENBOT_WORKSPACE_TOKEN: "  workspace_tok  ",
    OPENBOT_PROJECT_ID: "../ignored",
  });
  assert.equal(workspace.workspaceMode, true);
  assert.equal(workspace.workspaceToken, "workspace_tok");
  assert.equal(workspace.ownerToken, undefined);
  assert.equal(workspace.projectId, undefined);

  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        OPENBOT_WORKSPACE_TOKEN: "bad token",
      }),
    /OPENBOT_WORKSPACE_TOKEN invalid/,
  );
  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        OPENBOT_WORKSPACE_TOKEN: "   ",
      }),
    /OWNER_TOKEN is required/,
  );
});

test("workspace operator MCP surface is closed and excludes admin/worker tools", async () => {
  assert.equal(WORKSPACE_OPERATOR_MCP_TOOLS.has("get_project"), true);
  for (const tool of OWNER_MCP_TOOLS) {
    assert.equal(WORKSPACE_OPERATOR_MCP_TOOLS.has(tool), true, `${tool} should be inherited`);
  }
  for (const tool of ["register_project", "update_project", "archive_project"]) {
    assert.equal(WORKSPACE_OPERATOR_MCP_TOOLS.has(tool), true);
    assert.equal(OWNER_MCP_TOOLS.has(tool), false);
  }
  const forbidden = [
    "create_ticket",
    "claim_ticket",
    "open_pr",
    "claim_review",
    "process_merge_queue",
    "select_model",
    "manage_profiles",
    "set_role",
  ];
  const client = new OwnerMcpClient({
    client: { callTool: async (name) => ({ name }) },
    allowed: WORKSPACE_OPERATOR_MCP_TOOLS,
  });
  for (const tool of forbidden) {
    assert.equal(WORKSPACE_OPERATOR_MCP_TOOLS.has(tool), false, `${tool} must stay closed`);
    await assert.rejects(
      () => client.callTool(tool, {}),
      (error) => error instanceof OpenBotError && error.code === "forbidden_tool" && error.status === 403,
    );
  }
  for (const tool of ["register_project", "update_project", "archive_project", "get_project"]) {
    const result = await client.callTool(tool, {});
    assert.equal(result.name, tool);
  }
});

test("workspace mode requires explicit project_id on domain GET and POST routes", async () => {
  const mcp = await startMockMcp({ token: WORKSPACE_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, workspaceToken: WORKSPACE_TOKEN });
  try {
    for (const path of [
      "/api/status",
      "/api/status?project_id=",
      "/api/tickets",
      "/api/chat",
      "/api/approvals",
      "/api/prs",
      "/api/prs/12/diff",
      "/api/artifacts",
      "/api/artifacts/ART-1",
      "/api/artifacts/ART-1/content",
      "/api/project",
      "/api/chat?since_id=0",
    ]) {
      const response = await getJson(openbot.baseUrl, path);
      assert.equal(response.status, 400, path);
      assert.equal(response.data.error.code, "validation_error", path);
    }
    const postChat = await getJson(openbot.baseUrl, "/api/chat", {
      method: "POST",
      body: { message: "hello" },
    });
    assert.equal(postChat.status, 400);
    assert.equal(postChat.data.error.code, "validation_error");

    const postDecide = await getJson(openbot.baseUrl, "/api/approvals/decide", {
      method: "POST",
      body: { approval_ids: ["AP-1"], decision: "approve" },
    });
    assert.equal(postDecide.status, 400);
    assert.equal(postDecide.data.error.code, "validation_error");

    const postReady = await getJson(openbot.baseUrl, "/api/tickets/T-0001/ready", {
      method: "POST",
      body: { reason: "x" },
    });
    assert.equal(postReady.status, 400);
    assert.equal(postReady.data.error.code, "validation_error");

    for (const invalidId of ["bad_id", "default.app", "Bad", "-leading"]) {
      const invalid = await getJson(
        openbot.baseUrl,
        `/api/status?project_id=${encodeURIComponent(invalidId)}`,
      );
      assert.equal(invalid.status, 400, invalidId);
      assert.equal(invalid.data.error.code, "validation_error", invalidId);
    }
    const missing = await getJson(openbot.baseUrl, "/api/status?project_id=unknown");
    assert.equal(missing.status, 404);
    assert.equal(missing.data.error.code, "not_found");
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("workspace status includes project metadata and injects explicit project_id", async () => {
  const mcp = await startMockMcp({ token: WORKSPACE_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, workspaceToken: WORKSPACE_TOKEN });
  try {
    const status = await getJson(openbot.baseUrl, "/api/status?project_id=default");
    assert.equal(status.status, 200);
    assert.equal(status.data.project_id, "default");
    assert.equal(status.data.workspace_mode, true);
    assert.deepEqual(status.data.project, { project_id: "default", status: "active" });
    assert.equal(status.data.counts.tickets, 2);
    for (const tool of [
      "get_tickets",
      "list_prs",
      "list_approvals",
      "list_validations",
      "list_review_tasks",
      "list_merge_queue",
      "get_project",
    ]) {
      const call = mcp.calls(tool).at(-1);
      assert.equal(call.args.project_id, "default", `${tool} must receive project_id`);
    }

    const project = await getJson(openbot.baseUrl, "/api/project?project_id=default");
    assert.equal(project.status, 200);
    assert.equal(project.data.project_id, "default");

    const tickets = await getJson(openbot.baseUrl, "/api/tickets?project_id=default&status=backlog");
    assert.equal(tickets.status, 200);
    assert.equal(tickets.data.length, 1);
    assert.equal(mcp.calls("get_tickets").at(-1).args.project_id, "default");

    const chatGet = await getJson(openbot.baseUrl, "/api/chat?project_id=default&since_id=0");
    assert.equal(chatGet.status, 200);
    assert.equal(mcp.calls("read_chat").at(-1).args.project_id, "default");

    const chatPost = await getJson(openbot.baseUrl, "/api/chat?project_id=default", {
      method: "POST",
      body: { message: "workspace hello" },
    });
    assert.equal(chatPost.status, 200);
    assert.equal(chatPost.headers.get("x-openbot-project"), "default");
    assert.equal(mcp.calls("post_chat").at(-1).args.project_id, "default");

    const decided = await getJson(openbot.baseUrl, "/api/approvals/decide", {
      method: "POST",
      body: { project_id: "default", approval_ids: ["AP-1"], decision: "approve" },
    });
    assert.equal(decided.status, 200);
    assert.equal(decided.headers.get("x-openbot-project"), "default");
    assert.equal(mcp.calls("decide_approval").at(-1).args.project_id, "default");

    const promoted = await getJson(openbot.baseUrl, "/api/tickets/T-0001/ready", {
      method: "POST",
      body: { project_id: "default", reason: "ready" },
    });
    assert.equal(promoted.status, 200);
    assert.equal(promoted.headers.get("x-openbot-project"), "default");
    assert.equal(mcp.calls("update_ticket_status").at(-1).args.project_id, "default");

    const approvals = await getJson(openbot.baseUrl, "/api/approvals?project_id=default&status=pending");
    assert.equal(approvals.status, 200);
    assert.equal(mcp.calls("list_approvals").at(-1).args.project_id, "default");

    const prs = await getJson(openbot.baseUrl, "/api/prs?project_id=default");
    assert.equal(prs.status, 200);
    assert.equal(mcp.calls("list_prs").at(-1).args.project_id, "default");

    const diff = await getJson(openbot.baseUrl, "/api/prs/12/diff?project_id=default");
    assert.equal(diff.status, 200);
    assert.equal(mcp.calls("get_pr_diff").at(-1).args.project_id, "default");

    const artifacts = await getJson(openbot.baseUrl, "/api/artifacts?project_id=default&kind=log");
    assert.equal(artifacts.status, 200);
    assert.equal(mcp.calls("list_artifacts").at(-1).args.project_id, "default");

    const artifact = await getJson(openbot.baseUrl, "/api/artifacts/ART-2?project_id=default");
    assert.equal(artifact.status, 200);
    assert.equal(mcp.calls("read_artifact").at(-1).args.project_id, "default");

    const content = await fetch(`${openbot.baseUrl}/api/artifacts/ART-1/content?project_id=default`);
    assert.equal(content.status, 200);
    assert.equal(content.headers.get("content-type"), "image/png");
    assert.equal(content.headers.get("x-content-type-options"), "nosniff");
    assert.equal(mcp.calls("read_artifact").at(-1).args.project_id, "default");
    await content.arrayBuffer();
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("legacy mutation routes also advertise the fixed project header", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const sent = await getJson(openbot.baseUrl, "/api/chat", {
      method: "POST",
      body: { message: "legacy hello" },
    });
    assert.equal(sent.status, 200);
    assert.equal(sent.headers.get("x-openbot-project"), "default");
    assert.equal(mcp.calls("post_chat").at(-1).args.project_id, "default");

    const status = await getJson(openbot.baseUrl, "/api/status");
    assert.equal(status.status, 200);
    assert.equal(status.data.workspace_mode, false);
    assert.deepEqual(status.data.project, { project_id: "default", status: "active" });
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("workspace list/get/create/update/archive lifecycle and validation", async () => {
  const mcp = await startMockMcp({
    token: WORKSPACE_TOKEN,
    projects: [
      {
        project_id: "default",
        repo_path: "/repos/default",
        ci_config: { checks: ["test"] },
        smoke_test_cmd: "npm test",
        required_approvals: 1,
        ticket_ready_mode: "manual",
        human_approval_required: true,
        github_repo: "ruanzerah/agentic-heaven",
        model_policy: {},
        validation_config: {},
        auto_merge: false,
        status: "active",
      },
      {
        project_id: "legacy-app",
        repo_path: "/repos/legacy-app",
        ci_config: {},
        smoke_test_cmd: "",
        required_approvals: 1,
        ticket_ready_mode: "manual",
        human_approval_required: true,
        github_repo: "",
        model_policy: {},
        validation_config: {},
        auto_merge: false,
        status: "archived",
      },
    ],
  });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, workspaceToken: WORKSPACE_TOKEN });
  try {
    const all = await getJson(openbot.baseUrl, "/api/projects");
    assert.equal(all.status, 200);
    assert.equal(all.data.length, 2);
    const active = await getJson(openbot.baseUrl, "/api/projects?status=active");
    assert.deepEqual(active.data.map((p) => p.project_id), ["default"]);
    const archived = await getJson(openbot.baseUrl, "/api/projects?status=archived");
    assert.deepEqual(archived.data.map((p) => p.project_id), ["legacy-app"]);
    const blankFilter = await getJson(openbot.baseUrl, "/api/projects?status=%20");
    assert.equal(blankFilter.status, 200);
    assert.equal(blankFilter.data.length, 2);
    const badFilter = await getJson(openbot.baseUrl, "/api/projects?status=deleted");
    assert.equal(badFilter.status, 400);
    assert.equal(badFilter.data.error.code, "validation_error");

    const missingProject = await getJson(openbot.baseUrl, "/api/project?project_id=missing");
    assert.equal(missingProject.status, 404);
    assert.equal(missingProject.data.error.code, "not_found");

    for (const body of [
      { project_id: "Bad_ID", repo_path: "/repos/x" },
      { project_id: "good-id", repo_path: "" },
      { project_id: "good-id", repo_path: "/repos/x", ci_config: [] },
      { project_id: "good-id", repo_path: "/repos/x", ci_config: null },
      { project_id: "good-id", repo_path: "/repos/x", smoke_test_cmd: null },
      { project_id: "good-id", repo_path: "/repos/x", required_approvals: 0 },
      { project_id: "good-id", repo_path: "/repos/x", required_approvals: 6 },
      { project_id: "good-id", repo_path: "/repos/x", required_approvals: 1.5 },
      { project_id: "good-id", repo_path: "/repos/x", ticket_ready_mode: "later" },
      { project_id: "good-id", repo_path: "/repos/x", human_approval_required: "yes" },
      { project_id: "good-id", repo_path: "/repos/x", unknown_field: true },
    ]) {
      const response = await getJson(openbot.baseUrl, "/api/projects", {
        method: "POST",
        body,
      });
      assert.equal(response.status, 400, JSON.stringify(body));
      assert.equal(response.data.error.code, "validation_error");
    }

    const created = await getJson(openbot.baseUrl, "/api/projects", {
      method: "POST",
      body: {
        project_id: "new-project",
        repo_path: "/repos/new-project",
        smoke_test_cmd: "npm run smoke",
        required_approvals: 2,
        ci_config: { checks: ["test", "lint"] },
        ticket_ready_mode: "auto",
        human_approval_required: false,
        github_repo: "owner/new-project",
        auto_merge: true,
      },
    });
    assert.equal(created.status, 200);
    assert.equal(created.headers.get("x-openbot-project"), "new-project");
    assert.equal(created.data.project_id, "new-project");
    assert.equal(created.data.status, "active");
    assert.equal(created.data.required_approvals, 2);
    const registerArgs = mcp.calls("register_project").at(-1).args;
    assert.equal(registerArgs.project_id, "new-project");
    assert.equal(registerArgs.ticket_ready_mode, "auto");
    assert.equal(registerArgs.auto_merge, true);

    const minimal = await getJson(openbot.baseUrl, "/api/projects", {
      method: "POST",
      body: { project_id: "minimal-project", repo_path: "/repos/minimal" },
    });
    assert.equal(minimal.status, 200);
    const minimalArgs = mcp.calls("register_project").at(-1).args;
    assert.deepEqual(minimalArgs, {
      project_id: "minimal-project",
      repo_path: "/repos/minimal",
      ci_config: {},
      smoke_test_cmd: "",
      required_approvals: 1,
    });

    const duplicate = await getJson(openbot.baseUrl, "/api/projects", {
      method: "POST",
      body: { project_id: "default", repo_path: "/repos/dupe" },
    });
    assert.equal(duplicate.status, 409);
    assert.equal(duplicate.data.error.code, "conflict");

    const patched = await getJson(openbot.baseUrl, "/api/projects/default", {
      method: "PATCH",
      body: {
        smoke_test_cmd: "npm run smoke",
        required_approvals: 3,
        ci_config: { checks: ["build"] },
        auto_merge: true,
        refresh_stack: true,
      },
    });
    assert.equal(patched.status, 200);
    assert.equal(patched.headers.get("x-openbot-project"), "default");
    assert.equal(patched.data.smoke_test_cmd, "npm run smoke");
    assert.equal(patched.data.required_approvals, 3);
    const updateArgs = mcp.calls("update_project").at(-1).args;
    assert.equal(updateArgs.project_id, "default");
    assert.equal(updateArgs.required_approvals, 3);
    assert.equal(updateArgs.auto_merge, true);
    assert.equal(updateArgs.refresh_stack, true);

    for (const [path, body] of [
      ["/api/projects/default", {}],
      ["/api/projects/default", { bogus: 1 }],
      ["/api/projects/default", { required_approvals: 9 }],
      ["/api/projects/default", { ci_config: "nope" }],
      ["/api/projects/default", { refresh_stack: "yes" }],
      ["/api/projects/Bad_ID", { auto_merge: true }],
    ]) {
      const response = await getJson(openbot.baseUrl, path, { method: "PATCH", body });
      assert.equal(response.status, 400, JSON.stringify(body));
      assert.equal(response.data.error.code, "validation_error");
    }

    const updateArchived = await getJson(openbot.baseUrl, "/api/projects/legacy-app", {
      method: "PATCH",
      body: { auto_merge: true },
    });
    assert.equal(updateArchived.status, 409);
    assert.equal(updateArchived.data.error.code, "invalid_state");

    const mismatch = await getJson(openbot.baseUrl, "/api/projects/default/archive", {
      method: "POST",
      body: { confirm_project_id: "other" },
    });
    assert.equal(mismatch.status, 400);
    assert.equal(mismatch.data.error.code, "validation_error");

    const missingConfirm = await getJson(openbot.baseUrl, "/api/projects/default/archive", {
      method: "POST",
      body: {},
    });
    assert.equal(missingConfirm.status, 400);
    assert.equal(missingConfirm.data.error.code, "validation_error");

    const archivedResponse = await getJson(openbot.baseUrl, "/api/projects/default/archive", {
      method: "POST",
      body: { confirm_project_id: "default" },
    });
    assert.equal(archivedResponse.status, 200);
    assert.equal(archivedResponse.headers.get("x-openbot-project"), "default");
    assert.equal(archivedResponse.data.status, "archived");
    const archiveArgs = mcp.calls("archive_project").at(-1).args;
    assert.equal(archiveArgs.project_id, "default");
    assert.equal(archiveArgs.confirm_project_id, "default");

    const idempotent = await getJson(openbot.baseUrl, "/api/projects/default/archive", {
      method: "POST",
      body: { confirm_project_id: "default" },
    });
    assert.equal(idempotent.status, 200);
    assert.equal(idempotent.data.status, "archived");

    const unknownArchive = await getJson(openbot.baseUrl, "/api/projects/unknown/archive", {
      method: "POST",
      body: { confirm_project_id: "unknown" },
    });
    assert.equal(unknownArchive.status, 404);
    assert.equal(unknownArchive.data.error.code, "not_found");
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("legacy mode forbids project lifecycle routes while allowing list/get", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const list = await getJson(openbot.baseUrl, "/api/projects");
    assert.equal(list.status, 200);
    assert.equal(list.data[0].project_id, "default");

    const project = await getJson(openbot.baseUrl, "/api/project");
    assert.equal(project.status, 200);
    assert.equal(project.data.project_id, "default");

    for (const [method, path, body] of [
      ["POST", "/api/projects", { project_id: "new-project", repo_path: "/repos/new" }],
      ["PATCH", "/api/projects/default", { auto_merge: true }],
      ["POST", "/api/projects/default/archive", { confirm_project_id: "default" }],
    ]) {
      const response = await getJson(openbot.baseUrl, path, { method, body });
      assert.equal(response.status, 403, path);
      assert.equal(response.data.error.code, "forbidden_tool");
    }
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("archived projects are readable but mutations are rejected", async () => {
  const mcp = await startMockMcp({
    token: WORKSPACE_TOKEN,
    projects: [
      {
        project_id: "default",
        repo_path: "/repos/default",
        ci_config: {},
        smoke_test_cmd: "",
        required_approvals: 1,
        status: "archived",
      },
    ],
  });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, workspaceToken: WORKSPACE_TOKEN });
  try {
    const status = await getJson(openbot.baseUrl, "/api/status?project_id=default");
    assert.equal(status.status, 200);
    assert.equal(status.data.workspace_mode, true);
    assert.deepEqual(status.data.project, { project_id: "default", status: "archived" });

    const tickets = await getJson(openbot.baseUrl, "/api/tickets?project_id=default");
    assert.equal(tickets.status, 200);
    assert.ok(Array.isArray(tickets.data));

    const update = await getJson(openbot.baseUrl, "/api/projects/default", {
      method: "PATCH",
      body: { smoke_test_cmd: "npm test" },
    });
    assert.equal(update.status, 409);
    assert.equal(update.data.error.code, "invalid_state");

    const archive = await getJson(openbot.baseUrl, "/api/projects/default/archive", {
      method: "POST",
      body: { confirm_project_id: "default" },
    });
    assert.equal(archive.status, 200);
    assert.equal(archive.data.status, "archived");
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("project switch scopes data by explicit project_id without cross-project leakage", async () => {
  const mcp = await startMockMcp({
    token: WORKSPACE_TOKEN,
    projects: [
      {
        project_id: "default",
        repo_path: "/repos/default",
        ci_config: {},
        smoke_test_cmd: "",
        required_approvals: 1,
        status: "active",
      },
      {
        project_id: "other",
        repo_path: "/repos/other",
        ci_config: {},
        smoke_test_cmd: "",
        required_approvals: 1,
        status: "active",
      },
    ],
    tickets: [
      {
        project_id: "default",
        ticket_id: "EX-1",
        title: "Sample ticket",
        description: "default",
        status: "backlog",
        priority: "medium",
        depends_on: [],
        attempts: 0,
      },
      {
        project_id: "other",
        ticket_id: "OT-1",
        title: "Other ticket",
        description: "other",
        status: "backlog",
        priority: "medium",
        depends_on: [],
        attempts: 0,
      },
    ],
    approvals: [
      {
        approval_id: "AP-EX",
        project_id: "default",
        pr_id: 1,
        head_sha: "aaaa",
        kind: "pr_merge",
        summary: "default",
        status: "pending",
        created_at: "2026-12-19T00:00:00Z",
      },
      {
        approval_id: "AP-OT",
        project_id: "other",
        pr_id: 2,
        head_sha: "bbbb",
        kind: "pr_merge",
        summary: "other",
        status: "pending",
        created_at: "2026-12-19T00:00:00Z",
      },
    ],
  });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, workspaceToken: WORKSPACE_TOKEN });
  try {
    const exTickets = await getJson(openbot.baseUrl, "/api/tickets?project_id=default");
    assert.deepEqual(exTickets.data.map((t) => t.ticket_id), ["EX-1"]);
    const otTickets = await getJson(openbot.baseUrl, "/api/tickets?project_id=other");
    assert.deepEqual(otTickets.data.map((t) => t.ticket_id), ["OT-1"]);

    const exApprovals = await getJson(openbot.baseUrl, "/api/approvals?project_id=default&status=pending");
    assert.deepEqual(exApprovals.data.map((a) => a.approval_id), ["AP-EX"]);
    const otApprovals = await getJson(openbot.baseUrl, "/api/approvals?project_id=other&status=pending");
    assert.deepEqual(otApprovals.data.map((a) => a.approval_id), ["AP-OT"]);

    const crossDecide = await getJson(openbot.baseUrl, "/api/approvals/decide", {
      method: "POST",
      body: { project_id: "other", approval_ids: ["AP-EX"], decision: "approve" },
    });
    assert.equal(crossDecide.status, 403);
    assert.equal(crossDecide.data.error.code, "cross_project");

    const exChat = await getJson(openbot.baseUrl, "/api/chat", {
      method: "POST",
      body: { project_id: "default", message: "only default" },
    });
    assert.equal(exChat.status, 200);
    const otherChat = await getJson(openbot.baseUrl, "/api/chat?project_id=other&since_id=0");
    assert.deepEqual(otherChat.data, []);
    const exChatList = await getJson(openbot.baseUrl, "/api/chat?project_id=default&since_id=0");
    assert.equal(exChatList.data.length, 1);
    assert.equal(exChatList.data[0].message, "only default");
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("workspace project switch selects distinct tickets with the same ID", async () => {
  const shared = { ticket_id: "T-0001", status: "backlog", priority: "medium", depends_on: [], attempts: 0 };
  const atlas = { ...shared, project_id: "atlas", title: "Draw map", description: "Add contour lines" };
  const ledger = { ...shared, project_id: "ledger", title: "Export sales", description: "Generate CSV" };
  const mcp = await startMockMcp({
    token: WORKSPACE_TOKEN,
    projects: [atlas, ledger].map(({ project_id }) => ({
      project_id,
      repo_path: `/repos/${project_id}`,
      status: "active",
    })),
    tickets: [atlas, ledger],
  });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, workspaceToken: WORKSPACE_TOKEN });
  try {
    for (const ticket of [atlas, ledger, atlas]) {
      const query = new URLSearchParams({ project_id: ticket.project_id, id: ticket.ticket_id });
      const response = await getJson(openbot.baseUrl, `/api/tickets?${query}`);
      assert.equal(response.status, 200);
      assert.deepEqual(response.data, [ticket]);
      const { args } = mcp.calls("get_tickets").at(-1);
      assert.equal(args.project_id, ticket.project_id);
      assert.equal(args.filter.id, ticket.ticket_id);
    }
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("workspace token is used for MCP auth and never leaked in responses", async () => {
  const mcp = await startMockMcp({ token: WORKSPACE_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, workspaceToken: WORKSPACE_TOKEN });
  try {
    const status = await getJson(openbot.baseUrl, "/api/status?project_id=default");
    assert.equal(status.status, 200);
    assert.ok(!JSON.stringify(status.data).includes(WORKSPACE_TOKEN));
    const html = await fetch(`${openbot.baseUrl}/`);
    const body = await html.text();
    assert.ok(!body.includes(WORKSPACE_TOKEN));
    assertNoTokenStorage(body);
    assert.match(body, /openbot\.selectedProjectId/);
    assert.match(body, /role="alert"/);
    assert.match(body, /role="status"/);
    assert.match(body, /<dialog/);
  } finally {
    await openbot.close();
    await mcp.close();
  }

  const badMcp = await startMockMcp({ token: "some_other_token" });
  const badOpenbot = await startOpenBot({
    mcpUrl: badMcp.url,
    workspaceToken: WORKSPACE_TOKEN,
  });
  try {
    const failed = await getJson(badOpenbot.baseUrl, "/api/status?project_id=default");
    assert.equal(failed.status, 401);
    assert.equal(failed.data.error.code, "unauthorized");
    assert.ok(!JSON.stringify(failed.data).includes(WORKSPACE_TOKEN));
  } finally {
    await badOpenbot.close();
    await badMcp.close();
  }
});

test("malformed percent-encoding in path segments returns validation_error instead of 500", async () => {
  const mcp = await startMockMcp({ token: OWNER_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, token: OWNER_TOKEN });
  try {
    const bad = "%E0%A4%A";
    const cases = [
      ["POST", `/api/tickets/${bad}/ready`, { reason: "go" }],
      ["GET", `/api/prs/${bad}/diff`],
      ["GET", `/api/artifacts/${bad}`],
      ["GET", `/api/artifacts/${bad}/content`],
    ];
    for (const [method, path, body] of cases) {
      const res = await getJson(openbot.baseUrl, path, { method, body });
      assert.equal(res.status, 400, `${method} ${path}`);
      if (typeof res.data === "object" && res.data !== null) {
        assert.equal(res.data.error.code, "validation_error");
      }
    }
  } finally {
    await openbot.close();
    await mcp.close();
  }

  const wsMcp = await startMockMcp({ token: WORKSPACE_TOKEN });
  const wsOpenbot = await startOpenBot({
    mcpUrl: wsMcp.url,
    workspaceToken: WORKSPACE_TOKEN,
  });
  try {
    const bad = "%E0%A4%A";
    for (const [method, path, body] of [
      ["PATCH", `/api/projects/${bad}`, { smoke_test_cmd: "true" }],
      ["POST", `/api/projects/${bad}/archive`, { confirm_project_id: "default" }],
    ]) {
      const res = await getJson(wsOpenbot.baseUrl, path, { method, body });
      assert.equal(res.status, 400, `${method} ${path}`);
      if (typeof res.data === "object" && res.data !== null) {
        assert.equal(res.data.error.code, "validation_error");
      }
    }
  } finally {
    await wsOpenbot.close();
    await wsMcp.close();
  }
});

test("tool errors echoing the workspace token are redacted before delivery", async () => {
  const mcp = await startMockMcp({ token: WORKSPACE_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, workspaceToken: WORKSPACE_TOKEN });
  try {
    mcp.state.toolError = {
      code: "internal_error",
      message: `control plane echoed ${WORKSPACE_TOKEN}`,
    };
    const res = await getJson(openbot.baseUrl, "/api/status?project_id=default");
    assert.ok(res.status >= 400);
    const text = JSON.stringify(res.data);
    assert.ok(!text.includes(WORKSPACE_TOKEN));
    assert.match(text, /\[redacted\]/);
  } finally {
    await openbot.close();
    await mcp.close();
  }
});

test("UI defines chat polling and declares browser-valid input patterns", async () => {
  const mcp = await startMockMcp({ token: WORKSPACE_TOKEN });
  const openbot = await startOpenBot({ mcpUrl: mcp.url, workspaceToken: WORKSPACE_TOKEN });
  try {
    const body = await (await fetch(`${openbot.baseUrl}/`)).text();
    const script = body.match(/<script>([\s\S]*?)<\/script>/)?.[1] ?? "";
    assert.match(script, /function startChatTimer\s*\(/, "startChatTimer must be defined");
    assert.match(script, /function boot\s*\([\s\S]*?startChatTimer\(\)/);
    const patterns = [...body.matchAll(/\bpattern="([^"]*)"/g)].map((match) => match[1]);
    assert.ok(patterns.length > 0, "expected project id pattern");
    for (const pattern of patterns) {
      const compiled = new RegExp(`^(?:${pattern})$`, "v");
      assert.equal(compiled.test("good-id"), true, pattern);
      assert.equal(compiled.test("Bad_ID"), false, pattern);
    }
  } finally {
    await openbot.close();
    await mcp.close();
  }
});
