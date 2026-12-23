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
import { isAuthError, McpToolError, McpRpcError, McpTransportError } from "../src/errors.js";

const TOKEN = "rev_secret_token_123";

function baseEnv(ctx, extra = {}) {
  return {
    ORCHESTRATOR_MCP_URL: ctx.mcpUrl,
    REVIEWER_TOKEN: TOKEN,
    REVIEWER_PROJECT_ID: "default",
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

test("config requires REVIEWER_TOKEN (no fallback to ORCHESTRATOR_TOKEN) and normalizes proxy", () => {
  assert.throws(
    () => loadConfig({ ORCHESTRATOR_MCP_URL: "http://mcp" }),
    /REVIEWER_TOKEN is required/,
  );
  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        REVIEWER_TOKEN: "tok",
        REVIEWER_AGENT_ID: "bad agent",
      }),
    /REVIEWER_AGENT_ID invalid/,
  );
  assert.throws(
    () =>
      loadConfig({
        ORCHESTRATOR_MCP_URL: "http://mcp",
        REVIEWER_TOKEN: "tok",
        REVIEWER_PROJECT_ID: "../etc",
      }),
    /REVIEWER_PROJECT_ID invalid/,
  );
  assert.equal(normalizeModelProxyUrl("http://model-proxy:4000"), "http://model-proxy:4000/v1");
  assert.equal(normalizeModelProxyUrl("http://model-proxy:4000/v1/"), "http://model-proxy:4000/v1");
  assert.throws(
    () => normalizeModelProxyUrl("http://user:pass@model-proxy:4000/v1"),
    /credentials/,
  );
  const config = loadConfig({
    ORCHESTRATOR_MCP_URL: "http://mcp",
    REVIEWER_TOKEN: "tok",
    MODEL_PROXY_URL: "http://proxy:4000",
  });
  assert.equal(config.reviewerToken, "tok");
  assert.equal(config.modelProxyUrl, "http://proxy:4000/v1");
  assert.equal(config.projectId, "default");
  assert.equal(config.agentId, "reviewer-1");
  assert.equal(config.childUid, 10001);
  assert.equal(config.modelMaxTokens, 4096);
});

