#!/usr/bin/env node
// Filesystem inventory gate for release Slice 2. It inspects image tar
// listings without executing image code; offline tests call checkInventory()
// with synthetic listings.
import { spawn } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const RELEASE_IMAGES = Object.freeze({
  orchestrator: "agentic-heaven/orchestrator:local",
  "model-proxy": "agentic-heaven/model-proxy:local",
  console: "agentic-heaven/console:local",
  reviewer: "agentic-heaven/reviewer:local",
  pm: "agentic-heaven/pm:local",
  worker: "agentic-heaven/worker:local",
  validator: "agentic-heaven/validator:local",
});

const WORKER_SOURCES = [
  "agent-child.js", "checkout.js", "codemode.js", "config.js", "durable.js",
  "errors.js", "git.js", "job-context.js", "log.js", "models.js", "pr.js",
  "prompt.js", "tools.js",
];

const COMPACT_ROLES = ["model-proxy", "console", "reviewer", "pm"];
const BASH_ROLES = new Set(["orchestrator", "worker", "validator"]);
const GIT_ROLES = new Set(["orchestrator", "worker", "validator"]);
const SETPRIV_ROLES = new Set(["orchestrator", "reviewer", "pm", "worker", "validator"]);
const CA_CERT_ROLES = new Set(["orchestrator", "worker", "validator"]);

const LOCAL_BIN = {
  orchestrator: ["orchestrator"],
  "model-proxy": ["model-proxy"],
  console: ["console"],
  reviewer: ["reviewer"],
  pm: ["pm"],
  worker: ["worker", "worker-start", "node", "nodejs"],
  validator: ["validator"],
};

const REQUIRED = {
  orchestrator: [
    "usr/local/bin/orchestrator", "usr/bin/bash", "usr/bin/bwrap", "usr/bin/git",
    "usr/bin/setpriv", "usr/bin/mount", "usr/bin/cp",
    "etc/ssl/certs/ca-certificates.crt",
  ],
  "model-proxy": ["usr/local/bin/model-proxy", "usr/share/licenses/agentic-heaven/LICENSE"],
  console: ["usr/local/bin/console", "usr/share/licenses/agentic-heaven/LICENSE"],
  reviewer: ["usr/local/bin/reviewer", "usr/bin/setpriv", "usr/share/licenses/agentic-heaven/LICENSE"],
  pm: ["usr/local/bin/pm", "usr/bin/setpriv", "usr/share/licenses/agentic-heaven/LICENSE"],
  worker: [
    "usr/local/bin/worker", "usr/local/bin/worker-start", "usr/local/bin/node",
    "usr/local/bin/nodejs", "usr/local/LICENSE",
    "usr/share/licenses/agentic-heaven/LICENSE", "etc/ssl/certs/ca-certificates.crt",
    "app/package.json", ...WORKER_SOURCES.map(file => `app/src/${file}`),
    "app/bolt/worker.js", "app/node_modules/@earendil-works/chord/package.json",
  ],
  validator: [
    "usr/local/bin/validator", "app/bin/visual-harness.sh",
    "app/bin/validator-screenshot", "usr/bin/bash", "usr/bin/git",
    "usr/bin/setpriv", "etc/ssl/certs/ca-certificates.crt",
    "usr/share/licenses/agentic-heaven/LICENSE",
  ],
};

const TOOL_SEGMENTS = new Set(["npm", "npx", "yarn", "corepack"]);
const LEAK_SEGMENTS = new Set([
  "doc", "test", "example", "examples", "mock", "fixture",
  "__tests__", "__mocks__", "__fixtures__", "browser-test",
  "system-test", "coverage",
]);
const LEAK_BASENAME = [
  /\.(test|spec)\./,
  /^test\.[^/]+$/,
  /^test-[^/]+$/,
  /^mock[-.]/,
  /[-.]mock\.[^/]+$/,
  /^fixture[-.]/,
  /[-.]fixture\.[^/]+$/,
  /^browser-test-runner\./,
  /^test\.install\./,
];

export function normalizeInventory(rawPaths) {
  const list = Array.isArray(rawPaths) ? rawPaths : String(rawPaths).split(/\r?\n/);
  const out = [];
  for (const raw of list) {
    let p = String(raw).trim();
    if (!p) continue;
    while (p.startsWith("./")) p = p.slice(2);
    while (p.startsWith("/")) p = p.slice(1);
    if (p) out.push(p);
  }
  return out;
}

const hasSegment = (segments, value) => segments.includes(value);
const hasDir = (p, name) => new RegExp(`(^|/)${name}(/|$)`).test(p);
const isDir = p => p.endsWith("/");
const cleanPath = p => (p.endsWith("/") ? p.slice(0, -1) : p);
const basename = p => cleanPath(p).split("/").pop() ?? "";

