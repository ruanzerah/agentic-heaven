import test, { before, after } from "node:test";
import assert from "node:assert/strict";
import { spawnSync, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync,
  writeFileSync
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { fileURLToPath } from "node:url";

const scriptPath = fileURLToPath(new URL("./bolt-runtime.sh", import.meta.url));
const runPath = fileURLToPath(new URL("./run.sh", import.meta.url));
const DEFAULT_ASSET = "pi-bolt-linux-x64.tar.xz";
const JIT_ASSET = "pi-bolt-linux-x64-jit.tar.xz";
const OLD_JIT_SHA = "1f38578bde17bedac314fe6e3d71f245ede7dcb7bbe397c227e6df0bd533bd1c";
const OLD_DEFAULT_SHA = "2c5c281395fffd58ce4d611c7211bf06fab9457d6b72988b321fa879b73a6a51";
const ANCHOR = "ca62e43535443d2bb7235c954d565ec843dabf58a457e4bfaf27de5df4594a51";

const sha256 = data => createHash("sha256").update(data).digest("hex");
const sha256File = file => sha256(readFileSync(file));

const curlStub = `#!${process.execPath}
const fs = require("node:fs");
const path = require("node:path");
const args = process.argv.slice(2);
const fixture = process.env.BOLT_TEST_FIXTURE;
const tag = process.env.BOLT_TEST_TAG;
const log = process.env.BOLT_TEST_CURL_LOG;
if (log) fs.appendFileSync(log, args.join(" ") + "\\n");

let output = null;
let writeOut = null;
let head = false;
let follow = false;
const urls = [];
const valueOptions = new Set([
  "--retry", "--retry-delay", "--connect-timeout", "--max-time", "-H", "--header",
  "-A", "--user-agent", "-X", "--request", "--proto", "--ciphers", "-D", "--dump-header",
  "-b", "--cookie", "-c", "--cookie-jar", "-e", "--referer", "--resolve"
]);
for (let i = 0; i < args.length; i++) {
  const a = args[i];
  if (a === "-o" || a === "--output") output = args[++i];
  else if (a.startsWith("--output=")) output = a.slice(9);
  else if (a.startsWith("-o") && a.length > 2) output = a.slice(2);
  else if (a === "-w" || a === "--write-out") writeOut = args[++i];
  else if (a.startsWith("--write-out=")) writeOut = a.slice(12);
  else if (a.startsWith("-w") && a.length > 2) writeOut = a.slice(2);
  else if (a === "-I" || a === "--head") head = true;
  else if (a === "-L" || a === "--location") follow = true;
  else if (a.startsWith("http://") || a.startsWith("https://")) urls.push(a);
  else if (valueOptions.has(a)) i++;
}
function fail(message, code = 22) {
  process.stderr.write("curl(stub): " + message + "\\n");
  process.exit(code);
}
function expand(format, effective, status, redirect) {
  return format
    .replace(/%\\{url_effective\\}/g, effective)
    .replace(/%\\{http_code\\}/g, String(status))
    .replace(/%\\{redirect_url\\}/g, redirect || "")
    .replace(/\\\\n/g, "\\n");
}
function emit(data, effective, status, redirect, headers) {
  if (output && output !== "/dev/null") {
    fs.writeFileSync(output, head ? headers : data);
  } else if (!output && head) {
    process.stdout.write(headers);
  } else if (!output && data) {
    process.stdout.write(data);
  }
  if (writeOut !== null) process.stdout.write(expand(writeOut, effective, status, redirect));
}
const url = urls.at(-1);
if (!url) fail("no URL in arguments");
if (/\\/releases\\/latest(?:[?#]|$)/.test(url)) {
  const location = "https://github.com/opensec-git/Pi-Bolt/releases/tag/" + tag;
  const headers = "HTTP/2 302\\r\\nlocation: " + location + "\\r\\n\\r\\n";
  const effective = follow ? location : url;
  const status = follow ? 200 : 302;
  emit("<!doctype html>", effective, status, location, headers);
  process.exit(0);
}
let parsed;
try { parsed = new URL(url); } catch { fail("invalid URL " + url); }
const pathname = parsed.pathname;
let file;
if (/\\/keys\\/release\\.pub$/.test(pathname)) file = path.join(fixture, "release.pub");
else if (/\\/SHA256SUMS\\.sig$/.test(pathname)) file = path.join(fixture, "SHA256SUMS.sig");
else if (/\\/SHA256SUMS$/.test(pathname)) file = path.join(fixture, "SHA256SUMS");
else if (/\\/[^/]+\\.tar\\.xz$/.test(pathname)) file = path.join(fixture, path.basename(pathname));
else fail("unexpected URL " + url);
if (!fs.existsSync(file)) fail("404 " + url);
emit(fs.readFileSync(file), url, 200, "", "");
`;

let baseDir;
let publicKeyHash;
let archives;

function makeArchive(dirName) {
  const stage = mkdtempSync(join(baseDir, "stage-"));
  const target = join(stage, dirName);
  mkdirSync(target);
  const pi = join(target, "pi");
  writeFileSync(pi, `#!/bin/sh\nprintf '${dirName}\\n'\n`);
  chmodSync(pi, 0o755);
  writeFileSync(join(target, "marker.txt"), dirName);
  const out = join(stage, `${dirName}.tar.xz`);
  execFileSync("tar", ["-cJf", out, dirName], { cwd: stage });
  return out;
}

before(() => {
  baseDir = mkdtempSync(join(tmpdir(), "bolt-runtime-test-"));
  const keyDir = join(baseDir, "keys");
  mkdirSync(keyDir);
  const privateKey = join(keyDir, "private.pem");
  const publicKey = join(keyDir, "release.pub");
  execFileSync("openssl", ["genpkey", "-algorithm", "Ed25519", "-out", privateKey], { stdio: "pipe" });
  execFileSync("openssl", ["pkey", "-in", privateKey, "-pubout", "-out", publicKey], { stdio: "pipe" });
  const publicKeyBytes = readFileSync(publicKey);
  publicKeyHash = sha256(publicKeyBytes);
  const defaultArchive = makeArchive("pi-bolt-linux-x64");
  const jitArchive = makeArchive("pi-bolt-linux-x64-jit");
  archives = {
    privateKey,
    publicKeyBytes,
    default: { path: defaultArchive, sha: sha256File(defaultArchive), asset: DEFAULT_ASSET },
    jit: { path: jitArchive, sha: sha256File(jitArchive), asset: JIT_ASSET }
  };
  assert.notEqual(archives.default.sha, archives.jit.sha);
});

after(() => {
  if (baseDir) rmSync(baseDir, { recursive: true, force: true });
});

function signedSums(entries) {
  return entries.map(([hash, name]) => `${hash}  ${name}`).join("\n") + "\n";
}

function defaultSums() {
  return signedSums([
    ["f".repeat(64), `${DEFAULT_ASSET}.sig`],
    ["e".repeat(64), `${JIT_ASSET}.sig`],
    ["d".repeat(64), `${DEFAULT_ASSET}.asc`],
    ["c".repeat(64), `x-${DEFAULT_ASSET}`],
    ["b".repeat(64), `old-${JIT_ASSET}`],
    [archives.default.sha, DEFAULT_ASSET],
    [archives.jit.sha, JIT_ASSET]
  ]);
}

function createFixture(options = {}) {
  const root = mkdtempSync(join(baseDir, "case-"));
  const binDir = join(root, "bin");
  const releaseDir = join(root, "release");
  const runDir = join(root, "run");
  mkdirSync(binDir);
  mkdirSync(releaseDir);
  mkdirSync(runDir);
  const log = join(root, "curl.log");

  const curlPath = join(binDir, "curl");
  writeFileSync(curlPath, curlStub);
  chmodSync(curlPath, 0o755);

  writeFileSync(join(releaseDir, "release.pub"), options.publicKey ?? archives.publicKeyBytes);
  writeFileSync(join(releaseDir, "SHA256SUMS"), options.sums ?? defaultSums());
  if (options.sign !== false) {
    const signPath = join(releaseDir, "SHA256SUMS");
    execFileSync("openssl", [
      "pkeyutl", "-sign", "-inkey", archives.privateKey, "-rawin",
      "-in", signPath, "-out", join(releaseDir, "SHA256SUMS.sig")
    ], { stdio: "pipe" });
  } else {
    writeFileSync(join(releaseDir, "SHA256SUMS.sig"), options.sig ?? "invalid signature\n");
  }
  if (options.afterSign) options.afterSign(releaseDir);
  for (const name of [DEFAULT_ASSET, JIT_ASSET]) {
    const source = name === DEFAULT_ASSET ? archives.default.path : archives.jit.path;
    let bytes = readFileSync(source);
    if (options.corruptArchive === name) bytes = Buffer.concat([bytes, Buffer.from("corrupt")]);
    writeFileSync(join(releaseDir, name), bytes);
  }
  if (options.extraFiles) {
    for (const [name, content] of Object.entries(options.extraFiles)) {
      writeFileSync(join(releaseDir, name), content);
    }
  }

  const tag = options.tag ?? "pi-bolt-v2.1.0";
  const locationTag = options.locationTag ?? tag;
  const env = {
    ...process.env,
    PATH: `${binDir}:${process.env.PATH}`,
    RUNNER_TEMP: runDir,
    TMPDIR: runDir,
    BOLT_TEST_FIXTURE: releaseDir,
    BOLT_TEST_TAG: locationTag,
    BOLT_TEST_CURL_LOG: log
  };
  if (options.anchor === null) delete env.PI_BOLT_RELEASE_KEY_SHA256;
  else env.PI_BOLT_RELEASE_KEY_SHA256 = options.anchor ?? publicKeyHash;
  if (options.variant === undefined) delete env.BOLT_VARIANT;
  else env.BOLT_VARIANT = options.variant;
  const fixture = { root, releaseDir, runDir, binDir, log, tag, locationTag, env };
  return fixture;
}

function runBolt(fixture, args = [], envChanges = {}) {
  return spawnSync("bash", [scriptPath, ...args], {
    cwd: fixture.root,
    env: { ...fixture.env, ...envChanges },
    encoding: "utf8",
    timeout: 60000
  });
}

function curlLog(fixture) {
  return existsSync(fixture.log) ? readFileSync(fixture.log, "utf8") : "";
}

test("resolves current and legacy tags and prints --tag", () => {
  for (const tag of ["pi-bolt-v2.1.0", "bolt-v1.9.3"]) {
    const fixture = createFixture({ tag });
    const result = runBolt(fixture, ["--tag"]);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout, `${tag}\n`);
    const log = curlLog(fixture);
    assert.match(log, /releases\/latest/);
    assert.doesNotMatch(log, /\/keys\/release\.pub|SHA256SUMS|releases\/download/);
  }
});

