import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";

import {
  loadConfig,
  normalizeModelProxyUrl,
  normalizeThinkingLevel,
  validateAgentId,
  validateProjectId,
} from "../src/config.js";
import {
  branchBundlePath,
  buildBranchName,
  checkoutIsUsable,
  commitAll,
  currentBranch,
  encodeBranchComponent,
  exportBranchBundle,
  prepareCheckout,
  validateBranch,
  worktreePath,
} from "../src/git.js";
import { buildSystemPrompt, extractAnswerText, truncateText } from "../src/prompt.js";
import { buildPrPayload, releaseLease } from "../src/pr.js";
import { McpToolError } from "../src/errors.js";
import {
  createSourceRepo,
  git,
  makeTempDir,
  makeTicket,
} from "./helpers.js";

const BASE_ENV = {
  PROJECT_ID: "default",
  WORKER_ID: "worker-1",
  AGENT_ID: "agent-1",
  ORCHESTRATOR_TOKEN: "wrk_test",
};

test("prompt: uses approved profile prompt/commands and generic defaults without game config", () => {
  const job = { ticket_id: "T-1", branch: "feat/t1", ticket: { title: "x" } };
  const fallback = buildSystemPrompt(job);
  assert.match(fallback, /implementation worker for a software project/);
  assert.doesNotMatch(fallback, /Sample Project/);

  const profile = {
    prompts: { worker: "Custom worker prompt for the project." },
    commands: {
      build: "make build",
      test: ["npm", "test"],
      lint: "npm run lint",
      ci: "make ci",
    },
  };
  const text = buildSystemPrompt(job, profile);
  assert.match(text, /^Custom worker prompt for the project\./);
  assert.match(text, /- build: make build/);
  assert.match(text, /- test: npm test/);
  assert.match(text, /- lint: npm run lint/);
  assert.match(text, /- ci: make ci/);
  assert.doesNotMatch(text, /Sample Project/);

  const stack = {
    mode: "compose",
    services: [
      { name: "db", role: "database" },
      { name: "web", role: "server" },
    ],
    endpoints: [
      {
        service: "db",
        host_env: "PROJECT_DB_HOST",
        port_env: "PROJECT_DB_PORT",
        port: 3306,
      },
    ],
  };
  const withStack = buildSystemPrompt(job, profile, stack);
  assert.match(withStack, /Project worker stack \(compose\): db \(database\), web \(server\)\./);
  assert.match(withStack, /PROJECT_DB_HOST provides its host name and PROJECT_DB_PORT provides port 3306/);
  assert.match(withStack, /platform owns the validator, agents and control plane/);
  const generic = buildSystemPrompt(
    job,
    profile,
    { mode: "generic", services: [], endpoints: [] },
  );
  assert.doesNotMatch(generic, /Project worker stack/);
});

test("config: loads defaults and normalizes proxy URL", () => {
  const cfg = loadConfig({ ...BASE_ENV });
  assert.equal(cfg.projectId, "default");
  assert.equal(cfg.agentId, "agent-1");
  assert.equal(cfg.mcpUrl, "http://orchestrator:8765/mcp");
  assert.equal(cfg.modelProxyUrl, "http://model-proxy:4000/v1");
  assert.equal(cfg.workspaceRoot, "/workspace");
  assert.equal(cfg.sharedRoot, "/workspace");
  assert.equal(cfg.dataDir, "/data");
  assert.equal(cfg.once, false);
  assert.equal(cfg.leaseSeconds, 300);
  assert.equal(cfg.childUid, 10001);
  assert.equal(cfg.childGid, 10001);
  assert.equal(cfg.baseBranch, "main");

  assert.equal(normalizeModelProxyUrl("http://proxy:4000"), "http://proxy:4000/v1");
  assert.equal(normalizeModelProxyUrl("http://proxy:4000/v1/"), "http://proxy:4000/v1");
  assert.equal(normalizeModelProxyUrl("http://proxy:4000/api/v1"), "http://proxy:4000/api/v1");
  assert.equal(normalizeModelProxyUrl("http://proxy:4000/api"), "http://proxy:4000/api/v1");
  assert.throws(() => normalizeModelProxyUrl("ftp://proxy:4000"), /http\/https/);
  assert.throws(() => normalizeModelProxyUrl("http://u:p@proxy:4000"), /credentials/);
  assert.throws(() => normalizeModelProxyUrl("http://proxy:4000/v1?x=1"), /query/);
});

