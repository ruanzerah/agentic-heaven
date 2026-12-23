import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { stackEndpointEnv } from "../src/phases.js";
import {
  createGitRepo,
  makeValidation,
  pngHeader,
  spawnValidator,
  startMockMcp,
  VALIDATOR_ROOT,
} from "./helpers.js";
import { isAuthError, McpToolError, McpRpcError, McpTransportError } from "../src/errors.js";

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
    ...(options.claimValidationConfig
      ? { claimValidationConfig: options.claimValidationConfig }
      : {}),
    ...(options.claimStack ? { claimStack: options.claimStack } : {}),
    ...(options.mcpOptions ?? {}),
  });
  const env = {
    ORCHESTRATOR_MCP_URL: mcp.url,
    ORCHESTRATOR_TOKEN: TOKEN,
    VALIDATOR_PROJECT_ID: "default",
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

test("validation passes through phases, checks out exact head and registers logs as artifacts", async () => {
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
      assert.ok(phase.artifacts.length >= 1, `phase ${phase.name} without artifact`);
    }
    assert.match(final.summary, /4\/4 phases pass/);
    const kinds = ctx.mcp.state.artifacts.map((a) => a.kind).sort();
    assert.deepEqual(kinds, ["log", "log", "log", "log", "report"]);
    for (const artifact of ctx.mcp.state.artifacts) {
      assert.equal(artifact.validation_id, "VAL-0001");
      assert.equal(artifact.ticket_id, "T-1");
      assert.equal(artifact.pr_id, "PR-1");
      assert.ok(fs.existsSync(artifact.path), `artifact missing: ${artifact.path}`);
      const content = fs.readFileSync(artifact.path, "utf8");
      assert.ok(!content.includes(TOKEN), "token leaked into artifact");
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
    // Temporary checkout is cleaned at the end (no leftover empty directory).
    assert.equal(
      fs.existsSync(path.join(ctx.workDir, "default")) &&
        fs.readdirSync(path.join(ctx.workDir, "default")).length > 0,
      false,
    );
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

test("validator executes the effective validation_config returned by the claim", async () => {
  const ctx = await setup({
    validationConfig: {
      phases: [{ name: "legacy", kind: "build", cmd: "exit 9" }],
    },
    claimValidationConfig: {
      required: true,
      phases: [
        { name: "profile-build", kind: "build", cmd: "echo effective-profile-phase" },
      ],
    },
  });
  try {
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "pass");
    assert.deepEqual(
      final.phases.map((phase) => phase.name),
      ["profile-build"],
    );
    const log = fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8");
    assert.match(log, /effective-profile-phase/);
  } finally {
    await ctx.cleanup();
  }
});

test("validator excludes agent and package paths from stack endpoints", () => {
  const keys = [
    "NODE_PATH", "NPM_CONFIG_CACHE", "NPM_CONFIG_PREFIX", "NPM_CONFIG_USERCONFIG",
    "NPM_CONFIG_GLOBALCONFIG", "PI_CODING_AGENT_DIR", "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
  ];
  const endpoints = keys.map(port_env => ({ host_env: "PROJECT_DB_HOST", port_env }));
  const env = Object.fromEntries(keys.map(key => [key, "/fixture/operator"]));
  env.PROJECT_DB_HOST = "db";
  assert.deepEqual(stackEndpointEnv({ endpoints }, env), { PROJECT_DB_HOST: "db" });
});

test("validator exposes only declared stack endpoint env to phases", async () => {
  const ctx = await setup({
    validationConfig: {
      phases: [
        {
          name: "stack",
          kind: "smoke",
          cmd: 'test "$PROJECT_DB_HOST" = db && test "$PROJECT_DB_PORT" = 3306 && test -z "${PROJECT_DB_PASSWORD:-}" && test -z "${WORKER_DB_PASSWORD:-}"',
        },
      ],
    },
    claimStack: {
      mode: "compose",
      services: [{ name: "db", role: "database" }],
      endpoints: [
        {
          service: "db",
          host_env: "PROJECT_DB_HOST",
          port_env: "PROJECT_DB_PORT",
          port: 3306,
        },
        {
          service: "db",
          host_env: "WORKER_DB_PASSWORD",
          port_env: "PROJECT_EXTRA_PORT",
          port: 3307,
        },
      ],
    },
    env: {
      PROJECT_DB_HOST: "db",
      PROJECT_DB_PORT: "3306",
      PROJECT_DB_PASSWORD: "secret-marker",
      WORKER_DB_PASSWORD: "secret-marker",
    },
  });
  try {
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    assert.equal(ctx.mcp.state.validations.get("VAL-0001").status, "pass");
    for (const artifact of ctx.mcp.state.artifacts) {
      const content = fs.readFileSync(artifact.path, "utf8");
      assert.ok(!content.includes("secret-marker"), "secret leaked into artifact");
    }
  } finally {
    await ctx.cleanup();
  }
});

test("failure interrupts following phases, marks skip and records failure", async () => {
  const validationConfig = {
    phases: [
      { name: "build", kind: "build", cmd: "echo failed >&2; exit 3" },
      { name: "lua", kind: "lua", cmd: "echo must-not-run" },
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
    assert.match(final.summary, /phase build failed/);
    const kinds = ctx.mcp.state.artifacts.map((a) => a.kind).sort();
    assert.deepEqual(kinds, ["log", "report"]);
    const log = fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8");
    assert.match(log, /failed/);
    assert.ok(!log.includes("must-not-run"));
    assert.equal(ctx.mcp.state.validations.get("VAL-0001").status, "fail");
  } finally {
    await ctx.cleanup();
  }
});

test("timeout terminates process and fails phase", async () => {
  const validationConfig = {
    phases: [
      { name: "long", kind: "smoke", cmd: ["/bin/sleep", "10"], timeout_secs: 1 },
    ],
  };
  const ctx = await setup({ validationConfig });
  try {
    const started = Date.now();
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    const elapsed = Date.now() - started;
    assert.equal(exit.code, 0, run.stderr);
    assert.ok(elapsed < 8000, `timeout took too long: ${elapsed}ms`);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "fail");
    assert.match(final.phases[0].summary, /timeout after 1s/);
    const log = fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8");
    assert.match(log, /timed_out: true/);
  } finally {
    await ctx.cleanup();
  }
});

test("visual timeout terminates WM together with harness", async () => {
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

test("resume after SIGKILL cleans abandoned validation checkout", async () => {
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

test("invalid configuration fails closed without running anything", async () => {
  const validationConfig = {
    phases: [
      { name: "escape", kind: "smoke", cmd: "true", cwd: "../outside" },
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
    assert.match(final.summary, /invalid cwd/);
    const kinds = ctx.mcp.state.artifacts.map((a) => a.kind).sort();
    assert.deepEqual(kinds, ["report"]);
    assert.equal(ctx.mcp.state.claims.length, 1);
  } finally {
    await ctx.cleanup();
  }
});

test("missing head_sha in trusted cache fails at checkout", async () => {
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
    assert.match(final.summary, /trusted checkout/);
    const kinds = ctx.mcp.state.artifacts.map((a) => a.kind).sort();
    assert.deepEqual(kinds, ["log", "report"]);
    assert.match(
      fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8"),
      /trusted checkout/,
    );
  } finally {
    await ctx.cleanup();
  }
});

test("visual phase uses harness (Xvfb/scrot) and registers valid screenshots", async () => {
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
      "screenshots must be distinct files",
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

test("relative checkout_source escaping sourceRoot fails closed", async () => {
  const ctx = await setup({
    mcpOptions: {
      checkoutSource: "../outside",
      checkoutSourceRelative: true,
    },
    validationConfig: {
      phases: [{ name: "smoke", kind: "smoke", cmd: "echo must-not-run" }],
    },
  });
  try {
    const run = spawnValidator(ctx.env);
    const exit = await run.exited;
    assert.equal(exit.code, 0, run.stderr);
    const final = ctx.mcp.state.records.at(-1);
    assert.equal(final.status, "fail");
    assert.equal(final.phases[0].name, "checkout");
    assert.match(final.summary, /invalid relative checkout_source/);
    const log = fs.readFileSync(ctx.mcp.state.artifacts[0].path, "utf8");
    assert.ok(!log.includes("must-not-run"));
  } finally {
    await ctx.cleanup();
  }
});

test("background processes from phase are terminated at the end", async () => {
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
    assert.ok(Number.isInteger(pid) && pid > 0, `invalid pid: ${pid}`);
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
    assert.equal(alive, false, `background process ${pid} survived the phase`);
  } finally {
    fs.rmSync(path.dirname(pidFile), { recursive: true, force: true });
    await ctx.cleanup();
  }
});
