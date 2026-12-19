import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import {
  startMockMcp,
  startMockModelProxy,
  makeClaim,
  makeWorkDir,
  approvalContent,
  spawnReviewer,
  REVIEWER_ROOT,
} from "./helpers.js";
import { loadConfig, normalizeModelProxyUrl } from "../src/config.js";
import { parseDecisionContent } from "../src/decision.js";
import { buildChildEnv } from "../src/review.js";

const TOKEN = "rev_secret_token_123";

function baseEnv(ctx, extra = {}) {
  return {
    ORCHESTRATOR_MCP_URL: ctx.mcpUrl,
    REVIEWER_TOKEN: TOKEN,
    REVIEWER_PROJECT_ID: "exodus",
    REVIEWER_AGENT_ID: "reviewer-1",
    MODEL_PROXY_URL: ctx.proxyUrl,
    REVIEWER_WORK_DIR: ctx.workDir,
    REVIEWER_ONCE: "1",
    REVIEWER_POLL_MS: "50",
    REVIEWER_LOG_LEVEL: "info",
    ...extra,
  };
}

async function setup(options = {}) {
  const workDir = makeWorkDir();
  if (process.getuid?.() === 0) fs.chownSync(workDir, 10001, 10001);
  const mcp = await startMockMcp({ token: TOKEN, ...(options.mcp ?? {}) });
  const proxy = await startMockModelProxy(options.proxy ?? {});
  return {
    workDir,
    mcpUrl: mcp.url,
    proxyUrl: proxy.baseUrl,
    cleanup: async () => {
      await mcp.close();
      await proxy.close();
      fs.rmSync(workDir, { recursive: true, force: true });
    },
    mcp,
    proxy,
  };
}

test("config exige REVIEWER_TOKEN (sem fallback para ORCHESTRATOR_TOKEN) e normaliza proxy", () => {
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "http://mcp" }),
    /REVIEWER_TOKEN e obrigatorio/,
  );
  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        REVIEWER_TOKEN: "tok",
        REVIEWER_AGENT_ID: "bad agent",
      }),
    /REVIEWER_AGENT_ID invalido/,
  );
  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        REVIEWER_TOKEN: "tok",
        REVIEWER_PROJECT_ID: "../etc",
      }),
    /REVIEWER_PROJECT_ID invalido/,
  );
  assert.equal(normalizeModelProxyUrl("http://model-proxy:4000"), "http://model-proxy:4000/v1");
  assert.equal(normalizeModelProxyUrl("http://model-proxy:4000/v1/"), "http://model-proxy:4000/v1");
  assert.throws(
    () => normalizeModelProxyUrl("http://user:pass@model-proxy:4000/v1"),
    /credenciais/,
  );
  const config = loadConfig({
    ORCHESTRATOR_MCP_URL: "http://mcp",
    REVIEWER_TOKEN: "tok",
    MODEL_PROXY_URL: "http://proxy:4000",
  });
  assert.equal(config.reviewerToken, "tok");
  assert.equal(config.modelProxyUrl, "http://proxy:4000/v1");
  assert.equal(config.projectId, "exodus");
  assert.equal(config.agentId, "reviewer-1");
  assert.equal(config.childUid, 10001);
  assert.equal(config.modelMaxTokens, 4096);
});

test("ambiente do filho e lista fechada sem token/credenciais", () => {
  const env = buildChildEnv({
    workDir: "/work",
    modelProxyUrl: "http://model-proxy:4000/v1",
    reviewerToken: TOKEN,
  });
  assert.deepEqual(
    Object.keys(env).sort(),
    ["HOME", "LANG", "LC_ALL", "MODEL_PROXY_URL", "NODE_ENV", "PATH", "TMPDIR"],
  );
  assert.ok(!JSON.stringify(env).includes(TOKEN));
});

