const { app, BrowserWindow } = require("electron");
const assert = require("node:assert/strict");
const path = require("node:path");
const { networkInterfaces } = require("node:os");
const { setTimeout: delay } = require("node:timers/promises");

app.enableSandbox();
app.on("window-all-closed", () => {});

const tickets = [
  { project_id: "atlas", title: "Draw map", description: "Add contour lines" },
  { project_id: "ledger", title: "Export sales", description: "Generate CSV" },
].map(ticket => ({ ...ticket, ticket_id: "T-0001", status: "backlog" }));

async function until(label, check) {
  const deadline = Date.now() + 5000;
  while (Date.now() < deadline) {
    if (await check()) return;
    await delay(20);
  }
  throw Error(`Timed out waiting for ${label}`);
}

async function exercise(baseUrl, identity) {
  const workspace = identity === "workspace";
  const win = new BrowserWindow({
    webPreferences: {
      partition: identity, sandbox: true, contextIsolation: true, nodeIntegration: false,
      preload: path.join(__dirname, "preload.cjs"),
    },
  });
  const web = win.webContents;
  const run = script => web.executeJavaScript(script);
  const click = selector => run(`document.querySelector(${JSON.stringify(selector)}).click()`);
  const visible = selector => until(selector, () => run(`document.querySelector(${JSON.stringify(selector)})?.checkVisibility()`));
  const requests = web.session.webRequest;
  let refreshId;
  let expectRefresh = false;
  requests.onBeforeRequest(({ id, url, method }, done) => {
    const target = new URL(url);
    if (expectRefresh && method === "GET" && target.pathname === "/api/projects") {
      refreshId = id;
      expectRefresh = false;
    }
    done({ cancel: target.origin !== baseUrl });
  });
  web.setWindowOpenHandler(() => ({ action: "deny" }));
  const held = [];
  let pendingProject;
  let pendingPath;
  let failStatus = false;
  let statusCode;
  requests.onHeadersReceived(({ id, method, url, statusCode: code }, done) => {
    const target = new URL(url);
    if (method === "POST" && target.pathname === "/api/projects" && code === 200) expectRefresh = true;
    if (id === refreshId) {
      held.push(done);
      return;
    }
    if (target.pathname === "/api/status") statusCode = code;
    if (pendingProject && target.pathname === pendingPath && target.searchParams.get("project_id") === pendingProject) {
      held.push(done);
    } else done({ cancel: failStatus && target.pathname === "/api/status" });
  });
  function release(cancel = false) {
    refreshId = undefined;
    pendingProject = undefined;
    for (const done of held.splice(0)) done({ cancel });
  }

  async function login(id) {
    await run(`document.querySelector('#access-token').value = ${JSON.stringify(`fixture-${id}`)}`);
    await click("#login-btn");
  }
  async function checkTicket(id) {
    const expected = tickets.find(t => t.project_id === id);
    await visible("#tickets-list .card h2");
    assert.equal(await run(`document.querySelector('#active-project').innerText`), `Active project: ${id} · active`);
    const text = await run(`document.querySelector('#tickets-list').innerText`);
    assert.equal(await run(`document.querySelectorAll('#tickets-list .card').length`), 1);
    for (const value of [expected.ticket_id, expected.title, expected.description]) assert.ok(text.includes(value), text);
    const other = tickets.find(t => t !== expected);
    assert.ok(!text.includes(other.title) && !text.includes(other.description), text);
    console.log(`PASS ${identity}: ${id} T-0001 ${expected.title}`);
  }
  async function checkStatus(id) {
    await click('[data-view="status"]');
    await visible("#status-tickets .row");
    const ticket = tickets.find(t => t.project_id === id);
    assert.deepEqual(await run(`Array.from(document.querySelectorAll('#status-tickets .row span'), s => s.innerText)`),
      [ticket.ticket_id, ticket.status, ticket.title]);
    const counts = await run(`Array.from(document.querySelectorAll('#status-grid .value'), s => s.innerText)`);
    assert.deepEqual(counts, id === "atlas" ? ["1", "1", "1", "0", "0", "0"] : ["1", "0", "0", "0", "0", "0"]);
    assert.equal(await run(`document.querySelector('#status-prs').innerText.includes('PR 12')`), id === "atlas");
    console.log(`PASS ${id} status: ${ticket.title}, scoped PRs and six counts`);
  }
  const statusSnapshot = () => run(`['status-tickets', 'status-prs', 'status-grid'].map(id => document.getElementById(id).innerText)`);
  async function checkCreation(project, manualSelection) {
    await run(`document.querySelector('#create-project-id').value = ${JSON.stringify(project)};
      document.querySelector('#create-repo-path').value = ${JSON.stringify(`/repos/${project}`)}`);
    await click('#project-create-submit');
    await visible('#confirm-ok');
    await click('#confirm-ok');
    await until('post-create project refresh', () => held.length);
    assert.equal(await run(`document.querySelector('#project-create-submit').disabled`), true);
    if (manualSelection) {
      const select = `[aria-label="Select project ${manualSelection}"]`;
      await visible(select);
      await click(select);
    }
    release();
    await until('create handler finished', () => run(`!document.querySelector('#project-create-submit').disabled`));
    const expected = manualSelection || project;
    assert.equal(await run(`document.querySelector('#active-project').innerText`), `Active project: ${expected} · active`);
    assert.equal(await run(`document.querySelector('#project-action-status').textContent`),
      manualSelection ? '' : `Project ${project} created and selected.`);
    await visible(`[aria-label="Selected project ${expected}"]`);
    console.log(`PASS created ${project}: ${manualSelection ? 'manual' : 'automatic'} selection ${expected}`);
  }
  try {
    await win.loadURL(baseUrl);
    assert.equal(await run("window.rendererSandboxed && typeof require === 'undefined'"), true);
    await visible("#access-token");
    if (!workspace) {
      const other = identity === "atlas" ? "ledger" : "atlas";
      statusCode = undefined;
      await login(other);
      await until("login rejection", () => run(`!!document.querySelector('#login-error').innerText`));
      assert.equal(statusCode, 401);
      await visible("#access-token");
      console.log(`PASS ${identity}: rejected ${other} login (401)`);
    }
    await login(identity);
    await visible('[data-view="tickets"]');
    await click('[data-view="tickets"]');
    await checkTicket(workspace ? "atlas" : identity);
    if (!workspace) return;
    await checkStatus("atlas");
    await click('[data-view="approvals"]');
    await visible('#approvals-list button');
    await click('#approvals-list input[type=checkbox]');
    await click('[data-view="artifacts"]');
    await visible('#artifacts-list button');
    await click('#artifacts-list button');
    await visible('#artifacts-list pre');
    await click('[data-view="chat"]');
    await visible('#chat-list .msg');
    await run(`document.querySelector('#chat-input').value = 'Atlas draft'`);
    for (const id of ["ledger", "atlas"]) {
      await click('[data-view="projects"]');
      const select = `[aria-label="Select project ${id}"]`;
      await visible(select);
      if (id === "ledger") {
        await click('[aria-label="Edit project atlas"]');
        await visible('#project-edit-submit');
      }
      const residual = await run(`(() => {
        document.querySelector(${JSON.stringify(select)}).click();
        return ['#status-tickets', '#status-prs', '#status-grid', '#tickets-list', '#approvals-list',
          '#artifacts-list', '#chat-error', '#chat-list .msg', '#edit-project-id'].filter(selector =>
          document.querySelector(selector)?.hasChildNodes()).concat(document.querySelector('#chat-input').value ? ['draft'] : []);
      })()`);
      pendingProject = id;
      pendingPath = "/api/status";
      await click('[data-view="status"]');
      await until(`delayed ${id} status`, () => held.length);
      await visible("#status-tickets");
      assert.equal(await run(`document.querySelector('#active-project').innerText`), `Active project: ${id} · active`);
      const pending = await statusSnapshot();
      // The project metadata response can also trigger a status refresh.
      failStatus = true;
      release(true);
      await visible('#status-grid [role=alert]');
      const failed = await statusSnapshot();
      assert.match(failed[2], /Error loading status/);
      assert.deepEqual({ residual, pending, afterError: failed.slice(0, 2) },
        { residual: [], pending: ["", "", ""], afterError: ["", ""] });
      assert.equal(await run(`document.querySelectorAll('#status-grid .stat').length`), 0);
      assert.equal(await run(`document.querySelector('#project-edit-card').classList.contains('hidden')`), true);
      console.log(`PASS ${id}: panels cleared synchronously; pending and failed status contain no old data`);
      failStatus = false;
      await checkStatus(id);
      pendingProject = id;
      pendingPath = "/api/tickets";
      await click('[data-view="tickets"]');
      await until(`delayed ${id} response`, () => held.length);
      await visible("#tickets-list");
      assert.equal(await run(`document.querySelector('#active-project').innerText`), `Active project: ${id} · active`);
      assert.equal(await run(`document.querySelector('#tickets-list').innerText`), "");
      console.log(`PASS ${id} pending: no previous ticket or promotion button`);
      release();
      await checkTicket(id);
    }
    await click('[data-view="projects"]');
    await visible('#project-create-submit');
    await checkCreation('harbor');
    await checkCreation('summit', 'ledger');
    await click('#project-refresh');
    await visible('[aria-label="Select project summit"]');
    await click('[data-view="tickets"]');
    await checkTicket('ledger');
  } finally {
    release();
    win.destroy();
  }
}