test("child environment is a closed list without tokens/credentials", () => {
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

test("strict parsing of the model decision", () => {
  const ok = parseDecisionContent(
    '```json\n{"decision":"request_changes","summary":"missing test","comments":[{"file":"a.cpp","line":3,"issue":"no validation"}]}\n```',
  );
  assert.equal(ok.decision, "request_changes");
  assert.equal(ok.comments.length, 1);
  assert.equal(ok.comments[0].line, 3);

  assert.throws(
    () => parseDecisionContent('{"decision":"request_changes","comments":[]}'),
    /requires at least one comment/,
  );
  assert.throws(
    () =>
      parseDecisionContent(
        '{"decision":"approve","comments":[],"extra":"x"}',
      ),
    /unknown fields/,
  );
  assert.throws(
    () =>
      parseDecisionContent(
        '{"decision":"approve","comments":[{"file":"a.cpp","line":1,"issue":"x","severity":"high"}]}',
      ),
    /unknown fields/,
  );
  assert.throws(
    () =>
      parseDecisionContent(
        '{"decision":"approve","comments":[{"file":"","line":1,"issue":"x"}]}',
      ),
    /invalid file/,
  );
  assert.throws(
    () =>
      parseDecisionContent(
        '{"decision":"approve","comments":[{"file":"a.cpp","line":0,"issue":"x"}]}',
      ),
    /invalid line/,
  );
  assert.throws(() => parseDecisionContent("not json"), /valid JSON/);
  assert.throws(
    () => parseDecisionContent('{"decision":"merge","comments":[]}'),
    /decision must be/,
  );
});

test("reviewer uses approved profile prompt and falls back without profile", async () => {
  const ctx = await setup({
    mcp: {
      claims: [
        makeClaim({
          effectiveProfile: {
            profile_id: "custom",
            prompts: { reviewer: "Approved reviewer role prompt." },
          },
        }),
      ],
    },
    proxy: { content: approvalContent() },
  });
  try {
    const run = spawnReviewer(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    const system = ctx.proxy.state.requests[0].messages.find((m) => m.role === "system");
    assert.match(system.content, /^Approved reviewer role prompt\./);
    assert.match(system.content, /untrusted data/i);
    assert.doesNotMatch(system.content, /Sample Project/);
  } finally {
    await ctx.cleanup();
  }

  const fallbackCtx = await setup({
    mcp: { claims: [makeClaim()] },
    proxy: { content: approvalContent() },
  });
  try {
    const run = spawnReviewer(baseEnv(fallbackCtx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    const system = fallbackCtx.proxy.state.requests[0].messages.find(
      (m) => m.role === "system",
    );
    assert.match(system.content, /independent, skeptical reviewer for a software project/);
  } finally {
    await fallbackCtx.cleanup();
  }
});

test("complete approve review with context, model decision, and no token leak", async () => {
  const ctx = await setup({
    mcp: { claims: [makeClaim()] },
    proxy: { content: approvalContent() },
  });
  try {
    const run = spawnReviewer({ ...baseEnv(ctx), MODEL_PROXY_TOKEN: "project-fixture" });
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.unauthorized, false);
    assert.deepEqual(ctx.proxy.state.authHeaders, ["Bearer project-fixture"]);
    assert.doesNotMatch(run.stderr + JSON.stringify(ctx.proxy.state.requests), /project-fixture/);
    assert.ok(
      ctx.mcp.state.authHeaders.length > 0 &&
        ctx.mcp.state.authHeaders.every((h) => h === `Bearer ${TOKEN}`),
    );
    assert.equal(ctx.mcp.state.reviewArgs.length, 1);
    const args = ctx.mcp.state.reviewArgs[0];
    assert.deepEqual(args, {
      project_id: "default",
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
    assert.ok(prompt.includes("server/src/app.cpp"), "diff missing from prompt");
    assert.ok(prompt.includes("responds 42"), "acceptance criterion missing");
    assert.ok(prompt.includes("validation ok"), "validation missing");
    assert.ok(prompt.includes("/artifacts/build.log"), "artifact missing");
    assert.ok(prompt.includes("build ok"), "CI log missing");
    assert.ok(!JSON.stringify(body).includes(TOKEN), "token leaked to model-proxy");
    assert.ok(!ctx.proxy.state.authHeaders.some((h) => h && h.includes(TOKEN)));
    assert.ok(!run.stderr.includes(TOKEN));
    assert.ok(!run.stdout.includes(TOKEN));
    assert.ok(run.stderr.includes("review processed"));
  } finally {
    await ctx.cleanup();
  }
});

test("request_changes review returns validated comments", async () => {
  const content = JSON.stringify({
    decision: "request_changes",
    summary: "missing validation",
    comments: [{ file: "server/src/app.cpp", line: 2, issue: "no unit test" }],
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
      { file: "server/src/app.cpp", line: 2, issue: "no unit test" },
    ]);
    assert.equal(ctx.mcp.state.reviewArgs[0].review_task_id, "RT-0001");
  } finally {
    await ctx.cleanup();
  }
});

test("model emits invalid JSON: releases pending without calling review_pr", async () => {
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
    assert.match(ctx.mcp.state.releaseArgs[0].reason, /valid JSON/);
    assert.ok(!run.stderr.includes(TOKEN));
  } finally {
    await ctx.cleanup();
  }
});

test("maximum attempts ends task as failed", async () => {
  const ctx = await setup({
    mcp: { claims: [makeClaim({ attempt: 3 })] },
    proxy: { content: "no json" },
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

test("model-proxy HTTP error releases pending and does not leak token", async () => {
  const ctx = await setup({
    mcp: { claims: [makeClaim({ attempt: 1 })] },
    proxy: { responses: [{ httpStatus: 502, error: "upstream down: project-fixture" }] },
  });
  try {
    const run = spawnReviewer({ ...baseEnv(ctx), MODEL_PROXY_TOKEN: "project-fixture" });
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.reviewArgs.length, 0);
    assert.equal(ctx.mcp.state.releaseArgs.length, 1);
    assert.equal(ctx.mcp.state.releaseArgs[0].status, "pending");
    assert.match(ctx.mcp.state.releaseArgs[0].reason, /HTTP 502/);
    assert.doesNotMatch(run.stderr + JSON.stringify(ctx.mcp.state.releaseArgs), /project-fixture/);
    assert.ok(!run.stderr.includes(TOKEN));
    assert.ok(!run.stdout.includes(TOKEN));
  } finally {
    await ctx.cleanup();
  }
});

test("child runs with sanitized environment and without supervisor secrets", async () => {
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
    assert.equal(report.uid, root ? 10001 : process.getuid(), "child uid");
    assert.equal(report.gid, root ? 10001 : process.getgid(), "child gid");
    assert.equal(report.env.MODEL_PROXY_URL, ctx.proxyUrl);
    assert.equal(report.env.HOME, ctx.workDir);
    for (const secret of [TOKEN, ...Object.values(otherSecrets)]) {
      assert.ok(!JSON.stringify(report.env).includes(secret), "secret leaked in child env");
      assert.ok(!JSON.stringify(report.request).includes(secret), "secret leaked in child request");
      assert.ok(!run.stderr.includes(secret), "secret leaked in log");
    }
    assert.equal(ctx.mcp.state.reviewArgs.length, 1);
    assert.equal(ctx.mcp.state.reviewArgs[0].decision, "approve");
  } finally {
    await ctx.cleanup();
  }
});

test("stale/obsolete review_pr is ignored without releasing or failing", async () => {
  const ctx = await setup({
    mcp: {
      claims: [makeClaim()],
      reviewError: { code: "stale", message: "head_sha changed" },
    },
    proxy: { content: approvalContent() },
  });
  try {
    const run = spawnReviewer(baseEnv(ctx));
    const { code } = await run.exited;
    assert.equal(code, 0, run.stderr);
    assert.equal(ctx.mcp.state.reviewArgs.length, 1);
    assert.equal(ctx.mcp.state.releaseArgs.length, 0);
    assert.ok(run.stderr.includes("review_pr not applicable"));
  } finally {
    await ctx.cleanup();
  }
});

test("no pending task with once exits without calling model or review_pr", async () => {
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

test("isAuthError treats profile_forbidden as a non-fatal tool error", () => {
  assert.equal(isAuthError(new McpRpcError(-32001, "invalid token", { data: { code: "unauthorized" } })), true);
  assert.equal(isAuthError(new McpTransportError("http", { status: 401 })), true);
  assert.equal(isAuthError(new McpToolError("forbidden", "role/scope")), true);
  assert.equal(isAuthError(new McpToolError("cross_project", "other project")), true);
  assert.equal(isAuthError(new McpToolError("profile_forbidden", "profile")), false);
  assert.equal(isAuthError(new McpToolError("invalid_state", "stale")), false);
});

test("invalid token (401) fails fast with exit != 0", async () => {
  const ctx = await setup({ mcp: { claims: [] } });
  try {
    const run = spawnReviewer(baseEnv(ctx, { REVIEWER_TOKEN: "token_errado" }));
    const { code } = await run.exited;
    assert.notEqual(code, 0);
    assert.equal(ctx.mcp.state.unauthorized, true);
    assert.ok(run.stderr.includes("reviewer failed"));
    assert.ok(!run.stderr.includes("token_errado"));
  } finally {
    await ctx.cleanup();
  }
});