test("rejects malformed and unsafe release tags before requesting assets", () => {
  const invalidTags = [
    "v1.6.0",
    "pi-bolt-v1.6",
    "pi-bolt-v1.6.0-rc1",
    "bolt-v1.6.0.1",
    "bolt-1.6.0",
    "pi-bolt-v1.6.0/../../evil",
    "pi-bolt-v1.6.0; touch pwned",
    "pi-bolt-v1.6.0 extra"
  ];
  for (const locationTag of invalidTags) {
    const fixture = createFixture({ locationTag });
    const result = runBolt(fixture, ["--tag"]);
    assert.notEqual(result.status, 0, `accepted ${locationTag}`);
    assert.equal(result.stdout, "", `printed output for ${locationTag}`);
    assert.ok(result.stderr.length > 0);
    assert.equal(existsSync(join(fixture.root, "pwned")), false);
    const log = curlLog(fixture);
    assert.doesNotMatch(log, /\/keys\/release\.pub|SHA256SUMS|releases\/download/);
  }
});

test("selects jit by default and honors BOLT_VARIANT=jit or default", () => {
  for (const [variant, expected, expectedDir] of [
    [undefined, archives.jit, "pi-bolt-linux-x64-jit"],
    ["jit", archives.jit, "pi-bolt-linux-x64-jit"],
    ["default", archives.default, "pi-bolt-linux-x64"]
  ]) {
    const fixture = createFixture({ variant });
    const sha = runBolt(fixture, ["--sha"]);
    assert.equal(sha.status, 0, sha.stderr);
    assert.equal(sha.stdout, `${expected.sha}\n`);

    const archive = runBolt(fixture, ["--archive"]);
    assert.equal(archive.status, 0, archive.stderr);
    const archivePath = archive.stdout.trim();
    assert.ok(existsSync(archivePath), `archive missing: ${archivePath}`);
    assert.equal(sha256File(archivePath), expected.sha);

    const extracted = runBolt(fixture, []);
    assert.equal(extracted.status, 0, extracted.stderr);
    const dir = extracted.stdout.trim();
    assert.ok(existsSync(dir), `directory missing: ${dir}`);
    assert.equal(basename(dir), expectedDir);
    assert.equal(readFileSync(join(dir, "marker.txt"), "utf8"), expectedDir);
    const log = curlLog(fixture);
    assert.ok(log.includes(`/${expected.asset}`), `did not request ${expected.asset}`);
  }
});

