import test from "node:test";
import assert from "node:assert/strict";

import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";

import {
  RELEASE_IMAGES,
  checkInventory,
  listImage,
  normalizeInventory,
  parseTarListing,
} from "./release-inventory.mjs";

const common = [
  "usr/lib/x86_64-linux-gnu/libc.so.6",
  "usr/share/doc/base-files/copyright",
  "usr/share/licenses/agentic-heaven/LICENSE",
];
const workerSources = [
  "agent-child.js",
  "checkout.js",
  "codemode.js",
  "config.js",
  "durable.js",
  "errors.js",
  "git.js",
  "job-context.js",
  "log.js",
  "models.js",
  "pr.js",
  "prompt.js",
  "tools.js",
].map(file => `app/src/${file}`);

const valid = {
  orchestrator: [
    ...common,
    "usr/local/bin/orchestrator",
    "usr/bin/bash",
    "usr/bin/bwrap",
    "usr/bin/git",
    "usr/bin/setpriv",
    "usr/bin/mount",
    "usr/bin/cp",
    "etc/ssl/certs/ca-certificates.crt",
  ],
  "model-proxy": [...common, "usr/local/bin/model-proxy"],
  console: [...common, "usr/local/bin/console"],
  reviewer: [...common, "usr/local/bin/reviewer", "usr/bin/setpriv"],
  pm: [...common, "usr/local/bin/pm", "usr/bin/setpriv"],
  worker: [
    ...common,
    "usr/local/bin/worker",
    "usr/local/bin/worker-start",
    "usr/local/bin/node",
    "usr/local/bin/nodejs",
    "usr/local/LICENSE",
    "usr/bin/bash",
    "usr/bin/git",
    "usr/bin/setpriv",
    "etc/ssl/certs/ca-certificates.crt",
    "app/package.json",
    "app/bolt/worker.js",
    ...workerSources,
    "app/node_modules/@earendil-works/chord/package.json",
  ],
  validator: [
    ...common,
    "usr/local/bin/validator",
    "app/bin/visual-harness.sh",
    "app/bin/validator-screenshot",
    "usr/bin/bash",
    "usr/bin/git",
    "usr/bin/setpriv",
    "etc/ssl/certs/ca-certificates.crt",
  ],
};

const EXECUTABLE = new Set([
  "usr/local/bin/orchestrator", "usr/local/bin/model-proxy",
  "usr/local/bin/console", "usr/local/bin/reviewer", "usr/local/bin/pm",
  "usr/local/bin/worker", "usr/local/bin/worker-start", "usr/local/bin/node",
  "usr/local/bin/nodejs", "usr/local/bin/validator",
  "app/bin/visual-harness.sh", "app/bin/validator-screenshot",
  "usr/bin/bash", "usr/bin/bwrap", "usr/bin/git", "usr/bin/setpriv",
  "usr/bin/mount", "usr/bin/cp",
]);

function makeEntry(raw) {
  if (raw && typeof raw === "object") return raw;
  const isDir = raw.endsWith("/");
  const clean = raw.replace(/\/$/, "");
  return {
    path: raw,
    type: isDir ? "dir" : "file",
    mode: isDir ? 0o755 : EXECUTABLE.has(clean) ? 0o755 : 0o644,
  };
}

function violations(role, extra = [], remove = []) {
  const removed = new Set(remove);
  const entries = [...valid[role], ...extra]
    .map(makeEntry)
    .filter(entry => !removed.has(entry.path) && !removed.has(entry.path.replace(/\/$/, "")));
  return checkInventory(role, entries).violations;
}

test("the release image map covers every shipped service", () => {
  assert.deepEqual(Object.keys(RELEASE_IMAGES).sort(), [
    "console", "model-proxy", "orchestrator", "pm", "reviewer", "validator", "worker",
  ]);
  assert.equal(RELEASE_IMAGES["model-proxy"], "agentic-heaven/model-proxy:local");
  assert.equal(RELEASE_IMAGES.console, "agentic-heaven/console:local");
  assert.equal(RELEASE_IMAGES.worker, "agentic-heaven/worker:local");
});

test("leading slashes and dot paths are normalized", () => {
  assert.deepEqual(normalizeInventory(["/usr/bin/bash", "./app/src/config.js", "", "  app/x.js\n"]), [
    "usr/bin/bash",
    "app/src/config.js",
    "app/x.js",
  ]);
});

