import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import {
  startMockMcp,
  startMockModelProxy,
  ownerMessage,
  makeWorkDir,
  replyContent,
  spawnPm,
} from "./helpers.js";
import { loadConfig, normalizeModelProxyUrl } from "../src/config.js";
import { parsePmContent } from "../src/decision.js";
import { buildChildEnv } from "../src/pm.js";
import { McpClient } from "../src/mcp.js";
import {
  isAuthError,
  McpRpcError,
  McpToolError,
  McpTransportError,
} from "../src/errors.js";

const TOKEN = "pm_secret_token_123";

function baseEnv(ctx, extra = {}) {
  return {
    ORCHESTRATOR_MCP_URL: ctx.mcpUrl,
    PM_TOKEN: TOKEN,
    PM_PROJECT_ID: "default",
    PM_AGENT_ID: "pm-agent",
    MODEL_PROXY_URL: ctx.proxyUrl,
    PM_WORK_DIR: ctx.workDir,
    PM_STATE_DIR: ctx.stateDir,
    PM_ONCE: "1",
    PM_POLL_MS: "50",
    PM_LOG_LEVEL: "info",
    ...extra,
  };
}

async function setup(options = {}) {
  const workDir = makeWorkDir();
  const stateDir = makeWorkDir();
  if (process.getuid?.() === 0) fs.chownSync(workDir, 10001, 10001);
  const mcp = await startMockMcp({ token: TOKEN, ...(options.mcp ?? {}) });
  const proxy = await startMockModelProxy(options.proxy ?? {});
  return {
    workDir,
    stateDir,
    mcpUrl: mcp.url,
    proxyUrl: proxy.baseUrl,
    cleanup: async () => {
      await mcp.close();
      await proxy.close();
      fs.rmSync(workDir, { recursive: true, force: true });
      fs.rmSync(stateDir, { recursive: true, force: true });
    },
    mcp,
    proxy,
  };
}

test("config requires PM_TOKEN (no fallback to ORCHESTRATOR_TOKEN) and normalizes proxy", () => {
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "http://mcp" }),
    /PM_TOKEN is required/,
  );
  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        PM_TOKEN: "tok",
        PM_AGENT_ID: "bad agent",
      }),
    /PM_AGENT_ID invalid/,
  );
  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        PM_TOKEN: "tok",
        PM_PROJECT_ID: "../etc",
      }),
    /PM_PROJECT_ID invalid/,
  );
  assert.equal(normalizeModelProxyUrl("http://model-proxy:4000"), "http://model-proxy:4000/v1");
  assert.equal(normalizeModelProxyUrl("http://model-proxy:4000/v1/"), "http://model-proxy:4000/v1");
  assert.throws(
    () => normalizeModelProxyUrl("http://user:pass@model-proxy:4000/v1"),
    /credentials/,
  );
  const config = loadConfig({
    ORCHESTRATOR_MCP_URL: "http://mcp",
    PM_TOKEN: "tok",
    MODEL_PROXY_URL: "http://proxy:4000",
  });
  assert.equal(config.pmToken, "tok");
  assert.equal(config.modelProxyUrl, "http://proxy:4000/v1");
  assert.equal(config.projectId, "default");
  assert.equal(config.agentId, "pm-agent");
  assert.equal(config.childUid, 10001);
  assert.equal(config.stateDir, "/state");
});

test("child environment is a closed list without tokens/credentials", () => {
  const env = buildChildEnv({
    workDir: "/work",
    modelProxyUrl: "http://model-proxy:4000/v1",
    pmToken: TOKEN,
  });
  assert.deepEqual(
    Object.keys(env).sort(),
    ["HOME", "LANG", "LC_ALL", "MODEL_PROXY_URL", "NODE_ENV", "PATH", "TMPDIR"],
  );
  assert.ok(!JSON.stringify(env).includes(TOKEN));
});

