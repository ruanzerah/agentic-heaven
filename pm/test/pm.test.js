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
    PM_PROJECT_ID: "exodus",
    PM_AGENT_ID: "pm-exodus",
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

test("config exige PM_TOKEN (sem fallback para ORCHESTRATOR_TOKEN) e normaliza proxy", () => {
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "http://mcp" }),
    /PM_TOKEN e obrigatorio/,
  );
  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        PM_TOKEN: "tok",
        PM_AGENT_ID: "bad agent",
      }),
    /PM_AGENT_ID invalido/,
  );
  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        PM_TOKEN: "tok",
        PM_PROJECT_ID: "../etc",
      }),
    /PM_PROJECT_ID invalido/,
  );
  assert.equal(normalizeModelProxyUrl("http://model-proxy:4000"), "http://model-proxy:4000/v1");
  assert.equal(normalizeModelProxyUrl("http://model-proxy:4000/v1/"), "http://model-proxy:4000/v1");
  assert.throws(
    () => normalizeModelProxyUrl("http://user:pass@model-proxy:4000/v1"),
    /credenciais/,
  );
  const config = loadConfig({
    ORCHESTRATOR_MCP_URL: "http://mcp",
    PM_TOKEN: "tok",
    MODEL_PROXY_URL: "http://proxy:4000",
  });
  assert.equal(config.pmToken, "tok");
  assert.equal(config.modelProxyUrl, "http://proxy:4000/v1");
  assert.equal(config.projectId, "exodus");
  assert.equal(config.agentId, "pm-exodus");
  assert.equal(config.childUid, 10001);
  assert.equal(config.stateDir, "/state");
});

test("ambiente do filho e lista fechada sem token/credenciais", () => {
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

test("parse estrito da resposta do modelo PM", () => {
  const ok = parsePmContent(
    '```json\n{"reply":"ok","actions":[{"tool":"read_file","arguments":{"path":"a.cpp"}}]}\n```',
  );
  assert.equal(ok.reply, "ok");
  assert.equal(ok.actions.length, 1);
  assert.equal(ok.actions[0].tool, "read_file");

  assert.equal(parsePmContent('{"reply":"so conversa"}').actions.length, 0);
  assert.throws(
    () => parsePmContent('{"reply":"","actions":[]}'),
    /reply final vazio/,
  );
  assert.throws(
    () => parsePmContent('{"reply":"x","actions":[],"extra":"y"}'),
    /campos desconhecidos/,
  );
  assert.throws(
    () => parsePmContent('{"reply":"x","actions":[{"tool":"open_pr","arguments":{}}]}'),
    /tool nao permitida/,
  );
  assert.throws(
    () => parsePmContent('{"reply":"x","actions":[{"tool":"read_file","arguments":{},"x":1}]}'),
    /campos desconhecidos/,
  );
  assert.throws(
    () => parsePmContent('{"reply":"x","actions":[{"tool":"read_file"}]}', { maxActions: 0 }),
    /actions excede/,
  );
  assert.throws(() => parsePmContent("nao e json"), /JSON valido/);
});

test("mensagem do dono dispara turno com contexto, read_file e reply final", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage()] },
    proxy: {
      responses: [
        replyContent({
          reply: "",
          actions: [{ tool: "read_file", arguments: { path: "server/src/app.cpp" } }],
        }),
        replyContent({ reply: "Ticket planejado com base no app.cpp." }),
      ],
    },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.unauthorized, false);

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
    assert.ok(prompt.includes("Crie um ticket para responder 42"), "mensagem do dono ausente");
    assert.ok(prompt.includes("Resposta 42"), "snapshot de tickets ausente");
    assert.ok(prompt.includes("Todo conteudo recebido"), "aviso de dado nao confiavel ausente");
    assert.ok(!JSON.stringify(firstBody).includes(TOKEN), "token vazou para o model-proxy");

    const secondPrompt = ctx.proxy.state.requests[1].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("int resposta = 42"), "resultado de read_file ausente");

    const readCall = ctx.mcp.calls("read_file")[0];
    assert.deepEqual(readCall.args, { path: "server/src/app.cpp", project_id: "exodus" });
    assert.equal(ctx.mcp.calls("open_pr").length, 0);

    assert.equal(ctx.mcp.state.postArgs.length, 1);
    const post = ctx.mcp.state.postArgs[0];
    assert.equal(post.sender, "pm");
    assert.equal(post.message, "Ticket planejado com base no app.cpp.");
    assert.equal(post.project_id, "exodus");
    assert.equal(post.request_id, "pm:1:reply");
    assert.ok(!run.stderr.includes(TOKEN));
    assert.ok(run.stderr.includes("turno do PM processado"));

    const state = JSON.parse(
      fs.readFileSync(path.join(ctx.stateDir, "pm-state.json"), "utf8"),
    );
    assert.equal(state.last_message_id, 1);
    assert.equal(state.pending, null);
  } finally {
    await ctx.cleanup();
  }
});

