import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const workflow = readFileSync(`${root}.github/workflows/ci.yml`, "utf8");
const security = readFileSync(`${root}.github/workflows/security.yml`, "utf8");
const lines = workflow.split(/\r?\n/);
const jobsStart = lines.indexOf("jobs:");
const jobNames = [];
for (let i = jobsStart + 1; jobsStart !== -1 && i < lines.length; i++) {
  const match = lines[i].match(/^  ([A-Za-z0-9_-]+):\s*$/);
  if (match) jobNames.push(match[1]);
}

function jobLines(name) {
  const start = lines.indexOf(`  ${name}:`);
  if (start === -1) return [];
  const end = lines.findIndex((line, i) => i > start && /^  [A-Za-z0-9_-]+:\s*$/.test(line));
  return lines.slice(start, end === -1 ? lines.length : end);
}

function runCommands(name) {
  const job = jobLines(name);
  const commands = [];
  for (let i = 0; i < job.length; i++) {
    const match = job[i].match(/^(\s*)(?:- )?run: (.*)$/);
    if (!match) continue;
    const indent = job[i].length - job[i].trimStart().length;
    if (match[2] === "|" || match[2] === "|-" || match[2] === ">") {
      const block = [];
      let j = i + 1;
      while (j < job.length) {
        if (!job[j].trim()) {
          block.push("");
          j++;
          continue;
        }
        const lineIndent = job[j].length - job[j].trimStart().length;
        if (lineIndent <= indent) break;
        block.push(job[j]);
        j++;
      }
      const common = Math.min(...block.filter(line => line.trim())
        .map(line => line.length - line.trimStart().length));
      commands.push(block.map(line => line.trim() ? line.slice(common) : "").join("\n"));
      i = j - 1;
    } else {
      commands.push(match[2]);
    }
  }
  return commands;
}

function rustTestTargets(name) {
  return runCommands(name)
    .filter(command => /^cargo test\b/.test(command))
    .flatMap(command =>
      [...command.matchAll(/(?:^|\s)--test\s+([A-Za-z][A-Za-z0-9_]*)/g)].map(match => match[1]));
}

test("keeps the nine functional jobs and the separate security check", () => {
  assert.deepEqual(jobNames, ["native", "integration", "orchestrator", "model-proxy", "worker",
    "validator", "reviewer", "pm", "console"]);
  assert.match(security, /^  security:/m);
  assert.match(security, /runs-on: ubuntu-24\.04/);
  assert.doesNotMatch(workflow, /^  security:/m);
});

test("keeps hosted runners and draft gating for every functional job", () => {
  assert.match(workflow,
    /^    if: &ready github\.event_name != 'pull_request' \|\| github\.event\.pull_request\.draft == false$/m);
  assert.match(workflow, /^    runs-on: &runner ubuntu-24\.04$/m);
  assert.doesNotMatch(workflow, /self-hosted|ubuntu-latest/);
  for (const name of jobNames) {
    const job = jobLines(name);
    assert.match(job.find(line => /^    if: /.test(line)) || "",
      /^    if: (?:&ready |\*ready)/, `${name} must use draft gating`);
    assert.match(job.find(line => /^    runs-on: /.test(line)) || "",
      /^    runs-on: (?:&runner ubuntu-24\.04|\*runner)$/, `${name} must use the hosted runner`);
  }
});

test("assigns each native Rust integration target to exactly one job", () => {
  const targets = readdirSync(`${root}native/tests`)
    .filter(file => file.endsWith(".rs"))
    .map(file => file.slice(0, -3))
    .sort();
  const owners = new Map();
  for (const name of jobNames) {
    for (const target of rustTestTargets(name)) {
      owners.set(target, [...(owners.get(target) || []), name]);
    }
  }
  assert.deepEqual([...owners.keys()].sort(), targets);
  for (const target of targets)
    assert.equal(owners.get(target).length, 1, `${target} must run in exactly one job`);
  assert.deepEqual(rustTestTargets("native").sort(), ["ah_cli", "contracts", "e2e_fixture"]);
  assert.deepEqual(rustTestTargets("model-proxy").sort(), ["proxy", "proxy_config", "proxy_limits"]);
  assert.deepEqual(rustTestTargets("integration"), []);
  assert.deepEqual(rustTestTargets("orchestrator"), []);
  for (const name of ["worker", "validator", "reviewer", "pm", "console"])
    assert.deepEqual(rustTestTargets(name), [name]);
});

test("native owns offline e2e suites, shared Rust targets and the native build", () => {
  const commands = runCommands("native");
  const nodeSuite = commands.find(command => /^node --test e2e\//.test(command));
  assert.ok(nodeSuite, "native must run the offline Node e2e suites");
  for (const file of [
    "e2e/verify-pr-ci.test.mjs", "e2e/dependency-review.test.mjs",
    "e2e/bolt-runtime.test.mjs", "e2e/proxy-compose.test.mjs",
    "e2e/u4b-backup-restore-real.test.mjs", "e2e/ci-partition.test.mjs",
  ]) assert.ok(nodeSuite.split(/\s+/).includes(file), `native must run ${file}`);
  const cargoTest = commands.find(command => /^cargo test\b/.test(command));
  assert.ok(cargoTest, "native must run its Rust tests");
  assert.match(cargoTest, /--lib\b/);
  assert.match(cargoTest, /--bins\b/);
  assert.ok(commands.some(command =>
    /^cargo build --locked --manifest-path native\/Cargo\.toml$/.test(command)));
  const joined = commands.join("\n");
  assert.doesNotMatch(joined, /npm --prefix worker|worker\/test|bolt-runtime\.sh|id -u/);
});

test("worker owns the worker JS suite with verified Bolt, TAP checks and non-root", () => {
  const commands = runCommands("worker");
  const joined = commands.join("\n");
  assert.ok(commands.some(command =>
    /^npm --prefix worker ci --ignore-scripts --no-audit --no-fund$/.test(command)));
  assert.match(joined, /test ! -e worker\/src\/main\.js/);
  assert.match(joined, /for file in worker\/src\/\*\.js; do node --check "\$file"; done/);
  assert.match(joined, /test "\$\(id -u\)" -ne 0/);
  assert.match(joined, /BOLT_DIR="\$\(bash e2e\/bolt-runtime\.sh\)"/);
  assert.match(joined, /test -x "\$BOLT_DIR\/pi"/);
  assert.equal((joined.match(/node --test --test-reporter=tap worker\/test\/\*\.test\.js/g) || []).length, 1);
  assert.match(joined, /for scenario in history MCP 'Code Mode combines' SIGKILL; do/);
  assert.match(joined, /grep -E "\^ok \[0-9\]\+ - Bolt: \$scenario \.\*" "\$RUNNER_TEMP\/worker\.tap"/);
  assert.match(joined, /grep -Ev '# \(SKIP\|TODO\)'/);
});

test("integration remains a real Docker end-to-end job", () => {
  const joined = runCommands("integration").join("\n");
  assert.match(joined, /bash e2e\/verify-bwrap\.sh/);
  assert.match(joined, /bash e2e\/run\.sh/);
  assert.match(joined, /docker run --rm --network none --entrypoint \/bin\/sh agentic-heaven\/worker:local/);
});
