import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const workflow = readFileSync(`${root}.github/workflows/ci.yml`, "utf8");
const security = readFileSync(`${root}.github/workflows/security.yml`, "utf8");
function parseScalar(raw) {
  const value = raw.trim();
  if (value.startsWith('"') && value.endsWith('"')) return JSON.parse(value);
  if (value.startsWith("'") && value.endsWith("'")) return value.slice(1, -1).replaceAll("''", "'");
  return value;
}

function parseWorkflow(source) {
  const lines = source.split(/\r?\n/);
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
      const match = job[i].match(/^(\s*)(?:- )?run:(.*)$/);
      if (!match) continue;
      const indent = job[i].length - job[i].trimStart().length;
      const scalar = match[2].trim();
      if (/^[|>][+-]?\d*$/.test(scalar)) {
        const block = [];
        let j = i + 1;
        while (j < job.length) {
          if (!job[j].trim()) {
            block.push("");
            j++;
            continue;
          }
          if (job[j].length - job[j].trimStart().length <= indent) break;
          block.push(job[j]);
          j++;
        }
        const common = Math.min(...block.filter(line => line.trim())
          .map(line => line.length - line.trimStart().length));
        const dedented = block.map(line => line.trim() ? line.slice(common) : "");
        const folded = scalar[0] === ">";
        commands.push(folded
          ? dedented.join(" ").replace(/\s+/g, " ").trim()
          : dedented.join("\n"));
        i = j - 1;
      } else {
        commands.push(parseScalar(scalar));
      }
    }
    return commands;
  }

  return { jobNames, jobLines, runCommands };
}

const ci = parseWorkflow(workflow);
const { jobNames, jobLines, runCommands } = ci;

function splitShellCommands(script) {
  const commands = [];
  let current = "";
  let quote = null;
  for (let i = 0; i < script.length; i++) {
    const ch = script[i];
    if (quote) {
      current += ch;
      if (ch === quote) quote = null;
      else if (ch === "\\" && quote === '"' && i + 1 < script.length) current += script[++i];
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      current += ch;
      continue;
    }
    if (ch === "\\" && i + 1 < script.length) {
      current += ch + script[++i];
      continue;
    }
    if (ch === "#" && (!current.trim() || /\s$/.test(current))) {
      while (i < script.length && script[i] !== "\n") i++;
      commands.push(current);
      current = "";
      continue;
    }
    if ((ch === "&" || ch === "|") && script[i + 1] === ch) {
      commands.push(current);
      current = "";
      i++;
      continue;
    }
    if (ch === "\n" || ch === ";" || ch === "|") {
      commands.push(current);
      current = "";
      continue;
    }
    current += ch;
  }
  commands.push(current);
  return commands.map(command => command.trim()).filter(Boolean);
}

function shellWords(command) {
  const words = [];
  let word = "";
  let quote = null;
  let started = false;
  for (let i = 0; i < command.length; i++) {
    const ch = command[i];
    if (quote) {
      if (ch === quote) quote = null;
      else if (ch === "\\" && quote === '"' && i + 1 < command.length) word += command[++i];
      else word += ch;
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      started = true;
      continue;
    }
    if (ch === "\\" && i + 1 < command.length) {
      word += command[++i];
      started = true;
      continue;
    }
    if (/\s/.test(ch)) {
      if (started) words.push(word);
      word = "";
      started = false;
      continue;
    }
    word += ch;
    started = true;
  }
  if (started) words.push(word);
  return words;
}

function cargoTestInvocations(script) {
  const normalized = script.replace(/\\\r?\n[ \t]*/g, " ");
  const invocations = [];
  for (const command of splitShellCommands(normalized)) {
    const words = shellWords(command);
    const cargo = words.findIndex(word => /(?:^|\/)cargo(?:\.exe)?$/.test(word));
    if (cargo !== -1) {
      const test = words.findIndex((word, i) => i > cargo && word === "test");
      if (test !== -1)
        invocations.push({ text: words.slice(cargo).join(" "), args: words.slice(test + 1) });
    }
    for (const word of words)
      if (/\bcargo\s+test(?:\s|$)/.test(word)) invocations.push(...cargoTestInvocations(word));
  }
  return invocations;
}