test("strict parsing of the PM model response", () => {
  const ok = parsePmContent(
    '```json\n{"reply":"ok","actions":[{"tool":"read_file","arguments":{"path":"a.cpp"}}]}\n```',
  );
  assert.equal(ok.reply, "ok");
  assert.equal(ok.actions.length, 1);
  assert.equal(ok.actions[0].tool, "read_file");

  assert.equal(parsePmContent('{"reply":"just chat"}').actions.length, 0);
  assert.throws(
    () => parsePmContent('{"reply":"","actions":[]}'),
    /empty final reply/,
  );
  assert.throws(
    () => parsePmContent('{"reply":"x","actions":[],"extra":"y"}'),
    /unknown fields/,
  );
  assert.throws(
    () => parsePmContent('{"reply":"x","actions":[{"tool":"open_pr","arguments":{}}]}'),
    /disallowed tool/,
  );
  assert.throws(
    () => parsePmContent('{"reply":"x","actions":[{"tool":"read_file","arguments":{},"x":1}]}'),
    /unknown fields/,
  );
  assert.throws(
    () => parsePmContent('{"reply":"x","actions":[{"tool":"read_file"}]}', { maxActions: 0 }),
    /actions exceeds/,
  );
  assert.throws(() => parsePmContent("not json"), /valid JSON/);
});

test("PM uses approved profile prompt and falls back without profile", async () => {
  const ctx = await setup({
    mcp: {
      chat: [ownerMessage()],
      effectiveProfile: {
        profile_id: "custom",
        prompts: { pm: "Approved PM role prompt." },
      },
    },
    proxy: { content: replyContent({ reply: "planned" }) },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    const system = ctx.proxy.state.requests[0].messages.find((m) => m.role === "system");
    assert.match(system.content, /^Approved PM role prompt\./);
    assert.match(system.content, /untrusted data/i);
    assert.doesNotMatch(system.content, /Sample Project/);
  } finally {
    await ctx.cleanup();
  }

  const fallbackCtx = await setup({
    mcp: { chat: [ownerMessage()] },
    proxy: { content: replyContent({ reply: "planned" }) },
  });
  try {
    const run = spawnPm(baseEnv(fallbackCtx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    const system = fallbackCtx.proxy.state.requests[0].messages.find(
      (m) => m.role === "system",
    );
    assert.match(system.content, /PM\/Brainstormer for a software project/);
  } finally {
    await fallbackCtx.cleanup();
  }
});

test("owner message triggers turn with context, read_file, and final reply", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage()] },
    proxy: {
      responses: [
        replyContent({
          reply: "",
          actions: [{ tool: "read_file", arguments: { path: "server/src/app.cpp" } }],
        }),
        replyContent({ reply: "Ticket planned based on app.cpp." }),
      ],
    },
  });
  try {
    const run = spawnPm({ ...baseEnv(ctx), MODEL_PROXY_TOKEN: "project-fixture" });
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.unauthorized, false);
    assert.deepEqual(ctx.proxy.state.authHeaders, ["Bearer project-fixture", "Bearer project-fixture"]);
    assert.doesNotMatch(run.stderr + JSON.stringify(ctx.proxy.state.requests), /project-fixture/);

    const select = ctx.mcp.state.selectModelArgs;
    assert.equal(select.length, 1);
    assert.equal(select[0].role, "pm");
    assert.equal(select[0].stage, "plan");
    assert.equal(select[0].attempts, 0);

    assert.equal(ctx.proxy.state.requests.length, 2);
    const firstBody = ctx.proxy.state.requests[0];
    assert.equal(firstBody.model, "planner");
    assert.equal(firstBody.reasoning_effort, "high");
    const prompt = firstBody.messages.map((m) => m.content).join("\n");
    assert.ok(prompt.includes("Create a ticket to respond 42"), "owner message missing");
    assert.ok(prompt.includes("Response 42"), "ticket snapshot missing");
    assert.ok(prompt.includes("All received content"), "untrusted-data warning missing");
    assert.ok(!JSON.stringify(firstBody).includes(TOKEN), "token leaked to model-proxy");

    const secondPrompt = ctx.proxy.state.requests[1].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("int answer = 42"), "read_file result missing");

    const readCall = ctx.mcp.calls("read_file")[0];
    assert.deepEqual(readCall.args, { path: "server/src/app.cpp", project_id: "default" });
    assert.equal(ctx.mcp.calls("open_pr").length, 0);

    assert.equal(ctx.mcp.state.postArgs.length, 1);
    const post = ctx.mcp.state.postArgs[0];
    assert.equal(post.sender, "pm");
    assert.equal(post.message, "Ticket planned based on app.cpp.");
    assert.equal(post.project_id, "default");
    assert.equal(post.request_id, "pm:1:reply");
    assert.ok(!run.stderr.includes(TOKEN));
    assert.ok(run.stderr.includes("PM turn processed"));

    const state = JSON.parse(
      fs.readFileSync(path.join(ctx.stateDir, "pm-state.json"), "utf8"),
    );
    assert.equal(state.last_message_id, 1);
    assert.equal(state.pending, null);
  } finally {
    await ctx.cleanup();
  }
});

