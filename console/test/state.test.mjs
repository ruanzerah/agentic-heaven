import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";

const INDEX = new URL("../public/index.html", import.meta.url);
const HTML = fs.readFileSync(INDEX, "utf8");

function loadConsoleState() {
  const match = HTML.match(/<script id="console-state">([\s\S]*?)<\/script>/);
  assert.ok(match, "index.html must embed the classic console-state script");
  const context = vm.createContext({ AbortController });
  vm.runInContext(match[1], context);
  assert.equal(typeof context.ConsoleState?.createConsoleState, "function");
  return context.ConsoleState.createConsoleState;
}

function fakeStorage(initial = {}) {
  const values = new Map(Object.entries(initial));
  const writes = [];
  return {
    writes,
    getItem(key) { return values.has(key) ? values.get(key) : null; },
    setItem(key, value) { writes.push([key, String(value)]); values.set(key, String(value)); },
    removeItem(key) { writes.push([key, null]); values.delete(key); },
  };
}

function response(data, status = 200) {
  return {
    ok: status >= 200 && status < 300,
    status,
    async text() { return data === undefined ? "" : JSON.stringify(data); },
  };
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

function plainFetch(handler) {
  const calls = [];
  const fetchImpl = (path, options = {}) => {
    calls.push({ path, options });
    return Promise.resolve(handler(path, options));
  };
  return { calls, fetchImpl };
}

function abortableFetch(handler) {
  const calls = [];
  const fetchImpl = (path, options = {}) => {
    calls.push({ path, options });
    return new Promise((resolve, reject) => {
      const signal = options.signal;
      if (signal?.aborted) {
        const error = new Error("Aborted");
        error.name = "AbortError";
        reject(error);
        return;
      }
      signal?.addEventListener("abort", () => {
        const error = new Error("Aborted");
        error.name = "AbortError";
        reject(error);
      }, { once: true });
      Promise.resolve(handler(path, options)).then(resolve, reject);
    });
  };
  return { calls, fetchImpl };
}

function makeState(handler, options = {}) {
  const createConsoleState = loadConsoleState();
  const transport = options.abortable ? abortableFetch(handler) : plainFetch(handler);
  const storage = options.storage || fakeStorage();
  const auth = [];
  const state = createConsoleState({
    fetchImpl: transport.fetchImpl,
    storage,
    onUnauthorized: (event) => auth.push(event),
  });
  return { state, calls: transport.calls, storage, auth };
}

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

test("project switching resets state synchronously and suppresses in-flight old responses", async () => {
  const atlasStatus = deferred();
  const ledgerStatus = deferred();
  const { state } = makeState((path) => {
    if (path.startsWith("/api/project")) {
      const id = new URL(path, "http://x").searchParams.get("project_id");
      return response({ project_id: id, status: "active" });
    }
    if (path === "/api/status?project_id=atlas") return atlasStatus.promise;
    if (path === "/api/status?project_id=ledger") return ledgerStatus.promise;
    throw new Error(`unexpected ${path}`);
  });
  state.workspaceMode = true;
  state.knownProjects = [
    { project_id: "atlas", status: "active" },
    { project_id: "ledger", status: "active" },
  ];
  const renders = [];
  const errors = [];
  let resetCalls = 0;
  const loadStatus = () => state.loadResource({
    path: () => state.withProject("/api/status"),
    onSuccess: (data, epoch) => renders.push({ project: state.selectedProjectId, data, epoch }),
    onError: (error, epoch) => errors.push({ error, epoch }),
  });
  const hooks = {
    onReset: () => { resetCalls += 1; },
    onProjectChange: () => {},
    onLoadView: loadStatus,
  };

  await state.selectProject("atlas", "active", hooks);
  assert.equal(state.selectedProjectId, "atlas");
  await flush();
  assert.equal(renders.length, 0);
  await state.selectProject("ledger", "active", hooks);
  assert.equal(resetCalls, 2);
  assert.equal(state.selectedProjectId, "ledger");
  atlasStatus.resolve(response({ project: { status: "active" }, counts: { tickets: 99 } }));
  await flush();
  assert.deepEqual(renders, []);
  assert.deepEqual(errors, []);
  ledgerStatus.resolve(response({ project: { status: "active" }, counts: { tickets: 1 } }));
  await flush();
  assert.equal(renders.length, 1);
  assert.equal(renders[0].project, "ledger");
  assert.equal(renders[0].data.counts.tickets, 1);
});

test("cancellation ignores aborted work and retry renders after failure", async () => {
  const first = deferred();
  let attempt = 0;
  const { state } = makeState((path) => {
    if (path === "/api/status?project_id=atlas") {
      attempt += 1;
      if (attempt === 1) return first.promise;
      if (attempt === 2) return Promise.reject(new TypeError("offline"));
      return response({ counts: { tickets: 3 } });
    }
    return response({ project: { status: "active" } });
  }, { abortable: true });
  state.workspaceMode = true;
  state.selectedProjectId = "atlas";
  state.knownProjects = [{ project_id: "atlas", status: "active" }];
  const events = [];
  const loader = () => state.loadResource({
    path: () => state.withProject("/api/status"),
    onSuccess: (data) => events.push(["ok", data.counts.tickets]),
    onError: (error) => events.push(["err", error.message]),
  });

  const cancelled = loader();
  await flush();
  state.beginEpoch();
  first.resolve(response({ counts: { tickets: 1 } }));
  await cancelled;
  assert.deepEqual(events, []);

  await loader();
  assert.equal(events.length, 1);
  assert.match(events[0][1], /Network failure/);
  await loader();
  assert.deepEqual(events[1], ["ok", 3]);
});

test("401 clears the memory token and logout clears authorization", async () => {
  const { state, calls, storage, auth } = makeState((path) => {
    if (path === "/api/status") {
      return response({ error: { code: "unauthorized", message: "bad token" } }, 401);
    }
    return response({ ok: true });
  });
  state.setToken("memory-secret");
  state.workspaceMode = true;
  assert.equal(state.storedProjectId(), null);
  state.persistProjectId("atlas");
  assert.deepEqual(storage.writes, [["console.selectedProjectId", "atlas"]]);

  await assert.rejects(state.api("/api/status"), (error) => {
    assert.equal(error.status, 401);
    assert.equal(error.code, "unauthorized");
    return true;
  });
  assert.equal(calls[0].options.headers.authorization, "Bearer memory-secret");
  assert.equal(state.token, "");
  assert.equal(auth.length, 1);
  assert.deepEqual(storage.writes, [["console.selectedProjectId", "atlas"]]);

  state.setToken("another-secret");
  state.logout();
  assert.equal(state.token, "");
  assert.equal(auth.length, 2);
  await state.api("/health");
  assert.equal(calls[1].options.headers.authorization, undefined);
  assert.deepEqual(storage.writes, [["console.selectedProjectId", "atlas"]]);
});

test("switching projects clears drafts and invokes reset before project metadata resolves", async () => {
  const metadata = deferred();
  const { state, calls } = makeState((path) => {
    if (path.startsWith("/api/project")) return metadata.promise;
    return response({});
  });
  state.workspaceMode = true;
  state.selectedProjectId = "atlas";
  state.selectedProjectStatus = "active";
  state.knownProjects = [
    { project_id: "atlas", status: "active" },
    { project_id: "ledger", status: "active" },
  ];
  state.chatMessages = [{ message_id: 1, message: "old" }];
  state.chatSince = 1;
  state.lastRequestId = "request-old";
  state.editingProjectId = "atlas";
  const order = [];
  const hooks = {
    onReset: () => {
      order.push("reset");
      assert.equal(state.editingProjectId, null);
      assert.deepEqual(state.chatMessages, []);
      assert.equal(state.chatSince, 0);
      assert.equal(state.lastRequestId, null);
    },
    onProjectChange: () => order.push("change"),
    onLoadView: () => order.push("view"),
  };
  const pending = state.selectProject("ledger", "active", hooks);
  assert.deepEqual(order, ["reset", "change"]);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].path, "/api/project?project_id=ledger");
  metadata.resolve(response({ project_id: "ledger", status: "active" }));
  await pending;
  assert.deepEqual(order, ["reset", "change", "change", "view"]);
  assert.equal(state.storedProjectId(), "ledger");
});