test("rejects unknown BOLT_VARIANT values before network access", () => {
  for (const variant of ["aot", "standard", "JIT", "jit "]) {
    const fixture = createFixture({ variant });
    const result = runBolt(fixture, ["--sha"]);
    assert.notEqual(result.status, 0, `accepted variant ${variant}`);
    assert.equal(result.stdout, "");
    assert.match(result.stderr, /BOLT_VARIANT/);
    assert.equal(curlLog(fixture), "");
  }
});

test("--sha uses the exact signed asset entry and rejects missing or ambiguous entries", () => {
  for (const variant of ["jit", "default"]) {
    const fixture = createFixture({ variant });
    const expected = variant === "jit" ? archives.jit.sha : archives.default.sha;
    const decoy = variant === "jit" ? archives.default.sha : archives.jit.sha;
    const result = runBolt(fixture, ["--sha"]);
    assert.equal(result.status, 0, result.stderr);
    assert.equal(result.stdout.trim(), expected);
    assert.notEqual(result.stdout.trim(), decoy);
  }
  for (const [name, sums] of [
    ["missing", signedSums([[archives.jit.sha, JIT_ASSET], [archives.default.sha, DEFAULT_ASSET]].filter(([, file]) => file !== JIT_ASSET))],
    ["duplicate", signedSums([[archives.jit.sha, JIT_ASSET], ["a".repeat(64), JIT_ASSET], [archives.default.sha, DEFAULT_ASSET]])]
  ]) {
    const fixture = createFixture({ variant: "jit", sums });
    const result = runBolt(fixture, ["--sha"]);
    assert.notEqual(result.status, 0, `accepted ${name} SHA256SUMS entry`);
    assert.equal(result.stdout, "");
    assert.ok(result.stderr.length > 0);
  }
});