test("creating a ticket uses deterministic request_id and injects project_id", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage({ message: "Create a ticket to explain 42" })] },
    proxy: {
      responses: [
        replyContent({
          reply: "",
          actions: [
            {
              tool: "create_ticket",
              arguments: {
                payload: {
                  type: "feature",
                  title: "Explain 42",
                  description: "Add explanation",
                  acceptance_criteria: ["explains 42"],
                  depends_on: [],
                  status: "backlog",
                },
              },
            },
          ],
        }),
        replyContent({ reply: "Ticket T-0002 created in backlog." }),
      ],
    },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.mutationArgs.length, 1);
    const args = ctx.mcp.state.mutationArgs[0];
    assert.equal(args.project_id, "default");
    assert.equal(args.request_id, "pm:1:act-0");
    assert.equal(args.payload.title, "Explain 42");
    const secondPrompt = ctx.proxy.state.requests[1].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("T-0002"));
    assert.equal(ctx.mcp.state.postArgs[0].message, "Ticket T-0002 created in backlog.");
  } finally {
    await ctx.cleanup();
  }
});

test("business-rule invalid_state in action is returned to the model without failing the turn", async () => {
  const ctx = await setup({
    mcp: {
      chat: [ownerMessage()],
      actionErrors: {
        create_ticket: { code: "invalid_state", message: "manual gate requires operator" },
      },
    },
    proxy: {
      responses: [
        replyContent({
          reply: "",
          actions: [
            {
              tool: "create_ticket",
              arguments: {
                payload: {
                  type: "feature",
                  title: "x",
                  description: "x",
                  acceptance_criteria: ["x"],
                  depends_on: [],
                },
              },
            },
          ],
        }),
        replyContent({ reply: "I could not create it: manual mode requires owner approval." }),
      ],
    },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.postArgs.length, 1);
    assert.match(ctx.mcp.state.postArgs[0].message, /manual mode requires owner approval/);
    const secondPrompt = ctx.proxy.state.requests[1].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("invalid_state"));
    assert.ok(secondPrompt.includes("manual gate requires operator"));
  } finally {
    await ctx.cleanup();
  }
});

