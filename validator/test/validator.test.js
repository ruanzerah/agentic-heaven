import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import {
  createGitRepo,
  makeValidation,
  pngHeader,
  spawnValidator,
  startMockMcp,
  VALIDATOR_ROOT,
} from "./helpers.js";

const TOKEN = "val_secret_token_123";

async function setup(options = {}) {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "validator-test-"));
  const workDir = path.join(tmp, "work");
  const artifactsDir = path.join(tmp, "artifacts");
  fs.mkdirSync(workDir, { recursive: true });
  fs.mkdirSync(artifactsDir, { recursive: true });
  const repo = createGitRepo(tmp);
  const validationId = options.validationId ?? "VAL-0001";
  const validationConfig = options.validationConfig ?? {
    phases: [{ name: "smoke", kind: "smoke", cmd: "true" }],
  };
  const validation = makeValidation({
    validationId,
    headSha: options.headSha ?? repo.firstSha,
    validationConfig,
  });
  const mcp = await startMockMcp({
    token: TOKEN,
    validations: [validation],
    repoPath: repo.repo,
    branch: repo.branch,
    ...(options.mcpOptions ?? {}),
  });
  const env = {
    ORCHESTRATOR_MCP_URL: mcp.url,
    ORCHESTRATOR_TOKEN: TOKEN,
    VALIDATOR_PROJECT_ID: "exodus",
    VALIDATOR_AGENT_ID: "validator-1",
    VALIDATOR_ONCE: "1",
    VALIDATOR_SOURCE_ROOT: tmp,
    VALIDATOR_WORK_DIR: workDir,
    VALIDATOR_ARTIFACTS_DIR: artifactsDir,
    VALIDATOR_PHASE_PATH: options.phasePath ?? process.env.PATH,
    VALIDATOR_VISUAL_HARNESS:
      options.visualHarness ??
      path.join(VALIDATOR_ROOT, "bin/visual-harness.sh"),
    VALIDATOR_SCREENSHOT_HELPER:
      options.screenshotHelper ??
      path.join(VALIDATOR_ROOT, "bin/validator-screenshot"),
    VALIDATOR_MCP_TIMEOUT_MS: "5000",
    VALIDATOR_LOG_LEVEL: "debug",
    ...(options.env ?? {}),
  };
  return {
    tmp,
    workDir,
    artifactsDir,
    repo,
    mcp,
    validationId,
    env,
    async cleanup() {
      await mcp.close();
      fs.rmSync(tmp, { recursive: true, force: true });
    },
  };
}