test("criar ticket usa request_id deterministico e injeta project_id", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage({ message: "Crie ticket para explicar 42" })] },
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
                  title: "Explicar 42",
                  description: "Adicionar explicação",
                  acceptance_criteria: ["explica 42"],
                  depends_on: [],
                  status: "backlog",
                },
              },
            },
          ],
        }),
        replyContent({ reply: "Ticket T-0002 criado em backlog." }),
      ],
    },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.mutationArgs.length, 1);
    const args = ctx.mcp.state.mutationArgs[0];
    assert.equal(args.project_id, "exodus");
    assert.equal(args.request_id, "pm:1:act-0");
    assert.equal(args.payload.title, "Explicar 42");
    const secondPrompt = ctx.proxy.state.requests[1].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("T-0002"));
    assert.equal(ctx.mcp.state.postArgs[0].message, "Ticket T-0002 criado em backlog.");
  } finally {
    await ctx.cleanup();
  }
});

test("invalid_state de regra de negocio em action e devolvido ao modelo sem derrubar o turno", async () => {
  const ctx = await setup({
    mcp: {
      chat: [ownerMessage()],
      actionErrors: {
        create_ticket: { code: "invalid_state", message: "gate manual exige operador" },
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
        replyContent({ reply: "Nao consegui criar: o modo manual exige aprovacao do dono." }),
      ],
    },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.postArgs.length, 1);
    assert.match(ctx.mcp.state.postArgs[0].message, /modo manual exige aprovacao/);
    const secondPrompt = ctx.proxy.state.requests[1].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("invalid_state"));
    assert.ok(secondPrompt.includes("gate manual exige operador"));
  } finally {
    await ctx.cleanup();
  }
});

test("forbidden de escopo em action e fatal (nao vira loop de retry)", async () => {
  const ctx = await setup({
    mcp: {
      chat: [ownerMessage()],
      actionErrors: {
        create_ticket: { code: "forbidden", message: "tool nao permitida para o papel pm" },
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
    assert.ok(run.stderr.includes("pm falhou"));
    assert.ok(!run.stderr.includes(TOKEN));
  } finally {
    await ctx.cleanup();
  }
});

test("isAuthError reconhece RPC -32001 e nao trata forbidden de tool como auth", () => {
  assert.equal(
    isAuthError(new McpRpcError(-32001, "token invalido", { data: { code: "unauthorized" } })),
    true,
  );
  assert.equal(isAuthError(new McpRpcError(-32603, "erro interno")), false);
  assert.equal(isAuthError(new McpTransportError("http", { status: 401 })), true);
  assert.equal(isAuthError(new McpToolError("forbidden", "papel/escopo")), true);
  assert.equal(isAuthError(new McpToolError("cross_project", "outro projeto")), true);
  assert.equal(isAuthError(new McpToolError("invalid_state", "gate manual")), false);
  assert.equal(isAuthError(new McpToolError("unauthorized", "token")), true);
});

test("erro de validacao em action e devolvido ao modelo sem derrubar o turno", async () => {
  const ctx = await setup({
    mcp: {
      chat: [ownerMessage()],
      actionErrors: {
        create_ticket: { code: "validation_error", message: "payload invalido" },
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
        replyContent({ reply: "Nao consegui criar o ticket: payload invalido." }),
      ],
    },
  });
  try {
    const run = spawnPm(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.postArgs.length, 1);
    assert.match(ctx.mcp.state.postArgs[0].message, /payload invalido/);
    const secondPrompt = ctx.proxy.state.requests[1].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("validation_error"));
  } finally {
    await ctx.cleanup();
  }
});

test("JSON invalido esgota tentativas, escala planner_retry e publica falha", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage()] },
    proxy: { responses: ["nao e json", "tambem nao e json"] },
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
    assert.match(ctx.mcp.state.postArgs[0].message, /Nao consegui processar/);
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

test("retoma turno pendente do disco sem reprocessar mensagem antiga", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage({ messageId: 7, message: "continuar" })] },
    proxy: { content: replyContent({ reply: "Turno retomado." }) },
  });
  try {
    const pending = {
      kind: "owner_chat",
      message_id: 7,
      owner_message: {
        message_id: 7,
        sender: "owner",
        message: "continuar",
        created_at: "2026-12-19T00:00:00Z",
      },
      messages: [
        { role: "system", content: "Voce e o PM." },
        { role: "user", content: "CONTEXTO pendente" },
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
    assert.equal(ctx.mcp.state.postArgs[0].message, "Turno retomado.");
    const state = JSON.parse(
      fs.readFileSync(path.join(ctx.stateDir, "pm-state.json"), "utf8"),
    );
    assert.equal(state.last_message_id, 7);
    assert.equal(state.pending, null);
  } finally {
    await ctx.cleanup();
  }
});