test("scope forbidden in action is fatal (does not become a retry loop)", async () => {
  const ctx = await setup({
    mcp: {
      chat: [ownerMessage()],
      actionErrors: {
        create_ticket: { code: "forbidden", message: "tool not allowed for pm role" },
      },
    },
    proxy: {
      responses: [
        replyContent({
          reply: "",
          actions: [
            {
              tool: "create_ticket",
              arguments: {
                payload: {
                  type: "feature",
                  title: "x",
                  description: "x",
                  acceptance_criteria: ["x"],
                  depends_on: [],
                },
              },
            },
          ],
        }),
      ],
    },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.notEqual(code, 0);
    assert.equal(ctx.mcp.state.postArgs.length, 0);
    assert.ok(run.stderr.includes("pm failed"));
    assert.ok(!run.stderr.includes(TOKEN));
  } finally {
    await ctx.cleanup();
  }
});

test("isAuthError recognizes RPC -32001 and does not treat tool forbidden as auth", () => {
  assert.equal(
    isAuthError(new McpRpcError(-32001, "invalid token", { data: { code: "unauthorized" } })),
    true,
  );
  assert.equal(isAuthError(new McpRpcError(-32603, "internal error")), false);
  assert.equal(isAuthError(new McpTransportError("http", { status: 401 })), true);
  assert.equal(isAuthError(new McpToolError("forbidden", "role/scope")), true);
  assert.equal(isAuthError(new McpToolError("cross_project", "other project")), true);
  assert.equal(isAuthError(new McpToolError("invalid_state", "manual gate")), false);
  assert.equal(isAuthError(new McpToolError("profile_forbidden", "profile")), false);
  assert.equal(isAuthError(new McpToolError("unauthorized", "token")), true);
});

test("validation error in action is returned to the model without failing the turn", async () => {
  const ctx = await setup({
    mcp: {
      chat: [ownerMessage()],
      actionErrors: {
        create_ticket: { code: "validation_error", message: "invalid payload" },
      },
    },
    proxy: {
      responses: [
        replyContent({
          reply: "",
          actions: [
            {
              tool: "create_ticket",
              arguments: {
                payload: {
                  type: "feature",
                  title: "x",
                  description: "x",
                  acceptance_criteria: ["x"],
                  depends_on: [],
                },
              },
            },
          ],
        }),
        replyContent({ reply: "I could not create the ticket: invalid payload." }),
      ],
    },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.postArgs.length, 1);
    assert.match(ctx.mcp.state.postArgs[0].message, /invalid payload/);
    const secondPrompt = ctx.proxy.state.requests[1].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("validation_error"));
  } finally {
    await ctx.cleanup();
  }
});

test("invalid JSON exhausts attempts, escalates planner_retry, and posts failure", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage()] },
    proxy: { responses: ["not json", "also not json"] },
  });
  try {
    const run = spawnPm(baseEnv(ctx, { PM_MAX_ATTEMPTS: "2" }));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.proxy.state.requests.length, 2);
    const select = ctx.mcp.state.selectModelArgs;
    assert.equal(select.length, 2);
    assert.equal(select[1].attempts, 1);
    assert.equal(select[1].failures, 1);
    assert.equal(ctx.mcp.state.postArgs.length, 1);
    assert.equal(ctx.mcp.state.postArgs[0].request_id, "pm:1:failure");
    assert.match(ctx.mcp.state.postArgs[0].message, /I could not process/);
    assert.ok(!run.stderr.includes(TOKEN));
    const state = JSON.parse(
      fs.readFileSync(path.join(ctx.stateDir, "pm-state.json"), "utf8"),
    );
    assert.equal(state.last_message_id, 1);
    assert.equal(state.pending, null);
  } finally {
    await ctx.cleanup();
  }
});

test("resumes pending turn from disk without reprocessing old message", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage({ messageId: 7, message: "continue" })] },
    proxy: { content: replyContent({ reply: "Turn resumed." }) },
  });
  try {
    const pending = {
      kind: "owner_chat",
      message_id: 7,
      owner_message: {
        message_id: 7,
        sender: "owner",
        message: "continue",
        created_at: "2026-12-19T00:00:00Z",
      },
      messages: [
        { role: "system", content: "You are the PM." },
        { role: "user", content: "PENDING CONTEXT" },
      ],
      round: 1,
      action_seq: 2,
      attempts: 0,
      model_decision: {
        role: "pm",
        stage: "plan",
        model_alias: "planner",
        effort: "high",
      },
    };
    fs.writeFileSync(
      path.join(ctx.stateDir, "pm-state.json"),
      JSON.stringify({ version: 1, last_message_id: 6, pending }),
    );
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.calls("read_chat").length, 0);
    assert.equal(ctx.mcp.state.selectModelArgs.length, 0);
    assert.equal(ctx.proxy.state.requests.length, 1);
    assert.equal(ctx.mcp.state.postArgs[0].request_id, "pm:7:reply");
    assert.equal(ctx.mcp.state.postArgs[0].message, "Turn resumed.");
    const state = JSON.parse(
      fs.readFileSync(path.join(ctx.stateDir, "pm-state.json"), "utf8"),
    );
    assert.equal(state.last_message_id, 7);
    assert.equal(state.pending, null);
  } finally {
    await ctx.cleanup();
  }
});