test("fails closed when archive bytes do not match the signed SHA", () => {
  for (const variant of ["jit", "default"]) {
    const asset = variant === "jit" ? JIT_ASSET : DEFAULT_ASSET;
    for (const args of [["--archive"], []]) {
      const fixture = createFixture({ variant, corruptArchive: asset });
      const result = runBolt(fixture, args);
      assert.notEqual(result.status, 0, `accepted corrupt archive for ${variant} ${args.join(" ")}`);
      assert.equal(result.stdout, "");
      assert.ok(result.stderr.length > 0);
    }
  }
});

test("fails closed on invalid or tampered signatures", () => {
  const badSig = createFixture({ variant: "jit" });
  writeFileSync(join(badSig.releaseDir, "SHA256SUMS.sig"), "not a signature\n");
  for (const args of [["--sha"], ["--archive"]]) {
    const result = runBolt(badSig, args);
    assert.notEqual(result.status, 0, `accepted corrupt signature for ${args.join(" ")}`);
    assert.equal(result.stdout, "");
    assert.ok(result.stderr.length > 0);
  }

  const tampered = createFixture({
    variant: "jit",
    afterSign: releaseDir => {
      const file = join(releaseDir, "SHA256SUMS");
      writeFileSync(file, readFileSync(file, "utf8").replace(archives.jit.sha, "a".repeat(64)));
    }
  });
  for (const args of [["--sha"], ["--archive"]]) {
    const result = runBolt(tampered, args);
    assert.notEqual(result.status, 0, `accepted tampered SHA256SUMS for ${args.join(" ")}`);
    assert.equal(result.stdout, "");
    assert.ok(result.stderr.length > 0);
  }
});

