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
    "etc/ssl/certs/ca-certificates.crt", "usr/share/licenses/agentic-heaven/LICENSE",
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
// Development names are matched as whole words inside every path segment so
// `test-utils`, `docs-old`, `__tests__` and `my-fixtures` are rejected too.
const LEAK_SEGMENT = /(?:^|[-_.])(?:docs?|tests?|mocks?|fixtures?|examples?|e2e|coverage)(?:$|[-_.])/i;
const LEAK_BASENAME = [
  /\.(?:test|spec)\./i,
  /^browser-test-runner\./i,
];
// Explicit exceptions for distro runtime files whose package paths contain
// development-looking words (Python stdlib, Boost headers, Perl/CMake,
// coreutils test(1), libphysfs test_physfs, Debian doc-base metadata).
const SYSTEM_LEAK_ALLOW = [
  /^usr\/bin\/test$/,
  /^usr\/bin\/test_physfs$/,
  /^usr\/include\/boost(?:\/|$)/,
  /^usr\/include\/openssl\/self_test\.h$/,
  /^usr\/lib\/python\d+(?:\.\d+)?\/test(?:\/|$)/,
  /^usr\/lib\/python\d+(?:\.\d+)?\/unittest(?:\/|$)/,
  /^usr\/lib\/python\d+(?:\.\d+)?\/lib-dynload\/_ctypes_test\.[^/]+$/,
  /^usr\/lib\/systemd\/network\/[^/]+\.network\.example$/,
  /^usr\/lib\/[^/]+\/libhwy_test\.so(?:\.[^/]*)?$/,
  /^usr\/share\/perl(?:\/|$)/,
  /^usr\/share\/perl5(?:\/|$)/,
  /^usr\/share\/cmake-[^/]+(?:\/|$)/,
  /^usr\/share\/doc-base(?:\/|$)/,
  /^usr\/share\/doc(?:\/|$)/,
];
const REQUIRED_EXECUTABLE = new Set([
  "usr/local/bin/orchestrator", "usr/local/bin/model-proxy",
  "usr/local/bin/console", "usr/local/bin/reviewer", "usr/local/bin/pm",
  "usr/local/bin/worker", "usr/local/bin/worker-start", "usr/local/bin/node",
  "usr/local/bin/validator", "app/bin/visual-harness.sh",
  "app/bin/validator-screenshot", "usr/bin/bash", "usr/bin/bwrap",
  "usr/bin/git", "usr/bin/setpriv", "usr/bin/mount", "usr/bin/cp",
]);

function normalizePath(raw) {
  let p = String(raw ?? "").trim();
  while (p.startsWith("./")) p = p.slice(2);
  while (p.startsWith("/")) p = p.slice(1);
  return p;
}

export function normalizeInventory(rawPaths) {
  const list = Array.isArray(rawPaths) ? rawPaths : String(rawPaths).split(/\r?\n/);
  const out = [];
  for (const raw of list) {
    const value = raw && typeof raw === "object" ? raw.path : raw;
    const p = normalizePath(value);
    if (p) out.push(p);
  }
  return out;
}

function normalizeEntries(rawPaths) {
  const list = Array.isArray(rawPaths) ? rawPaths : String(rawPaths).split(/\r?\n/);
  const entries = [];
  for (const raw of list) {
    if (raw && typeof raw === "object") {
      const p = normalizePath(raw.path);
      if (p) entries.push({ ...raw, path: p });
    } else {
      const p = normalizePath(raw);
      if (p) entries.push({ path: p });
    }
  }
  return entries;
}

const hasSegment = (segments, value) => segments.includes(value);
const hasDir = (p, name) => new RegExp(`(^|/)${name}(/|$)`).test(p);
const isDir = p => p.endsWith("/");
const cleanPath = p => (p.endsWith("/") ? p.slice(0, -1) : p);
const basename = p => cleanPath(p).split("/").pop() ?? "";
const isSystemLeakAllowed = p => SYSTEM_LEAK_ALLOW.some(rx => rx.test(p));

function pathLeak(clean) {
  if (isSystemLeakAllowed(clean)) return null;
  for (const segment of clean.split("/").filter(Boolean)) {
    if (LEAK_SEGMENT.test(segment)) return segment;
    if (LEAK_BASENAME.some(rx => rx.test(segment))) return segment;
  }
  return null;
}

function parseMode(perm) {
  if (typeof perm === "number") return perm;
  const text = String(perm ?? "");
  if (/^[0-7]{3,4}$/.test(text)) return Number.parseInt(text, 8);
  if (text.length < 9) return 0;
  let mode = 0;
  for (let i = 0; i < 9; i += 1) {
    const c = text[i];
    const kind = i % 3;
    if ((kind === 0 && c === "r") || (kind === 1 && c === "w") ||
        (kind === 2 && (c === "x" || c === "s" || c === "t"))) {
      mode |= 1 << (8 - i);
    }
  }
  return mode;
}

