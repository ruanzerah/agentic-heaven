import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";
import { once } from "node:events";

import {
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

async function setup({ tickets, handler, modelDecision, splitRoot = true } = {}) {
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

test("Code Mode combina ferramentas dentro da conversa duravel", async () => {
  const ctx = await setup({
    handler(body) {
      if (messagesHaveToolResult(body)) return { text: "feito" };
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
  test("Bolt: recusa nível de raciocínio divergente antes do prompt", async () => {
    const ctx = await setup();
    try {
      const exe = path.join(ctx.tmp, "fake-pi");
      fs.writeFileSync(exe, `#!/bin/sh
read -r init
echo '{"type":"response","command":"get_state","id":"init","success":true,"data":{"model":{"provider":"exodus","id":"worker-fast"},"thinkingLevel":"low","messageCount":0}}'
if read -r task; then touch prompt-recebido; fi
`, { mode: 0o700 });
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt", WORKER_BOLT_BIN: exe });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(ctx.mcp.state.runs[0].status, "failed");
      assert.equal(fs.existsSync(path.join(ctx.workspaceRoot, "worktrees/exodus/agent-agent-1/prompt-recebido")), false);
      assert.equal(ctx.model.requests.length, 0);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) for (const effort of ["low", "medium", "high"]) {
    test(`Bolt: envia nível de raciocínio ${effort} ao proxy`, async () => {
      const ctx = await setup({
        modelDecision: () => ({ model_alias: "worker-fast", effort }),
        handler: () => ({ text: "fim" }),
      });
      try {
        const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
          WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
        assert.equal((await worker.exited).code, 0, worker.stderr);
        assert.equal(ctx.model.requests[0]?.body.reasoning_effort, effort, worker.stderr);
      } finally { await ctx.cleanup(); }
    });
  }
  test("Bolt: resposta interrompida nao reinicia no Q nem renova indefinidamente", async () => {
    const ctx = await setup();
    try {
      const exe = path.join(ctx.tmp, "fake-pi");
      fs.writeFileSync(exe, `#!/bin/sh
read -r init
echo '{"type":"response","command":"get_state","id":"init","success":true,"data":{"model":{"provider":"exodus","id":"worker-fast"},"thinkingLevel":"high","messageCount":0}}'
read -r task
echo '{"type":"response","command":"prompt","id":"task","success":true}'
echo '{"type":"extension_ui_request","id":"1","method":"input","title":"exodus:open_pr"}'
`, { mode: 0o700 });
      const first = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt", WORKER_BOLT_BIN: exe });
      assert.equal((await first.exited).code, 1);
      assert.match(first.stderr, /evento Bolt inesperado/);
      const state = JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json")));
      assert.equal(state.job.executor, "bolt");
      assert.equal(state.job.bolt_started, true);
      const before = ctx.mcp.state.calls.length;
      const next = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "q" });
      assert.equal((await next.exited).code, 1);
      assert.match(next.stderr, /reconciliacao/);
      assert.equal(ctx.mcp.state.calls.length, before);
      assert.equal(ctx.mcp.state.prs.length, 0);
      assert.equal(ctx.model.requests.length, 0);
    } finally { await ctx.cleanup(); }
  });
  test("Bolt: perda do RPC após open_pr recupera o recibo sem outra entrega", async () => {
    const ctx = await setup();
    try {
      const exe = path.join(ctx.tmp, "fake-pi");
      fs.writeFileSync(exe, `#!/bin/bash
read -r init
echo '{"type":"response","command":"get_state","id":"init","success":true,"data":{"model":{"provider":"exodus","id":"worker-fast"},"thinkingLevel":"high","messageCount":0}}'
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
echo '{"type":"extension_ui_request","id":"p","method":"input","title":"exodus:open_pr","placeholder":"{}"}'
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
  test("Bolt: heartbeat renova o lease sem campo lease", async () => {
    const ctx = await setup();
    try {
      const exe = path.join(ctx.tmp, "fake-pi");
      fs.writeFileSync(exe, `#!/bin/sh
read -r init
echo '{"type":"response","command":"get_state","id":"init","success":true,"data":{"model":{"provider":"exodus","id":"worker-fast"},"thinkingLevel":"high","messageCount":0}}'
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
  test("Bolt: perda de lease elimina inclusive neto em outra sessao", async () => {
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
  test("Bolt ausente encerra a tentativa antes do fallback Q", async () => {
    const ctx = await setup({ handler: body => messagesHaveToolResult(body)
      ? { text: "feito" }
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

  if (process.env.BOLT_DIR) for (const outcome of ["pass", "fail", "stale", "timeout"]) {
    test(`Bolt Durable: espera CI apos liberar lease e retoma com ${outcome}`, async () => {
      const ctx = await setup({ handler: body => messagesHaveToolResult(body)
        ? { text: "feito" }
        : { toolCalls: [{ name: "write", arguments: { path: "ok", content: "feito" } }] } });
      let first;
      try {
        first = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
          WORKER_BOLT_WAIT_CI_SECONDS: "60", WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
        const file = path.join(ctx.dataDir, "state.json");
        const read = () => JSON.parse(fs.readFileSync(file));
        await waitFor(() => first.child.exitCode !== null || read().job.ci_wait.parked);
        assert.equal(first.child.exitCode, null, first.stderr);
        assert.equal(ctx.mcp.state.leases.size, 0);
        first.kill("SIGKILL");
        await first.exited;
        const state = read();
        if (outcome === "timeout") {
          state.job.ci_wait.deadline = Date.now() - 1;
          fs.writeFileSync(file, JSON.stringify(state));
        } else {
          if (outcome === "stale") ctx.mcp.state.prs[0].head_sha = "f".repeat(40);
          ctx.mcp.state.ciStatus = outcome === "fail" ? "fail" : "pass";
        }
        const next = spawnWorker(ctx.env);
        assert.equal((await next.exited).code, 0, next.stderr);
        assert.match(next.stderr, new RegExp(`CI Bolt: ${outcome}`));
        assert.equal(read().job, null);
        // Simulate a crash after the Durable commit but before clearing state.json.
        state.job.ci_wait.status = outcome;
        fs.writeFileSync(file, JSON.stringify(state));
        const before = ctx.mcp.state.calls.length;
        const replay = spawnWorker(ctx.env);
        assert.equal((await replay.exited).code, 0, replay.stderr);
        assert.equal(ctx.mcp.state.calls.length, before);
        assert.equal(read().job, null);
        assert.equal(ctx.model.requests.length, 2);
        assert.equal(ctx.mcp.state.prs.length, 1);
        assert.equal(ctx.mcp.state.runs.length, 1);
      } finally {
        if (first?.child.exitCode === null) first.kill();
        await ctx.cleanup();
      }
    });
  }

  if (process.env.BOLT_DIR) test("Bolt: recupera bundle pelo SHA sem repetir commit, modelo ou PR", async t => {
    const ctx = await setup({ handler: body => messagesHaveToolResult(body)
      ? { text: "feito" }
      : { toolCalls: [{ name: "write", arguments: { path: "ok", content: "feito" } }] } });
    try {
      let usage;
      if (process.env.PROXY_BIN) {
        const dir = path.join(ctx.tmp, "proxy");
        fs.mkdirSync(dir);
        const seed = path.join(dir, "seed.json");
        fs.writeFileSync(seed, JSON.stringify({
          providers: [{ id: "fixture", base_url: ctx.model.url, api_key: "fixture",
            pricing: { input_per_million: 1, output_per_million: 1 } }],
          aliases: { "worker-fast": ["fixture/worker-fast"] },
        }));
        const proxy = spawn(process.env.PROXY_BIN, [], {
          env: { MODEL_PROXY_CONFIG_FILE: seed, MODEL_PROXY_DATA_DIR: dir,
            MODEL_PROXY_BIND: "127.0.0.1", MODEL_PROXY_PORT: "0",
            MODEL_PROXY_ALLOW_INSECURE_HTTP: "1", MODEL_PROXY_CATALOG_SYNC_SECS: "0" },
          stdio: ["ignore", "pipe", "inherit"],
        });
        const exited = once(proxy, "exit");
        t.after(async () => { proxy.kill(); await exited; });
        const base = await Promise.race([once(proxy.stdout, "data").then(([line]) => line.toString().trim()),
          exited.then(() => { throw Error("proxy encerrou antes de iniciar"); })]);
        ctx.env.MODEL_PROXY_URL = `${base}/v1`;
        usage = () => JSON.parse(fs.readFileSync(path.join(dir, "usage.json")));
      }
      fs.mkdirSync(ctx.sharedRoot, { recursive: true });
      const blocker = path.join(ctx.sharedRoot, "incoming");
      fs.writeFileSync(blocker, "indisponivel");
      const first = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await first.exited).code, 1, first.stderr);
      const job = JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"))).job;
      assert.match(job.bolt_commit.head, /^[0-9a-f]{40}$/);
      const billed = usage?.();
      if (usage) {
        assert.equal(billed.requests, 2);
        assert.ok(billed.cost_usd > 0);
      }
      assert.equal(ctx.mcp.state.prs.length, 0);
      fs.unlinkSync(blocker);
      const cwd = path.join(ctx.workspaceRoot, "worktrees/exodus/agent-agent-1");
      git(["switch", "-c", "other"], { cwd });
      const wrong = spawnWorker(ctx.env);
      assert.equal((await wrong.exited).code, 1);
      assert.equal(ctx.mcp.state.prs.length, 0);
      git(["switch", job.branch], { cwd });
      const next = spawnWorker(ctx.env);
      assert.equal((await next.exited).code, 0, next.stderr);
      assert.equal(ctx.mcp.state.prs.length, 1);
      assert.equal(ctx.mcp.state.prs[0].head_sha, job.bolt_commit.head);
      if (usage) assert.deepEqual(usage(), billed);
      assert.equal(ctx.model.requests.length, 2);
      assert.equal(ctx.mcp.state.runs.length, 1);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: histórico por tentativa fora do checkout mesmo com sessionDir do projeto", async () => {
    const ctx = await setup({
      tickets: [makeTicket(), makeTicket({ ticket_id: "T-2" })],
      handler: body => messagesHaveToolResult(body) ? { text: "entregue" }
        : { toolCalls: [{ name: "write", arguments: { path: "resultado", content: "ok" } }] },
    });
    try {
      fs.mkdirSync(path.join(ctx.sourceRepo, ".pi"));
      fs.writeFileSync(path.join(ctx.sourceRepo, ".pi/settings.json"), '{"sessionDir":"historico"}');
      git(["add", ".pi"], { cwd: ctx.sourceRepo });
      git(["-c", "user.name=Teste", "-c", "user.email=teste@example.com",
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
        assert.match(JSON.stringify(messages.at(-1)), /entregue/);
        assert.doesNotMatch(JSON.stringify(entries), /wrk_test/);
        assert.equal(fs.existsSync(path.join(entries[0].cwd, "historico")), false);
      }
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt RPC: consulta Rust, edita e entrega uma PR", async () => {
    const ctx = await setup({ handler(body) {
      const count = body.messages.filter(m => m.role === "tool").length;
      if (!count) return { toolCalls: [{ name: "list_prs", arguments: {} }] };
      if (count === 1) return { toolCalls: [{ name: "post_chat", arguments: { message: "  Progresso: ação 1  " } }] };
      if (count === 2) return { toolCalls: [{ name: "write", arguments: { path: "ok", content: "Bolt" } }] };
      return { text: "feito" };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(ctx.mcp.state.prs.length, 1, worker.stderr);
      assert.equal(ctx.model.requests.length, 4);
      assert.equal(ctx.mcp.state.chats.length, 1);
      assert.equal(ctx.mcp.state.chats[0].sender, "agent-1");
      assert.equal(ctx.mcp.state.chats[0].message, "Progresso: ação 1");
      assert.match(toolResultContents(ctx.model.requests[2].body).join(" "), /MSG-0001/);
      assert.deepEqual(ctx.model.requests[0].body.tools.map(t => t.function.name).sort(),
        ["bash", "codemode", "edit", "find", "grep", "list_prs", "ls", "open_pr", "post_chat", "read", "tool_search", "write"]);
      assert.match(toolResultContents(ctx.model.requests[1].body).join(" "), /\[\]/);
      assert.equal(fs.readFileSync(path.join(ctx.workspaceRoot, "worktrees/exodus/agent-agent-1/ok"), "utf8"), "Bolt");
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: carrega AGENTS.md do checkout no contexto", async () => {
    const ctx = await setup({ handler() { return { text: "fim" }; } });
    try {
      fs.mkdirSync(path.join(ctx.workspaceRoot, "worktrees/exodus"), { recursive: true });
      fs.writeFileSync(path.join(ctx.workspaceRoot, "AGENTS.md"), "OUTSIDE_CONTEXT");
      fs.writeFileSync(path.join(ctx.workspaceRoot, "worktrees/exodus/AGENTS.md"), "OUTSIDE_CONTEXT");
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      const system = ctx.model.requests[0].body.messages.find(m => m.role === "system");
      assert.match(JSON.stringify(system?.content), /Instrucoes/);
      assert.doesNotMatch(JSON.stringify(system?.content), /OUTSIDE_CONTEXT/);
      assert.doesNotMatch(JSON.stringify(system?.content), /ORCHESTRATOR_TOKEN|wrk_test/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: carrega skills do projeto e rejeita skills globais", async () => {
    const ctx = await setup({ handler() { return { text: "fim" }; } });
    const skillDir = path.join(ctx.sourceRepo, ".pi/skills/demo");
    fs.mkdirSync(skillDir, { recursive: true });
    fs.writeFileSync(path.join(skillDir, "SKILL.md"),
      "---\nname: demo\ndescription: Skill do projeto\n---\nDEMO_SKILL_CONTENT\n");
    git(["add", "-A"], { cwd: ctx.sourceRepo });
    git(["-c", "user.name=Teste", "-c", "user.email=teste@example.com",
      "commit", "-m", "skill"], { cwd: ctx.sourceRepo });
    const globalDir = path.join(ctx.dataDir, "agent/home/pi/skills/global");
    fs.mkdirSync(globalDir, { recursive: true });
    fs.writeFileSync(path.join(globalDir, "SKILL.md"),
      "---\nname: global\ndescription: OUTSIDE_SKILL\n---\nOUTSIDE_SKILL\n");
    fs.writeFileSync(path.join(ctx.sourceRepo, ".pi/APPEND_SYSTEM.md"), "OUTSIDE_APPEND");
    fs.writeFileSync(path.join(ctx.sourceRepo, ".pi/SYSTEM.md"), "OUTSIDE_SYSTEM");
    git(["add", "-A"], { cwd: ctx.sourceRepo });
    git(["-c", "user.name=Teste", "-c", "user.email=teste@example.com",
      "commit", "-m", "system override"], { cwd: ctx.sourceRepo });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      const system = ctx.model.requests[0].body.messages.find(m => m.role === "system");
      assert.match(JSON.stringify(system?.content), /Skill do projeto/);
      assert.doesNotMatch(JSON.stringify(system?.content), /OUTSIDE_SKILL|OUTSIDE_APPEND|OUTSIDE_SYSTEM/);
      assert.match(JSON.stringify(system?.content), /running inside Pi-Bolt/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: MCP do projeto expõe ferramenta e recurso sem token", async () => {
    const serverStates = [];
    const ctx = await setup({ handler(body) {
      if (body.messages.filter(m => m.role === "tool").length === 7) {
        for (const name of ["lab", "deferred"]) {
          const pid = fs.readFileSync(path.join(ctx.workspaceRoot,
            `worktrees/exodus/agent-agent-1/.git/${name}.pid`), "utf8");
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
        ["write", { path: "antes", content: "ok" }],
        ["open_pr", {}],
        ["mcp__lab__echo", {}],
        ["read_mcp_resource", { server: "lab", uri: "fixture://sample" }],
        ["codemode", { code: "return await tools.mcp__deferred__echo({})" }],
      ];
      const next = calls[body.messages.filter(m => m.role === "tool").length];
      return next ? { toolCalls: [{ name: next[0], arguments: next[1] }] } : { text: "fim" };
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
    git(["-c", "user.name=Teste", "-c", "user.email=teste@example.com",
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
      for (const result of results.slice(-3)) assert.match(result, /checkout fechado/);
      assert.match(outputs, /fixture:\/\/sample/);
      assert.match(outputs, /resource-ok/);
      assert.match(outputs, /Loaded 1 tool[\s\S]*mcp__deferred__echo/);
      assert.doesNotMatch(JSON.stringify(ctx.model.requests[0].body.tools), /mcp__deferred__echo/);
      assert.ok(ctx.model.requests.some(request =>
        JSON.stringify(request.body.tools).includes("mcp__deferred__echo")));
      assert.doesNotMatch(outputs, /wrk_test/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: bash roda no checkout sem token e com git não interativo", async () => {
    const ctx = await setup({ handler(body) {
      if (body.messages.some(m => m.role === "tool")) return { text: "feito" };
      return { toolCalls: [{ name: "bash", arguments: { command:
        'printf "uid=%s token=%s git=%s pwd=%s\\n" "$(id -u)" "${ORCHESTRATOR_TOKEN:-unset}" "${GIT_TERMINAL_PROMPT:-unset}" "$PWD"' } }] };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      const output = toolResultContents(ctx.model.requests[1].body).join(" ");
      if (process.getuid() === 0) assert.match(output, /uid=10001 token=unset git=0/);
      else assert.match(output, /token=unset git=0/);
      assert.match(output, /pwd=.*worktrees\/exodus\/agent-agent-1/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: codemode combina ferramentas do checkout", async () => {
    const calls = [
      ["write", { path: "code.txt", content: "codemode-ok\n" }],
      ["codemode", { code: 'await tools.edit({path:"code.txt",edits:[{oldText:"ok",newText:"done"}]});return await tools.read({path:"code.txt"})' }],
      ["codemode", { code: '// @options: {"timeout_ms": 999999, "max_output_tokens": 500}\nreturn await tools.read({path:"code.txt"})' }],
    ];
    const ctx = await setup({ handler(body) {
      const next = calls[body.messages.filter(m => m.role === "tool").length];
      return next ? { toolCalls: [{ name: next[0], arguments: next[1] }] } : { text: "fim" };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.match(toolResultContents(ctx.model.requests[2].body).at(-1), /codemode-done/);
      assert.match(toolResultContents(ctx.model.requests[3].body).at(-1), /codemode-done/);
      assert.equal(fs.readFileSync(path.join(ctx.workspaceRoot,
        "worktrees/exodus/agent-agent-1/code.txt"), "utf8"), "codemode-done\n");
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: codemode não contorna o confinamento nem a entrega", async () => {
    const calls = [
      ["codemode", { code: 'return await tools.read({path:"../../../outside"})' }],
      ["open_pr", {}],
      ["codemode", { code: 'await tools.write({path:"nested-late",content:"late"});return "done"' }],
    ];
    const ctx = await setup({ handler(body) {
      const outside = path.join(ctx.workspaceRoot, "outside");
      fs.writeFileSync(outside, "OUTSIDE_SECRET");
      const next = calls[body.messages.filter(m => m.role === "tool").length];
      return next ? { toolCalls: [{ name: next[0], arguments: next[1] }] } : { text: "fim" };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      const output = toolResultContents(ctx.model.requests[3].body).at(-1);
      assert.match(output, /checkout fechado/);
      assert.equal(fs.existsSync(path.join(ctx.workspaceRoot,
        "worktrees/exodus/agent-agent-1/nested-late")), false);
      assert.doesNotMatch(toolResultContents(ctx.model.requests[1].body).at(-1), /OUTSIDE_SECRET/);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: open_pr devolve o ID antes do fim e preserva o commit", async () => {
    const calls = [
      ["write", {path:"before", content:"ok"}],
      ["open_pr", {title:"PR explícita", description:"corpo"}],
      ["open_pr", {}],
      ["write", {path:"after", content:"late"}],
      ["bash", {command:"printf late > after-bash"}],
    ];
    const ctx = await setup({ handler(body) {
      const next = calls[body.messages.filter(m => m.role === "tool").length];
      return next ? {toolCalls:[{name:next[0], arguments:next[1]}]} : {text:"fim"};
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(ctx.mcp.state.prs.length, 1);
      const [pr] = ctx.mcp.state.prs;
      assert.equal(pr.title, "PR explícita");
      assert.equal(pr.description, "corpo");
      for (const i of [2, 3]) {
        const receipt = JSON.parse(toolResultContents(ctx.model.requests[i].body).at(-1));
        assert.equal(receipt.pr_id, pr.pr_id);
        assert.equal(receipt.branch, pr.branch);
      }
      const cwd = path.join(ctx.workspaceRoot, "worktrees/exodus/agent-agent-1");
      assert.equal(fs.existsSync(path.join(cwd, "after")), false);
      assert.equal(fs.existsSync(path.join(cwd, "after-bash")), false);
      assert.match(toolResultContents(ctx.model.requests[5].body).at(-1), /checkout fechado/);
      assert.equal(git(["rev-parse", "HEAD"], {cwd}).trim(), pr.head_sha);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: SIGKILL após recibo real não repete modelo nem publicação", async () => {
    let first;
    const ctx = await setup({ handler(body) {
      const count = body.messages.filter(m => m.role === "tool").length;
      if (!count) return { toolCalls: [{ name: "write", arguments: { path: "once", content: "ok" } }] };
      if (count === 1) return { toolCalls: [{ name: "open_pr", arguments: {} }] };
      // O provedor recebeu a confirmação da ferramenta, mas ainda não respondeu.
      first.kill("SIGKILL");
      return { text: "fim" };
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

  if (process.env.BOLT_DIR) test("Bolt: troca de tentativa impede post_chat", async () => {
    const ctx = await setup({ handler() {
      ctx.mcp.state.leases.get("T-1").attempt++;
      return { toolCalls: [{ name: "post_chat", arguments: { message: "obsoleta" } }] };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 1, worker.stderr);
      assert.equal(ctx.model.requests.length, 1);
      assert.equal(ctx.mcp.state.chats.length, 0);
    } finally { await ctx.cleanup(); }
  });

  if (process.env.BOLT_DIR) test("Bolt: bloqueia caminhos e symlinks fora do checkout", async () => {
    const ctx = await setup({ handler(body) {
      const count = body.messages.filter(m => m.role === "tool").length;
      if (!count) {
        const checkout = path.join(ctx.workspaceRoot, "worktrees/exodus/agent-agent-1");
        fs.writeFileSync(path.join(ctx.tmp, "secret.txt"), "SEGREDO-EXTERNO");
        fs.symlinkSync(path.join(ctx.tmp, "secret.txt"), path.join(checkout, "escape"));
        fs.symlinkSync(ctx.tmp, path.join(checkout, "escape-dir"));
        return { toolCalls: [
          { name: "read", arguments: { path: "escape" } },
          { name: "ls", arguments: { path: "escape-dir" } },
          { name: "find", arguments: { path: "escape-dir", pattern: "*.txt" } },
          { name: "grep", arguments: { path: "escape", pattern: "SEGREDO" } },
          { name: "read", arguments: { path: "../../../../secret.txt" } },
          { name: "write", arguments: { path: "escape-dir/escape-out.txt", content: "fora" } },
          { name: "write", arguments: { path: "allowed.txt", content: "ok" } },
        ] };
      }
      return { text: "feito" };
    } });
    try {
      const worker = spawnWorker({ ...ctx.env, WORKER_EXECUTOR: "bolt",
        WORKER_BOLT_BIN: path.join(process.env.BOLT_DIR, "pi") });
      assert.equal((await worker.exited).code, 0, worker.stderr);
      assert.equal(ctx.mcp.state.prs.length, 1, worker.stderr);
      const results = toolResultContents(ctx.model.requests[1].body).join(" ");
      assert.doesNotMatch(results, /SEGREDO-EXTERNO/);
      assert.equal((results.match(/fora do checkout/g) ?? []).length, 6);
      assert.match(results, /fora do checkout/);
      assert.equal(fs.readFileSync(path.join(ctx.workspaceRoot, "worktrees/exodus/agent-agent-1/allowed.txt"), "utf8"), "ok");
      assert.equal(fs.existsSync(path.join(ctx.tmp, "escape-out.txt")), false);
      assert.equal(fs.readFileSync(path.join(ctx.tmp, "secret.txt"), "utf8"), "SEGREDO-EXTERNO");
    } finally { await ctx.cleanup(); }
  });
}

test("e2e: implementa com write, abre PR automaticamente e libera completed", async () => {
  const ctx = await setup({
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "write",
              arguments: { path: "hello.txt", content: "Ola do worker\n" },
            },
          ],
        };
      }
      return { text: "Implementei hello.txt e validei o conteudo." };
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
    assert.match(pr.description, /Resultado do worker:/);
    assert.match(pr.description, /Implementei hello\.txt/);
    assert.match(pr.head_sha, /^[0-9a-f]{40}$/);

    const checkout = path.join(
      ctx.workspaceRoot,
      "worktrees",
      "exodus",
      "agent-agent-1",
    );
    assert.equal(
      fs.readFileSync(path.join(checkout, "hello.txt"), "utf8"),
      "Ola do worker\n",
    );
    // Fase H: worktree fica no volume privado do worker; bundle e cache
    // compartilhado vivem em sharedRoot, nunca na workspaceRoot privada.
    assert.equal(fs.existsSync(path.join(ctx.workspaceRoot, "incoming")), false);
    const sharedBundle = path.join(
      ctx.sharedRoot,
      "incoming",
      "exodus",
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
    assert.equal(runs[0].durable_task_id, "exodus/T-1/attempt-1");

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
    assert.match(systemText, /worker de implementacao/);
    assert.match(systemText, /T-1/);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: open_pr explicito commita, post_chat usa sender do agente e finalizer nao duplica PR", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-2", title: "Ticket dois" })],
    modelDecision: () => ({
      decision_id: "DEC-2",
      role: "worker",
      stage: "implement",
      model_alias: "worker-deep",
      effort: "medium",
      rationale: "teste",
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
            { name: "post_chat", arguments: { message: "implementando src.txt" } },
          ],
        };
      }
      if (toolCount === 2) {
        return {
          toolCalls: [
            {
              name: "open_pr",
              arguments: {
                title: "Titulo custom",
                description: "Descricao custom",
              },
            },
          ],
        };
      }
      return { text: "Trabalho concluido." };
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
    assert.equal(pr.title, "Titulo custom");
    assert.equal(pr.description, "Descricao custom");
    assert.equal(pr.branch, "feat/T-2-attempt-1");
    assert.match(pr.head_sha, /^[0-9a-f]{40}$/);
    assert.equal(ctx.mcp.calls("open_pr").length, 1);

    assert.equal(ctx.mcp.state.chats.length, 1);
    assert.equal(ctx.mcp.state.chats[0].sender, "agent-1");
    assert.equal(ctx.mcp.state.chats[0].message, "implementando src.txt");
    assert.equal(ctx.mcp.calls("post_chat")[0].args.sender, "agent-1");

    const checkout = path.join(
      ctx.workspaceRoot,
      "worktrees",
      "exodus",
      "agent-agent-1",
    );
    assert.equal(fs.readFileSync(path.join(checkout, "src.txt"), "utf8"), "abc\n");
    assert.equal(
      git(["log", "-1", "--pretty=%s"], { cwd: checkout }),
      "Implement T-2: Ticket dois",
    );
    assert.equal(ctx.mcp.state.tickets.get("T-2").status, "in_review");
    assert.equal(ctx.mcp.state.runs.at(-1).status, "completed");
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: turn_limit libera failed e devolve ticket para ready", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-3" })],
    modelDecision: () => ({
      decision_id: "DEC-3",
      role: "worker",
      stage: "implement",
      model_alias: "worker-fast",
      effort: "low",
      rationale: "teste",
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
    assert.match(releases[0].args.note, /resultado=turn_limit/);

    assert.equal(ctx.model.requests.length, 1);
    assert.equal(ctx.model.requests[0].body.reasoning_effort, "low");
    assert.equal(JSON.parse(fs.readFileSync(path.join(ctx.dataDir, "state.json"), "utf8")).job, null);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: sem ticket pronto em WORKER_ONCE sai 0 sem estado", async () => {
  const ctx = await setup({
    tickets: [],
    handler() {
      return { text: "nao deveria chamar modelo" };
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
    assert.ok(logs.some((entry) => /nenhum ticket pronto/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: renova lease durante execucao longa", async () => {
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
      return { text: "Feito apos sleep." };
    },
  });
  try {
    ctx.env.WORKER_RENEW_INTERVAL_MS = "100";
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);

    const renews = ctx.mcp.calls("renew_lease");
    assert.ok(renews.length >= 1, `esperava renovacoes, recebeu ${renews.length}`);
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

test("e2e: perda de lease aborta execucao e preserva estado local", async () => {
  const ctx = await setup({
    tickets: [makeTicket({ ticket_id: "T-5" })],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            {
              name: "bash",
              arguments: {
                command: "sleep 5; echo nunca > nao.txt",
                timeout: 20,
              },
            },
          ],
        };
      }
      return { text: "nao deveria completar" };
    },
  });
  try {
    ctx.env.WORKER_RENEW_INTERVAL_MS = "100";
    ctx.mcp.state.renewFailWith = {
      code: "forbidden",
      message: "lease pertence a outro worker/agente",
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
    assert.ok(logs.some((entry) => /lease perdido/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: configuracao invalida sai com codigo 2", async () => {
  const worker = spawnWorker({
    PROJECT_ID: "Invalido",
    WORKER_ID: "worker-1",
    AGENT_ID: "agent-1",
    ORCHESTRATOR_TOKEN: "wrk_test",
  });
  const exit = await worker.exited;
  assert.equal(exit.code, 2);
  assert.match(worker.stderr, /configuracao invalida/);
});

test("e2e: comandos do modelo nao herdam token do orquestrador ou segredos do supervisor", async () => {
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
      return { text: "Ambiente conferido." };
    },
  });
  try {
    ctx.env.MODEL_PROXY_ADMIN_TOKEN = "admin_secret";
    ctx.env.GITHUB_APP_PRIVATE_KEY = "gh_secret";
    ctx.env.DISPLAY = ":97";
    ctx.env.WORKER_DB_HOST = "worker-1-db";
    ctx.env.WORKER_DB_PORT = "3306";
    ctx.env.WORKER_DB_NAME = "exodus";
    ctx.env.WORKER_DB_USER = "exodus";
    ctx.env.WORKER_DB_PASSWORD = "dev-db-only";
    const worker = spawnWorker(ctx.env);
    const exit = await worker.exited;
    assert.equal(exit.code, 0, worker.stderr);
    assert.equal(ctx.model.requests.length, 2);
    const toolOutput = toolResultContents(ctx.model.requests[1].body).join("\n");
    assert.doesNotMatch(toolOutput, /wrk_test/);
    assert.doesNotMatch(toolOutput, /admin_secret/);
    assert.doesNotMatch(toolOutput, /gh_secret/);
    assert.match(toolOutput, /TOKEN_MARKER=missing/);
    assert.match(toolOutput, /ADMIN_MARKER=missing/);
    assert.match(toolOutput, /GITHUB_MARKER=missing/);
    assert.match(toolOutput, /DISPLAY_MARKER=:97/);
    assert.match(toolOutput, /DB_MARKER=worker-1-db\/exodus/);
    assert.match(toolOutput, /WORKER_DB_PASSWORD=dev-db-only/);
    if (process.getuid() === 0) assert.match(toolOutput, /^10001$/m);
    assert.doesNotMatch(toolOutput, /wrk_test|admin_secret|gh_secret/);
  } finally {
    await ctx.cleanup();
  }
});

test("e2e: claim com resposta perdida reutiliza claim_key persistido sem duplicar ticket", async () => {
  const ctx = await setup({
    tickets: [
      makeTicket({ ticket_id: "T-6" }),
      makeTicket({ ticket_id: "T-7" }),
    ],
    handler(body) {
      if (!messagesHaveToolResult(body)) {
        return {
          toolCalls: [
            { name: "write", arguments: { path: "claim.txt", content: "ok\n" } },
          ],
        };
      }
      return { text: "Trabalho concluido apos retry de claim." };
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

    const second = spawnWorker(ctx.env);
    const secondExit = await second.exited;
    assert.equal(secondExit.code, 0, second.stderr);

    const claims = ctx.mcp.calls("claim_ticket");
    assert.equal(claims.length, 2);
    assert.equal(claims[1].args.claim_key, claimKey);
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
    assert.ok(second.logs().some((entry) => /claim pendente/.test(entry.msg ?? "")));
  } finally {
    await ctx.cleanup();
  }
});