function checkGlobal(role, p, segments, base, add) {
  if (hasDir(p, "\\.github")) add(p, "repository CI configuration (.github) is not a release asset");
  if (hasDir(p, "docs")) add(p, "documentation tree (docs/) is not a release asset");
  if (hasDir(p, "tests")) add(p, "test tree (tests/) is not a release asset");
  if (hasSegment(segments, "mocks")) add(p, "mock tree (mocks/) is not a release asset");
  if (hasSegment(segments, "fixtures")) add(p, "fixture tree (fixtures/) is not a release asset");
  if (hasDir(p, "e2e")) add(p, "end-to-end tree (e2e/) is not a release asset");
  if (/^Cargo\.[^/]+$/.test(base)) add(p, "Cargo build configuration is not a release asset");
  if (/(^|\/)target\//.test(p)) add(p, "Rust target/ build tree is not a release asset");
  if (base === "package-lock.json" || base === ".package-lock.json") {
    add(p, "package-lock.json is not a release asset");
  }
  for (const tool of TOOL_SEGMENTS) {
    if (hasSegment(segments, tool)) add(p, `package manager tooling (${tool}) is not a release asset`);
  }
  if (hasSegment(segments, "e2e-fixture")) add(p, "e2e-fixture is a development-only binary/asset");
  if (hasSegment(segments, "ah")) add(p, "host ah CLI is development-only and absent from release images");
  if (p === "app/public" || p.startsWith("app/public/")) {
    add(p, "Console UI is embedded in the console binary; /app/public is not allowed");
  }
  if (base === "curl" || hasSegment(segments, "curl")) {
    add(p, "curl is healthcheck/e2e tooling, not product runtime");
  }
  if (role !== "worker") {
    if (base === "node" || base === "nodejs" || hasSegment(segments, "node_modules") ||
        hasSegment(segments, "nodejs") || p.startsWith("usr/local/include/node") ||
        p.startsWith("usr/include/node") || p.startsWith("usr/local/share/doc/node")) {
      add(p, "Node runtime is only allowed in the worker image");
    }
  }
  if (p.startsWith("usr/local/bin/") && !isDir(p)) {
    if (!LOCAL_BIN[role].includes(base)) add(p, `unexpected /usr/local/bin entry for ${role}`);
  }
  if (p.startsWith("usr/share/doc/")) {
    const rest = cleanPath(p).slice("usr/share/doc/".length).split("/").filter(Boolean);
    const topLevel = rest.length <= 1;
    const copyright = rest.length === 2 && rest[1] === "copyright";
    if (!topLevel && !copyright) {
      add(p, "only distro package copyrights may remain under /usr/share/doc");
    }
  }
  if (p.startsWith("usr/local/include/node") || p.startsWith("usr/local/share/doc/node") ||
      p === "usr/local/CHANGELOG.md" || p === "usr/local/README.md") {
    add(p, "Node headers/documentation are not release runtime assets");
  }
  if (!BASH_ROLES.has(role) && base === "bash") add(p, `bash is not allowed in the ${role} image`);
  if (!GIT_ROLES.has(role) &&
      (base === "git" || p.startsWith("usr/lib/git-core/") || p.startsWith("usr/share/git-core/"))) {
    add(p, `git is not allowed in the ${role} image`);
  }
  if (!SETPRIV_ROLES.has(role) && (base === "setpriv" || hasSegment(segments, "setpriv"))) {
    add(p, `setpriv/util-linux is not allowed in the ${role} image`);
  }
  if (!CA_CERT_ROLES.has(role) && p === "etc/ssl/certs/ca-certificates.crt") {
    add(p, `ca-certificates store is not part of the ${role} runtime`);
  }
}

function checkApp(role, p, segments, base, add) {
  if (p !== "app" && !p.startsWith("app/")) return;
  if (role === "worker") {
    const allowedDir = p === "app/" || p === "app/src/" || p === "app/bolt/" ||
      p === "app/node_modules/" || (p.startsWith("app/node_modules/") && isDir(p));
    const allowedFile = p === "app/package.json" ||
      WORKER_SOURCES.some(file => p === `app/src/${file}`) ||
      (p.startsWith("app/bolt/") && !isDir(p)) ||
      (p.startsWith("app/node_modules/") && !isDir(p));
    if (!allowedDir && !allowedFile) add(p, "unlisted worker application payload");
  } else if (role === "validator") {
    const allowed = p === "app/" || p === "app/bin/" ||
      p === "app/bin/visual-harness.sh" || p === "app/bin/validator-screenshot";
    if (!allowed) add(p, "validator /app may only contain the visual harness scripts");
  } else {
    add(p, `${role} image must not contain an /app payload`);
  }
  for (const seg of segments) {
    if (LEAK_SEGMENTS.has(seg)) {
      add(p, `development asset segment (${seg}) is not allowed in release images`);
      return;
    }
  }
  if (LEAK_BASENAME.some(rx => rx.test(base))) {
    add(p, "test/mock/fixture development file is not allowed in release images");
  }
}

export function checkInventory(role, rawPaths) {
  if (!Object.prototype.hasOwnProperty.call(RELEASE_IMAGES, role)) {
    throw new Error(`unknown release role: ${role}`);
  }
  const paths = normalizeInventory(rawPaths);
  const pathSet = new Set(paths);
  const violations = [];
  const add = (p, reason) => violations.push(`${p}: ${reason}`);
  for (const p of paths) {
    const clean = cleanPath(p);
    const segments = clean.split("/").filter(Boolean);
    const base = basename(p);
    checkGlobal(role, p, segments, base, add);
    checkApp(role, p, segments, base, add);
  }
  for (const required of REQUIRED[role]) {
    if (!pathSet.has(required)) add(required, "missing required release file");
  }
  if (!paths.some(p => /^usr\/share\/doc\/[^/]+\/copyright$/.test(p))) {
    add("usr/share/doc/*/copyright", "missing distro package copyright files");
  }
  const repoLicense = "usr/share/licenses/agentic-heaven/LICENSE";
  if (!pathSet.has(repoLicense)) add(repoLicense, "missing repository LICENSE");
  if (role === "worker" && !pathSet.has("usr/local/LICENSE")) {
    add("usr/local/LICENSE", "missing Node/LICENSE file");
  }
  return { role, entries: paths.length, violations };
}

function listImage(image) {
  return new Promise((resolve, reject) => {
    const create = spawn("docker", ["create", image], { stdio: ["ignore", "pipe", "pipe"] });
    let cid = "";
    let createErr = "";
    create.stdout.on("data", chunk => { cid += chunk; });
    create.stderr.on("data", chunk => { createErr += chunk; });
    create.on("error", reject);
    create.on("close", code => {
      if (code !== 0) return reject(new Error(`docker create ${image}: ${createErr.trim()}`));
      const id = cid.trim();
      if (!/^[0-9a-f]{12,64}$/.test(id)) return reject(new Error(`invalid container id for ${image}`));
      const exp = spawn("docker", ["export", id], { stdio: ["ignore", "pipe", "pipe"] });
      const tar = spawn("tar", ["-tf", "-"], { stdio: ["pipe", "pipe", "pipe"] });
      let out = "";
      let err = "";
      let tarErr = "";
      exp.stderr.on("data", chunk => { err += chunk; });
      tar.stderr.on("data", chunk => { tarErr += chunk; });
      exp.stdout.pipe(tar.stdin);
      tar.stdout.on("data", chunk => { out += chunk; });
      let done = 0;
      const finish = () => {
        done += 1;
        if (done < 2) return;
        spawn("docker", ["rm", "-f", id], { stdio: "ignore" }).on("close", () => {
          if (exp.exitCode !== 0 || tar.exitCode !== 0) {
            return reject(new Error(`list ${image}: ${(err || tarErr).trim() || "command failed"}`));
          }
          resolve(out.split(/\r?\n/).filter(Boolean));
        });
      };
      exp.on("error", reject);
      tar.on("error", reject);
      exp.on("close", finish);
      tar.on("close", finish);
    });
  });
}

async function main() {
  const args = process.argv.slice(2);
  if (args.includes("--help") || args.includes("-h")) {
    console.log("usage: node e2e/release-inventory.mjs [role ...]");
    return;
  }
  const roles = args.length ? args : Object.keys(RELEASE_IMAGES);
  for (const role of roles) {
    if (!Object.prototype.hasOwnProperty.call(RELEASE_IMAGES, role)) {
      throw new Error(`unknown release role: ${role}`);
    }
  }
  let failed = false;
  for (const role of roles) {
    const image = RELEASE_IMAGES[role];
    const paths = await listImage(image);
    const result = checkInventory(role, paths);
    if (result.violations.length) {
      failed = true;
      console.error(`${role} (${image}) FAILED with ${result.violations.length} violation(s):`);
      for (const violation of result.violations) console.error(`  - ${violation}`);
    } else {
      console.log(`${role} (${image}): ${result.entries} entries, release inventory OK`);
    }
  }
  if (failed) process.exitCode = 1;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch(error => {
    console.error(`release-inventory: ${error.message}`);
    process.exitCode = 1;
  });
}