function entryType(entry) {
  const type = entry.type;
  if (type === undefined || type === null) return undefined;
  if (type === "-" || type === "f" || type === "file" || type === "regular") return "file";
  if (type === "d" || type === "dir" || type === "directory") return "dir";
  if (type === "l" || type === "symlink") return "symlink";
  if (type === "h" || type === "hardlink") return "hardlink";
  return String(type);
}

const TAR_LINE = /^(\S{10}\S*)\s+\S+\s+\S+\s+\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}(?::\d{2})?\s(.*)$/;

export function parseTarListing(output) {
  const entries = [];
  for (const line of String(output).split(/\r?\n/)) {
    if (!line.trim()) continue;
    const match = TAR_LINE.exec(line);
    if (!match) throw new Error(`unparseable tar listing line: ${line.slice(0, 120)}`);
    const typeChar = match[1][0];
    const mode = parseMode(match[1].slice(1, 10));
    let entryPath = match[2];
    let linkname;
    if (typeChar === "l") {
      const index = entryPath.indexOf(" -> ");
      if (index < 0) throw new Error(`symlink entry without target: ${line.slice(0, 120)}`);
      linkname = entryPath.slice(index + 4);
      entryPath = entryPath.slice(0, index);
    } else if (typeChar === "h") {
      const marker = " link to ";
      const index = entryPath.indexOf(marker);
      if (index >= 0) {
        linkname = entryPath.slice(index + marker.length);
        entryPath = entryPath.slice(0, index);
      }
    }
    const type = { "-": "file", d: "dir", l: "symlink", h: "hardlink" }[typeChar] ?? typeChar;
    entries.push({ path: entryPath, type, mode, linkname });
  }
  return entries;
}

function linkTarget(entry) {
  return entry.linkname ?? entry.link ?? entry.target;
}

function resolvesTo(entry, expected, byPath) {
  const target = linkTarget(entry);
  if (!target) return false;
  let resolved;
  if (String(target).startsWith("/")) {
    resolved = normalizePath(target);
  } else {
    const dir = path.posix.dirname(cleanPath(entry.path));
    resolved = path.posix.normalize(path.posix.join(dir, target));
  }
  return cleanPath(resolved) === expected && byPath.has(expected);
}