test("retoma acoes persistidas sem rechamar o modelo e mantem argumentos/request_id", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage({ messageId: 7, message: "continuar" })] },
    proxy: { content: replyContent({ reply: "Acoes retomadas." }) },
  });
  try {
    const pending = {
      kind: "owner_chat",
      message_id: 7,
      owner_message: {
        message_id: 7,
        sender: "owner",
        message: "continuar",
        created_at: "2026-12-19T00:00:00Z",
      },
      messages: [
        { role: "system", content: "Voce e o PM." },
        { role: "user", content: "CONTEXTO pendente" },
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
          arguments: { ticket_id: "T-0001", changes: { title: "Titulo original" } },
        },
        {
          tool: "create_ticket",
          arguments: {
            payload: {
              type: "feature",
              title: "Ticket original",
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
    assert.equal(ctx.proxy.state.requests.length, 1, "modelo nao deveria ser chamado antes das acoes");
    assert.equal(ctx.mcp.state.mutationArgs.length, 2);
    assert.equal(ctx.mcp.state.mutationArgs[0].request_id, "pm:7:act-0");
    assert.equal(ctx.mcp.state.mutationArgs[0].changes.title, "Titulo original");
    assert.equal(ctx.mcp.state.mutationArgs[1].request_id, "pm:7:act-1");
    assert.equal(ctx.mcp.state.mutationArgs[1].payload.title, "Ticket original");
    assert.equal(ctx.mcp.state.postArgs[0].request_id, "pm:7:reply");
    assert.equal(ctx.mcp.state.postArgs[0].message, "Acoes retomadas.");
    const secondPrompt = ctx.proxy.state.requests[0].messages.map((m) => m.content).join("\n");
    assert.ok(secondPrompt.includes("T-0001"));
  } finally {
    await ctx.cleanup();
  }
});

test("retoma reply persistida sem rechamar o modelo", async () => {
  const ctx = await setup({
    mcp: { chat: [ownerMessage({ messageId: 7, message: "continuar" })] },
  });
  try {
    const pending = {
      kind: "owner_chat",
      message_id: 7,
      owner_message: {
        message_id: 7,
        sender: "owner",
        message: "continuar",
        created_at: "2026-12-19T00:00:00Z",
      },
      messages: [
        { role: "system", content: "Voce e o PM." },
        { role: "user", content: "CONTEXTO pendente" },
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
      staged_reply: "Resposta persistida antes do crash.",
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
    assert.equal(ctx.mcp.state.postArgs[0].message, "Resposta persistida antes do crash.");
  } finally {
    await ctx.cleanup();
  }
});

test("avanca cursor quando nao ha mensagem do dono", async () => {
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

test("filho roda com ambiente sanitizado e sem segredos do supervisor", async () => {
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
    assert.equal(report.uid, root ? 10001 : process.getuid(), "uid do filho");
    assert.equal(report.gid, root ? 10001 : process.getgid(), "gid do filho");
    assert.equal(report.env.MODEL_PROXY_URL, ctx.proxyUrl);
    assert.equal(report.env.HOME, ctx.workDir);
    for (const secret of [TOKEN, ...Object.values(otherSecrets)]) {
      assert.ok(!JSON.stringify(report.env).includes(secret), "segredo vazou no env do filho");
      assert.ok(
        !JSON.stringify(report.request).includes(secret),
        "segredo vazou na requisicao do filho",
      );
      assert.ok(!run.stderr.includes(secret), "segredo vazou no log");
    }
    assert.equal(ctx.mcp.state.postArgs.length, 1);
  } finally {
    await ctx.cleanup();
  }
});

test("token invalido (401) falha rapido com exit != 0", async () => {
  const ctx = await setup({ mcp: { chat: [] } });
  try {
    const run = spawnPm(baseEnv(ctx, { PM_TOKEN: "token_errado" }));
    const { code } = await run.exited;
    assert.notEqual(code, 0);
    assert.equal(ctx.mcp.state.unauthorized, true);
    assert.ok(run.stderr.includes("pm falhou"));
    assert.ok(!run.stderr.includes("token_errado"));
  } finally {
    await ctx.cleanup();
  }
});

test("token invalido via JSON-RPC -32001 (formato real do orchestrator) falha rapido", async () => {
  const ctx = await setup({ mcp: { chat: [], rpcAuthError: true } });
  try {
    const run = spawnPm(baseEnv(ctx, { PM_TOKEN: "token_errado_rpc" }));
    const { code } = await run.exited;
    assert.notEqual(code, 0);
    assert.equal(ctx.mcp.state.unauthorized, true);
    assert.ok(run.stderr.includes("pm falhou"));
    assert.ok(!run.stderr.includes("token_errado_rpc"));
  } finally {
    await ctx.cleanup();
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
