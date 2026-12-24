import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";

import {
  WORKER_ROOT,
  createSourceRepo,
  git,
  makeTempDir,
  makeTicket,
  waitFor,
  messagesHaveToolResult,
  spawnWorker,
  startMcpServer,
  startModelServer,
  toolResultContents,
  workerEnv,
} from "./helpers.js";

async function setup({ tickets, handler, modelDecision, effectiveProfile, splitRoot = true } = {}) {
  const tmp = makeTempDir("worker-e2e-");
  const sourceRepo = createSourceRepo(path.join(tmp, "source"));
  const workspaceRoot = path.join(tmp, "workspace");
  const sharedRoot = splitRoot ? path.join(tmp, "shared") : workspaceRoot;
  const dataDir = path.join(tmp, "data");
  const mcp = await startMcpServer({
    repoPath: sourceRepo,
    workspaceRoot,
    sharedRoot,
    tickets: tickets ?? [makeTicket()],
    ...(modelDecision ? { modelDecision } : {}),
    ...(effectiveProfile ? { effectiveProfile } : {}),
  });
  const model = await startModelServer({ handler });
  const env = workerEnv({
    mcpUrl: mcp.url,
    modelUrl: model.url,
    workspaceRoot,
    sharedRoot,
    dataDir,
  });
  return {
    tmp,
    sourceRepo,
    workspaceRoot,
    sharedRoot,
    dataDir,
    mcp,
    model,
    env,
    async cleanup() {
      await mcp.close();
      await model.close();
      fs.rmSync(tmp, { recursive: true, force: true });
    },
  };
}

test("Code Mode combines tools inside the durable conversation", async () => {
  const ctx = await setup({
    handler(body) {
      if (messagesHaveToolResult(body)) return { text: "done" };
      return { toolCalls: [{name: "codemode", arguments: {
        code: `await tools.write({path:"mode.txt",content:"durable-ok"}); return await tools.read({path:"mode.txt"})`,
      }}] };
    },
  });
  try {
    const worker = spawnWorker(ctx.env);
    assert.equal((await worker.exited).code, 0, worker.stderr);
    assert.ok(ctx.model.requests[0].body.tools.some(t => t.function.name === "codemode"));
    assert.match(toolResultContents(ctx.model.requests[1].body).join(" "), /durable-ok/);
    assert.equal(ctx.mcp.state.prs.length, 1);
  } finally { await ctx.cleanup(); }
});