function checkGlobal(role, entry, p, segments, base, add) {
  const leakSegment = pathLeak(cleanPath(p));
  if (leakSegment) {
    add(p, `development asset segment (${leakSegment}) is not allowed in release images`);
  }
  if (hasDir(p, "\\.github")) add(p, "repository CI configuration (.github) is not a release asset");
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
  if (p === "usr/share/doc" || p === "usr/share/doc/" || p.startsWith("usr/share/doc/")) {
    const clean = cleanPath(p);
    const rest = clean.slice("usr/share/doc/".length).split("/").filter(Boolean);
    const type = entryType(entry);
    if (clean === "usr/share/doc") {
      // The /usr/share/doc directory entry itself is allowed.
    } else if (rest.length === 0 || (rest.length === 1 && (isDir(p) || type === "dir"))) {
      // A package directory entry at depth one.
    } else if (rest.length === 1 && type === "symlink") {
      const target = linkTarget(entry);
      const targetPath = target && String(target).startsWith("/")
        ? normalizePath(target)
        : path.posix.normalize(path.posix.join("usr/share/doc", String(target ?? "")));
      if (!target || targetPath.split("/").length !== 4 ||
          !targetPath.startsWith("usr/share/doc/")) {
        add(p, "only package directory entries and copyright files may remain under /usr/share/doc");
      }
    } else if (rest.length === 2 && rest[1] === "copyright" && !isDir(p) &&
               (type === undefined || type === "file")) {
      // A distro package copyright file at depth two.
    } else {
      add(p, "only distro package directories and copyright files may remain under /usr/share/doc");
    }
    if (rest.length === 2 && rest[1] === "copyright" && type !== undefined &&
        type !== "file") {
      add(p, "distro package copyright entries must be regular files");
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
}

function validateRequiredEntry(required, entry, byPath, add) {
  const type = entryType(entry);
  const hasMetadata = entry.type !== undefined || entry.mode !== undefined;
  if (!hasMetadata) return;
  if (required === "usr/local/bin/nodejs") {
    if (type === "symlink") {
      const target = byPath.get("usr/local/bin/node");
      const targetType = target ? entryType(target) : undefined;
      if (!resolvesTo(entry, "usr/local/bin/node", byPath) || targetType !== "file" ||
          (parseMode(target.mode) & 0o001) === 0) {
        add(required, "required nodejs symlink must resolve to executable usr/local/bin/node");
      }
      return;
    }
    if (type !== "file" || (parseMode(entry.mode) & 0o001) === 0) {
      add(required, "required nodejs must be an executable regular file or symlink to node");
    }
    return;
  }
  if (type === "symlink") {
    add(required, "required release asset must be a regular file, not a symlink");
    return;
  }
  if (type !== "file") {
    add(required, `required release asset must be a regular file, found ${type ?? "unknown"}`);
    return;
  }
  const mode = parseMode(entry.mode);
  if (REQUIRED_EXECUTABLE.has(required)) {
    if ((mode & 0o001) === 0) add(required, "required executable lacks execute permission");
  } else if ((mode & 0o004) === 0) {
    add(required, "required readable file lacks read permission");
  }
}

export function checkInventory(role, rawPaths) {
  if (!Object.prototype.hasOwnProperty.call(RELEASE_IMAGES, role)) {
    throw new Error(`unknown release role: ${role}`);
  }
  const entries = normalizeEntries(rawPaths);
  const byPath = new Map();
  for (const entry of entries) {
    const clean = cleanPath(entry.path);
    if (!byPath.has(clean)) byPath.set(clean, entry);
  }
  const paths = entries.map(entry => entry.path);
  const violations = [];
  const add = (p, reason) => violations.push(`${p}: ${reason}`);
  for (const entry of entries) {
    const p = entry.path;
    const clean = cleanPath(p);
    const segments = clean.split("/").filter(Boolean);
    const base = basename(p);
    checkGlobal(role, entry, p, segments, base, add);
    checkApp(role, p, segments, base, add);
  }
  for (const required of REQUIRED[role]) {
    const entry = byPath.get(required);
    if (!entry) add(required, "missing required release file");
    else validateRequiredEntry(required, entry, byPath, add);
  }
  if (!paths.some(p => /^usr\/share\/doc\/[^/]+\/copyright$/.test(cleanPath(p)))) {
    add("usr/share/doc/*/copyright", "missing distro package copyright files");
  }
  const repoLicense = "usr/share/licenses/agentic-heaven/LICENSE";
  if (!byPath.has(repoLicense)) add(repoLicense, "missing repository LICENSE");
  if (role === "worker" && !byPath.has("usr/local/LICENSE")) {
    add("usr/local/LICENSE", "missing Node/LICENSE file");
  }
  return { role, entries: entries.length, violations };
}

function removeContainer(spawnImpl, id) {
  return new Promise(resolve => {
    let done = false;
    const finish = () => {
      if (done) return;
      done = true;
      resolve();
    };
    let rm;
    try {
      rm = spawnImpl("docker", ["rm", "-f", id], { stdio: "ignore" });
    } catch {
      finish();
      return;
    }
    rm.on("error", finish);
    rm.on("close", finish);
  });
}

function exportListing(spawnImpl, id, image) {
  return new Promise((resolve, reject) => {
    let settled = false;
    const fail = error => {
      if (settled) return;
      settled = true;
      reject(error);
    };
    let exp;
    let tar;
    try {
      exp = spawnImpl("docker", ["export", id], { stdio: ["ignore", "pipe", "pipe"] });
      tar = spawnImpl("tar", ["-tvf", "-"], { stdio: ["pipe", "pipe", "pipe"] });
    } catch (error) {
      fail(error);
      return;
    }
    let out = "";
    let err = "";
    let tarErr = "";
    let expDone = false;
    let tarDone = false;
    exp.stderr.on("data", chunk => { err += chunk; });
    tar.stderr.on("data", chunk => { tarErr += chunk; });
    tar.stdout.on("data", chunk => { out += chunk; });
    exp.stdout.pipe(tar.stdin);
    const maybeFinish = () => {
      if (settled || !expDone || !tarDone) return;
      if (exp.exitCode !== 0 || tar.exitCode !== 0) {
        fail(new Error(`list ${image}: ${(err || tarErr).trim() || "command failed"}`));
        return;
      }
      try {
        settled = true;
        resolve(parseTarListing(out));
      } catch (error) {
        settled = true;
        reject(error);
      }
    };
    exp.on("error", error => {
      try { tar.kill?.(); } catch {}
      fail(error);
    });
    tar.on("error", error => {
      try { exp.kill?.(); } catch {}
      fail(error);
    });
    exp.on("close", code => { exp.exitCode = code; expDone = true; maybeFinish(); });
    tar.on("close", code => { tar.exitCode = code; tarDone = true; maybeFinish(); });
  });
}

export function listImage(image, spawnImpl = spawn) {
  return new Promise((resolve, reject) => {
    let create;
    try {
      create = spawnImpl("docker", ["create", image], { stdio: ["ignore", "pipe", "pipe"] });
    } catch (error) {
      reject(error);
      return;
    }
    let cid = "";
    let createErr = "";
    create.stdout.on("data", chunk => { cid += chunk; });
    create.stderr.on("data", chunk => { createErr += chunk; });
    create.on("error", reject);
    create.on("close", async code => {
      if (code !== 0) {
        reject(new Error(`docker create ${image}: ${createErr.trim()}`));
        return;
      }
      const id = cid.trim();
      if (!/^[0-9a-f]{12,64}$/.test(id)) {
        reject(new Error(`invalid container id for ${image}`));
        return;
      }
      let result;
      let failure;
      try {
        result = await exportListing(spawnImpl, id, image);
      } catch (error) {
        failure = error;
      }
      await removeContainer(spawnImpl, id);
      if (failure) reject(failure);
      else resolve(result);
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