async function main() {
  assert.equal(process.env.OPENBOT_BIN, "/openbot", "Use the isolated run.sh launcher");
  assert.deepEqual(Object.keys(networkInterfaces()), ["lo"]);
  const { startMockMcp, startOpenBot } = await import("../helpers.js");
  const projects = tickets.map(({ project_id }) => ({ project_id, status: "active", repo_path: `/repos/${project_id}` }));
  for (const identity of ["atlas", "ledger", "workspace"]) {
    const token = `fixture-mcp-${identity}`;
    const mcp = await startMockMcp({ projects, tickets, token, projectId: "atlas",
      approvals: [{ project_id: "atlas", approval_id: "AP-1", pr_id: 12, status: "pending" }],
    });
    mcp.state.chat.push({ project_id: "atlas", message_id: 1, sender: "pm", message: "Atlas only" });
    let bot;
    try {
      bot = await startOpenBot({
        mcpUrl: mcp.url, accessToken: `fixture-${identity}`,
        ...(identity === "workspace" ? { workspaceToken: token } : { projectId: identity, token }),
      });
      await exercise(bot.baseUrl, identity);
    } finally {
      await bot?.close();
      await mcp.close();
    }
  }
  console.log(`PASS Electron ${process.versions.electron}: sandboxed renderers, loopback only`);
}

app.whenReady().then(main).then(() => app.exit(0), error => {
  console.error(error);
  app.exit(1);
});