test("config: rejects invalid inputs", () => {
  assert.throws(() => loadConfig({}), /PROJECT_ID/);
  assert.throws(() => loadConfig({ ...BASE_ENV, PROJECT_ID: "Uppercase" }), /PROJECT_ID/);
  assert.throws(() => loadConfig({ ...BASE_ENV, AGENT_ID: "a/b" }), /AGENT_ID/);
  assert.throws(() => loadConfig({ ...BASE_ENV, WORKER_ID: "" }), /WORKER_ID/);
  assert.throws(() => loadConfig({ ...BASE_ENV, WORKER_ONCE: "talvez" }), /boolean/);
  assert.throws(() => loadConfig({ ...BASE_ENV, WORKER_LEASE_SECONDS: "10" }), /range/);
  assert.throws(() => loadConfig({ ...BASE_ENV, WORKER_MAX_TURNS: "0" }), /range/);
  assert.throws(() => loadConfig({ ...BASE_ENV, WORKER_CHILD_UID: "0" }), /range/);
  assert.throws(() => loadConfig({ ...BASE_ENV, WORKER_TICKET_ID: "x".repeat(65) }), /exceeds/);
  assert.equal(validateProjectId("default-2"), "default-2");
  assert.equal(validateAgentId("agent_1").length, 7);
  assert.equal(normalizeThinkingLevel("HIGH"), "high");
  assert.equal(normalizeThinkingLevel("desconhecido"), "off");

  const custom = loadConfig({
    ...BASE_ENV,
    WORKER_ONCE: "yes",
    WORKER_TICKET_ID: "T-42",
    WORKER_LEASE_SECONDS: "60",
    WORKER_RENEW_INTERVAL_MS: "1000",
    WORKER_IDLE_POLL_MS: "25",
    WORKER_MCP_TIMEOUT_MS: "1500",
    WORKER_MAX_TURNS: "7",
    WORKER_WORKSPACE_ROOT: "/tmp/ws",
    WORKER_SHARED_ROOT: "/tmp/shared",
    WORKER_DATA_DIR: "/tmp/data",
    MODEL_PROXY_URL: "http://proxy:4000",
  });
  assert.equal(custom.once, true);
  assert.equal(custom.ticketId, "T-42");
  assert.equal(custom.leaseSeconds, 60);
  assert.equal(custom.renewIntervalMs, 1000);
  assert.equal(custom.idlePollMs, 25);
  assert.equal(custom.mcpTimeoutMs, 1500);
  assert.equal(custom.maxTurns, 7);
  assert.equal(custom.modelProxyUrl, "http://proxy:4000/v1");
  assert.equal(custom.workspaceRoot, "/tmp/ws");
  assert.equal(custom.sharedRoot, "/tmp/shared");
});