test("create auto-selects the new project and announces the selection", async () => {
  const { state, calls, storage } = makeState((path, options) => {
    if (path === "/api/projects" && options.method === "POST") {
      return response({ project_id: "harbor" });
    }
    if (path === "/api/project?project_id=harbor") {
      return response({ project_id: "harbor", status: "active" });
    }
    throw new Error(`unexpected ${path}`);
  });
  state.workspaceMode = true;
  state.selectedProjectId = "atlas";
  state.knownProjects = [{ project_id: "atlas", status: "active" }];
  const announced = [];
  let afterCreate = 0;
  const hooks = { onReset() {}, onProjectChange() {}, onLoadView() {} };
  const id = await state.completeProjectCreate({
    epoch: state.requestEpoch,
    fallbackId: "harbor",
    createRequest: () => state.api("/api/projects", {
      method: "POST",
      body: { project_id: "harbor", repo_path: "/repos/harbor" },
    }),
    afterCreate: () => { afterCreate += 1; },
    refreshProjects: async () => { state.knownProjects.push({ project_id: "harbor", status: "active" }); },
    selectProject: (projectId, statusHint) => state.selectProject(projectId, statusHint, hooks),
    onAnnounce: (projectId) => announced.push(projectId),
  });
  assert.equal(id, "harbor");
  assert.equal(afterCreate, 1);
  assert.equal(state.selectedProjectId, "harbor");
  assert.deepEqual(announced, ["harbor"]);
  assert.deepEqual(storage.writes, [["console.selectedProjectId", "harbor"]]);
  assert.equal(calls[0].options.headers["content-type"], "application/json");
  assert.deepEqual(JSON.parse(calls[0].options.body), {
    project_id: "harbor",
    repo_path: "/repos/harbor",
  });
});