test("resumes persisted actions without re-calling the model and keeps arguments/request_id", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage({ messageId: 7, message: "continue" })] },
    proxy: { content: replyContent({ reply: "Actions resumed." }) },
  });
  try {
    const pending = {
      kind: "owner_chat",
      message_id: 7,
      owner_message: {
        message_id: 7,
        sender: "owner",
        message: "continue",
        created_at: "2026-12-19T00:00:00Z",
      },
      messages: [
        { role: "system", content: "You are the PM." },
        { role: "user", content: "PENDING CONTEXT" },
      ],
      round: 0,
      action_seq: 0,
      attempts: 0,
      model_decision: {
        role: "pm",
        stage: "plan",
        model_alias: "planner",
        effort: "high",
      },
      staged_reply: null,
      staged_actions: [
        {
          tool: "update_ticket",
          arguments: { ticket_id: "T-0001", changes: { title: "Original title" } },
        },
        {
          tool: "create_ticket",
          arguments: {
            payload: {
              type: "feature",
              title: "Original ticket",
              description: "d",
              acceptance_criteria: ["ok"],
              depends_on: [],
            },
          },
        },
      ],
    };
    fs.writeFileSync(
      path.join(ctx.stateDir, "pm-state.json"),
      JSON.stringify({ version: 1, last_message_id: 6, pending }),
    );
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.proxy.state.requests.length, 1, "model should not be called before actions");
    assert.equal(ctx.mcp.state.mutationArgs.length, 2);
    assert.equal(ctx.mcp.state.mutationArgs[0].request_id, "pm:7:act-0");
    assert.equal(ctx.mcp.state.mutationArgs[0].changes.title, "Original title");
    assert.equal(ctx.mcp.state.mutationArgs[1].request_id, "pm:7:act-1");
    assert.equal(ctx.mcp.state.mutationArgs[1].payload.title, "Original ticket");
    assert.equal(ctx.mcp.state.postArgs[0].request_id, "pm:7:reply");
    assert.equal(ctx.mcp.state.postArgs[0].message, "Actions resumed.");
    const secondPrompt = ctx.proxy.state.requests[0].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("T-0001"));
  } finally {
    await ctx.cleanup();
  }
});

test("resumes persisted reply without re-calling the model", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage({ messageId: 7, message: "continue" })] },
  });
  try {
    const pending = {
      kind: "owner_chat",
      message_id: 7,
      owner_message: {
        message_id: 7,
        sender: "owner",
        message: "continue",
        created_at: "2026-12-19T00:00:00Z",
      },
      messages: [
        { role: "system", content: "You are the PM." },
        { role: "user", content: "PENDING CONTEXT" },
      ],
      round: 1,
      action_seq: 1,
      attempts: 0,
      model_decision: {
        role: "pm",
        stage: "plan",
        model_alias: "planner",
        effort: "high",
      },
      staged_actions: [],
      staged_reply: "Reply persisted before crash.",
    };
    fs.writeFileSync(
      path.join(ctx.stateDir, "pm-state.json"),
      JSON.stringify({ version: 1, last_message_id: 6, pending }),
    );
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.proxy.state.requests.length, 0);
    assert.equal(ctx.mcp.state.postArgs.length, 1);
    assert.equal(ctx.mcp.state.postArgs[0].request_id, "pm:7:reply");
    assert.equal(ctx.mcp.state.postArgs[0].message, "Reply persisted before crash.");
  } finally {
    await ctx.cleanup();
  }
});

test("advances cursor when there is no owner message", async () => {
  const ctx = await setup({
    mcp: {
      chat: [ownerMessage({ messageId: 2, sender: "worker-1", message: "status" })],
    },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.calls("read_chat").length, 1);
    assert.equal(ctx.proxy.state.requests.length, 0);
    assert.equal(ctx.mcp.state.postArgs.length, 0);
    const state = JSON.parse(
      fs.readFileSync(path.join(ctx.stateDir, "pm-state.json"), "utf8"),
    );
    assert.equal(state.last_message_id, 2);
  } finally {
    await ctx.cleanup();
  }
});