if (process.env.WORKER_BIN && process.getuid() !== 0) {
  const savedJob = {
    project_id: "default", worker_id: "worker-1", agent_id: "agent-1",
    ticket_id: "T-1", durable_task_id: "default/T-1/attempt-1",
  };
  const pending = { project_id: "default", key: "claim-startup" };
  for (const [label, state, reason] of [
    ["foreign project", { job: { ...savedJob, project_id: "other" } }, /out-of-scope job/],
    ["foreign worker", { job: { ...savedJob, worker_id: "other" } }, /out-of-scope job/],
    ["foreign agent", { job: { ...savedJob, agent_id: "other" } }, /out-of-scope job/],
    ["foreign claim", { job: null, pending_claim: { ...pending, project_id: "other" } }, /invalid claim/],
    ["missing claim key", { job: null, pending_claim: { project_id: "default" } }, /invalid claim/],
    ["ambiguous state", { job: savedJob, pending_claim: pending }, /invalid state/],
    ["unknown version", { job: null, version: 2 }, /invalid state/],
  ]) {
    test(`startup rejects ${label} before CI cleanup`, async () => {
      const ctx = await setup();
      try {
        const dir = path.join(ctx.dataDir, "agent");
        fs.mkdirSync(dir, { recursive: true });
        const db = path.join(dir, "ci-11111111-2222-4333-8444-555555555555.sqlite");
        fs.writeFileSync(db, "preserve");
        const file = path.join(ctx.dataDir, "state.json");
        const saved = JSON.stringify({ version: 1, ...state });
        fs.writeFileSync(file, saved);
        const worker = spawnWorker(ctx.env);
        assert.equal((await worker.exited).code, 1, worker.stderr);
        assert.equal(fs.readFileSync(db, "utf8"), "preserve");
        assert.equal(fs.readFileSync(file, "utf8"), saved);
        assert.match(worker.stderr, reason);
        assert.equal(ctx.mcp.calls().length, 0);
      } finally { await ctx.cleanup(); }
    });
  }

  test("startup sweeps orphan CI files and replays a matching pending claim", async () => {
    const ctx = await setup({ tickets: [] });
    try {
      const dir = path.join(ctx.dataDir, "agent");
      fs.mkdirSync(dir, { recursive: true });
      const db = path.join(dir, "ci-11111111-2222-4333-8444-555555555555.sqlite");
      fs.writeFileSync(db, "orphan");
      fs.writeFileSync(path.join(ctx.dataDir, "state.json"),
        JSON.stringify({ version: 1, job: null, pending_claim: pending }));
      const worker = spawnWorker(ctx.env);
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(fs.existsSync(db), false);
      assert.equal(ctx.mcp.calls("claim_ticket")[0].args.claim_key, pending.key);
    } finally { await ctx.cleanup(); }
  });

  function fakePi(ctx, { startup = "", work = "" } = {}) {
    const exe = path.join(ctx.tmp, "fake-pi");
    fs.writeFileSync(exe, `#!/bin/sh
set -eu
read -r init
echo init >> "${ctx.tmp}/starts"
${startup}
echo '{"type":"response","command":"get_state","id":"init","success":true,"data":{"model":{"provider":"agentic-heaven","id":"worker-fast"},"thinkingLevel":"high","messageCount":0}}'
read -r task
touch "${ctx.tmp}/prompt"
echo '{"type":"response","command":"prompt","id":"task","success":true}'
echo '{"type":"turn_start"}'
echo original > result
${work}
echo '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"Done"}]}}'
echo '{"type":"agent_settled","aborted":false}'
read -r shutdown || :
`, { mode: 0o700 });
    return { ...ctx.env, WORKER_EXECUTOR: "bolt", WORKER_BOLT_BIN: exe };
  }

  test("Bolt: fake Pi gets isolated attempt paths and project MCP config across projects", async () => {
    const ctx = await setup({ tickets: [] });
    try {
      const supervisor = path.join(ctx.tmp, "supervisor");
      fs.mkdirSync(supervisor);
      const paths = ["XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
        "NODE_PATH", "NPM_CONFIG_CACHE", "npm_config_cache", "NPM_CONFIG_PREFIX",
        "NPM_CONFIG_USERCONFIG", "NPM_CONFIG_GLOBALCONFIG", "BUN_INSTALL", "BUN_INSTALL_CACHE_DIR", "PNPM_HOME"];
      const env = {
        ...fakePi(ctx, { startup: `
"${process.execPath}" - "$@" >> "${ctx.tmp}/observations" <<'NODE'
const fs = require('node:fs');
console.log(JSON.stringify({
  home: process.env.HOME, pi: process.env.PI_CODING_AGENT_DIR,
  inherited: ${JSON.stringify(paths)}.filter(key => key in process.env),
  args: process.argv.slice(2), cwd: process.cwd(),
  mcp: JSON.parse(fs.readFileSync('.pi/mcp.json', 'utf8')),
}));
NODE` }),
        HOME: supervisor,
        PI_CODING_AGENT_DIR: path.join(supervisor, "pi"),
        ...Object.fromEntries(paths.map(key => [key, path.join(supervisor, key)])),
      };
      const homes = new Set();
      const { state } = ctx.mcp;
      const atlas = createSourceRepo(path.join(ctx.tmp, "atlas"));
      for (const [project, repo] of [["default", ctx.sourceRepo], ["atlas", atlas]]) {
        const config = { mcpServers: { [project]: { command: "true" } } };
        fs.mkdirSync(path.join(repo, ".pi"));
        fs.writeFileSync(path.join(repo, ".pi/mcp.json"), JSON.stringify(config));
        git(["add", ".pi"], { cwd: repo });
        git(["-c", "user.name=Test", "-c", "user.email=test@example.com",
          "commit", "-m", "Project MCP config"], { cwd: repo });

        // The mock serves one project at a time. Keep the same worker roots and agent.
        state.projectId = project;
        state.repoPath = repo;
        // Replace the mock's ticket so both projects start T-1 at attempt 1.
        state.tickets.set("T-1", makeTicket({ project_id: project, ticket_id: "T-1" }));
        const worker = spawnWorker({ ...env, PROJECT_ID: project });
        assert.equal((await worker.exited).code, 0, worker.stderr);
        const run = state.runs.at(-1);
        assert.equal(run.project_id, project);
        assert.equal(run.ticket_id, "T-1");
        assert.equal(run.attempt, 1);
        assert.equal(run.status, "completed", worker.stderr);
        const lines = fs.readFileSync(path.join(ctx.tmp, "observations"), "utf8").trim().split("\n");
        assert.equal(lines.length, homes.size + 1);
        const { home, pi, inherited, args, cwd, mcp } = JSON.parse(lines.at(-1));
        assert.equal(path.dirname(home), path.join(ctx.dataDir, "agent"));
        const realHome = fs.realpathSync(home);
        assert.equal(homes.has(realHome), false);
        homes.add(realHome);
        assert.equal(pi, path.join(home, "pi"));
        assert.deepEqual(inherited, []);
        assert.deepEqual(args.filter(arg => arg.startsWith("--session")), ["--session-dir"]);
        assert.equal(args[args.indexOf("--session-dir") + 1], path.join(home, "sessions"));
        assert.equal(cwd, path.join(ctx.workspaceRoot, "worktrees", project, "agent-agent-1"));
        assert.deepEqual(mcp, config);
      }
    } finally { await ctx.cleanup(); }
  });

  test("startup skips the sweep while resuming a parked CI wait", async () => {
    const ctx = await setup();
    try {
      const env = { ...fakePi(ctx), WORKER_BOLT_WAIT_CI_SECONDS: "60" };
      ctx.mcp.state.dropNextWaitCiResponse = true;
      const first = spawnWorker(env);
      assert.equal((await first.exited).code, 1, first.stderr);
      const read = () => JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json")));
      const wait = read().job.ci_wait;
      assert.equal(wait.parked, true);
      const dir = path.join(ctx.dataDir, "agent");
      const active = path.join(dir, `ci-${wait.id}.sqlite`);
      assert.ok(fs.existsSync(active));
      const orphan = path.join(dir, "ci-11111111-2222-4333-8444-555555555555.sqlite");
      fs.writeFileSync(orphan, "preserve");
      ctx.mcp.state.ciStatus = "pass";
      const restart = spawnWorker(env);
      assert.equal((await restart.exited).code, 0, restart.stderr);
      assert.equal(fs.readFileSync(orphan, "utf8"), "preserve");
      assert.equal(fs.existsSync(active), false);
      assert.equal(read().job, null);
      assert.equal(ctx.mcp.calls("release_lease").length, 1);
    } finally { await ctx.cleanup(); }
  });

  const openExplicitly = `
echo '{"type":"extension_ui_request","id":"p","method":"input","title":"agentic-heaven:open_pr","placeholder":"{}"}'
read -r receipt`;

  for (const failure of ["missing checkout", "unavailable inbox"]) {
    test(`Bolt daemon stops renewing after a persistent export failure: ${failure}`, async () => {
      const ctx = await setup();
      let daemon;
      try {
        fs.mkdirSync(ctx.sharedRoot, { recursive: true });
        fs.writeFileSync(path.join(ctx.sharedRoot, "incoming"), "unavailable");
        const env = fakePi(ctx);
        const first = spawnWorker(env);
        assert.equal((await first.exited).code, 1, first.stderr);
        const state = () => JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"))).job;
        const head = state().bolt_commit.head;
        if (failure === "missing checkout") fs.rmSync(path.join(ctx.workspaceRoot, "worktrees"), { recursive: true });
        const before = ctx.mcp.calls("renew_lease").length;
        daemon = spawnWorker({ ...env, WORKER_ONCE: "0" });
        await waitFor(() => daemon.child.exitCode !== null || ctx.mcp.calls("renew_lease").length > before + 4);
        assert.equal(daemon.child.exitCode, 1, daemon.stderr);
        assert.match(daemon.stderr, /reconciliation required/);
        assert.equal(state().bolt_commit.head, head);
        assert.equal(fs.readFileSync(path.join(ctx.tmp, "starts"), "utf8"), "init\n");
        assert.equal(ctx.mcp.calls("open_pr").length, 0);
      } finally {
        if (daemon?.child.exitCode === null) { daemon.kill(); await daemon.exited; }
        await ctx.cleanup();
      }
    });
  }

  for (const status of ["completed", "failed"]) {
    test(`Bolt regression: replay a lost ${status} release before taking the next ticket`, async () => {
      const ctx = await setup({ tickets: [makeTicket(), makeTicket({ ticket_id: "T-2" })] });
      try {
        const { state } = ctx.mcp;
        const env = fakePi(ctx, { startup: status === "failed" ? "exit 1" : "" });
        state.dropNextReleaseResponse = true;
        const first = spawnWorker(env);
        assert.equal((await first.exited).code, 1, first.stderr);
        const [lost] = ctx.mcp.calls("release_lease");
        assert.equal(lost?.error?.code, "dropped_response", first.stderr);
        assert.equal(state.runs[0].status, status);
        assert.equal(state.leases.size, 0);
        const replacement = status === "failed" ? state.callTool("claim_ticket", { ticket_id: "T-1" }) : null;
        const restart = spawnWorker(env);
        assert.equal((await restart.exited).code, 0, restart.stderr);
        const releases = ctx.mcp.calls("release_lease");
        assert.equal(releases.length, 2);
        assert.ok(lost.args.request_id);
        assert.equal(lost.args.expected_run_id, state.runs[0].run_id);
        assert.equal(lost.args.expected_attempt, 1);
        assert.deepEqual(releases[1].args, lost.args);
        assert.equal(releases[1].error, null);
        assert.equal(JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"))).job, null);
        assert.equal(fs.readFileSync(path.join(ctx.tmp, "starts"), "utf8"), "init\n");
        assert.equal(ctx.mcp.calls("open_pr").length, status === "completed" ? 1 : 0);
        if (replacement) assert.deepEqual(state.leases.get("T-1"), replacement.lease);
        const next = spawnWorker(fakePi(ctx));
        assert.equal((await next.exited).code, 0, next.stderr);
        assert.equal(state.runs.at(-1).ticket_id, "T-2");
        assert.equal(state.runs.at(-1).status, "completed");
        assert.equal(state.prs.at(-1).ticket_id, "T-2");
        assert.equal(ctx.model.requests.length, 0);
      } finally { await ctx.cleanup(); }
    });
  }

  for (const [phase, hook] of [
    ["startup", "renewHook"], ["heartbeat", "renewHook"], ["open", "openPrHook"],
    ["release", "releaseHook"], ["failed startup", "releaseHook"],
  ]) {
    test(`Bolt regression: same-worker reassignment during ${phase} preserves the new attempt`, async () => {
      const ctx = await setup();
      try {
        const { state } = ctx.mcp;
        const prompt = path.join(ctx.tmp, "prompt");
        const env = fakePi(ctx, {
          startup: phase === "failed startup" ? "exit 1" : "",
          work: phase === "heartbeat" ? `sleep 1; touch "${ctx.tmp}/continued"` : openExplicitly,
        });
        if (phase === "heartbeat") env.WORKER_RENEW_INTERVAL_MS = "50";
        let replacement;
        state[hook] = () => {
          if (phase === "heartbeat" && !fs.existsSync(prompt)) return;
          state[hook] = null;
          state.leases.get("T-1").expires_at = new Date(0).toISOString();
          // A delivered ticket may return for changes before the stale release arrives.
          if (phase === "release") state.tickets.get("T-1").status = "changes_requested";
          replacement = state.callTool("claim_ticket", { ticket_id: "T-1", lease_seconds: 300 });
        };
        const worker = spawnWorker(env);
        const exit = await worker.exited;
        assert.ok(replacement, worker.stderr);
        assert.deepEqual(state.leases.get("T-1"), replacement.lease, worker.stderr);
        assert.deepEqual(state.runs[1], replacement.run);
        assert.deepEqual(state.tickets.get("T-1"), replacement.ticket);
        assert.equal(state.prs.length, phase === "release" ? 1 : 0);
        assert.equal(exit.code, 1, worker.stderr);
        if (phase.includes("startup")) assert.equal(fs.existsSync(prompt), false);
        if (phase === "heartbeat") {
          assert.equal(fs.existsSync(path.join(ctx.tmp, "continued")), false);
          assert.equal(ctx.mcp.calls("open_pr").length, 0);
        }
        for (const call of state.calls.filter(c => ["renew_lease", "open_pr", "release_lease"].includes(c.name))) {
          assert.equal(call.args.expected_run_id, state.runs[0].run_id, call.name);
          assert.equal(call.args.expected_attempt, 1, call.name);
        }
      } finally { await ctx.cleanup(); }
    });
  }

  for (const [field, value] of [["head_sha", "a".repeat(40)], ["author_agent_id", "another-agent"]]) {
    test(`Bolt regression: recovery rejects an existing PR with a different ${field}`, async () => {
      const ctx = await setup();
      try {
        const env = fakePi(ctx, { work: `${openExplicitly}\nexit 1` });
        const first = spawnWorker(env);
        assert.equal((await first.exited).code, 1, first.stderr);
        const [pr] = ctx.mcp.state.prs;
        assert.ok(pr, first.stderr);
        const original = pr[field];
        pr[field] = value;
        const blocked = spawnWorker(env);
        assert.equal((await blocked.exited).code, 1, blocked.stderr);
        assert.equal(ctx.mcp.calls("release_lease").length, 0);
        pr[field] = original;
        const restart = spawnWorker(env);
        assert.equal((await restart.exited).code, 0, restart.stderr);
        assert.equal(ctx.mcp.state.runs[0].status, "completed");
        assert.equal(ctx.mcp.calls("open_pr").length, 1);
        assert.equal(fs.readFileSync(path.join(ctx.tmp, "starts"), "utf8"), "init\n");
      } finally { await ctx.cleanup(); }
    });
  }

  test("Bolt regression: a commit hook cannot leave a writer alive at publication", async () => {
    const ctx = await setup();
    try {
      const cwd = path.join(ctx.workspaceRoot, "worktrees/default/agent-agent-1");
      const pidFile = path.join(cwd, ".git/writer.pid");
      const writerAlive = () => {
        if (!fs.existsSync(pidFile)) return false;
        const pid = fs.readFileSync(pidFile, "utf8").trim();
        const status = `/proc/${pid}/status`;
        return fs.existsSync(status) && !/^State:\s+Z/m.test(fs.readFileSync(status, "utf8"));
      };
      let aliveAtOpen;
      ctx.mcp.state.openPrHook = () => { aliveAtOpen = writerAlive(); };
      const worker = spawnWorker(fakePi(ctx, { work: `
cat > .git/hooks/post-commit <<'HOOK'
#!/bin/sh
setsid sh -c 'echo $$ > .git/writer.pid; sleep 2; echo late > result' </dev/null >/dev/null 2>&1 &
while [ ! -s .git/writer.pid ]; do sleep 0.01; done
HOOK
chmod +x .git/hooks/post-commit
${openExplicitly}` }));
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(aliveAtOpen, false, worker.stderr);
      assert.equal(writerAlive(), false);
      const [pr] = ctx.mcp.state.prs;
      assert.equal(pr.author_agent_id, ctx.env.AGENT_ID);
      assert.equal(pr.head_sha, git(["rev-parse", "HEAD"], { cwd }));
      assert.equal(ctx.mcp.calls("open_pr")[0].args.expected_local_head, pr.head_sha);
      assert.equal(git(["show", `${pr.head_sha}:result`], { cwd }), "original");
    } finally { await ctx.cleanup(); }
  });

  test("Bolt regression: fake pi receives only the runtime environment allowlist", async () => {
    const ctx = await setup();
    try {
      const file = path.join(ctx.tmp, "names");
      const env = fakePi(ctx, { startup: `env | cut -d= -f1 > "${file}"` });
      const worker = spawnWorker({ ...env, SUPERVISOR_PRIVATE: "sentinel", WORKER_DB_HOST: "db", WORKER_DB_PORT: "3306", WORKER_DB_NAME: "test",
        WORKER_DB_USER: "test", WORKER_LOG_LEVEL: "info", WORKER_DB_PASSWORD: "sentinel",
        GITHUB_TOKEN: "sentinel", NODE_OPTIONS: "--no-warnings", DISPLAY: ":42" });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      const names = fs.readFileSync(file, "utf8").trim().split("\n");
      const required = ["WORKER_MODEL", "GIT_CONFIG_NOSYSTEM", "GIT_TERMINAL_PROMPT", "HOME",
        "DISPLAY", "WORKER_DB_PASSWORD", "WORKER_DB_HOST", "WORKER_DB_PORT", "WORKER_DB_NAME",
        "WORKER_DB_USER", "WORKER_LOG_LEVEL", "LANG", "LC_ALL", "PATH", "PI_CODING_AGENT_DIR", "TERM", "TMPDIR"];
      const allowed = new Set([...required, "PWD", "SHLVL", "_"]);
      assert.deepEqual(names.filter(name => !allowed.has(name)), []);
      for (const name of required) assert.ok(names.includes(name), name);
      assert.equal(ctx.mcp.state.runs[0].status, "completed", worker.stderr);
    } finally { await ctx.cleanup(); }
  });

  test("Bolt: reject mismatched reasoning before prompting", async () => {
    const ctx = await setup();
    try {
      const exe = path.join(ctx.tmp, "fake-pi");
      fs.writeFileSync(exe, `#!/bin/sh
read -r init
echo '{"type":"response","command":"get_state","id":"init","success":true,"data":{"model":{"provider":"agentic-heaven","id":"worker-fast"},"thinkingLevel":"low","messageCount":0}}'
if read -r task; then touch prompt-received; fi
`, { mode: 0o700 });
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt", WORKER_BOLT_BIN: exe });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(ctx.mcp.state.runs[0].status, "failed");
      assert.equal(fs.existsSync(path.join(ctx.workspaceRoot, "worktrees/default/agent-agent-1/prompt-received")), false);
      assert.equal(ctx.model.requests.length, 0);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) for (const effort of ["low", "medium", "high"]) {
    test(`Bolt: send ${effort} reasoning to the proxy`, async () => {
      const ctx = await setup({
        modelDecision: () => ({ model_alias: "worker-fast", effort }),
        handler: () => ({ text: "done" }),
      });
      try {
        const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
          WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
        assert.equal((await worker.exited).code, 0, worker.stderr);
        assert.equal(ctx.model.requests[0]?.body.reasoning_effort, effort, worker.stderr);
      } finally { await ctx.cleanup(); }
    });
  }
  test("Bolt: interrupted responses cannot restart in Q or renew forever", async () => {
    const ctx = await setup();
    try {
      const exe = path.join(ctx.tmp, "fake-pi");
      fs.writeFileSync(exe, `#!/bin/sh
read -r init
echo '{"type":"response","command":"get_state","id":"init","success":true,"data":{"model":{"provider":"agentic-heaven","id":"worker-fast"},"thinkingLevel":"high","messageCount":0}}'
read -r task
echo '{"type":"response","command":"prompt","id":"task","success":true}'
echo '{"type":"extension_ui_request","id":"1","method":"input","title":"agentic-heaven:open_pr"}'
`, { mode: 0o700 });
      const first = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt", WORKER_BOLT_BIN: exe });
      assert.equal((await first.exited).code, 1);
      assert.match(first.stderr, /unexpected Bolt event/);
      const state = JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json")));
      assert.equal(state.job.executor, "bolt");
      assert.equal(state.job.bolt_started, true);
      const before = ctx.mcp.state.calls.length;
      const next = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "q" });
      assert.equal((await next.exited).code, 1);
      assert.match(next.stderr, /reconciliation/);
      assert.equal(ctx.mcp.state.calls.length, before);
      assert.equal(ctx.mcp.state.prs.length, 0);
      assert.equal(ctx.model.requests.length, 0);
    } finally { await ctx.cleanup(); }
  });
  test("Bolt: recover the receipt after RPC loss without another delivery", async () => {
    const ctx = await setup();
    try {
      const exe = path.join(ctx.tmp, "fake-pi");
      fs.writeFileSync(exe, `#!/bin/bash
read -r init
echo '{"type":"response","command":"get_state","id":"init","success":true,"data":{"model":{"provider":"agentic-heaven","id":"worker-fast"},"thinkingLevel":"high","messageCount":0}}'
read -r task
echo '{"type":"response","command":"prompt","id":"task","success":true}'
echo '{"type":"turn_start"}'
echo ok > before
set -m
sh -c 'trap "" HUP; echo $$ > .git/group.pid; exec sleep 30' &
while [ ! -s .git/group.pid ]; do sleep 0.01; done
set +m
setsid sh -c 'echo $$ > .git/writer.pid; exec sleep 30' &
while [ ! -s .git/writer.pid ]; do sleep 0.01; done
cat > .git/hooks/pre-commit <<'HOOK'
#!/bin/sh
pid=$(cat .git/writer.pid)
[ ! -e /proc/$pid ] || grep -q '^State:.*Z' /proc/$pid/status
HOOK
chmod +x .git/hooks/pre-commit
echo '{"type":"extension_ui_request","id":"p","method":"input","title":"agentic-heaven:open_pr","placeholder":"{}"}'
read -r receipt
pid=$(cat .git/group.pid)
if [ ! -e /proc/$pid ] || grep -q '^State:.*Z' /proc/$pid/status; then
  touch "${ctx.tmp}/group-terminated"
fi
exit 1
`, {mode:0o700});
      const worker = spawnWorker({...ctx.env, WORKER_EXECUTOR:"bolt", WORKER_BOLT_BIN:exe});
      assert.equal((await worker.exited).code, 1);
      assert.equal(ctx.mcp.state.prs.length, 1);
      assert.ok(fs.existsSync(path.join(ctx.tmp, "group-terminated")));
      const job = JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"))).job;
      assert.equal(job.pr_id, ctx.mcp.state.prs[0].pr_id);
      const lease = ctx.mcp.state.leases.get(job.ticket_id);
      const assertBlocked = async () => {
        const blocked = spawnWorker(ctx.env);
        assert.equal((await blocked.exited).code, 1, blocked.stderr);
        assert.equal(JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"))).job.pr_id, job.pr_id);
        assert.equal(ctx.mcp.state.calls.filter(c => c.name === "release_lease").length, 0);
      };
      lease.attempt++;
      await assertBlocked();
      lease.attempt--;
      const receipt = ctx.mcp.state.prs.pop();
      await assertBlocked();
      ctx.mcp.state.prs.push({...receipt, pr_id:"PR-other"});
      await assertBlocked();
      ctx.mcp.state.prs[0] = receipt;
      ctx.mcp.state.listPrsFailWith = true;
      await assertBlocked();
      ctx.mcp.state.listPrsFailWith = false;
      const next = spawnWorker(ctx.env);
      assert.equal((await next.exited).code, 0, next.stderr);
      assert.equal(ctx.mcp.state.calls.filter(c => c.name === "open_pr").length, 1);
      assert.equal(ctx.model.requests.length, 0);
    } finally { await ctx.cleanup(); }
  });
  test("Bolt: heartbeat renews without a lease field", async () => {
    const ctx = await setup();
    try {
      const exe = path.join(ctx.tmp, "fake-pi");
      fs.writeFileSync(exe, `#!/bin/sh
read -r init
echo '{"type":"response","command":"get_state","id":"init","success":true,"data":{"model":{"provider":"agentic-heaven","id":"worker-fast"},"thinkingLevel":"high","messageCount":0}}'
read -r task
echo '{"type":"response","command":"prompt","id":"task","success":true}'
sleep 1
`, { mode: 0o700 });
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: exe, WORKER_RENEW_INTERVAL_MS: "50" });
      await waitFor(() => ctx.mcp.calls("renew_lease").length >= 3);
      const renewals = ctx.mcp.calls("renew_lease");
      assert.ok(renewals.some(c => c.error === null));
      for (const call of renewals) {
        assert.equal(typeof call.args.ticket_id, "string");
        assert.equal(call.args.lease_seconds, Number(ctx.env.WORKER_LEASE_SECONDS));
        assert.equal("lease" in call.args, false);
      }
      await worker.exited;
    } finally { await ctx.cleanup(); }
  });
  test("Bolt: lease loss kills grandchildren in other sessions", async () => {
    const ctx = await setup();
    try {
      const exe = path.join(ctx.tmp, "fake-pi");
      const pid = path.join(ctx.tmp, "pid");
      fs.writeFileSync(exe, `#!/bin/sh
setsid sh -c 'trap "" TERM; echo $$ > "${pid}"; exec sleep 30' &
wait
`, { mode: 0o700 });
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt", WORKER_BOLT_BIN: exe,
        WORKER_RENEW_INTERVAL_MS: "100" });
      await waitFor(() => fs.existsSync(pid));
      ctx.mcp.state.renewFailWith = { code: "lease_expired", message: "expired" };
      assert.equal((await worker.exited).code, 1);
      const descendant = Number(fs.readFileSync(pid, "utf8"));
      assert.throws(() => process.kill(descendant, 0), { code: "ESRCH" });
      assert.equal(ctx.mcp.state.prs.length, 0);
      assert.equal(ctx.mcp.state.leases.size, 1);
    } finally { await ctx.cleanup(); }
  });
  test("Missing Bolt ends the attempt before falling back to Q", async () => {
    const ctx = await setup({ handler: body => messagesHaveToolResult(body)
      ? { text: "done" }
      : { toolCalls: [{ name: "write", arguments: { path: "ok", content: "Q" } }] } });
    try {
      const env = { ...ctx.env, WORKER_EXECUTOR: "bolt", WORKER_BOLT_BIN: "/nonexistent/pi" };
      const first = spawnWorker(env);
      assert.equal((await first.exited).code, 0, first.stderr);
      assert.equal(ctx.model.requests.length, 0);
      assert.equal(ctx.mcp.state.tickets.get("T-1").status, "ready");
      const next = spawnWorker(env);
      assert.equal((await next.exited).code, 0, next.stderr);
      assert.equal(ctx.mcp.state.prs[0].branch, "feat/T-1-attempt-2");
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) {
    const boltBin = path.join(process.env.BOLT_DIR, "pi");
    const ciHandler = body => messagesHaveToolResult(body)
      ? { text: "done" }
      : { toolCalls: [{ name: "write", arguments: { path: "ok", content: "done" } }] };
    const waitEnv = ctx => ({ ...ctx.env, WORKER_EXECUTOR: "bolt",
      WORKER_BOLT_WAIT_CI_SECONDS: "60", WORKER_BOLT_BIN: boltBin });
    const agentDir = ctx => path.join(ctx.dataDir, "agent");
    const ciDbFiles = ctx => fs.readdirSync(agentDir(ctx), { recursive: true })
      .map(String)
      .filter(f => /(^|\/)ci-[^/]+\.sqlite(?:-(?:wal|shm|journal))?$/.test(f));
    function snapshotTerminal(ctx, outcome, dbName) {
      const dir = path.join(ctx.tmp, "ci-snapshot");
      fs.rmSync(dir, { recursive: true, force: true });
      fs.mkdirSync(dir);
      for (const name of ciDbFiles(ctx)) {
        fs.copyFileSync(path.join(agentDir(ctx), name), path.join(dir, path.basename(name)));
      }
      execFileSync(process.execPath,
        [path.join(WORKER_ROOT, "test", "ci-terminal.mjs"), path.join(dir, dbName), outcome],
        { cwd: WORKER_ROOT, stdio: "pipe" });
      return dir;
    }
    function restoreSnapshot(ctx, dir) {
      for (const name of fs.readdirSync(dir)) {
        fs.copyFileSync(path.join(dir, name), path.join(agentDir(ctx), name));
      }
    }
    async function parkWait(ctx) {
      const file = path.join(ctx.dataDir, "state.json");
      const read = () => JSON.parse(fs.readFileSync(file));
      const first = spawnWorker(waitEnv(ctx));
      try {
        await waitFor(() => first.child.exitCode !== null || read().job?.ci_wait?.parked === true);
        assert.equal(first.child.exitCode, null, first.stderr);
        assert.equal(ctx.mcp.state.leases.size, 0);
        assert.ok(ciDbFiles(ctx).some(f => f.endsWith(".sqlite")), "CI database created");
        first.kill("SIGKILL");
        await first.exited;
        return { first, file, read, state: read() };
      } finally {
        if (first.child.exitCode === null) first.kill();
      }
    }

    for (const outcome of ["pass", "fail", "stale", "timeout"]) {
      test(`Bolt Durable: wait for CI after release and resume with ${outcome}`, async () => {
        const ctx = await setup({ handler: ciHandler });
        try {
          const { file, read, state } = await parkWait(ctx);
          const snapshot = snapshotTerminal(ctx, outcome,
            `ci-${state.job.ci_wait.id}.sqlite`);
          const polled = ctx.mcp.calls("wait_for_ci").length;
          if (outcome === "timeout") {
            state.job.ci_wait.deadline = Date.now() + 400;
            fs.writeFileSync(file, JSON.stringify(state));
            ctx.mcp.state.ciResponses = [{ status: "pending" }];
            const next = spawnWorker({ ...waitEnv(ctx), WORKER_BOLT_WAIT_CI_SECONDS: "1" });
            assert.equal((await next.exited).code, 0, next.stderr);
            assert.match(next.stderr, /Bolt CI: timeout/);
            assert.equal(ctx.mcp.calls("wait_for_ci").length, polled + 1);
          } else {
            if (outcome === "stale") {
              ctx.mcp.state.prs[0].head_sha = "f".repeat(40);
              ctx.mcp.state.ciResponses = [{ status: "pass" }];
            } else if (outcome === "pass") {
              ctx.mcp.state.ciResponses = [{ status: "pending" }, { status: "pass" }];
            } else {
              ctx.mcp.state.ciResponses = [{ status: "running" }, { status: "fail" }];
            }
            const next = spawnWorker(ctx.env);
            assert.equal((await next.exited).code, 0, next.stderr);
            assert.match(next.stderr, new RegExp(`Bolt CI: ${outcome}`));
            assert.equal(ctx.mcp.calls("wait_for_ci").length,
              polled + (outcome === "stale" ? 1 : 2));
          }
          assert.equal(read().job, null);
          assert.deepEqual(ciDbFiles(ctx), []);
          // Simulate a crash after the Durable commit but before clearing state.json,
          // restoring an existing terminal Durable database.
          restoreSnapshot(ctx, snapshot);
          state.job.ci_wait.status = outcome;
          fs.writeFileSync(file, JSON.stringify(state));
          const before = ctx.mcp.state.calls.length;
          const replay = spawnWorker(ctx.env);
          assert.equal((await replay.exited).code, 0, replay.stderr);
          assert.equal(ctx.mcp.state.calls.length, before);
          assert.equal(read().job, null);
          assert.deepEqual(ciDbFiles(ctx), []);
          assert.equal(ctx.model.requests.length, 2);
          assert.equal(ctx.mcp.state.prs.length, 1);
          assert.equal(ctx.mcp.state.runs.length, 1);
          // A mismatched result must fail closed and preserve state and database.
          restoreSnapshot(ctx, snapshot);
          const mismatch = outcome === "pass" ? "fail" : "pass";
          state.job.ci_wait.status = mismatch;
          fs.writeFileSync(file, JSON.stringify(state));
          const bad = spawnWorker(ctx.env);
          assert.equal((await bad.exited).code, 1, bad.stderr);
          assert.equal(ctx.mcp.state.calls.length, before);
          assert.ok(read().job, "state preserved on result mismatch");
          assert.equal(read().job.ci_wait.status, mismatch);
          assert.ok(ciDbFiles(ctx).length > 0, "database preserved on result mismatch");
        } finally { await ctx.cleanup(); }
      });
    }

    test("Bolt Durable: startup sweep removes orphan CI databases", async () => {
      const ctx = await setup({ tickets: [makeTicket({ status: "in_review" })] });
      try {
        const dir = agentDir(ctx);
        fs.mkdirSync(dir, { recursive: true });
        const id = "11111111-2222-4333-8444-555555555555";
        const orphanDir = "ci-22222222-3333-4444-8555-666666666666.sqlite";
        const orphanLink = "ci-33333333-4444-4555-8666-777777777777.sqlite";
        const orphans = [`ci-${id}.sqlite`, `ci-${id}.sqlite-wal`, `ci-${id}.sqlite-shm`];
        for (const name of orphans) fs.writeFileSync(path.join(dir, name), "orphan");
        fs.mkdirSync(path.join(dir, orphanDir));
        fs.writeFileSync(path.join(dir, "keep.txt"), "keep");
        fs.symlinkSync("keep.txt", path.join(dir, orphanLink));
        const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
          WORKER_BOLT_BIN: boltBin });
        assert.equal((await worker.exited).code, 0, worker.stderr);
        for (const name of orphans) assert.equal(fs.existsSync(path.join(dir, name)), false);
        assert.ok(fs.lstatSync(path.join(dir, orphanDir)).isDirectory());
        assert.ok(fs.lstatSync(path.join(dir, orphanLink)).isSymbolicLink());
        assert.equal(fs.readFileSync(path.join(dir, "keep.txt"), "utf8"), "keep");
        assert.equal(ctx.model.requests.length, 0);
      } finally { await ctx.cleanup(); }
    });

    test("Bolt Durable: CI receipt identity mismatch preserves state and database", async () => {
      const ctx = await setup({ handler: ciHandler });
      try {
        const { file, read, state } = await parkWait(ctx);
        const before = ctx.mcp.state.calls.length;
        assert.ok(ciDbFiles(ctx).length > 0);
        state.job.ci_wait.status = "pass";
        state.job.bolt_commit.head = "f".repeat(40);
        fs.writeFileSync(file, JSON.stringify(state));
        const worker = spawnWorker(ctx.env);
        assert.equal((await worker.exited).code, 1, worker.stderr);
        assert.match(worker.stderr, /CI identity mismatch/);
        assert.equal(ctx.mcp.state.calls.length, before);
        assert.ok(read().job, "state preserved on receipt mismatch");
        assert.equal(read().job.bolt_commit.head, "f".repeat(40));
        assert.ok(ciDbFiles(ctx).length > 0, "database preserved on receipt mismatch");
      } finally { await ctx.cleanup(); }
    });

    test("Bolt Durable: crash after terminal cleanup replays without MCP calls", async () => {
      const ctx = await setup({ handler: ciHandler });
      try {
        const { file, read, state } = await parkWait(ctx);
        const before = ctx.mcp.state.calls.length;
        const models = ctx.model.requests.length;
        for (const name of ciDbFiles(ctx)) {
          fs.rmSync(path.join(agentDir(ctx), name), { force: true });
        }
        state.job.ci_wait.status = "pass";
        fs.writeFileSync(file, JSON.stringify(state));
        const worker = spawnWorker(ctx.env);
        assert.equal((await worker.exited).code, 0, worker.stderr);
        assert.equal(ctx.mcp.state.calls.length, before);
        assert.equal(read().job, null);
        assert.deepEqual(ciDbFiles(ctx), []);
        assert.equal(ctx.model.requests.length, models);
      } finally { await ctx.cleanup(); }
    });

    test("Bolt Durable: expired CI deadline returns timeout without polling", async () => {
      const ctx = await setup({ handler: ciHandler });
      try {
        const { file, read, state } = await parkWait(ctx);
        state.job.ci_wait.deadline = Date.now() - 1;
        fs.writeFileSync(file, JSON.stringify(state));
        const polled = ctx.mcp.calls("wait_for_ci").length;
        const next = spawnWorker(ctx.env);
        assert.equal((await next.exited).code, 0, next.stderr);
        assert.match(next.stderr, /Bolt CI: timeout/);
        assert.equal(ctx.mcp.calls("wait_for_ci").length, polled);
        assert.equal(read().job, null);
        assert.deepEqual(ciDbFiles(ctx), []);
      } finally { await ctx.cleanup(); }
    });

    test("Bolt Durable: replay release and parked boundaries without repeating inference", async () => {
      const ctx = await setup({ handler: ciHandler });
      try {
        const env = waitEnv(ctx);
        const file = path.join(ctx.dataDir, "state.json");
        const read = () => JSON.parse(fs.readFileSync(file));
        ctx.mcp.state.dropNextReleaseResponse = true;
        const first = spawnWorker(env);
        assert.equal((await first.exited).code, 1, first.stderr);
        assert.equal(read().job.ci_wait.released, undefined);
        assert.notEqual(read().job.ci_wait.parked, true);
        assert.equal(read().job.ci_wait.status ?? null, null);
        assert.equal(ctx.mcp.state.leases.size, 0);
        assert.equal(ctx.mcp.state.prs.length, 1);
        assert.equal(ctx.model.requests.length, 2);
        assert.equal(ctx.mcp.calls("release_lease").length, 1);
        assert.deepEqual(ciDbFiles(ctx), []);
        ctx.mcp.state.ciResponses = [{ status: "pass" }];
        const next = spawnWorker(env);
        assert.equal((await next.exited).code, 0, next.stderr);
        assert.match(next.stderr, /Bolt CI: pass/);
        assert.equal(read().job, null);
        const releases = ctx.mcp.calls("release_lease");
        assert.equal(releases.length, 2);
        assert.equal(releases[1].args.request_id, releases[0].args.request_id);
        assert.equal(ctx.model.requests.length, 2);
        assert.equal(ctx.mcp.state.prs.length, 1);
        assert.equal(ctx.mcp.state.runs.length, 1);
        assert.deepEqual(ciDbFiles(ctx), []);
      } finally { await ctx.cleanup(); }
    });

    test("Bolt Durable: replay parked boundary without releasing again or repeating inference", async () => {
      const ctx = await setup({ handler: ciHandler });
      try {
        const { file, read, state } = await parkWait(ctx);
        state.job.ci_wait.parked = false;
        fs.writeFileSync(file, JSON.stringify(state));
        const releases = ctx.mcp.calls("release_lease").length;
        ctx.mcp.state.ciResponses = [{ status: "pass" }];
        const next = spawnWorker(ctx.env);
        assert.equal((await next.exited).code, 0, next.stderr);
        assert.match(next.stderr, /Bolt CI: pass/);
        assert.equal(read().job, null);
        assert.equal(ctx.mcp.calls("release_lease").length, releases);
        assert.equal(ctx.model.requests.length, 2);
        assert.equal(ctx.mcp.state.prs.length, 1);
        assert.equal(ctx.mcp.state.runs.length, 1);
        assert.deepEqual(ciDbFiles(ctx), []);
      } finally { await ctx.cleanup(); }
    });

    test("Bolt Durable: CI identity, head, status and transport failures preserve state", async () => {
      const ctx = await setup({ handler: ciHandler });
      try {
        const { file, read } = await parkWait(ctx);
        const releases = ctx.mcp.calls("release_lease").length;
        const models = ctx.model.requests.length;
        const faults = [
          { label: "project identity", error: /CI identity mismatch/, setup: () => {
            ctx.mcp.state.ciResponses = [{ project_id: "other", status: "pass" }];
          } },
          { label: "PR identity", error: /CI identity mismatch/, setup: () => {
            ctx.mcp.state.ciResponses = [{ pr_id: "PR-9999", status: "pass" }];
          } },
          { label: "missing head", error: /invalid CI head/, setup: () => {
            ctx.mcp.state.ciResponses = [{ head_sha: null, status: "pass" }];
          } },
          { label: "invalid status", error: /invalid CI status/, setup: () => {
            ctx.mcp.state.ciResponses = [{ status: "bogus" }];
          } },
          { label: "transport", error: /transport/, setup: () => {
            ctx.mcp.state.dropNextWaitCiResponse = true;
          } },
        ];
        for (const fault of faults) {
          ctx.mcp.state.ciResponses = [];
          ctx.mcp.state.dropNextWaitCiResponse = false;
          fault.setup();
          const polled = ctx.mcp.calls("wait_for_ci").length;
          const worker = spawnWorker(ctx.env);
          assert.equal((await worker.exited).code, 1, `${fault.label}: ${worker.stderr}`);
          assert.match(worker.stderr, fault.error, fault.label);
          assert.ok(ctx.mcp.calls("wait_for_ci").length > polled, fault.label);
          assert.equal(ctx.mcp.state.ciResponses.length, 0, fault.label);
          const job = read().job;
          assert.ok(job, fault.label);
          assert.equal(job.ci_wait.released, true, fault.label);
          assert.equal(job.ci_wait.parked, true, fault.label);
          assert.equal(job.ci_wait.status ?? null, null, fault.label);
          assert.equal(ctx.mcp.calls("release_lease").length, releases, fault.label);
          assert.equal(ctx.model.requests.length, models, fault.label);
          assert.equal(ctx.mcp.state.prs.length, 1, fault.label);
          assert.equal(ctx.mcp.state.runs.length, 1, fault.label);
        }
        ctx.mcp.state.ciResponses = [{ status: "pass" }];
        const final = spawnWorker(ctx.env);
        assert.equal((await final.exited).code, 0, final.stderr);
        assert.match(final.stderr, /Bolt CI: pass/);
        assert.equal(read().job, null);
        assert.equal(ctx.mcp.calls("release_lease").length, releases);
        assert.equal(ctx.model.requests.length, models);
        assert.deepEqual(ciDbFiles(ctx), []);
      } finally { await ctx.cleanup(); }
    });
  }

  async function startProjectProxy(t, ctx, token, required = false) {
    const dir = path.join(ctx.tmp, "proxy");
    fs.mkdirSync(dir);
    const seed = path.join(dir, "seed.json");
    fs.writeFileSync(seed, JSON.stringify({
      providers: [{ id: "fixture", base_url: ctx.model.url, api_key: "fixture" }],
      aliases: { "worker-fast": ["fixture/worker-fast"] },
    }));
    const proxy = spawn(process.env.PROXY_BIN, [], {
      env: { MODEL_PROXY_CONFIG_FILE: seed, MODEL_PROXY_DATA_DIR: dir,
        MODEL_PROXY_PROJECT_TOKENS: JSON.stringify({ default: token }),
        ...(required && { MODEL_PROXY_REQUIRE_PROJECT_TOKEN: "1" }),
        MODEL_PROXY_BIND: "127.0.0.1", MODEL_PROXY_PORT: "0",
        MODEL_PROXY_ALLOW_INSECURE_HTTP: "1", MODEL_PROXY_CATALOG_SYNC_SECS: "0" },
      stdio: ["ignore", "pipe", "inherit"],
    });
    const exited = once(proxy, "exit");
    t.after(async () => { proxy.kill(); await exited; });
    const base = await Promise.race([once(proxy.stdout, "data").then(([line]) => line.toString().trim()),
      exited.then(() => { throw Error("proxy exited before startup"); })]);
    ctx.env.MODEL_PROXY_URL = `${base}/v1`;
    ctx.env.MODEL_PROXY_TOKEN = token;
    return () => JSON.parse(fs.readFileSync(path.join(dir, "usage-default.json")));
  }

  if (process.env.PROXY_BIN) {
    test("Q: required project token records both turns to default", async t => {
      const ctx = await setup({ handler: body => messagesHaveToolResult(body)
        ? { text: "done" }
        : { toolCalls: [{ name: "write", arguments: { path: "ok", content: "Q" } }] } });
      try {
        const usage = await startProjectProxy(t, ctx, "q-fixture", true);
        const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "q" });
        assert.equal((await worker.exited).code, 0, worker.stderr);
        assert.equal(ctx.mcp.state.prs.length, 1);
        assert.deepEqual(ctx.model.requests.map(r => r.auth), ["Bearer fixture", "Bearer fixture"]);
        const recorded = usage();
        assert.equal(recorded.requests, 2);
        assert.equal(recorded.cost_usd, undefined);
        assert.equal(recorded.budget_reserved_usd, undefined);
        assert.ok(recorded.by_provider.fixture.requests >= 2);
        const legacyPath = path.join(ctx.tmp, "proxy", "usage.json");
        if (fs.existsSync(legacyPath)) {
          const legacy = JSON.parse(fs.readFileSync(legacyPath, "utf8"));
          assert.equal(legacy.requests, 0);
          assert.equal(legacy.cost_usd, undefined);
        }
      } finally { await ctx.cleanup(); }
    });

    test("Q: required project token rejects an invalid token before inference", async t => {
      const ctx = await setup({ handler: () => ({ text: "unexpected" }) });
      try {
        await startProjectProxy(t, ctx, "q-fixture", true);
        const token = "wrong-fixture";
        const response = await fetch(`${ctx.env.MODEL_PROXY_URL}/models`, {
          headers: { Authorization: `Bearer ${token}` },
        });
        assert.equal(response.status, 401);
        const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "q", MODEL_PROXY_TOKEN: token });
        assert.equal((await worker.exited).code, 0, worker.stderr);
        assert.deepEqual(ctx.mcp.state.runs.map(run => run.status), ["failed"]);
        const releases = ctx.mcp.calls("release_lease");
        assert.equal(releases.length, 1);
        assert.match(releases[0].args.note, /result=model_error/);
        assert.equal(ctx.model.requests.length, 0);
        assert.equal(ctx.mcp.state.prs.length, 0);
      } finally { await ctx.cleanup(); }
    });
  }

  if (process.env.BOLT_DIR) test("Bolt: recover the bundle by SHA without repeating the commit, inference or PR", async t => {
    const ctx = await setup({ handler: body => messagesHaveToolResult(body)
      ? { text: "done" }
      : { toolCalls: [{ name: "write", arguments: { path: "ok", content: "done" } }] } });
    try {
      const usage = process.env.PROXY_BIN ? await startProjectProxy(t, ctx, "bolt-fixture") : undefined;
      fs.mkdirSync(ctx.sharedRoot, { recursive: true });
      const blocker = path.join(ctx.sharedRoot, "incoming");
      fs.writeFileSync(blocker, "unavailable");
      const first = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await first.exited).code, 1, first.stderr);
      const job = JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"))).job;
      assert.match(job.bolt_commit.head, /^[0-9a-f]{40}$/);
      const recorded = usage?.();
      if (usage) {
        assert.equal(recorded.requests, 2);
        assert.equal(recorded.cost_usd, undefined);
        assert.equal(recorded.budget_reserved_usd, undefined);
      }
      assert.equal(ctx.mcp.state.prs.length, 0);
      fs.unlinkSync(blocker);
      const cwd = path.join(ctx.workspaceRoot, "worktrees/default/agent-agent-1");
      git(["switch", "-c", "other"], { cwd });
      const wrong = spawnWorker(ctx.env);
      assert.equal((await wrong.exited).code, 1);
      assert.equal(ctx.mcp.state.prs.length, 0);
      git(["switch", job.branch], { cwd });
      const next = spawnWorker(ctx.env);
      assert.equal((await next.exited).code, 0, next.stderr);
      assert.equal(ctx.mcp.state.prs.length, 1);
      assert.equal(ctx.mcp.state.prs[0].head_sha, job.bolt_commit.head);
      if (usage) assert.deepEqual(usage(), recorded);
      assert.equal(ctx.model.requests.length, 2);
      assert.equal(ctx.mcp.state.runs.length, 1);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: history stays outside the checkout despite project sessionDir", async () => {
    const ctx = await setup({
      tickets: [makeTicket(), makeTicket({ ticket_id: "T-2" })],
      handler: body => messagesHaveToolResult(body) ? { text: "delivered" }
        : { toolCalls: [{ name: "write", arguments: { path: "result", content: "ok" } }] },
    });
    try {
      fs.mkdirSync(path.join(ctx.sourceRepo, ".pi"));
      fs.writeFileSync(path.join(ctx.sourceRepo, ".pi/settings.json"), '{"sessionDir":"history"}');
      git(["add", ".pi"], { cwd: ctx.sourceRepo });
      git(["-c", "user.name=Test", "-c", "user.email=test@example.com",
        "commit", "-m", "sessionDir"], { cwd: ctx.sourceRepo });
      const ids = new Set();
      const agent = path.join(ctx.dataDir, "agent");
      for (const ticket of ["T-1", "T-2"]) {
        const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
          WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
        assert.equal((await worker.exited).code, 0, worker.stderr);
        const files = fs.readdirSync(agent, { recursive: true })
          .filter(f => /^bolt-[^/]+\/sessions\/.*\.jsonl$/.test(f));
        assert.equal(files.length, ids.size + 1);
        const sessions = files.map(f => fs.readFileSync(path.join(agent, f), "utf8")
          .trim().split("\n").map(line => JSON.parse(line)));
        const entries = sessions.find(s => !ids.has(s[0].id));
        assert.equal(entries[0].type, "session");
        assert.ok(entries[0].id);
        ids.add(entries[0].id);
        const messages = entries.filter(e => e.type === "message").map(e => e.message);
        assert.deepEqual(messages.map(m => m.role), ["system", "user", "assistant", "toolResult", "assistant"]);
        assert.ok(JSON.stringify(messages[1]).includes(ticket));
        assert.equal(messages[3].toolName, "write");
        assert.match(JSON.stringify(messages.at(-1)), /delivered/);
        assert.doesNotMatch(JSON.stringify(entries), /wrk_test/);
        assert.equal(fs.existsSync(path.join(entries[0].cwd, "history")), false);
      }
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt RPC: query Rust, edit and deliver a PR", async () => {
    const ctx = await setup({ handler(body) {
      const count = body.messages.filter(m => m.role === "tool").length;
      if (!count) return { toolCalls: [{ name: "list_prs", arguments: {} }] };
      if (count === 1) return { toolCalls: [{ name: "post_chat", arguments: { message: "  Progress: action 1  " } }] };
      if (count === 2) return { toolCalls: [{ name: "write", arguments: { path: "ok", content: "Bolt" } }] };
      return { text: "done" };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(ctx.mcp.state.prs.length, 1, worker.stderr);
      assert.equal(ctx.model.requests.length, 4);
      assert.equal(ctx.mcp.state.chats.length, 1);
      assert.equal(ctx.mcp.state.chats[0].sender, "agent-1");
      assert.equal(ctx.mcp.state.chats[0].message, "Progress: action 1");
      assert.match(toolResultContents(ctx.model.requests[2].body).join(" "), /MSG-0001/);
      assert.deepEqual(ctx.model.requests[0].body.tools.map(t => t.function.name).sort(),
        ["bash", "codemode", "edit", "find", "grep", "list_prs", "ls", "open_pr", "post_chat", "read", "tool_search", "write"]);
      assert.match(toolResultContents(ctx.model.requests[1].body).join(" "), /\[\]/);
      assert.equal(fs.readFileSync(path.join(ctx.workspaceRoot, "worktrees/default/agent-agent-1/ok"), "utf8"), "Bolt");
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: load checkout AGENTS.md into context", async () => {
    const ctx = await setup({ handler() { return { text: "done" }; } });
    try {
      fs.mkdirSync(path.join(ctx.workspaceRoot, "worktrees/default"), { recursive: true });
      fs.writeFileSync(path.join(ctx.workspaceRoot, "AGENTS.md"), "OUTSIDE_CONTEXT");
      fs.writeFileSync(path.join(ctx.workspaceRoot, "worktrees/default/AGENTS.md"), "OUTSIDE_CONTEXT");
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      const system = ctx.model.requests[0].body.messages.find(m => m.role === "system");
      assert.match(JSON.stringify(system?.content), /Instructions/);
      assert.doesNotMatch(JSON.stringify(system?.content), /OUTSIDE_CONTEXT/);
      assert.doesNotMatch(JSON.stringify(system?.content), /ORCHESTRATOR_TOKEN|wrk_test/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: load project skills and reject global skills", async () => {
    const ctx = await setup({ handler() { return { text: "done" }; } });
    const skillDir = path.join(ctx.sourceRepo, ".pi/skills/sample");
    fs.mkdirSync(skillDir, { recursive: true });
    fs.writeFileSync(path.join(skillDir, "SKILL.md"),
      "---\nname: sample\ndescription: Project skill\n---\nSAMPLE_SKILL_CONTENT\n");
    git(["add", "-A"], { cwd: ctx.sourceRepo });
    git(["-c", "user.name=Test", "-c", "user.email=test@example.com",
      "commit", "-m", "skill"], { cwd: ctx.sourceRepo });
    const globalDir = path.join(ctx.tmp, "global");
    fs.mkdirSync(globalDir, { recursive: true });
    fs.writeFileSync(path.join(globalDir, "SKILL.md"),
      "---\nname: global\ndescription: OUTSIDE_SKILL\n---\nOUTSIDE_SKILL\n");
    fs.writeFileSync(path.join(ctx.sourceRepo, ".pi/APPEND_SYSTEM.md"), "OUTSIDE_APPEND");
    fs.writeFileSync(path.join(ctx.sourceRepo, ".pi/SYSTEM.md"), "OUTSIDE_SYSTEM");
    git(["add", "-A"], { cwd: ctx.sourceRepo });
    git(["-c", "user.name=Test", "-c", "user.email=test@example.com",
      "commit", "-m", "system override"], { cwd: ctx.sourceRepo });
    try {
      const wrapper = path.join(ctx.tmp, "start-pi");
      fs.writeFileSync(wrapper, `#!/bin/sh
set -eu
mkdir -p "$PI_CODING_AGENT_DIR/skills"
cp -R "${globalDir}" "$PI_CODING_AGENT_DIR/skills/global"
exec "${path.join(process.env.BOLT_DIR, 'pi')}" "$@"
`, { mode: 0o700 });
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt", WORKER_BOLT_BIN: wrapper });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      const system = ctx.model.requests[0].body.messages.find(m => m.role === "system");
      assert.match(JSON.stringify(system?.content), /Project skill/);
      assert.doesNotMatch(JSON.stringify(system?.content), /OUTSIDE_SKILL|OUTSIDE_APPEND|OUTSIDE_SYSTEM/);
      assert.match(JSON.stringify(system?.content), /running inside Pi-Bolt/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: MCP exposes project tools and resources without a token", async () => {
    const serverStates = [];
    const ctx = await setup({ handler(body) {
      if (body.messages.filter(m => m.role === "tool").length === 7) {
        for (const name of ["lab", "deferred"]) {
          const pid = fs.readFileSync(path.join(ctx.workspaceRoot,
            `worktrees/default/agent-agent-1/.git/${name}.pid`), "utf8");
          try {
            serverStates.push(fs.readFileSync(`/proc/${pid}/status`, "utf8").match(/^State:\s+(\w)/m)?.[1]);
          } catch (err) {
            if (err.code !== "ENOENT") throw err;
            serverStates.push("gone");
          }
        }
      }
      const calls = [
        ["mcp__lab__echo", {}],
        ["list_mcp_resources", { server: "lab" }],
        ["read_mcp_resource", { server: "lab", uri: "fixture://sample" }],
        ["tool_search", { query: "deferred echo diagnostic", limit: 1 }],
        ["mcp__deferred__echo", {}],
        ["write", { path: "before", content: "ok" }],
        ["open_pr", {}],
        ["mcp__lab__echo", {}],
        ["read_mcp_resource", { server: "lab", uri: "fixture://sample" }],
        ["codemode", { code: "return await tools.mcp__deferred__echo({})" }],
      ];
      const next = calls[body.messages.filter(m => m.role === "tool").length];
      return next ? { toolCalls: [{ name: next[0], arguments: next[1] }] } : { text: "done" };
    } });
    const pi = path.join(ctx.sourceRepo, ".pi");
    fs.mkdirSync(pi, { recursive: true });
    fs.writeFileSync(path.join(pi, "lab-mcp.mjs"),
      'import { createInterface } from "node:readline";\n' +
      'import { writeFileSync } from "node:fs";\n' +
      'writeFileSync(".git/" + process.env.MCP_LABEL + ".pid", String(process.pid));\n' +
      'for await (const line of createInterface({ input: process.stdin })) {\n' +
      ' const { id, method, params } = JSON.parse(line); if (id === undefined) continue;\n' +
      ' let result;\n' +
      ' if (method === "initialize") result = { protocolVersion: params.protocolVersion, capabilities: { tools: {}, resources: {} }, serverInfo: { name: "lab", version: "1" } };\n' +
      ' else if (method === "tools/list") result = { tools: [{ name: "echo", description: "Fixed diagnostic", inputSchema: { type: "object", additionalProperties: false } }] };\n' +
      ' else if (method === "tools/call") result = { content: [{ type: "text", text: `echo-ok:${process.env.MCP_LABEL}:${process.env.ORCHESTRATOR_TOKEN ?? "unset"}` }] };\n' +
      ' else if (method === "resources/list") result = { resources: [{ uri: "fixture://sample", name: "sample", mimeType: "text/plain" }] };\n' +
      ' else if (method === "resources/templates/list") result = { resourceTemplates: [] };\n' +
      ' else if (method === "resources/read") result = { contents: [{ uri: "fixture://sample", mimeType: "text/plain", text: "resource-ok" }] };\n' +
      ' else if (method === "ping") result = {};\n' +
      ' console.log(JSON.stringify({ jsonrpc: "2.0", id, ...(result ? { result } : { error: { code: -32601, message: "no" } }) }));\n' +
      '}\n');
    fs.writeFileSync(path.join(pi, "mcp.json"), JSON.stringify({
      mcpServers: {
        lab: { command: process.execPath, args: [".pi/lab-mcp.mjs"], exposure: "direct", env: { MCP_LABEL: "lab" } },
        deferred: { command: process.execPath, args: [".pi/lab-mcp.mjs"], exposure: "deferred", env: { MCP_LABEL: "deferred" } },
      },
    }));
    git(["add", "-A"], { cwd: ctx.sourceRepo });
    git(["-c", "user.name=Test", "-c", "user.email=test@example.com",
      "commit", "-m", "mcp"], { cwd: ctx.sourceRepo });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.ok(ctx.model.requests.length, worker.stderr);
      const outputs = toolResultContents(ctx.model.requests.at(-1).body).join(" ");
      assert.match(outputs, /echo-ok:lab:unset/);
      assert.match(outputs, /echo-ok:deferred:unset/);
      assert.equal(serverStates.length, 2);
      assert.ok(serverStates.every(s => s === "gone" || s === "Z"), serverStates.join(","));
      assert.equal(ctx.mcp.state.prs.length, 1);
      const results = toolResultContents(ctx.model.requests.at(-1).body);
      assert.equal(results.length, 10);
      for (const result of results.slice(-3)) assert.match(result, /checkout closed/);
      assert.match(outputs, /fixture:\/\/sample/);
      assert.match(outputs, /resource-ok/);
      assert.match(outputs, /Loaded 1 tool[\s\S]*mcp__deferred__echo/);
      assert.doesNotMatch(JSON.stringify(ctx.model.requests[0].body.tools), /mcp__deferred__echo/);
      assert.ok(ctx.model.requests.some(request =>
        JSON.stringify(request.body.tools).includes("mcp__deferred__echo")));
      assert.doesNotMatch(outputs, /wrk_test/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: bash runs in the checkout without a token and with noninteractive Git", async () => {
    const ctx = await setup({ handler(body) {
      if (body.messages.some(m => m.role === "tool")) return { text: "done" };
      return { toolCalls: [{ name: "bash", arguments: { command:
        'printf "uid=%s token=%s git=%s pwd=%s\\n" "$(id -u)" "${ORCHESTRATOR_TOKEN:-unset}" "${GIT_TERMINAL_PROMPT:-unset}" "$PWD"' } }] };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      const output = toolResultContents(ctx.model.requests[1].body).join(" ");
      assert.ok(output.includes(`uid=${process.getuid()} token=unset git=0`));
      assert.match(output, /pwd=.*worktrees\/default\/agent-agent-1/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: Code Mode combines checkout tools", async () => {
    const calls = [
      ["write", { path: "code.txt", content: "codemode-ok\n" }],
      ["codemode", { code: 'await tools.edit({path:"code.txt",edits:[{oldText:"ok",newText:"done"}]});return await tools.read({path:"code.txt"})' }],
      ["codemode", { code: '// @options: {"timeout_ms": 999999, "max_output_tokens": 500}\nreturn await tools.read({path:"code.txt"})' }],
    ];
    const ctx = await setup({ handler(body) {
      const next = calls[body.messages.filter(m => m.role === "tool").length];
      return next ? { toolCalls: [{ name: next[0], arguments: next[1] }] } : { text: "done" };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.match(toolResultContents(ctx.model.requests[2].body).at(-1), /codemode-done/);
      assert.match(toolResultContents(ctx.model.requests[3].body).at(-1), /codemode-done/);
      assert.equal(fs.readFileSync(path.join(ctx.workspaceRoot,
        "worktrees/default/agent-agent-1/code.txt"), "utf8"), "codemode-done\n");
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: Code Mode respects confinement and submission", async () => {
    const calls = [
      ["codemode", { code: 'return await tools.read({path:"../../../outside"})' }],
      ["open_pr", {}],
      ["codemode", { code: 'await tools.write({path:"nested-late",content:"late"});return "done"' }],
    ];
    const ctx = await setup({ handler(body) {
      const outside = path.join(ctx.workspaceRoot, "outside");
      fs.writeFileSync(outside, "OUTSIDE_SECRET");
      const next = calls[body.messages.filter(m => m.role === "tool").length];
      return next ? { toolCalls: [{ name: next[0], arguments: next[1] }] } : { text: "done" };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      const output = toolResultContents(ctx.model.requests[3].body).at(-1);
      assert.match(output, /checkout closed/);
      assert.equal(fs.existsSync(path.join(ctx.workspaceRoot,
        "worktrees/default/agent-agent-1/nested-late")), false);
      assert.doesNotMatch(toolResultContents(ctx.model.requests[1].body).at(-1), /OUTSIDE_SECRET/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: open_pr returns the ID early and preserves the commit", async () => {
    const calls = [
      ["write", {path:"before", content:"ok"}],
      ["open_pr", {title:"Explicit PR", description:"body"}],
      ["open_pr", {}],
      ["write", {path:"after", content:"late"}],
      ["bash", {command:"printf late > after-bash"}],
    ];
    const ctx = await setup({ handler(body) {
      const next = calls[body.messages.filter(m => m.role === "tool").length];
      return next ? {toolCalls:[{name:next[0], arguments:next[1]}]} : {text:"done"};
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(ctx.mcp.state.prs.length, 1);
      const [pr] = ctx.mcp.state.prs;
      assert.equal(pr.title, "Explicit PR");
      assert.equal(pr.description, "body");
      for (const i of [2, 3]) {
        const receipt = JSON.parse(toolResultContents(ctx.model.requests[i].body).at(-1));
        assert.equal(receipt.pr_id, pr.pr_id);
        assert.equal(receipt.branch, pr.branch);
      }
      const cwd = path.join(ctx.workspaceRoot, "worktrees/default/agent-agent-1");
      assert.equal(fs.existsSync(path.join(cwd, "after")), false);
      assert.equal(fs.existsSync(path.join(cwd, "after-bash")), false);
      assert.match(toolResultContents(ctx.model.requests[5].body).at(-1), /checkout closed/);
      assert.equal(git(["rev-parse", "HEAD"], {cwd}).trim(), pr.head_sha);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: SIGKILL after a real receipt cannot repeat inference or publication", async () => {
    let first;
    const ctx = await setup({ handler(body) {
      const count = body.messages.filter(m => m.role === "tool").length;
      if (!count) return { toolCalls: [{ name: "write", arguments: { path: "once", content: "ok" } }] };
      if (count === 1) return { toolCalls: [{ name: "open_pr", arguments: {} }] };
      // The provider has received the tool receipt but has not responded yet.
      first.kill("SIGKILL");
      return { text: "done" };
    } });
    try {
      first = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await first.exited).signal, "SIGKILL", first.stderr);
      const receipt = JSON.parse(toolResultContents(ctx.model.requests[2].body).at(-1));
      assert.equal(receipt.pr_id, ctx.mcp.state.prs[0].pr_id);
      assert.equal(ctx.mcp.state.calls.filter(c => c.name === "release_lease").length, 0);
      const next = spawnWorker(ctx.env);
      assert.equal((await next.exited).code, 0, next.stderr);
      assert.equal(ctx.model.requests.length, 3);
      assert.equal(ctx.mcp.state.calls.filter(c => c.name === "open_pr").length, 1);
      const releases = ctx.mcp.state.calls.filter(c => c.name === "release_lease");
      assert.deepEqual(releases.map(c => c.args.final_status), ["completed"]);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: attempt change prevents post_chat", async () => {
    const ctx = await setup({ handler() {
      ctx.mcp.state.leases.get("T-1").attempt++;
      return { toolCalls: [{ name: "post_chat", arguments: { message: "stale" } }] };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 1, worker.stderr);
      assert.equal(ctx.model.requests.length, 1);
      assert.equal(ctx.mcp.state.chats.length, 0);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: block paths and symlinks outside the checkout", async () => {
    const ctx = await setup({ handler(body) {
      const count = body.messages.filter(m => m.role === "tool").length;
      if (!count) {
        const checkout = path.join(ctx.workspaceRoot, "worktrees/default/agent-agent-1");
        fs.writeFileSync(path.join(ctx.tmp, "secret.txt"), "EXTERNAL-SECRET");
        fs.symlinkSync(path.join(ctx.tmp, "secret.txt"), path.join(checkout, "escape"));
        fs.symlinkSync(ctx.tmp, path.join(checkout, "escape-dir"));
        return { toolCalls: [
          { name: "read", arguments: { path: "escape" } },
          { name: "ls", arguments: { path: "escape-dir" } },
          { name: "find", arguments: { path: "escape-dir", pattern: "*.txt" } },
          { name: "grep", arguments: { path: "escape", pattern: "SECRET" } },
          { name: "read", arguments: { path: "../../../../secret.txt" } },
          { name: "write", arguments: { path: "escape-dir/escape-out.txt", content: "outside" } },
          { name: "write", arguments: { path: "allowed.txt", content: "ok" } },
        ] };
      }
      return { text: "done" };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(ctx.mcp.state.prs.length, 1, worker.stderr);
      const results = toolResultContents(ctx.model.requests[1].body).join(" ");
      assert.doesNotMatch(results, /EXTERNAL-SECRET/);
      assert.equal((results.match(/outside the checkout/g) ?? []).length, 6);
      assert.match(results, /outside the checkout/);
      assert.equal(fs.readFileSync(path.join(ctx.workspaceRoot, "worktrees/default/agent-agent-1/allowed.txt"), "utf8"), "ok");
      assert.equal(fs.existsSync(path.join(ctx.tmp, "escape-out.txt")), false);
      assert.equal(fs.readFileSync(path.join(ctx.tmp, "secret.txt"), "utf8"), "EXTERNAL-SECRET");
    } finally { await ctx.cleanup(); }
  });
}

test("e2e: a fresh Q job ignores another project's context with the same Durable ID", async () => {
  const ctx = await setup({ handler: () => ({ text: "No edits needed." }) });
  try {
    const file = path.join(ctx.dataDir, "agent", "job-context.json");
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, JSON.stringify({
      project_id: "other", ticket_id: "T-1", attempt: 1,
      durable_task_id: "default/T-1/attempt-1", conversation_id: "foreign-conversation",
      active_request_id: "foreign-request", continues: 2,
    }));
    const worker = spawnWorker(ctx.env);
    assert.equal((await worker.exited).code, 0, worker.stderr);
    const saved = JSON.parse(fs.readFileSync(file, "utf8"));
    assert.equal(saved.project_id, "default");
    assert.equal(saved.ticket_id, "T-1");
    assert.equal(saved.attempt, 1);
    assert.notEqual(saved.conversation_id, "foreign-conversation");
    assert.equal(saved.active_request_id, "worker:default/T-1/attempt-1:initial");
    assert.equal(saved.continues, 0);
  } finally { await ctx.cleanup(); }
});

test("e2e: a fresh Q job starts a new conversation even when the entire scope matches", async t => {
  const handler = () => ({ text: "No edits needed." });
  const first = await setup({ handler });
  t.after(() => first.cleanup());
  const second = await setup({ handler });
  t.after(() => second.cleanup());
  const file = path.join(first.dataDir, "agent", "job-context.json");
  // Both MCP fixtures issue a fresh T-1 attempt 1. Keep the real SQLite database.
  async function run(ctx) {
    const worker = spawnWorker({ ...ctx.env, WORKER_DATA_DIR: first.dataDir });
    assert.equal((await worker.exited).code, 0, worker.stderr);
    const saved = JSON.parse(fs.readFileSync(file, "utf8"));
    assert.ok(saved.conversation_id != null);
    return saved;
  }
  const before = await run(first);
  const after = await run(second);
  for (const key of ["project_id", "worker_id", "agent_id", "ticket_id", "attempt", "durable_task_id"]) {
    assert.ok(before[key] != null, key);
    assert.equal(after[key], before[key], key);
  }
  assert.notEqual(after.conversation_id, before.conversation_id);
  assert.ok(second.model.requests.length > 0);
});

test("e2e: implements with write, opens PR automatically and releases completed", async () => {
  const ctx = await setup({
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "write",
              arguments: { path: "hello.txt", content: "Hello from worker\n" },
            },
          ],
        };
      }
      return { text: "Implemented hello.txt and validated the content." };
    },
  });
  try {
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);
    assert.equal(exit.signal, null);

    const ticket = ctx.mcp.state.tickets.get("T-1");
    assert.equal(ticket.status, "in_review");
    assert.equal(ticket.assignee, "agent-1");
    assert.equal(ticket.attempts, 1);
    assert.equal(ctx.mcp.state.leases.size, 0);

    assert.equal(ctx.mcp.state.prs.length, 1);
    const pr = ctx.mcp.state.prs[0];
    assert.equal(pr.branch, "feat/T-1-attempt-1");
    assert.equal(pr.title, ticket.title);
    assert.match(pr.description, /Worker result:/);
    assert.match(pr.description, /Implemented hello\.txt/);
    assert.match(pr.head_sha, /^[0-9a-f]{40}$/);

    const checkout = path.join(
      ctx.workspaceRoot,
      "worktrees",
      "default",
      "agent-agent-1",
    );
    assert.equal(
      fs.readFileSync(path.join(checkout, "hello.txt"), "utf8"),
      "Hello from worker\n",
    );
    // Phase H: worktree stays on the worker's private volume; bundle and shared
    // cache live in sharedRoot, never in the private workspaceRoot.
    assert.equal(fs.existsSync(path.join(ctx.workspaceRoot, "incoming")), false);
    const sharedBundle = path.join(
      ctx.sharedRoot,
      "incoming",
      "default",
      "feat%2FT-1-attempt-1.bundle",
    );
    assert.equal(fs.lstatSync(sharedBundle).isFile(), true);
    assert.equal(fs.existsSync(path.join(ctx.workspaceRoot, "repos")), false);
    assert.equal(git(["rev-parse", "HEAD"], { cwd: checkout }), pr.head_sha);
    assert.equal(
      git(["log", "-1", "--pretty=%s"], { cwd: checkout }),
      `Implement T-1: ${ticket.title}`,
    );

    const runs = ctx.mcp.state.runs.filter((run) => run.ticket_id === "T-1");
    assert.equal(runs.length, 1);
    assert.equal(runs[0].status, "completed");
    assert.equal(runs[0].durable_task_id, "default/T-1/attempt-1");

    const releaseCalls = ctx.mcp.calls("release_lease");
    assert.equal(releaseCalls.length, 1);
    assert.equal(releaseCalls[0].args.final_status, "completed");
    assert.equal(releaseCalls[0].error, null);

    const statePath = path.join(ctx.dataDir, "state.json");
    assert.equal(JSON.parse(fs.readFileSync(statePath, "utf8")).job, null);
    assert.equal(fs.existsSync(path.join(ctx.dataDir, "durable.sqlite")), false);
    assert.ok(fs.existsSync(path.join(ctx.dataDir, "agent", "durable.sqlite")));
    const gitconfig = fs.readFileSync(
      path.join(ctx.dataDir, "agent", "home", ".gitconfig"),
      "utf8",
    );
    assert.match(gitconfig, /directory = \*/);
    assert.match(gitconfig, /sharedRepository = group/);

    assert.equal(ctx.model.requests.length, 2);
    const firstBody = ctx.model.requests[0].body;
    assert.equal(firstBody.model, "worker-fast");
    assert.equal(firstBody.reasoning_effort, "high");
    const toolNames = (firstBody.tools ?? []).map((tool) => tool.function?.name ?? tool.name);
    assert.ok(toolNames.includes("open_pr"));
    assert.ok(toolNames.includes("post_chat"));
    const systemText = (firstBody.messages ?? [])
      .filter((message) => message.role === "system")
      .map((message) => (typeof message.content === "string" ? message.content : JSON.stringify(message.content)))
      .join("\n");
    assert.match(systemText, /implementation worker/);
    assert.match(systemText, /T-1/);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: worker uses approved profile prompt and commands, with generic fallback without profile", async () => {
  const profile = {
    profile_id: "custom",
    prompts: { worker: "Approved worker role prompt." },
    commands: { build: "make build", test: ["npm", "test"] },
  };
  const ctx = await setup({
    effectiveProfile: profile,
    handler(body) {
      if (messagesHaveToolResult(body)) return { text: "done" };
      return { text: "done" };
    },
  });
  try {
    const worker = spawnWorker(ctx.env);
    assert.equal((await worker.exited).code, 0, worker.stderr);
    const firstBody = ctx.model.requests[0].body;
    const systemText = (firstBody.messages ?? [])
      .filter((message) => message.role === "system")
      .map((message) =>
        typeof message.content === "string" ? message.content : JSON.stringify(message.content),
      )
      .join("\n");
    assert.match(systemText, /Approved worker role prompt\./);
    assert.match(systemText, /- build: make build/);
    assert.match(systemText, /- test: npm test/);
  } finally {
    await ctx.cleanup();
  }

  const fallbackCtx = await setup({ handler: () => ({ text: "done" }) });
  try {
    const worker = spawnWorker(fallbackCtx.env);
    assert.equal((await worker.exited).code, 0, worker.stderr);
    const systemText = (fallbackCtx.model.requests[0].body.messages ?? [])
      .filter((message) => message.role === "system")
      .map((message) =>
        typeof message.content === "string" ? message.content : JSON.stringify(message.content),
      )
      .join("\n");
    assert.match(systemText, /implementation worker for a software project/);
    assert.doesNotMatch(systemText, /Sample Project/);
  } finally {
    await fallbackCtx.cleanup();
  }
});

test("e2e: explicit open_pr commits, post_chat uses agent sender and finalizer does not duplicate PR", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-2", title: "Ticket two" })],
    modelDecision: () => ({
      decision_id: "DEC-2",
      role: "worker",
      stage: "implement",
      model_alias: "worker-deep",
      effort: "medium",
      rationale: "test",
    }),
    handler(body) {
      const toolCount = (body.messages ?? []).filter((message) => message.role === "tool").length;
      if (toolCount === 0) {
        return {
          toolCalls: [
            { name: "write", arguments: { path: "src.txt", content: "abc\n" } },
          ],
        };
      }
      if (toolCount === 1) {
        return {
          toolCalls: [
            { name: "post_chat", arguments: { message: "implementing src.txt" } },
          ],
        };
      }
      if (toolCount === 2) {
        return {
          toolCalls: [
            {
              name: "open_pr",
              arguments: {
                title: "Custom title",
                description: "Custom description",
              },
            },
          ],
        };
      }
      return { text: "Work completed." };
    },
  });
  try {
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    assert.equal(ctx.model.requests.length, 4);
    assert.equal(ctx.model.requests[0].body.model, "worker-deep");
    assert.equal(ctx.model.requests[0].body.reasoning_effort, "medium");

    assert.equal(ctx.mcp.state.prs.length, 1);
    const pr = ctx.mcp.state.prs[0];
    assert.equal(pr.title, "Custom title");
    assert.equal(pr.description, "Custom description");
    assert.equal(pr.branch, "feat/T-2-attempt-1");
    assert.match(pr.head_sha, /^[0-9a-f]{40}$/);
    assert.equal(ctx.mcp.calls("open_pr").length, 1);
    const openPr = ctx.mcp.calls("open_pr")[0].args;
    assert.equal(openPr.expected_attempt, ctx.mcp.state.runs[0].attempt);
    assert.equal(openPr.expected_run_id, ctx.mcp.state.runs[0].run_id);
    assert.equal("expected_local_head" in openPr, false);
    assert.equal("bolt_checkpoint" in openPr, false);

    assert.equal(ctx.mcp.state.chats.length, 1);
    assert.equal(ctx.mcp.state.chats[0].sender, "agent-1");
    assert.equal(ctx.mcp.state.chats[0].message, "implementing src.txt");
    const postChat = ctx.mcp.calls("post_chat")[0].args;
    assert.equal(postChat.sender, "agent-1");
    assert.equal(postChat.project_id, "default");
    assert.equal(postChat.message, "implementing src.txt");
    assert.match(postChat.request_id, /^q-chat:[0-9a-f]{64}$/);
    assert.equal(postChat.expected_run_id, ctx.mcp.state.runs[0].run_id);

    const checkout = path.join(
      ctx.workspaceRoot,
      "worktrees",
      "default",
      "agent-agent-1",
    );
    assert.equal(fs.readFileSync(path.join(checkout, "src.txt"), "utf8"), "abc\n");
    assert.equal(
      git(["log", "-1", "--pretty=%s"], { cwd: checkout }),
      "Implement T-2: Ticket two",
    );
    assert.equal(ctx.mcp.state.tickets.get("T-2").status, "in_review");
    assert.equal(ctx.mcp.state.runs.at(-1).status, "completed");
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: turn_limit releases failed and returns ticket to ready", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-3" })],
    modelDecision: () => ({
      decision_id: "DEC-3",
      role: "worker",
      stage: "implement",
      model_alias: "worker-fast",
      effort: "low",
      rationale: "test",
    }),
    handler() {
      return {
        toolCalls: [
          { name: "write", arguments: { path: "loop.txt", content: "x\n" } },
        ],
      };
    },
  });
  try {
    ctx.env.WORKER_MAX_TURNS = "1";
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    const ticket = ctx.mcp.state.tickets.get("T-3");
    assert.equal(ticket.status, "ready");
    assert.equal(ticket.assignee, null);
    assert.equal(ticket.attempts, 1);
    assert.equal(ctx.mcp.state.leases.size, 0);
    assert.equal(ctx.mcp.state.prs.length, 0);
    assert.equal(ctx.mcp.state.runs.at(-1).status, "failed");

    const releases = ctx.mcp.calls("release_lease");
    assert.equal(releases.length, 1);
    assert.equal(releases[0].args.final_status, "failed");
    assert.match(releases[0].args.note, /result=turn_limit/);

    assert.equal(ctx.model.requests.length, 1);
    assert.equal(ctx.model.requests[0].body.reasoning_effort, "low");
    assert.equal(JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8")).job, null);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: no ready ticket in WORKER_ONCE exits 0 without state", async () => {
  const ctx = await setup({
    tickets: [],
    handler() {
      return { text: "should not call model" };
    },
  });
  try {
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);
    assert.equal(ctx.mcp.calls("claim_ticket").length, 1);
    assert.equal(
      ctx.mcp.calls("claim_ticket")[0].error.code,
      "no_ready_ticket",
    );
    assert.equal(ctx.model.requests.length, 0);
    assert.equal(ctx.mcp.state.prs.length, 0);
    const statePath = path.join(ctx.dataDir, "state.json");
    assert.equal(fs.existsSync(statePath), false);
    const logs = worker.logs();
    assert.ok(logs.some((entry) => /no ready ticket/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: renews lease during long execution", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-4" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command: "sleep 0.7; echo ok > done.txt",
                timeout: 10,
              },
            },
          ],
        };
      }
      return { text: "Done after sleep." };
    },
  });
  try {
    ctx.env.WORKER_RENEW_INTERVAL_MS = "100";
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    const renews = ctx.mcp.calls("renew_lease");
    assert.ok(renews.length >= 1, `expected renewals, got ${renews.length}`);
    for (const call of renews) {
      assert.equal(call.error, null);
    }
    assert.equal(ctx.mcp.state.prs.length, 1);
    assert.equal(ctx.mcp.state.tickets.get("T-4").status, "in_review");
    assert.equal(ctx.mcp.state.leases.size, 0);
    assert.equal(ctx.mcp.state.runs.at(-1).status, "completed");
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: lease loss aborts execution and preserves local state", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-5" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command: "sleep 5; echo never > no.txt",
                timeout: 20,
              },
            },
          ],
        };
      }
      return { text: "should not complete" };
    },
  });
  try {
    ctx.env.WORKER_RENEW_INTERVAL_MS = "100";
    ctx.mcp.state.renewFailWith = {
      code: "forbidden",
      message: "lease belongs to another worker/agent",
    };
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 1, worker.stderr);
    assert.equal(ctx.mcp.calls("open_pr").length, 0);
    assert.equal(ctx.mcp.calls("release_lease").length, 0);
    assert.equal(ctx.mcp.state.prs.length, 0);
    const state = JSON.parse(
      fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8"),
    );
    assert.equal(state.job.ticket_id, "T-5");
    assert.ok(state.job.conversation_id !== null);
    const logs = worker.logs();
    assert.ok(logs.some((entry) => /lease lost/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: invalid configuration exits with code 2", async () => {
  const worker = spawnWorker({
    PROJECT_ID: "Invalid",
    WORKER_ID: "worker-1",
    AGENT_ID: "agent-1",
    ORCHESTRATOR_TOKEN: "wrk_test",
  });
  const exit = await worker.exited;
  assert.equal(exit.code, 2);
  assert.match(worker.stderr, /invalid configuration/);
  if (process.env.WORKER_BIN) {
    const waitCi = spawnWorker({
      PROJECT_ID: "project-1",
      WORKER_ID: "worker-1",
      AGENT_ID: "agent-1",
      ORCHESTRATOR_TOKEN: "wrk_test",
      WORKER_BOLT_WAIT_CI_SECONDS: "invalid",
    });
    const waitExit = await waitCi.exited;
    assert.equal(waitExit.code, 2);
    assert.match(waitCi.stderr, /WORKER_BOLT_WAIT_CI_SECONDS is invalid/);
  }
});

test("e2e: model commands do not inherit orchestrator token or supervisor secrets", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-8" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command:
                  "env; echo TOKEN_MARKER=${ORCHESTRATOR_TOKEN:-missing}; echo ADMIN_MARKER=${MODEL_PROXY_ADMIN_TOKEN:-missing}; echo GITHUB_MARKER=${GITHUB_APP_PRIVATE_KEY:-missing}; echo DISPLAY_MARKER=${DISPLAY:-missing}; echo DB_MARKER=${WORKER_DB_HOST:-missing}/${WORKER_DB_NAME:-missing}; id -u",
                timeout: 10,
              },
            },
          ],
        };
      }
      return { text: "Environment checked." };
    },
  });
  try {
    ctx.env.MODEL_PROXY_ADMIN_TOKEN = "admin_secret";
    ctx.env.MODEL_PROXY_TOKEN = "worker-project-fixture";
    ctx.env.GITHUB_APP_PRIVATE_KEY = "gh_secret";
    ctx.env.DISPLAY = ":97";
    ctx.env.WORKER_DB_HOST = "worker-1-db";
    ctx.env.WORKER_DB_PORT = "3306";
    ctx.env.WORKER_DB_NAME = "default";
    ctx.env.WORKER_DB_USER = "default";
    ctx.env.WORKER_DB_PASSWORD = "dev-db-only";
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);
    assert.equal(ctx.model.requests.length, 2);
    const toolOutput = toolResultContents(ctx.model.requests[1].body).join("\n");
    assert.ok(ctx.model.requests.every(r => r.auth === "Bearer worker-project-fixture"));
    assert.doesNotMatch(worker.stderr + toolOutput, /worker-project-fixture/);
    assert.doesNotMatch(toolOutput, /wrk_test/);
    assert.doesNotMatch(toolOutput, /admin_secret/);
    assert.doesNotMatch(toolOutput, /gh_secret/);
    assert.match(toolOutput, /TOKEN_MARKER=missing/);
    assert.match(toolOutput, /ADMIN_MARKER=missing/);
    assert.match(toolOutput, /GITHUB_MARKER=missing/);
    assert.match(toolOutput, /DISPLAY_MARKER=:97/);
    assert.match(toolOutput, /DB_MARKER=worker-1-db\/default/);
    assert.match(toolOutput, /WORKER_DB_PASSWORD=dev-db-only/);
    if (process.getuid() === 0) assert.match(toolOutput, /^10001$/m);
    assert.doesNotMatch(toolOutput, /wrk_test|admin_secret|gh_secret/);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: claim with lost response reuses persisted claim_key without duplicating ticket", async () => {
  let atInference;
  const ctx = await setup({
    tickets: [
      makeTicket({ ticket_id: "T-6" }),
      makeTicket({ ticket_id: "T-7" }),
    ],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        atInference = JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"))).job;
        return {
          toolCalls: [
            { name: "write", arguments: { path: "claim.txt", content: "ok\n" } },
          ],
        };
      }
      return { text: "Work completed after claim retry." };
    },
  });
  try {
    ctx.mcp.state.dropNextClaimResponse = true;
    const first = spawnWorker(ctx.env);
    const firstExit = await first.exited;
    assert.equal(firstExit.code, 1, first.stderr);

    const pendingState = JSON.parse(
      fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8"),
    );
    assert.equal(pendingState.job, null);
    assert.ok(pendingState.pending_claim);
    const claimKey = pendingState.pending_claim.key;
    assert.match(claimKey, /^[A-Za-z0-9._:-]{8,200}$/);
    assert.equal(ctx.mcp.calls("claim_ticket").length, 1);
    assert.equal(ctx.mcp.calls("claim_ticket")[0].args.claim_key, claimKey);
    assert.equal(ctx.mcp.state.tickets.get("T-6").status, "in_progress");
    assert.equal(ctx.mcp.state.tickets.get("T-7").status, "ready");

    if (process.env.WORKER_BIN) {
      ctx.mcp.state.leases.get("T-6").expires_at = new Date(Date.now() + 3000).toISOString();
    }

    const second = spawnWorker(ctx.env);
    const secondExit = await second.exited;
    assert.equal(secondExit.code, 0, second.stderr);

    const claims = ctx.mcp.calls("claim_ticket");
    assert.equal(claims.length, 2);
    assert.equal(claims[1].args.claim_key, claimKey);
    if (process.env.WORKER_BIN) {
      const [refresh] = ctx.mcp.calls("renew_lease");
      assert.equal(refresh?.args.expected_attempt, 1);
      assert.equal(refresh.args.expected_run_id, ctx.mcp.state.runs[0].run_id);
      assert.equal(atInference.lease_expires_at, atInference.lease.expires_at);
      assert.ok(Date.parse(atInference.lease.expires_at) > refresh.at + 25000);
    }
    assert.equal(claims[1].error, null);
    assert.equal(ctx.mcp.state.tickets.get("T-6").attempts, 1);
    assert.equal(ctx.mcp.state.tickets.get("T-6").status, "in_review");
    assert.equal(ctx.mcp.state.tickets.get("T-7").attempts, 0);
    assert.equal(ctx.mcp.state.tickets.get("T-7").status, "ready");
    assert.equal(ctx.mcp.state.prs.length, 1);
    assert.equal(ctx.mcp.state.prs[0].branch, "feat/T-6-attempt-1");
    const finalState = JSON.parse(
      fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8"),
    );
    assert.equal(finalState.job, null);
    assert.equal(finalState.pending_claim, null);
    assert.ok(second.logs().some((entry) => /pending claim/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});