test("parse estrito da decisao do modelo", () => {
  const ok = parseDecisionContent(
    '```json\n{"decision":"request_changes","summary":"falta teste","comments":[{"file":"a.cpp","line":3,"issue":"sem validacao"}]}\n```',
  );
  assert.equal(ok.decision, "request_changes");
  assert.equal(ok.comments.length, 1);
  assert.equal(ok.comments[0].line, 3);

  assert.throws(
    () => parseDecisionContent('{"decision":"request_changes","comments":[]}'),
    /exige ao menos um comment/,
  );
  assert.throws(
    () =>
      parseDecisionContent(
        '{"decision":"approve","comments":[],"extra":"x"}',
      ),
    /campos desconhecidos/,
  );
  assert.throws(
    () =>
      parseDecisionContent(
        '{"decision":"approve","comments":[{"file":"a.cpp","line":1,"issue":"x","severity":"high"}]}',
      ),
    /campos desconhecidos/,
  );
  assert.throws(
    () =>
      parseDecisionContent(
        '{"decision":"approve","comments":[{"file":"","line":1,"issue":"x"}]}',
      ),
    /file invalido/,
  );
  assert.throws(
    () =>
      parseDecisionContent(
        '{"decision":"approve","comments":[{"file":"a.cpp","line":0,"issue":"x"}]}',
      ),
    /line invalida/,
  );
  assert.throws(() => parseDecisionContent("nao e json"), /JSON valido/);
  assert.throws(
    () => parseDecisionContent('{"decision":"merge","comments":[]}'),
    /decision deve ser/,
  );
});

test("revisao approve completa com contexto, decisao de modelo e sem vazar token", async () => {
  const ctx = await setup({
    mcp: { claims: [makeClaim()] },
    proxy: { content: approvalContent() },
  });
  try {
    const run = spawnReviewer(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.unauthorized, false);
    assert.ok(
      ctx.mcp.state.authHeaders.length > 0 &&
        ctx.mcp.state.authHeaders.every((h) => h === `Bearer ${TOKEN}`),
    );
    assert.equal(ctx.mcp.state.reviewArgs.length, 1);
    const args = ctx.mcp.state.reviewArgs[0];
    assert.deepEqual(args, {
      project_id: "exodus",
      pr_id: "PR-0001",
      reviewer_id: "reviewer-1",
      decision: "approve",
      comments: [],
      review_task_id: "RT-0001",
    });
    assert.equal(ctx.mcp.calls("release_review").length, 0);

    assert.equal(ctx.proxy.state.requests.length, 1);
    const body = ctx.proxy.state.requests[0];
    assert.equal(body.model, "reviewer");
    assert.equal(body.reasoning_effort, "high");
    assert.ok(Array.isArray(body.messages) && body.messages.length === 2);
    const prompt = body.messages.map((m) => m.content).join("\n");
    assert.ok(prompt.includes("server/src/app.cpp"), "diff ausente no prompt");
    assert.ok(prompt.includes("responde 42"), "criterio de aceite ausente");
    assert.ok(prompt.includes("validacao ok"), "validacao ausente");
    assert.ok(prompt.includes("/artifacts/build.log"), "artefato ausente");
    assert.ok(prompt.includes("build ok"), "log de CI ausente");
    assert.ok(!JSON.stringify(body).includes(TOKEN), "token vazou para o model-proxy");
    assert.ok(!ctx.proxy.state.authHeaders.some((h) => h && h.includes(TOKEN)));
    assert.ok(!run.stderr.includes(TOKEN));
    assert.ok(!run.stdout.includes(TOKEN));
    assert.ok(run.stderr.includes("revisao processada"));
  } finally {
    await ctx.cleanup();
  }
});

test("revisao request_changes devolve comments validados", async () => {
  const content = JSON.stringify({
    decision: "request_changes",
    summary: "falta validacao",
    comments: [{ file: "server/src/app.cpp", line: 2, issue: "sem teste unitario" }],
  });
  const ctx = await setup({
    mcp: { claims: [makeClaim({ attempt: 1 })] },
    proxy: { content },
  });
  try {
    const run = spawnReviewer(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.reviewArgs.length, 1);
    assert.equal(ctx.mcp.state.reviewArgs[0].decision, "request_changes");
    assert.deepEqual(ctx.mcp.state.reviewArgs[0].comments, [
      { file: "server/src/app.cpp", line: 2, issue: "sem teste unitario" },
    ]);
    assert.equal(ctx.mcp.state.reviewArgs[0].review_task_id, "RT-0001");
  } finally {
    await ctx.cleanup();
  }
});

test("modelo emite JSON invalido: libera pending sem chamar review_pr", async () => {
  const ctx = await setup({
    mcp: { claims: [makeClaim({ attempt: 1 })] },
    proxy: { content: '{"decision":"approve"' },
  });
  try {
    const run = spawnReviewer(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.reviewArgs.length, 0);
    assert.equal(ctx.mcp.state.releaseArgs.length, 1);
    assert.equal(ctx.mcp.state.releaseArgs[0].status, "pending");
    assert.equal(ctx.mcp.state.releaseArgs[0].review_task_id, "RT-0001");
    assert.match(ctx.mcp.state.releaseArgs[0].reason, /JSON valido/);
    assert.ok(!run.stderr.includes(TOKEN));
  } finally {
    await ctx.cleanup();
  }
});

