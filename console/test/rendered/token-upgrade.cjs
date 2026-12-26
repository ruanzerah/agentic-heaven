// Synthetic same-origin upgrade: use an isolated, in-memory browser profile.
const { app, BrowserWindow } = require('electron');
const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { createServer } = require('node:http');
const { once } = require('node:events');

app.enableSandbox();
app.whenReady().then(async () => {
  const html = readFileSync('/app/public/index.html');
  const server = createServer((req, res) => {
    if (req.url === '/' || req.url === '/previous') {
      res.writeHead(200, { 'Content-Type': 'text/html' });
      res.end(req.url === '/' ? html : '<title>Previous release fixture</title>');
    } else {
      res.writeHead(401, { 'Content-Type': 'application/json' });
      res.end('{}');
    }
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const origin = `http://127.0.0.1:${server.address().port}`;
  const win = new BrowserWindow({ show: false, webPreferences: {
    partition: 'synthetic-upgrade', sandbox: true, contextIsolation: true, nodeIntegration: false,
  } });
  try {
    await win.loadURL(`${origin}/previous`);
    await win.webContents.executeJavaScript(`
      localStorage.setItem('openbot_token', 'synthetic');
      localStorage.setItem('console_token', 'synthetic');
      localStorage.setItem('console.selectedProjectId', 'fixture');
    `);
    await win.loadURL(origin);
    const keys = await win.webContents.executeJavaScript('Object.keys(localStorage).sort()');
    assert.deepEqual(keys, ['console.selectedProjectId']);
    console.log('PASS: Console upgrade removed both stored credential keys and kept the project selection');
  } finally {
    win.destroy();
    server.close();
  }
}).then(() => app.exit(0), error => { console.error(error); app.exit(1); });