test("validacao passa por fases, faz checkout exato e registra logs como artefatos", async () => {
  const declared = {
    phases: [
      {
        name: "build",
        kind: "build",
        cmd: [
          "/bin/bash",
          "-c",
          "set -eu; if env | grep -q '^ORCHESTRATOR_TOKEN='; then echo LEAK-$FOO; exit 9; fi; echo build-ok; echo FOO=$FOO; git rev-parse HEAD; cat app.txt",
        ],
        env: { FOO: "bar" },
      },
      { name: "lua", kind: "lua", cmd: ["/bin/sh", "-c", "echo lua-ok"] },
      { name: "server", kind: "server", cmd: "printf 'server-ok\\n'" },
      { name: "smoke", kind: "smoke", cmd: "true" },
    ],
  };
  const ctx = await setup({ validationConfig: declared });
  try {
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    assert.equal(ctx.mcp.state.validations.get("VAL-0001").status, "pass");
    const records = ctx.mcp.state.records;
    assert.equal(records.length, 4);
    assert.deepEqual(
      records.slice(0, 3).map((r) => r.status),
      ["running", "running", "running"],
    );
    const final = records.at(-1);
    assert.equal(final.status, "pass");
    assert.deepEqual(
      final.phases.map((p) => p.status),
      ["pass", "pass", "pass", "pass"],
    );
    for (const phase of final.phases) {
      assert.ok(phase.artifacts.length >= 1, `fase ${phase.name} sem artefato`);
    }
    assert.match(final.summary, /4\/4 fases pass/);
    const kinds = ctx.mcp.state.artifacts.map((a) => a.kind).sort();
    assert.deepEqual(kinds, ["log", "log", "log", "log", "report"]);
    for (const artifact of ctx.mcp.state.artifacts) {
      assert.equal(artifact.validation_id, "VAL-0001");
      assert.equal(artifact.ticket_id, "T-1");
      assert.equal(artifact.pr_id, "PR-1");
      assert.ok(fs.existsSync(artifact.path), `artefato ausente: ${artifact.path}`);
      const content = fs.readFileSync(artifact.path, "utf8");
      assert.ok(!content.includes(TOKEN), "token vazou para artefato");
    }
    const buildLog = fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8");
    assert.match(buildLog, /build-ok/);
    assert.match(buildLog, /FOO=bar/);
    assert.match(buildLog, new RegExp(ctx.repo.firstSha));
    assert.match(buildLog, /v1/);
    assert.ok(!buildLog.includes("v2\n"));
    assert.ok(!buildLog.includes("LEAK-bar"));
    const luaLog = fs.readFileSync(ctx.mcp.state.artifacts[1].path, "utf8");
    assert.match(luaLog, /lua-ok/);
    // Checkout temporario e limpo ao final (sem diretorio vazio residual).
    assert.equal(
      fs.existsSync(path.join(ctx.workDir, "exodus")) &&
        fs.readdirSync(path.join(ctx.workDir, "exodus")).length > 0,
      false,
    );
  } finally {
    await ctx.cleanup();
  }
});

test("falha interrompe as fases seguintes, marca skip e registra falha", async () => {
  const validationConfig = {
    phases: [
      { name: "build", kind: "build", cmd: "echo falhou >&2; exit 3" },
      { name: "lua", kind: "lua", cmd: "echo nao-deve-rodar" },
      { name: "smoke", kind: "smoke", cmd: "true" },
    ],
  };
  const ctx = await setup({ validationConfig });
  try {
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "fail");
    assert.deepEqual(
      final.phases.map((p) => [p.name, p.status]),
      [
        ["build", "fail"],
        ["lua", "skip"],
        ["smoke", "skip"],
      ],
    );
    assert.match(final.phases[0].summary, /exit=3/);
    assert.match(final.summary, /falha na fase build/);
    const kinds = ctx.mcp.state.artifacts.map((a) => a.kind).sort();
    assert.deepEqual(kinds, ["log", "report"]);
    const log = fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8");
    assert.match(log, /falhou/);
    assert.ok(!log.includes("nao-deve-rodar"));
    assert.equal(ctx.mcp.state.validations.get("VAL-0001").status, "fail");
  } finally {
    await ctx.cleanup();
  }
});

test("timeout encerra o processo e falha a fase", async () => {
  const validationConfig = {
    phases: [
      { name: "longa", kind: "smoke", cmd: ["/bin/sleep", "10"], timeout_secs: 1 },
    ],
  };
  const ctx = await setup({ validationConfig });
  try {
    const started = Date.now();
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    const elapsed = Date.now() - started;
    assert.equal(exit.code, 0, run.stderr);
    assert.ok(elapsed < 8000, `timeout demorou demais: ${elapsed}ms`);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "fail");
    assert.match(final.phases[0].summary, /timeout apos 1s/);
    const log = fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8");
    assert.match(log, /timed_out: true/);
  } finally {
    await ctx.cleanup();
  }
});