test("valid inventories pass for every release role", () => {
  for (const role of Object.keys(valid)) {
    assert.deepEqual(checkInventory(role, valid[role].map(makeEntry)).violations, [], role);
  }
});

test("development trees and build configuration are rejected everywhere", () => {
  const leaks = [
    "app/docs/guide.md",
    "app/doc/guide.md",
    "app/e2e/runner.sh",
    "app/tests/example.test.js",
    "app/.github/workflows/ci.yml",
    "app/Cargo.toml",
    "app/Cargo.lock",
    "app/target/release/orchestrator",
    "app/package-lock.json",
    "app/node_modules/.package-lock.json",
    "app/node_modules/pkg/test/index.js",
    "app/node_modules/pkg/tests/index.js",
    "app/node_modules/pkg/docs/readme.md",
    "app/node_modules/pkg/mocks/client.js",
    "app/node_modules/pkg/fixtures/data.json",
    "app/node_modules/pkg/example/demo.js",
    "app/node_modules/pkg/browser-test/test.js",
    "app/node_modules/pkg/mock-client.js",
    "app/node_modules/pkg/fixture-data.json",
    "app/node_modules/pkg/test-utils/index.js",
    "app/node_modules/pkg/docs-old/index.js",
    "app/node_modules/pkg/my-fixtures/index.js",
    "usr/share/doc/git/contrib/coccinelle/tests/",
    "usr/share/pkg/doc/guide.md",
    "usr/share/pkg/__tests__/index.js",
    "usr/share/pkg/mocks/client.js",
    "usr/share/pkg/fixtures/data.json",
    "usr/share/pkg/test-utils/index.js",
    "usr/share/pkg/docs-old/guide.md",
    "usr/include/docs/guide.md",
    "usr/lib/python3.11/site-packages/test-utils/index.js",
  ];
  for (const role of Object.keys(valid)) {
    for (const leak of leaks) {
      assert.ok(violations(role, [leak]).some(message => message.includes(leak)),
        `${role} should reject ${leak}`);
    }
  }
});

test("package manager tooling and Node are rejected outside allowed roles", () => {
  const tooling = [
    "usr/local/bin/npm",
    "usr/local/bin/npx",
    "usr/local/bin/yarn",
    "usr/local/bin/corepack",
    "usr/local/lib/node_modules/npm/lib/npm.js",
    "usr/local/lib/node_modules/corepack/dist/corepack.js",
  ];
  for (const role of Object.keys(valid)) {
    for (const leak of tooling) {
      assert.ok(violations(role, [leak]).length > 0, `${role} should reject ${leak}`);
    }
  }
  for (const role of Object.keys(valid).filter(role => role !== "worker")) {
    assert.ok(violations(role, ["usr/local/bin/node"]).some(message => message.includes("Node")),
      `${role} must reject Node`);
    assert.ok(violations(role, ["usr/bin/node"]).length > 0, `${role} must reject /usr/bin/node`);
    assert.ok(violations(role, ["usr/share/nodejs/pkg/index.js"]).length > 0,
      `${role} must reject distro Node packages`);
  }
  assert.deepEqual(violations("worker"), []);
});

test("non-release binaries are rejected everywhere", () => {
  for (const role of Object.keys(valid)) {
    assert.ok(violations(role, ["usr/local/bin/e2e-fixture"]).some(m => m.includes("e2e-fixture")));
    assert.ok(violations(role, ["usr/local/bin/ah"]).some(m => m.includes("ah")));
    assert.ok(violations(role, ["app/e2e-fixture/helper.js"]).length > 0);
  }
});

test("OS/runtime files are distinguished from development leakage", () => {
  const osOnly = [
    "usr/share/icons/Adwaita/cursors/target",
    "usr/bin/test",
    "usr/bin/test_physfs",
    "usr/lib/python3.11/test/support.py",
    "usr/lib/python3.11/unittest/mock.py",
    "usr/lib/python3.11/lib-dynload/_ctypes_test.cpython-311-x86_64-linux-gnu.so",
    "usr/include/boost/test/tree/fixture.hpp",
    "usr/include/openssl/self_test.h",
    "usr/lib/systemd/network/80-ethernet.network.example",
    "usr/lib/x86_64-linux-gnu/libhwy_test.so.1",
    "usr/share/perl/5.36.0/Test/Simple.pm",
    "usr/share/cmake-3.25/Help/prop_test/COST.rst",
    "usr/share/doc-base/base-passwd.users-and-groups",
    "usr/lib/x86_64-linux-gnu/libcurl-gnutls.so.4",
  ];
  for (const role of Object.keys(valid)) {
    assert.deepEqual(violations(role, osOnly), [], role);
  }
  assert.ok(violations("orchestrator", ["usr/share/doc/git/contrib/coccinelle/tests/"]).length > 0);
  assert.ok(violations("worker", ["usr/share/doc/git/contrib/coccinelle/tests/"]).length > 0);
  assert.ok(violations("worker", ["usr/share/doc/ucf/examples/ucf_helper_functions/tests/"]).length > 0);
});