test("fails closed on release key hash mismatch and verifies the default trust anchor", () => {
  const wrongAnchor = createFixture({ anchor: "0".repeat(64) });
  let result = runBolt(wrongAnchor, ["--sha"]);
  assert.notEqual(result.status, 0);
  assert.equal(result.stdout, "");
  assert.match(result.stderr, /key/i);

  const alteredKey = createFixture({ publicKey: Buffer.concat([archives.publicKeyBytes, Buffer.from("\n")]) });
  result = runBolt(alteredKey, ["--sha"]);
  assert.notEqual(result.status, 0);
  assert.equal(result.stdout, "");
  assert.match(result.stderr, /key/i);

  const defaultAnchor = createFixture({ anchor: null });
  result = runBolt(defaultAnchor, ["--sha"]);
  assert.notEqual(result.status, 0);
  assert.equal(result.stdout, "");
  assert.match(result.stderr, /key/i);

  const malformedAnchor = createFixture({ anchor: "not-a-hash" });
  result = runBolt(malformedAnchor, ["--sha"]);
  assert.notEqual(result.status, 0);
  assert.equal(result.stdout, "");
  assert.equal(curlLog(malformedAnchor), "");
});

test("rejects unknown arguments and extra positional arguments", () => {
  for (const args of [["--bogus"], ["--tag", "extra"], ["extra"], ["--sha", "--tag"]]) {
    const fixture = createFixture();
    const result = runBolt(fixture, args);
    assert.notEqual(result.status, 0, `accepted args ${args.join(" ")}`);
    assert.equal(result.stdout, "");
    assert.ok(result.stderr.length > 0);
  }
});

test("script and E2E do not pin Bolt 1.5.0 or old archive hashes", () => {
  const runtime = readFileSync(scriptPath, "utf8");
  const runner = readFileSync(runPath, "utf8");
  for (const [name, source] of [["bolt-runtime.sh", runtime], ["run.sh", runner]]) {
    assert.doesNotMatch(source, /bolt-v1\.5\.0/, `${name} pins bolt-v1.5.0`);
    assert.doesNotMatch(source, /pi-bolt-v1\.5\.0/, `${name} pins pi-bolt-v1.5.0`);
    assert.ok(!source.includes(OLD_JIT_SHA), `${name} contains old JIT archive SHA`);
    assert.ok(!source.includes(OLD_DEFAULT_SHA), `${name} contains old default archive SHA`);
  }
  assert.ok(runtime.includes(ANCHOR), "bolt-runtime.sh lacks the release key trust anchor");
  assert.match(runner, /bolt-runtime\.sh[^\n]*--sha/, "run.sh does not resolve BOLT_SHA/sha dynamically with --sha");
  assert.match(runner, /variant="\$\{BOLT_VARIANT:-jit\}"/, "run.sh does not default to the JIT variant");
});