test("timeout visual encerra o WM junto com o harness", async () => {
  const ctx = await setup({ validationConfig: { phases: [
    { name: "visual", kind: "visual", screenshots: false, timeout_secs: 2, cmd: "sleep 30" },
  ] } });
  const marker = path.join(ctx.tmp, "wm.pid");
  try {
    fs.writeFileSync(path.join(ctx.tmp, "Xvfb"), "#!/bin/sh\necho 77 >&3\nexec sleep 30\n", { mode: 0o755 });
    fs.writeFileSync(path.join(ctx.tmp, "xdpyinfo"), "#!/bin/sh\nexit 0\n", { mode: 0o755 });
    const run = spawnValidator({
      ...ctx.env,
      VALIDATOR_PHASE_PATH: `${ctx.tmp}:${process.env.PATH}`,
      VALIDATOR_WM_CMD: `echo $$ > '${marker}'; exec sleep 30`,
      VALIDATOR_WM_SETTLE_SECS: "0",
    });
    assert.equal((await run.exited).code, 0, run.stderr);
    assert.match(ctx.mcp.state.records.at(-1).phases[0].summary, /timeout/);
    const pid = Number(fs.readFileSync(marker, "utf8"));
    assert.ok(pid > 1);
    assert.throws(() => process.kill(pid, 0), { code: "ESRCH" });
  } finally {
    await ctx.cleanup();
  }
});

test("retomada apos SIGKILL limpa o checkout abandonado da validacao", async () => {
  const ctx = await setup({ validationConfig: { phases: [
    { name: "build", kind: "build", cmd: 'pwd > "$MARKER"; sleep 0.3' },
  ] } });
  const marker = path.join(ctx.tmp, "checkout");
  ctx.mcp.state.validations.get(ctx.validationId).validation_config.phases[0].env = { MARKER: marker };
  try {
    const first = spawnValidator(ctx.env);
    for (let i = 0; i < 200 && !fs.existsSync(marker); i++) {
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    first.child.kill("SIGKILL");
    assert.equal((await first.exited).signal, "SIGKILL");
    const checkout = fs.readFileSync(marker, "utf8").trim();
    assert.ok(checkout.startsWith(`${ctx.workDir}/`));
    assert.ok(fs.existsSync(checkout));
    const second = spawnValidator(ctx.env);
    assert.equal((await second.exited).code, 0, second.stderr);
    assert.equal(ctx.mcp.state.claims.at(-1).resumed, true);
    assert.equal(ctx.mcp.state.records.at(-1).status, "pass");
    assert.equal(fs.existsSync(checkout), false);
  } finally {
    await ctx.cleanup();
  }
});

test("configuracao invalida falha fechado sem executar nada", async () => {
  const validationConfig = {
    phases: [
      { name: "escapa", kind: "smoke", cmd: "true", cwd: "../fora" },
    ],
  };
  const ctx = await setup({ validationConfig });
  try {
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "fail");
    assert.equal(final.phases[0].name, "config");
    assert.equal(final.phases[0].status, "fail");
    assert.match(final.summary, /cwd invalido/);
    const kinds = ctx.mcp.state.artifacts.map((a) => a.kind).sort();
    assert.deepEqual(kinds, ["report"]);
    assert.equal(ctx.mcp.state.claims.length, 1);
  } finally {
    await ctx.cleanup();
  }
});

test("head_sha ausente no cache confiavel falha no checkout", async () => {
  const ctx = await setup({
    headSha: "0".repeat(40),
    validationConfig: {
      phases: [{ name: "smoke", kind: "smoke", cmd: "true" }],
    },
  });
  try {
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "fail");
    assert.equal(final.phases[0].name, "checkout");
    assert.equal(final.phases[0].status, "fail");
    assert.equal(final.phases[1].status, "skip");
    assert.match(final.summary, /checkout confiavel/);
    const kinds = ctx.mcp.state.artifacts.map((a) => a.kind).sort();
    assert.deepEqual(kinds, ["log", "report"]);
    assert.match(
      fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8"),
      /checkout confiavel/,
    );
  } finally {
    await ctx.cleanup();
  }
});