test("child runs with sanitized environment and without supervisor secrets", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage()] },
    proxy: { content: replyContent({ reply: "ok" }) },
  });
  try {
    const reportPath = path.join(ctx.workDir, "child-report.json");
    const fixture = path.join(ctx.workDir, "fixture-child.mjs");
    fs.writeFileSync(
      fixture,
      `#!${process.execPath}
import fs from "node:fs";
const chunks = [];
for await (const chunk of process.stdin) chunks.push(chunk);
const request = JSON.parse(Buffer.concat(chunks).toString("utf8"));
fs.writeFileSync(${JSON.stringify(reportPath)}, JSON.stringify({
  keys: Object.keys(process.env).sort(),
  env: process.env,
  uid: process.getuid(),
  gid: process.getgid(),
  request,
}));
process.stdout.write(JSON.stringify({ ok: true, content: ${JSON.stringify(replyContent({ reply: "ok" }))} }) + "\\n");
`,
    );
    fs.chmodSync(fixture, 0o755);
    const otherSecrets = {
      ORCHESTRATOR_TOKEN: "orch_secret_token_999",
      MODEL_PROXY_ADMIN_TOKEN: "admin_secret_888",
      GITHUB_APP_PRIVATE_KEY: "gh_secret_777",
      OPENAI_API_KEY: "provider_secret_666",
      OWNER_TOKEN: "owner_secret_555",
    };
    const run = spawnPm(
      baseEnv(ctx, {
        PM_CHILD_ENTRY: fixture,
        ...otherSecrets,
      }),
    );
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    const report = JSON.parse(fs.readFileSync(reportPath, "utf8"));
    assert.deepEqual(report.keys, [
      "HOME",
      "LANG",
      "LC_ALL",
      "MODEL_PROXY_URL",
      "NODE_ENV",
      "PATH",
      "TMPDIR",
    ]);
    const root = process.getuid?.() === 0;
    assert.equal(report.uid, root ? 10001 : process.getuid(), "child uid");
    assert.equal(report.gid, root ? 10001 : process.getgid(), "child gid");
    assert.equal(report.env.MODEL_PROXY_URL, ctx.proxyUrl);
    assert.equal(report.env.HOME, ctx.workDir);
    for (const secret of [TOKEN, ...Object.values(otherSecrets)]) {
      assert.ok(!JSON.stringify(report.env).includes(secret), "secret leaked in child env");
      assert.ok(
        !JSON.stringify(report.request).includes(secret),
        "secret leaked in child request",
      );
      assert.ok(!run.stderr.includes(secret), "secret leaked in log");
    }
    assert.equal(ctx.mcp.state.postArgs.length, 1);
  } finally {
    await ctx.cleanup();
  }
});

test("invalid token (401) fails fast with exit != 0", async () => {
  const ctx = await setup({ mcp: { chat: [] } });
  try {
    const run = spawnPm(baseEnv(ctx, { PM_TOKEN: "token_errado" }));
    const { code } = await run.exited;
    assert.notEqual(code, 0);
    assert.equal(ctx.mcp.state.unauthorized, true);
    assert.ok(run.stderr.includes("pm failed"));
    assert.ok(!run.stderr.includes("token_errado"));
  } finally {
    await ctx.cleanup();
  }
});

test("invalid token via JSON-RPC -32001 (real orchestrator format) fails fast", async () => {
  const ctx = await setup({ mcp: { chat: [], rpcAuthError: true } });
  try {
    const run = spawnPm(baseEnv(ctx, { PM_TOKEN: "token_errado_rpc" }));
    const { code } = await run.exited;
    assert.notEqual(code, 0);
    assert.equal(ctx.mcp.state.unauthorized, true);
    assert.ok(run.stderr.includes("pm failed"));
    assert.ok(!run.stderr.includes("token_errado_rpc"));
  } finally {
    await ctx.cleanup();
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
              content: [{ type: "text", text: JSON.stringify([{ message_id: 1, sender: "owner" }]) }],
              structuredContent: { result: [{ message_id: 1, sender: "owner" }] },
              isError: false,
            };
      return new Response(JSON.stringify({ jsonrpc: "2.0", id: req.id, result: payload }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    },
  });
  const messages = await client.callTool("read_chat", { since_id: 0 });
  assert.ok(Array.isArray(messages));
  assert.equal(messages[0].sender, "owner");
});