function testSelection({ args }) {
  const tests = [];
  let missing = false;
  const broad = [];
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--test") {
      const value = args[++i];
      if (!value || value.startsWith("-")) missing = true;
      else tests.push(value);
    } else if (arg.startsWith("--test=")) {
      const value = arg.slice(7);
      if (value) tests.push(value);
    } else if (arg === "--bin" || arg === "--example") {
      i++;
    } else if (["--tests", "--all-targets", "--workspace", "--all"].includes(arg)) {
      broad.push(arg);
    }
  }
  return { tests, missing, broad };
}

function rustTestTargets(name, state = ci) {
  return state.runCommands(name)
    .flatMap(cargoTestInvocations)
    .flatMap(invocation => testSelection(invocation).tests);
}

function assertCargoTestPartition(state = ci) {
  for (const name of state.jobNames) {
    for (const script of state.runCommands(name)) {
      for (const invocation of cargoTestInvocations(script)) {
        const orchestratorCrate = name === "orchestrator" &&
          !/native\/Cargo\.toml|\bcd\s+native\b/.test(invocation.text);
        if (orchestratorCrate) continue;
        const selection = testSelection(invocation);
        assert.deepEqual(selection.broad, [],
          `${name} uses a broad cargo test selector: ${invocation.text}`);
        assert.ok(!selection.missing && selection.tests.length > 0,
          `${name} has a cargo test invocation without explicit --test ownership: ${invocation.text}`);
        for (const target of selection.tests)
          assert.match(target, /^[A-Za-z][A-Za-z0-9_]*$/,
            `${name} has an invalid --test target: ${target}`);
      }
    }
  }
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
  assert.doesNotThrow(() => assertCargoTestPartition());
  const orchestrator = runCommands("orchestrator");
  assert.ok(orchestrator.flatMap(splitShellCommands)
    .some(command => /^(?:exec )?cargo test --locked$/.test(command)));
  assert.ok(orchestrator.some(command => /^cargo build --release --locked$/.test(command)));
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

test("partition guard rejects unpartitioned or prefixed cargo test invocations", () => {
  const withStep = step => workflow.replace("\n  integration:\n", `\n${step}\n  integration:\n`);
  const rejected = [
    "      - run: cargo test --locked --manifest-path native/Cargo.toml",
    "      - run: cargo test --locked --manifest-path native/Cargo.toml --lib --bins",
    "      - run: cd native && cargo test --locked --manifest-path native/Cargo.toml",
    "      - run: env CI=1 cargo test --locked --manifest-path native/Cargo.toml",
    "      - run: cargo test --locked --manifest-path native/Cargo.toml --lib --tests",
    "      - run: |\n          cd native\n          cargo test --locked --manifest-path Cargo.toml",
    "      - run: \"cd native && cargo test --locked --manifest-path Cargo.toml\"",
    "      - run: >\n          cd native && cargo test --locked\n          --manifest-path Cargo.toml",
    "      - run: |\n          cargo test --locked \\\n            --manifest-path native/Cargo.toml",
    "      - run: cd native && bash -c 'cargo test --locked --manifest-path Cargo.toml'",
  ];
  assert.doesNotThrow(() => assertCargoTestPartition(parseWorkflow(workflow)));
  for (const step of rejected)
    assert.throws(() => assertCargoTestPartition(parseWorkflow(withStep(step))),
      /explicit --test ownership|broad cargo test selector/, step);
  const prefixedTargets = workflow.replace(
    "cargo test --locked --manifest-path native/Cargo.toml --lib --bins --test ah_cli --test contracts --test e2e_fixture",
    "cd native && cargo test --locked --lib --bins --test ah_cli --test contracts --test e2e_fixture");
  assert.doesNotThrow(() => assertCargoTestPartition(parseWorkflow(prefixedTargets)));
});