test("maximo de tentativas encerra task como failed", async () => {
  const ctx = await setup({
    mcp: { claims: [makeClaim({ attempt: 3 })] },
    proxy: { content: "sem json" },
  });
  try {
    const run = spawnReviewer(baseEnv(ctx, { REVIEWER_MAX_ATTEMPTS: "3" }));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.releaseArgs.length, 1);
    assert.equal(ctx.mcp.state.releaseArgs[0].status, "failed");
  } finally {
    await ctx.cleanup();
  }
});

test("erro HTTP do model-proxy libera pending e nao vaza token", async () => {
  const ctx = await setup({
    mcp: { claims: [makeClaim({ attempt: 1 })] },
    proxy: { responses: [{ httpStatus: 502, error: "upstream caiu" }] },
  });
  try {
    const run = spawnReviewer(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.reviewArgs.length, 0);
    assert.equal(ctx.mcp.state.releaseArgs.length, 1);
    assert.equal(ctx.mcp.state.releaseArgs[0].status, "pending");
    assert.match(ctx.mcp.state.releaseArgs[0].reason, /HTTP 502/);
    assert.ok(!run.stderr.includes(TOKEN));
    assert.ok(!run.stdout.includes(TOKEN));
  } finally {
    await ctx.cleanup();
  }
});

test("filho roda com ambiente sanitizado e sem segredos do supervisor", async () => {
  const ctx = await setup({ mcp: { claims: [makeClaim()] } });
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
process.stdout.write(JSON.stringify({ ok: true, content: ${JSON.stringify(approvalContent())} }) + "\\n");
`,
    );
    fs.chmodSync(fixture, 0o755);
    const otherSecrets = {
      ORCHESTRATOR_TOKEN: "orch_secret_token_999",
      MODEL_PROXY_ADMIN_TOKEN: "admin_secret_888",
      GITHUB_APP_PRIVATE_KEY: "gh_secret_777",
      OPENAI_API_KEY: "provider_secret_666",
    };
    const run = spawnReviewer(
      baseEnv(ctx, {
        REVIEWER_CHILD_ENTRY: fixture,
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
      assert.ok(!JSON.stringify(report.request).includes(secret), "segredo vazou na requisicao do filho");
      assert.ok(!run.stderr.includes(secret), "segredo vazou no log");
    }
    assert.equal(ctx.mcp.state.reviewArgs.length, 1);
    assert.equal(ctx.mcp.state.reviewArgs[0].decision, "approve");
  } finally {
    await ctx.cleanup();
  }
});

test("review_pr stale/obsoleto e ignorado sem liberar nem falhar", async () => {
  const ctx = await setup({
    mcp: {
      claims: [makeClaim()],
      reviewError: { code: "stale", message: "head_sha mudou" },
    },
    proxy: { content: approvalContent() },
  });
  try {
    const run = spawnReviewer(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.reviewArgs.length, 1);
    assert.equal(ctx.mcp.state.releaseArgs.length, 0);
    assert.ok(run.stderr.includes("review_pr nao aplicavel"));
  } finally {
    await ctx.cleanup();
  }
});

test("sem tarefa pendente once encerra sem chamar modelo nem review_pr", async () => {
  const ctx = await setup({ mcp: { claims: [] } });
  try {
    const run = spawnReviewer(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.calls("claim_review").length, 1);
    assert.equal(ctx.mcp.state.reviewArgs.length, 0);
    assert.equal(ctx.mcp.state.releaseArgs.length, 0);
    assert.equal(ctx.proxy.state.requests.length, 0);
  } finally {
    await ctx.cleanup();
  }
});

test("token invalido (401) falha rapido com exit != 0", async () => {
  const ctx = await setup({ mcp: { claims: [] } });
  try {
    const run = spawnReviewer(baseEnv(ctx, { REVIEWER_TOKEN: "token_errado" }));
    const { code } = await run.exited;
    assert.notEqual(code, 0);
    assert.equal(ctx.mcp.state.unauthorized, true);
    assert.ok(run.stderr.includes("reviewer falhou"));
    assert.ok(!run.stderr.includes("token_errado"));
  } finally {
    await ctx.cleanup();
  }
});