test("git: validates branches, prepares checkout and commits", async () => {
  assert.equal(buildBranchName("T-42/abc", 2), "feat/T-42-abc-attempt-2");
  assert.equal(buildBranchName("???", 1), "feat/ticket-attempt-1");
  assert.throws(() => validateBranch("main"));
  assert.throws(() => validateBranch("feat/a..b"));
  assert.throws(() => validateBranch("feat/a/"));
  assert.equal(validateBranch("feat/x-attempt-1"), "feat/x-attempt-1");
  assert.throws(() => worktreePath("/ws", "Uppercase", "agent-1"), /project_id/);
  assert.throws(() => worktreePath("/ws", "default", "../agent"), /agent_id/);

  const tmp = makeTempDir("git-unit-");
  try {
    const source = createSourceRepo(path.join(tmp, "source"));
    const workspace = path.join(tmp, "workspace");
    const home = path.join(tmp, "home");
    fs.mkdirSync(home, { recursive: true });

    const dest = await prepareCheckout({
      workspaceRoot: workspace,
      home,
      projectId: "default",
      agentId: "agent-1",
      sourceRepo: source,
      branch: "feat/T-1-attempt-1",
    });
    assert.equal(dest, worktreePath(workspace, "default", "agent-1"));
    assert.equal(await checkoutIsUsable(dest, home), true);
    assert.equal(await currentBranch({ cwd: dest, home }), "feat/T-1-attempt-1");

    fs.writeFileSync(path.join(dest, "hello.txt"), "content\n", "utf8");
    const head = await commitAll({
      cwd: dest,
      home,
      message: "Implement T-1: test",
    });
    assert.match(head, /^[0-9a-f]{40}$/);
    assert.equal(git(["rev-parse", "HEAD"], { cwd: dest }), head);
    assert.equal(git(["log", "-1", "--pretty=%s"], { cwd: dest }), "Implement T-1: test");
    assert.equal(
      git(["status", "--porcelain"], { cwd: dest }),
      "",
      "checkout should be clean after commit",
    );

    // Bundle exported to incoming/<project>/<encoded branch>.bundle,
    // atomic (rename) and readable by the infra group (0660).
    assert.equal(encodeBranchComponent("feat/T-1-attempt-1"), "feat%2FT-1-attempt-1");
    const bundle = await exportBranchBundle({
      workspaceRoot: workspace,
      projectId: "default",
      branch: "feat/T-1-attempt-1",
      cwd: dest,
      home,
    });
    assert.equal(bundle, branchBundlePath(workspace, "default", "feat/T-1-attempt-1"));
    assert.equal(path.basename(bundle), "feat%2FT-1-attempt-1.bundle");
    assert.equal(fs.lstatSync(bundle).isFile(), true);
    assert.equal(fs.lstatSync(bundle).mode & 0o777, 0o660);
    let heads = git(["bundle", "list-heads", bundle], { cwd: tmp });
    assert.match(
      heads,
      new RegExp(`^${head} refs/heads/feat/T-1-attempt-1$`, "m"),
    );

    fs.writeFileSync(path.join(dest, "hello.txt"), "v2\n", "utf8");
    const head2 = await commitAll({ cwd: dest, home, message: "second" });
    const bundle2 = await exportBranchBundle({
      workspaceRoot: workspace,
      projectId: "default",
      branch: "feat/T-1-attempt-1",
      cwd: dest,
      home,
    });
    assert.equal(bundle2, bundle);
    heads = git(["bundle", "list-heads", bundle], { cwd: tmp });
    assert.match(
      heads,
      new RegExp(`^${head2} refs/heads/feat/T-1-attempt-1$`, "m"),
    );
    const leftovers = fs
      .readdirSync(path.dirname(bundle))
      .filter((name) => name.endsWith(".tmp"));
    assert.deepEqual(leftovers, []);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

test("prompt: extracts assistant answer and truncates text", () => {
  const page = {
    items: [
      {
        id: 9,
        kind: "pi.assistant",
        model: [
          {
            role: "assistant",
            content: [{ type: "text", text: "Final worker answer" }],
          },
        ],
      },
      {
        id: 8,
        kind: "pi.assistant",
        model: [{ role: "assistant", content: "Another answer" }],
      },
    ],
  };
  assert.equal(extractAnswerText(page, 8), "Another answer");
  assert.equal(extractAnswerText(page, 9), "Final worker answer");
  assert.equal(extractAnswerText(page, 99), "Final worker answer");
  assert.equal(extractAnswerText({ items: [] }, 1), "");
  assert.equal(truncateText("a".repeat(20), 10, "..."), "aaaaaaa...");
  assert.equal(truncateText("short", 10), "short");
});

test("pr: payload, truncation and idempotent release by status", async () => {
  const payload = buildPrPayload(
    makeTicket({ title: "Title", description: "Ticket description" }),
    "Worker summary",
  );
  assert.equal(payload.title, "Title");
  assert.match(payload.description, /Ticket description/);
  assert.match(payload.description, /Worker summary/);
  const fallback = buildPrPayload({ title: "", description: "" });
  assert.equal(fallback.title, "Ticket implementation");
  assert.equal(fallback.description, "No description");

  let ticket = makeTicket({ ticket_id: "T-9", status: "in_review" });
  const calls = [];
  const mcp = {
    async callTool(name, args) {
      calls.push({ name, args });
      if (name === "release_lease") {
        throw new McpToolError("not_found", "lease missing");
      }
      if (name === "get_tickets") return [ticket];
      throw new Error(`unexpected tool ${name}`);
    },
  };
  const job = {
    project_id: "default",
    ticket_id: "T-9",
    branch: "feat/T-9-attempt-1",
    pr_id: "PR-0001",
  };
  const result = await releaseLease({
    mcp,
    job,
    finalStatus: "completed",
    note: "ok",
  });
  assert.equal(result.released, true);
  assert.equal(result.already, true);
  assert.equal(result.ticket_status, "in_review");
  assert.deepEqual(calls[1].args, {
    project_id: "default",
    filter: { id: "T-9" },
  });

  // Ticket in an incompatible state cannot be masked as released.
  ticket = makeTicket({ ticket_id: "T-9", status: "ready" });
  await assert.rejects(
    () =>
      releaseLease({
        mcp,
        job,
        finalStatus: "completed",
        note: "ok",
      }),
    (error) => error instanceof McpToolError && error.code === "not_found",
  );
});