test("fase visual usa harness (Xvfb/scrot) e registra screenshots validos", async () => {
  const ctx = await setup({
    validationConfig: {
      phases: [
        {
          name: "visual",
          kind: "visual",
          cmd: [
            "/bin/bash",
            "-c",
            'set -eu; test -n "$DISPLAY"; echo "display=$DISPLAY"; "$VALIDATOR_SCREENSHOT_HELPER" app-test; echo visual-ok',
          ],
          screenshots: true,
        },
      ],
    },
  });
  const fakeBin = path.join(ctx.tmp, "fake-bin");
  fs.mkdirSync(fakeBin);
  const pngBase64 = pngHeader(2, 3).toString("base64");
  const writeScript = (name, body) => {
    const file = path.join(fakeBin, name);
    fs.writeFileSync(file, `#!/bin/bash\n${body}\n`, { mode: 0o755 });
  };
  writeScript(
    "Xvfb",
    'if [ "$1" = "-displayfd" ]; then echo 77 >&3; fi\nexec /bin/sleep 30',
  );
  writeScript("xdpyinfo", "exit 0");
  writeScript(
    "scrot",
    `out="\${@: -1}"\nprintf '%s' '${pngBase64}' | base64 -d > "$out"`,
  );
  const env = {
    ...ctx.env,
    VALIDATOR_PHASE_PATH: `${fakeBin}:${process.env.PATH}`,
    VALIDATOR_WM_CMD: "exec /bin/sleep 30",
    VALIDATOR_WM_SETTLE_SECS: "0",
  };
  try {
    const run = spawnValidator(env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "pass", JSON.stringify(final));
    assert.equal(final.phases[0].status, "pass");
    assert.match(final.phases[0].summary, /3 screenshot/);
    const screenshots = ctx.mcp.state.artifacts.filter(
      (a) => a.kind === "screenshot",
    );
    assert.equal(screenshots.length, 3);
    assert.deepEqual(
      screenshots.map((a) => a.metadata.filename),
      ["00-initial.png", "99-final.png", "app-test.png"],
    );
    for (const shot of screenshots) {
      assert.equal(shot.mime, "image/png");
      assert.equal(shot.metadata.width, 2);
      assert.equal(shot.metadata.height, 3);
      assert.ok(fs.existsSync(shot.path));
    }
    assert.equal(
      new Set(screenshots.map((s) => s.path)).size,
      3,
      "screenshots devem ser arquivos distintos",
    );
    const log = fs.readFileSync(
      ctx.mcp.state.artifacts.find((a) => a.kind === "log").path,
      "utf8",
    );
    assert.match(log, /display=:77/);
    assert.match(log, /visual-ok/);
  } finally {
    await ctx.cleanup();
  }
});

test("checkout_source relativo que escapa do sourceRoot falha fechado", async () => {
  const ctx = await setup({
    mcpOptions: {
      checkoutSource: "../outside",
      checkoutSourceRelative: true,
    },
    validationConfig: {
      phases: [{ name: "smoke", kind: "smoke", cmd: "echo nao-deve-rodar" }],
    },
  });
  try {
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "fail");
    assert.equal(final.phases[0].name, "checkout");
    assert.match(final.summary, /checkout_source relativo invalido/);
    const log = fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8");
    assert.ok(!log.includes("nao-deve-rodar"));
  } finally {
    await ctx.cleanup();
  }
});

test("processos em background da fase sao encerrados ao final", async () => {
  const pidFile = path.join(
    fs.mkdtempSync(path.join(os.tmpdir(), "validator-bgpid-")),
    "bg.pid",
  );
  const ctx = await setup({
    validationConfig: {
      phases: [
        {
          name: "bg",
          kind: "smoke",
          cmd: 'sleep 30 >/dev/null 2>&1 & echo $! > "$BG_PID_FILE"; exit 0',
          env: { BG_PID_FILE: pidFile },
        },
      ],
    },
  });
  try {
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "pass", JSON.stringify(final));
    const pid = Number.parseInt(fs.readFileSync(pidFile, "utf8").trim(), 10);
    assert.ok(Number.isInteger(pid) && pid > 0, `pid invalido: ${pid}`);
    let alive = true;
    for (let i = 0; i < 40; i += 1) {
      try {
        process.kill(pid, 0);
      } catch {
        alive = false;
        break;
      }
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    assert.equal(alive, false, `processo background ${pid} sobreviveu a fase`);
  } finally {
    fs.rmSync(path.dirname(pidFile), { recursive: true, force: true });
    await ctx.cleanup();
  }
});