test("package copyrights and repository licenses are required", () => {
  for (const role of Object.keys(valid)) {
    assert.ok(violations(role, [], ["usr/share/doc/base-files/copyright"])
      .some(m => m.includes("copyright")), `${role} must require package copyrights`);
    assert.ok(violations(role, [], ["usr/share/licenses/agentic-heaven/LICENSE"])
      .some(m => m.includes("LICENSE")), `${role} must require the repository license`);
  }
  assert.ok(violations("worker", [], ["usr/local/LICENSE"]).some(m => m.includes("LICENSE")));
});

test("role-specific runtime requirements are enforced", () => {
  assert.ok(violations("orchestrator", [], ["usr/bin/bash"]).some(m => m.includes("bash")));
  assert.ok(violations("orchestrator", [], ["usr/bin/bwrap"]).some(m => m.includes("bwrap")));
  assert.ok(violations("orchestrator", ["usr/bin/curl"]).some(m => m.includes("curl")));

  assert.ok(violations("reviewer", [], ["usr/bin/setpriv"]).some(m => m.includes("setpriv")));
  assert.ok(violations("pm", [], ["usr/bin/setpriv"]).some(m => m.includes("setpriv")));
  for (const role of ["reviewer", "pm", "model-proxy", "console"]) {
    assert.ok(violations(role, ["usr/bin/bash"]).some(m => m.includes("bash")), `${role} bash`);
    assert.ok(violations(role, ["usr/bin/git"]).some(m => m.includes("git")), `${role} git`);
    assert.ok(violations(role, ["usr/bin/curl"]).length > 0, `${role} curl`);
  }
  for (const role of ["model-proxy", "console"]) {
    assert.ok(violations(role, ["usr/bin/setpriv"]).some(m => m.includes("setpriv")),
      `${role} must reject setpriv`);
  }

  assert.ok(violations("console", ["app/public/index.html"]).some(m => m.includes("app/public")));
  assert.ok(violations("console", ["app/public"]).some(m => m.includes("app/public")));
  assert.ok(violations("worker", ["app/src/main.js"]).length > 0);
  assert.ok(violations("worker", [], ["usr/local/bin/node"]).some(m => m.includes("node")));
  assert.ok(violations("worker", [], ["usr/local/bin/worker-start"]).some(m => m.includes("worker-start")));
  assert.ok(violations("worker", [], ["app/src/durable.js"]).some(m => m.includes("durable.js")));
  assert.ok(violations("validator", [], ["app/bin/visual-harness.sh"]).some(m => m.includes("visual-harness.sh")));
  assert.ok(violations("validator", ["usr/local/bin/node"]).some(m => m.includes("Node")));
});

test("/usr/share/doc allows only package directories and copyright files", () => {
  for (const role of Object.keys(valid)) {
    for (const leak of ["usr/share/doc/guide.md", "usr/share/doc/NEWS"]) {
      assert.ok(violations(role, [leak]).some(m => m.includes(leak) && m.includes("/usr/share/doc")),
        `${role} should reject top-level ${leak}`);
    }
    assert.ok(violations(role, ["usr/share/doc/base-files/NEWS"])
      .some(m => m.includes("base-files/NEWS")), `${role} should reject nested doc files`);
    assert.deepEqual(violations(role, ["usr/share/doc/base-files/"]), [], role);
    assert.deepEqual(violations(role, [
      { path: "usr/share/doc/libgcc-s1", type: "symlink", mode: 0o777, linkname: "gcc-12-base" },
    ]), [], role);
    assert.ok(violations(role, [
      { path: "usr/share/doc/libgcc-s1", type: "symlink", mode: 0o777, linkname: "../../../etc/passwd" },
    ]).some(m => m.includes("libgcc-s1")), `${role} should reject doc symlink escaping /usr/share/doc`);
  }
});