test("create preserves a manual selection made during the project refresh", async () => {
  const refreshGate = deferred();
  let refreshStarted = false;
  const { state } = makeState((path, options) => {
    if (path === "/api/projects" && options.method === "POST") {
      return response({ project_id: "summit" });
    }
    if (path === "/api/project?project_id=ledger") {
      return response({ project_id: "ledger", status: "active" });
    }
    throw new Error(`unexpected ${path}`);
  });
  state.workspaceMode = true;
  state.selectedProjectId = "atlas";
  state.knownProjects = [
    { project_id: "atlas", status: "active" },
    { project_id: "ledger", status: "active" },
  ];
  const announced = [];
  const hooks = { onReset() {}, onProjectChange() {}, onLoadView() {} };
  const pending = state.completeProjectCreate({
    epoch: state.requestEpoch,
    fallbackId: "summit",
    createRequest: () => state.api("/api/projects", {
      method: "POST",
      body: { project_id: "summit", repo_path: "/repos/summit" },
    }),
    refreshProjects: async () => {
      refreshStarted = true;
      await refreshGate.promise;
      state.knownProjects.push({ project_id: "summit", status: "active" });
    },
    selectProject: (projectId, statusHint) => state.selectProject(projectId, statusHint, hooks),
    onAnnounce: (projectId) => announced.push(projectId),
  });
  while (!refreshStarted) await flush();
  await state.selectProject("ledger", "active", hooks);
  refreshGate.resolve();
  assert.equal(await pending, null);
  assert.equal(state.selectedProjectId, "ledger");
  assert.deepEqual(announced, []);
});

test("stale responses are ignored when the selection epoch changes", async () => {
  const gate = deferred();
  const { state } = makeState(() => gate.promise);
  state.workspaceMode = true;
  state.selectedProjectId = "atlas";
  const events = [];
  const pending = state.loadResource({
    path: () => state.withProject("/api/status"),
    onSuccess: (data) => events.push(["ok", data]),
    onError: (error) => events.push(["err", error.message]),
  });
  const oldEpoch = state.requestEpoch;
  state.beginEpoch();
  assert.equal(state.isCurrent(oldEpoch), false);
  gate.resolve(response({ project: { status: "active" } }));
  await pending;
  await flush();
  assert.deepEqual(events, []);
});

test("legacy selectProject awaits the status load before resolving", async () => {
  const gate = deferred();
  const { state, calls } = makeState((path) => {
    if (path === "/api/status") return gate.promise;
    throw new Error(`unexpected ${path}`);
  });
  state.workspaceMode = false;
  state.selectedProjectId = "legacy";
  state.selectedProjectStatus = "active";
  state.knownProjects = [{ project_id: "legacy", status: "active" }];
  const renders = [];
  let settled = false;
  const pending = state.selectProject("legacy", "active", {
    onReset() {},
    onProjectChange() {},
    onLoadView: () => state.loadResource({
      path: () => state.withProject("/api/status"),
      onSuccess: (data) => renders.push(data),
    }),
  }).then((value) => {
    settled = true;
    return value;
  });

  await flush();
  assert.equal(settled, false);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].path, "/api/status");
  gate.resolve(response({ counts: { tickets: 2 } }));
  await pending;
  assert.equal(settled, true);
  assert.equal(renders.length, 1);
  assert.equal(renders[0].counts.tickets, 2);
});