test("required assets are validated through tar metadata", () => {
  const replace = (role, target, overrides) => checkInventory(role, valid[role].map(makeEntry)
    .map(entry => entry.path === target ? { ...entry, ...overrides } : entry)).violations;

  assert.ok(replace("orchestrator", "usr/local/bin/orchestrator", { mode: 0o644 })
    .some(m => m.includes("orchestrator") && m.includes("execute")));
  assert.ok(replace("orchestrator", "usr/local/bin/orchestrator", { type: "dir" })
    .some(m => m.includes("orchestrator") && m.includes("regular file")));
  assert.ok(replace("orchestrator", "usr/local/bin/orchestrator", {
    type: "symlink", linkname: "orchestrator.real",
  }).some(m => m.includes("orchestrator") && m.includes("symlink")));
  assert.ok(replace("orchestrator", "usr/share/licenses/agentic-heaven/LICENSE", { mode: 0o600 })
    .some(m => m.includes("LICENSE") && m.includes("read")));
  assert.ok(replace("validator", "app/bin/visual-harness.sh", { mode: 0o644 })
    .some(m => m.includes("visual-harness.sh") && m.includes("execute")));

  const worker = valid.worker.map(makeEntry);
  const nodejs = worker.findIndex(entry => entry.path === "usr/local/bin/nodejs");
  worker[nodejs] = {
    path: "usr/local/bin/nodejs", type: "symlink", mode: 0o777, linkname: "/usr/local/bin/node",
  };
  assert.deepEqual(checkInventory("worker", worker).violations, []);
  worker[nodejs] = {
    path: "usr/local/bin/nodejs", type: "symlink", mode: 0o777, linkname: "/usr/local/bin/missing",
  };
  assert.ok(checkInventory("worker", worker).violations
    .some(m => m.includes("nodejs") && m.includes("symlink")));

  const parsed = parseTarListing([
    "-rwxr-xr-x 0/0 10 2026-01-01 00:00 usr/local/bin/worker",
    "lrwxrwxrwx 0/0 0 2026-01-01 00:00 usr/local/bin/nodejs -> /usr/local/bin/node",
  ].join("\n"));
  assert.deepEqual(parsed, [
    { path: "usr/local/bin/worker", type: "file", mode: 0o755, linkname: undefined },
    { path: "usr/local/bin/nodejs", type: "symlink", mode: 0o777, linkname: "/usr/local/bin/node" },
  ]);
});

test("docker containers are removed when export or tar fails", async () => {
  const makeFakeSpawn = (failure, calls) => (cmd, args) => {
    calls.push([cmd, ...args]);
    const child = new EventEmitter();
    child.stdout = new PassThrough();
    child.stderr = new PassThrough();
    child.stdin = new PassThrough();
    child.exitCode = null;
    child.kill = () => {};
    const run = fn => setImmediate(fn);
    if (cmd === "docker" && args[0] === "create") {
      run(() => {
        child.stdout.write("0123456789ab\n");
        child.emit("close", 0);
      });
    } else if (cmd === "docker" && args[0] === "export") {
      if (failure === "export") {
        child.stderr.write("export failed");
        run(() => child.emit("error", new Error("export failed")));
      } else if (failure === "export-exit") {
        child.stderr.write("export exit");
        run(() => child.emit("close", 1));
      } else run(() => child.emit("close", 0));
    } else if (cmd === "tar") {
      if (failure === "tar") run(() => child.emit("error", new Error("tar failed")));
      else if (failure === "tar-exit") {
        child.stderr.write("tar exit");
        run(() => child.emit("close", 2));
      } else run(() => child.emit("close", 0));
    } else if (cmd === "docker" && args[0] === "rm") {
      run(() => child.emit("close", 0));
    }
    return child;
  };

  for (const failure of ["export", "tar", "export-exit", "tar-exit"]) {
    const calls = [];
    await assert.rejects(listImage("agentic-heaven/test:local", makeFakeSpawn(failure, calls)),
      /failed|exit/);
    assert.deepEqual(calls.at(-1), ["docker", "rm", "-f", "0123456789ab"], failure);
  }

  const calls = [];
  assert.deepEqual(await listImage("agentic-heaven/test:local", makeFakeSpawn("success", calls)), []);
  assert.deepEqual(calls.at(-1), ["docker", "rm", "-f", "0123456789ab"], "success");
});

test("unknown roles fail closed", () => {
  assert.throws(() => checkInventory("fixture", []), /unknown release role/i);
  assert.throws(() => checkInventory("ah", []), /unknown release role/i);
});
