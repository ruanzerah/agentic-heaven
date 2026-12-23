'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');

const {
  createModelProxy,
  createRateLimiter,
  validateBaseUrl,
  normalizeAlias,
} = require('../server');

function startServer(handler) {
  return new Promise((resolve) => {
    const calls = [];
    const server = http.createServer(async (req, res) => {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const raw = Buffer.concat(chunks).toString('utf8');
      let json = null;
      try {
        json = raw ? JSON.parse(raw) : null;
      } catch {
        json = null;
      }
      const call = { method: req.method, url: req.url, headers: req.headers, raw, json };
      calls.push(call);
      try {
        await handler(req, res, call, calls);
      } catch (error) {
        res.writeHead(500, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: String((error && error.message) || error) }));
      }
    });
    server.listen(0, '127.0.0.1', () => {
      resolve({
        server,
        calls,
        url: `http://127.0.0.1:${server.address().port}`,
        close: () => new Promise((r) => server.close(() => r())),
      });
    });
  });
}

async function startProxy(options = {}) {
  const dataDir = options.dataDir || fs.mkdtempSync(path.join(os.tmpdir(), 'model-proxy-test-'));
  const ownsDir = !options.dataDir;
  if (process.env.PROXY_BIN && !options.reference) {
    const { spawn } = require('node:child_process');
    const { once } = require('node:events');
    const seed = path.join(dataDir, 'seed.json');
    if (options.config) fs.writeFileSync(seed, JSON.stringify(options.config), {mode: 0o600});
    const child = spawn(process.env.PROXY_BIN, [], {env: {
      ...options.env, MODEL_PROXY_CONFIG_FILE: options.config ? seed : '',
      MODEL_PROXY_DATA_DIR: dataDir, MODEL_PROXY_BIND: '127.0.0.1', MODEL_PROXY_PORT: '0',
      MODEL_PROXY_ADMIN_TOKEN: options.adminToken, MODEL_PROXY_BUDGET_USD: options.budgetUsd,
      MODEL_PROXY_BUDGET_ALIAS: options.budgetAlias, MODEL_PROXY_MAX_QUEUE: options.maxQueue,
      MODEL_PROXY_MAX_ATTEMPTS: options.maxAttempts, MODEL_PROXY_RETRY_BASE_MS: '2',
      MODEL_PROXY_ALLOW_INSECURE_HTTP: '1', MODEL_PROXY_CATALOG_SYNC_SECS: '0',
    }, stdio: ['ignore','pipe','inherit']});
    const exit = once(child, 'exit');
    const base = await Promise.race([once(child.stdout,'data').then(([s])=>s.toString().trim()),
      exit.then(()=>{throw Error('proxy exited before listening')})]);
    return {base, dataDir, close: async () => {
      child.kill(); await exit;
      if (ownsDir) fs.rmSync(dataDir,{recursive:true, force:true});
    }};
  }
  const proxy = createModelProxy({
    allowInsecure: true,
    syncSecs: 0,
    retryBaseMs: 2,
    env: {},
    ...options,
    dataDir,
  });
  await new Promise((resolve) => proxy.server.listen(0, '127.0.0.1', resolve));
  const base = `http://127.0.0.1:${proxy.server.address().port}`;
  return {
    proxy,
    base,
    dataDir,
    close: async () => {
      await proxy.close();
      proxy.server.closeAllConnections?.();
      if (ownsDir) fs.rmSync(dataDir, { recursive: true, force: true });
    },
  };
}

async function jsonRequest(url, { method = 'GET', token, body } = {}) {
  const headers = {};
  if (token) headers.authorization = `Bearer ${token}`;
  if (body !== undefined) headers['content-type'] = 'application/json';
  const response = await fetch(url, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  let json = null;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    json = null;
  }
  return { status: response.status, headers: response.headers, text, json };
}

function sendChatOk(res, content = 'ok', usage = { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 }, extra = {}) {
  const payload = {
    id: 'chatcmpl-test',
    object: 'chat.completion',
    created: 1700000000,
    model: 'upstream-model',
    choices: [
      {
        index: 0,
        message: { role: 'assistant', content, ...extra },
        finish_reason: extra.tool_calls ? 'tool_calls' : 'stop',
      },
    ],
    usage,
  };
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify(payload));
}

function responsesSse(res, toolsOnly = false) {
  const events = [
    { type: 'response.created', response: { id: 'resp_1', status: 'in_progress', output: [] } },
    { type: 'response.output_text.delta', delta: 'hello ' },
    { type: 'response.output_text.delta', delta: 'world' },
    {
      type: 'response.output_item.added',
      item: { id: 'fc_1', type: 'function_call', call_id: 'call_1', name: 'run', arguments: '' },
    },
    { type: 'response.function_call_arguments.delta', item_id: 'fc_1', delta: '{"x":1}' },
    {
      type: 'response.output_item.done',
      item: { id: 'fc_1', type: 'function_call', call_id: 'call_1', name: 'run', arguments: '{"x":1}' },
    },
    {
      type: 'response.completed',
      response: {
        id: 'resp_1',
        status: 'completed',
        output: [],
        usage: { input_tokens: 12, output_tokens: 7, total_tokens: 19 },
      },
    },
  ];
  res.writeHead(200, { 'content-type': 'text/event-stream' });
  for (const event of events) {
    if (toolsOnly && event.type === 'response.output_text.delta') continue;
    res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`);
  }
  res.end('data: [DONE]\n\n');
}

function parseSse(text) {
  return text
    .split('\n\n')
    .map((chunk) => chunk.trim())
    .filter(Boolean)
    .map((chunk) => {
      const dataLines = chunk
        .split('\n')
        .filter((line) => line.startsWith('data:'))
        .map((line) => line.slice(5).trim());
      if (!dataLines.length) return null;
      const data = dataLines.join('\n');
      if (data === '[DONE]') return { done: true };
      return JSON.parse(data);
    })
    .filter(Boolean);
}

test('explicit mode 0 keeps anonymous discovery alongside project authentication', async () => {
  const proxy = await startProxy({
    env: {MODEL_PROXY_REQUIRE_PROJECT_TOKEN: '0', MODEL_PROXY_PROJECT_TOKENS: '{"alpha":"alpha-key"}'},
    config: {providers: [], aliases: {}},
  });
  try {
    const models = `${proxy.base}/v1/models`;
    assert.equal((await jsonRequest(models)).status, 200);
    assert.equal((await jsonRequest(models, {token: 'alpha-key'})).status, 200);
    assert.equal((await jsonRequest(models, {token: 'local'})).status, 401);
  } finally {
    await proxy.close();
  }
});

test('required project authentication gates models and inference before provider use', async () => {
  const upstream = await startServer((req, res) => sendChatOk(res));
  const proxy = await startProxy({
    adminToken: 'operator',
    env: {MODEL_PROXY_REQUIRE_PROJECT_TOKEN: '1', MODEL_PROXY_PROJECT_TOKENS: '{"alpha":"alpha-key"}'},
    config: {providers: [{id: 'p', base_url: upstream.url, api_key: 'fixture'}], aliases: {worker: ['p/m']}},
  });
  try {
    const request = (path, opts) => jsonRequest(`${proxy.base}${path}`, opts);
    const chat = {method: 'POST', body: {model: 'worker', max_tokens: 1}};
    assert.equal((await request('/health')).status, 200);
    assert.equal((await request('/admin/status', {token: 'alpha-key'})).status, 401);
    assert.equal((await request('/admin/sync-catalog', {method: 'POST', token: 'alpha-key'})).status, 401);
    for (const token of [undefined, 'local', 'operator', 'unknown']) {
      assert.equal((await request('/v1/models', {token})).status, 401);
      assert.equal((await request('/v1/models', {token, method: 'HEAD'})).status, 401);
      for (const path of ['/v1/chat/completions', '/v1/responses']) {
        assert.equal((await request(path, {...chat, token})).status, 401);
      }
    }
    assert.equal(upstream.calls.filter(c => c.method === 'POST').length, 0);
    assert.equal((await request('/v1/models', {token: 'alpha-key'})).status, 200);
    assert.equal((await request('/v1/chat/completions', {...chat, token: 'alpha-key'})).status, 200);
    const status = await request('/admin/status', {token: 'operator'});
    assert.equal(status.json.usage.requests, 0);
    assert.equal(status.json.projects.alpha.usage.requests, 1);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('project tokens isolate reservations, queue, usage and persisted budgets', async () => {
  let notify, unblock;
  const started = new Promise(resolve => { notify = resolve; });
  const release = new Promise(resolve => { unblock = resolve; });
  let firstCall = true;
  const upstream = await startServer(async (req, res) => {
    if (req.method === 'GET') return res.end('{"data":[]}');
    if (firstCall) {
      firstCall = false;
      notify();
      await release;
    }
    sendChatOk(res);
  });
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'proxy-projects-'));
  const options = {
    dataDir, adminToken: 'operator', maxQueue: 0,
    env: {
      MODEL_PROXY_PROJECT_TOKENS: JSON.stringify({alpha: 'alpha-key'}),
      MODEL_PROXY_PROJECTS: JSON.stringify({
        alpha: {budget_usd: 15, max_concurrent: 1, rate_limit_rpm: 1},
        beta: {token: 'beta-key', budget_usd: 50},
      }),
    },
    config: {providers: [{id: 'p', base_url: upstream.url, api_key: 'provider-key',
      headers: {'x-api-key': 'private-header'},
      max_concurrent: 1, pricing: {input_per_million: 1e6, output_per_million: 1e6}}],
      aliases: {worker: ['p/m'], budget: ['p/m']}},
  };
  let proxy = await startProxy(options);
  const post = (token, model = 'worker') => jsonRequest(`${proxy.base}/v1/chat/completions`, {
    method: 'POST', token, body: {model, max_tokens: 1},
  });
  const status = () => jsonRequest(`${proxy.base}/admin/status`, {token: 'operator'});
  try {
    for (const token of ['wrong', 'operator', 'local']) {
      assert.equal((await jsonRequest(`${proxy.base}/v1/models`, {token})).status, 401);
    }
    assert.equal((await jsonRequest(`${proxy.base}/admin/status`, {token: 'alpha-key'})).status, 401);
    const first = post('alpha-key');
    await Promise.race([started, first.then(() => assert.fail('first request never reached provider'))]);
    const pending = await status();
    assert.doesNotMatch(pending.text, /alpha-key|beta-key|provider-key|operator/);
    assert.ok(pending.json.projects.alpha.budget.reserved_usd > 0);
    assert.equal(pending.json.projects.beta.budget.reserved_usd, 0);
    const update = (path, body) => jsonRequest(`${proxy.base}/admin/${path}`, {
      token: 'operator', method: 'PUT', body,
    });
    assert.equal((await update('aliases/extra', {targets: ['p/m']})).status, 200);
    assert.equal((await post('alpha-key')).status, 429);
    const renamed = await update('providers/p', {name: 'Renamed'});
    assert.equal(renamed.status, 200);
    assert.equal((await post('alpha-key')).status, 429);
    assert.equal((await update('providers/p', {max_concurrent: 2})).status, 409);
    assert.equal((await post('beta-key')).status, 200);
    unblock();
    assert.equal((await first).status, 200);
    assert.equal((await post('alpha-key', 'budget')).status, 429);
    assert.equal((await post()).status, 200);
    assert.ok(upstream.calls.every(c => c.headers.authorization === 'Bearer provider-key'));
    assert.ok(upstream.calls.every(c => c.headers['x-api-key'] === 'private-header'));
    const providers = await jsonRequest(`${proxy.base}/admin/providers`, {token: 'operator'});
    assert.doesNotMatch(renamed.text + providers.text + pending.text, /private-header/);
    await proxy.close();
    proxy = await startProxy(options);
    assert.equal((await post('alpha-key')).status, 402);
    assert.equal((await post('beta-key')).status, 200);
    const info = (await status()).json;
    assert.equal(info.usage.requests, 1);
    assert.equal(info.projects.alpha.usage.requests, 1);
    assert.equal(info.projects.beta.usage.requests, 2);
    const scoped = await fetch(`${proxy.base}/admin/status`, {headers: {
      authorization: 'Bearer operator', 'x-model-project': 'alpha',
    }});
    const view = await scoped.json();
    assert.doesNotMatch(JSON.stringify(view), /private-header/);
    assert.equal(view.budget.exhausted, true);
    assert.equal(view.projects, undefined);
    const usage = await jsonRequest(`${proxy.base}/admin/usage`, {token: 'operator'});
    assert.equal(usage.json.projects.beta.requests, 2);
    assert.doesNotMatch(usage.text, /alpha-key|beta-key/);
    const unknown = await fetch(`${proxy.base}/admin/status`, {headers: {
      authorization: 'Bearer operator', 'x-model-project': 'unknown',
    }});
    assert.equal(unknown.status, 404);
  } finally {
    unblock();
    await proxy.close();
    await upstream.close();
    fs.rmSync(dataDir, {recursive: true, force: true});
  }
});

test('provider/alias validation and secrets never exposed', async () => {
  assert.throws(() => validateBaseUrl('http://insecure.example/v1', false));
  assert.throws(() => validateBaseUrl('ftp://example.com/v1', false));
  assert.throws(() => validateBaseUrl('https://user:pass@example.com/v1', false));
  assert.equal(validateBaseUrl('https://api.example.com/v1/', false), 'https://api.example.com/v1');
  assert.throws(() => normalizeAlias({ targets: [] }));

  const upstream = await startServer((req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ data: [] }));
  });
  const proxy = await startProxy({
    adminToken: 'admin-secret',
    env: { TEST_CHAT_KEY: 'super-secret-key' },
    config: {
      providers: [
        {
          id: 'chat',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'TEST_CHAT_KEY',
        },
      ],
      aliases: {
        'worker-fast': [{ provider: 'chat', model: 'm1', effort: 'low' }],
      },
    },
  });
  try {
    const health = await jsonRequest(`${proxy.base}/health`);
    assert.equal(health.status, 200);
    assert.equal(health.json.status, 'ok');

    const unauth = await jsonRequest(`${proxy.base}/admin/status`);
    assert.equal(unauth.status, 401);
    const wrong = await jsonRequest(`${proxy.base}/admin/status`, { token: 'wrong' });
    assert.equal(wrong.status, 401);

    const status = await jsonRequest(`${proxy.base}/admin/status`, { token: 'admin-secret' });
    assert.equal(status.status, 200);
    assert.equal(status.json.providers[0].key_configured, true);
    assert.equal(status.json.aliases['worker-fast'].available, true);
    assert.equal(JSON.stringify(status.json).includes('super-secret-key'), false);
    assert.equal(Object.prototype.hasOwnProperty.call(status.json.providers[0], 'api_key'), false);

    const created = await jsonRequest(`${proxy.base}/admin/providers`, {
      method: 'POST',
      token: 'admin-secret',
      body: {
        id: 'extra',
        base_url: `${upstream.url}/v1`,
        api_key: 'sk-extra-secret',
        wire: 'chat',
        rate_limit_rpm: 20,
      },
    });
    assert.equal(created.status, 201);
    assert.equal(created.json.provider.key_configured, true);
    assert.equal(JSON.stringify(created.json).includes('sk-extra-secret'), false);

    const listed = await jsonRequest(`${proxy.base}/admin/providers`, { token: 'admin-secret' });
    assert.equal(listed.json.providers.length, 2);
    assert.equal(JSON.stringify(listed.json).includes('sk-extra-secret'), false);

    const invalid = await jsonRequest(`${proxy.base}/admin/providers`, {
      method: 'POST',
      token: 'admin-secret',
      body: { id: 'bad', base_url: 'ftp://nope/v1' },
    });
    assert.equal(invalid.status, 400);

    const alias = await jsonRequest(`${proxy.base}/admin/aliases`, {
      method: 'POST',
      token: 'admin-secret',
      body: { name: 'extra-alias', targets: ['extra/gpt-x'] },
    });
    assert.equal(alias.status, 201);
    assert.equal(alias.json.alias.targets[0].provider, 'extra');

    const conflict = await jsonRequest(`${proxy.base}/admin/providers/extra`, {
      method: 'DELETE',
      token: 'admin-secret',
    });
    assert.equal(conflict.status, 409);

    const deleteAlias = await jsonRequest(`${proxy.base}/admin/aliases/extra-alias`, {
      method: 'DELETE',
      token: 'admin-secret',
    });
    assert.equal(deleteAlias.status, 200);
    const deleteProvider = await jsonRequest(`${proxy.base}/admin/providers/extra`, {
      method: 'DELETE',
      token: 'admin-secret',
    });
    assert.equal(deleteProvider.status, 200);

    const providersFile = path.join(proxy.dataDir, 'providers.json');
    assert.equal(fs.statSync(providersFile).mode & 0o777, 0o600);
    assert.equal(fs.readFileSync(providersFile, 'utf8').includes('super-secret-key'), false);
  } finally {
    await proxy.close();
    await upstream.close();
  }

  const noAdmin = await startProxy({ config: { providers: [], aliases: {} } });
  try {
    const disabled = await jsonRequest(`${noAdmin.base}/admin/status`, { token: 'any' });
    assert.equal(disabled.status, 503);
  } finally {
    await noAdmin.close();
  }
});

test('provider/alias state persists across restarts', async (t) => {
  const upstream = await startServer((req, res) => res.end('{"data":[]}'));
  t.after(() => upstream.close());
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'model-proxy-persist-'));
  const config = {
    providers: [
      { id: 'p1', base_url: `${upstream.url}/v1`, api_key_env: 'P1_KEY', wire: 'chat' },
    ],
    aliases: { a1: [{ provider: 'p1', model: 'model-1', effort: 'medium' }] },
  };
  const first = await startProxy({ dataDir, env: { P1_KEY: 'k' }, config, adminToken: 'adm' });
  try {
    const alias = await jsonRequest(`${first.base}/admin/aliases`, {
      method: 'POST',
      token: 'adm',
      body: { name: 'a2', targets: ['p1/model-2'] },
    });
    assert.equal(alias.status, 201);
  } finally {
    await first.close();
  }
  const second = await startProxy({ dataDir, env: { P1_KEY: 'k' }, adminToken: 'adm' });
  try {
    const status = await jsonRequest(`${second.base}/admin/status`, { token: 'adm' });
    assert.equal(status.json.providers.length, 1);
    assert.ok(status.json.aliases.a1);
    assert.ok(status.json.aliases.a2);
  } finally {
    await second.close();
    fs.rmSync(dataDir, { recursive: true, force: true });
  }
});

test('catalog sync normalizes metadata and preserves last good catalog on failure', async () => {
  let fail = false;
  const upstream = await startServer((req, res) => {
    if (req.url !== '/v1/models') {
      res.writeHead(404).end();
      return;
    }
    if (fail) {
      res.writeHead(503, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ error: 'unavailable' }));
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(
      JSON.stringify({
        data: [
          {
            id: 'm-cheap',
            name: 'Cheap Model',
            context_window: 128000,
            max_output_tokens: 8192,
            supported_reasoning_levels: [{ effort: 'low' }, { effort: 'high' }],
            pricing: { input_per_million: 0.1, output_per_million: 0.2 },
          },
          { id: 'm-big', context_length: 200000 },
        ],
      }),
    );
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    env: { CAT_KEY: 'cat-secret' },
    config: {
      providers: [
        { id: 'cat', base_url: `${upstream.url}/v1`, wire: 'chat', api_key_env: 'CAT_KEY' },
      ],
      aliases: { 'worker-fast': ['cat/m-cheap'] },
    },
  });
  try {
    const sync = await jsonRequest(`${proxy.base}/admin/sync-catalog`, {
      method: 'POST',
      token: 'adm',
    });
    assert.equal(sync.status, 200);
    assert.equal(sync.json.providers.cat.ok, true);
    assert.equal(sync.json.providers.cat.model_count, 2);

    const models = await jsonRequest(`${proxy.base}/v1/models`);
    assert.equal(models.status, 200);
    const alias = models.json.data.find((m) => m.id === 'worker-fast');
    assert.equal(alias.type, 'alias');
    assert.equal(alias.created, 0);
    assert.equal(alias.owned_by, 'alias');
    const cheap = models.json.data.find((m) => m.id === 'cat/m-cheap');
    assert.ok(cheap);
    assert.equal(cheap.created, 0);
    assert.equal(cheap.owned_by, 'cat');
    assert.equal(cheap.model, 'm-cheap');
    assert.equal(cheap.context_window, 128000);
    assert.deepEqual(cheap.reasoning_efforts, ['low', 'high']);
    assert.deepEqual(cheap.pricing, { input_per_million: 0.1, output_per_million: 0.2 });
    const big = models.json.data.find((m) => m.id === 'cat/m-big');
    assert.equal(big.context_window, 200000);

    fail = true;
    const updated = await jsonRequest(`${proxy.base}/admin/providers/cat`, {
      method: 'PUT', token: 'adm', body: { rate_limit_rpm: 60 },
    });
    assert.equal(updated.status, 200);
    const failedSync = await jsonRequest(`${proxy.base}/admin/sync-catalog`, {
      method: 'POST',
      token: 'adm',
    });
    assert.equal(failedSync.status, 200);
    assert.equal(failedSync.json.providers.cat.ok, false);
    const catalog = await jsonRequest(`${proxy.base}/admin/catalog`, { token: 'adm' });
    assert.equal(catalog.json.providers.cat.ok, false);
    assert.ok(catalog.json.providers.cat.error);
    assert.ok(catalog.json.models.some((m) => m.id === 'm-cheap'));
    const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'proxy-rollback-'));
    try {
      for (const file of ['catalog.json', 'providers.json', 'aliases.json']) {
        fs.copyFileSync(path.join(proxy.dataDir, file), path.join(dataDir, file));
      }
      const previous = await startProxy({ reference: true, dataDir, adminToken: 'adm', env: { CAT_KEY: 'cat-secret' } });
      try {
        const sync = await jsonRequest(`${previous.base}/admin/sync-catalog`, { method: 'POST', token: 'adm' });
        assert.equal(sync.json.providers.cat.ok, false);
        const restored = await jsonRequest(`${previous.base}/admin/catalog`, { token: 'adm' });
        assert.deepEqual(restored.json.models.find(m => m.id === 'm-cheap')?.pricing, cheap.pricing);
      } finally { await previous.close(); }
    } finally { fs.rmSync(dataDir, { recursive: true, force: true }); }
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('chat via alias routes, applies effort, retries/falls back and records usage', async () => {
  const cheap = await startServer((req, res) => sendChatOk(res, 'from cheap'));
  const bad = await startServer((req, res) => {
    res.writeHead(403, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ error: { message: 'forbidden' } }));
  });
  let retryHits = 0;
  const retry = await startServer((req, res) => {
    if (req.url === '/v1/models') return res.end('{"data":[]}');
    retryHits += 1;
    if (retryHits === 1) {
      res.writeHead(503, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ error: 'temporary' }));
      return;
    }
    sendChatOk(res, 'after retry');
  });

  const proxy = await startProxy({
    adminToken: 'adm',
    env: { CHEAP_KEY: 'cheap-key', BAD_KEY: 'bad-key', RETRY_KEY: 'retry-key' },
    config: {
      providers: [
        { id: ' cheap ', base_url: `${cheap.url}/v1`, wire: 'chat', api_key_env: 'CHEAP_KEY' },
        { id: 'bad', base_url: `${bad.url}/v1`, wire: 'chat', api_key_env: 'BAD_KEY' },
        { id: 'retry', base_url: `${retry.url}/v1`, wire: 'chat', api_key_env: 'RETRY_KEY' },
      ],
      aliases: {
        ' worker-fast ': [{ provider: 'cheap', model: ' cheap-model ', effort: ' low ' }],
        'worker-standard': [
          'bad/denied',
          { provider: 'cheap', model: 'improved-model', effort: 'medium' },
        ],
        'retry-alias': ['retry/flaky'],
        budget: ['cheap/cheap-model'],
      },
    },
  });
  try {
    const first = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: {
        model: 'worker-fast',
        messages: [
          { role: 'system', content: 'sys' },
          { role: 'user', content: 'hi' },
        ],
      },
    });
    assert.equal(first.status, 200);
    assert.equal(first.json.choices[0].message.content, 'from cheap');
    assert.equal(JSON.stringify(first.json).includes('cheap-key'), false);
    const cheapCall = cheap.calls.find(c => c.url === '/v1/chat/completions');
    assert.equal(cheapCall.url, '/v1/chat/completions');
    assert.equal(cheapCall.headers.authorization, 'Bearer cheap-key');
    assert.equal(cheapCall.json.model, 'cheap-model');
    assert.equal(cheapCall.json.reasoning_effort, 'low');
    assert.equal(cheapCall.json.messages[0].content, 'sys');

    const fallback = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'worker-standard', messages: [{ role: 'user', content: 'fallback?' }] },
    });
    assert.equal(fallback.status, 200);
    assert.equal(fallback.json.choices[0].message.content, 'from cheap');
    const badChatCalls = bad.calls.filter((c) => c.url === '/v1/chat/completions');
    assert.equal(badChatCalls.length, 1);
    assert.equal(badChatCalls[0].json.model, 'denied');
    const improved = cheap.calls.findLast(c => c.url === '/v1/chat/completions');
    assert.equal(improved.json.model, 'improved-model');
    assert.equal(improved.json.reasoning_effort, 'medium');

    const retried = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'retry-alias', messages: [{ role: 'user', content: 'retry' }] },
    });
    assert.equal(retried.status, 200);
    assert.equal(retried.json.choices[0].message.content, 'after retry');
    assert.equal(retryHits, 2);
    assert.equal(retry.calls.findLast(c => c.url === '/v1/chat/completions').json.model, 'flaky');

    const missing = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'does-not-exist', messages: [{ role: 'user', content: 'x' }] },
    });
    assert.equal(missing.status, 404);

    const usage = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.equal(usage.json.requests, 3);
    assert.equal(usage.json.input_tokens, 30);
    assert.equal(usage.json.output_tokens, 15);
    assert.equal(usage.json.by_alias['worker-fast'].requests, 1);
    assert.equal(usage.json.by_alias['worker-standard'].requests, 1);
    assert.equal(usage.json.by_alias['retry-alias'].requests, 1);
    assert.equal(usage.json.by_provider.cheap.requests, 2);
    assert.equal(usage.json.by_provider.retry.requests, 1);
    assert.equal(usage.json.by_provider.bad, undefined);
    const direct = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST', body: { model: 'cheap/cheap-model', messages: [{ role: 'user', content: 'x' }] },
    });
    assert.equal(direct.status, 200);
    const totals = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.equal(totals.json.by_alias.direct.requests, 1);
  } finally {
    await proxy.close();
    await Promise.all([cheap.close(), bad.close(), retry.close()]);
  }
});

test('initial sync without scheduling records missing key and incomplete responses preserves text', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') return res.end('{"data":[{"id":"m"}]}');
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write('data: {"type":"response.output_text.delta","delta":"partial"}\n\n');
    res.end('data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":3,"output_tokens":2}}}\n\n');
  });
  const proxy = await startProxy({
    adminToken: 'adm', env: { KEY: 'k' }, config: {
      providers: [
        { id: 'p', base_url: `${upstream.url}/v1`, wire: 'responses', api_key_env: 'KEY' },
        { id: 'missing', base_url: `${upstream.url}/v1`, api_key_env: 'MISSING_KEY' },
      ],
      aliases: { a: ['p/m'] },
    },
  });
  try {
    const response = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST', body: { model: 'a', messages: [{ role: 'user', content: 'x' }] },
    });
    assert.equal(response.status, 200);
    assert.equal(response.json.choices[0].message.content, 'partial');
    assert.equal(response.json.usage.completion_tokens, 2);
    if (process.env.PROXY_BIN) assert.equal(response.json.choices[0].finish_reason, 'length');
    let catalog;
    for (let i = 0; i < 100; i++) {
      catalog = (await jsonRequest(`${proxy.base}/admin/catalog`, { token: 'adm' })).json;
      if (catalog.providers.p && catalog.providers.missing) break;
      await new Promise(r => setTimeout(r, 10));
    }
    assert.equal(catalog.providers.p.ok, true);
    assert.equal(catalog.providers.missing.ok, false);
    assert.ok(catalog.providers.missing.error);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('responses-only provider: chat becomes responses (non-stream and stream) with tools', async () => {
  let toolsOnly = false;
  const upstream = await startServer((req, res, call) => {
    if (req.url === '/v1/models') return res.end('{"data":[]}');
    assert.equal(req.url, '/v1/responses');
    assert.equal(call.headers.authorization, 'Bearer resp-key');
    assert.equal(call.json.model, 'resp-model');
    assert.equal(call.json.instructions, 'Be terse');
    assert.equal(call.json.reasoning.effort, 'high');
    assert.equal(call.json.stream, true);
    assert.equal(call.json.tools[0].type, 'function');
    assert.equal(call.json.tools[0].name, 'run');
    assert.equal(call.json.tool_choice.name, 'run');
    assert.equal(call.json.input.at(-1).output, '{"ok":true}');
    responsesSse(res, toolsOnly);
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    env: { RESP_KEY: 'resp-key' },
    config: {
      providers: [
        { id: 'resp', base_url: `${upstream.url}/v1`, wire: 'responses', api_key_env: 'RESP_KEY' },
      ],
      aliases: {
        'worker-deep': [{ provider: 'resp', model: 'resp-model', effort: 'high' }],
      },
    },
  });
  try {
    const body = {
      model: 'worker-deep',
      messages: [
        { role: 'system', content: 'Be terse' },
        { role: 'user', content: 'use tool' },
        { role: 'tool', tool_call_id: 'previous', content: { ok: true } },
      ],
      tools: [
        {
          type: 'function',
          function: { name: 'run', description: 'run', parameters: { type: 'object' } },
        },
      ],
      tool_choice: { type: 'function', function: { name: 'run' } },
    };
    const collected = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body,
    });
    assert.equal(collected.status, 200);
    assert.equal(collected.json.choices[0].message.content, 'hello world');
    assert.ok(Number.isInteger(collected.json.created) && collected.json.created > 0);
    assert.equal(collected.json.choices[0].message.tool_calls[0].function.name, 'run');
    assert.equal(collected.json.choices[0].message.tool_calls[0].function.arguments, '{"x":1}');
    assert.equal(collected.json.choices[0].finish_reason, 'tool_calls');
    assert.equal(collected.json.usage.prompt_tokens, 12);
    assert.equal(collected.json.usage.completion_tokens, 7);

    const streamed = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { ...body, stream: true },
    });
    assert.equal(streamed.status, 200);
    const events = parseSse(streamed.text).filter((e) => !e.done);
    assert.ok(events.every(e => Number.isInteger(e.created) && e.created > 0));
    const text = events
      .map((e) => e.choices?.[0]?.delta?.content || '')
      .join('');
    assert.equal(text, 'hello world');
    const toolChunks = events.filter((e) => e.choices?.[0]?.delta?.tool_calls);
    assert.ok(toolChunks.some((e) => e.choices[0].delta.tool_calls[0].function.name === 'run'));
    assert.ok(
      toolChunks.some(
        (e) => e.choices[0].delta.tool_calls[0].function.arguments === '{"x":1}',
      ),
    );
    const final = events.at(-1);
    assert.equal(final.choices[0].finish_reason, 'tool_calls');
    assert.equal(final.usage.completion_tokens, 7);
    assert.ok(streamed.text.includes('data: [DONE]'));

    const usage = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.equal(usage.json.requests, 2);
    assert.equal(usage.json.input_tokens, 24);
    assert.equal(usage.json.output_tokens, 14);
    toolsOnly = true;
    const result = await jsonRequest(`${proxy.base}/v1/chat/completions`, { method: 'POST', body });
    assert.equal(result.json.choices[0].message.content, null);
    assert.equal(result.json.choices[0].message.tool_calls[0].function.name, 'run');
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('without budget and without usage does not invent cost; empty direct model does not reach provider', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') return res.end('{"data":[]}');
    res.end('{"choices":[{"message":{"content":"ok","role":"assistant"}}]}');
  });
  const proxy = await startProxy({adminToken: 'adm', env: { KEY: 'k' }, config: {
    providers: [{ id: 'p', base_url: `${upstream.url}/v1`, api_key_env: 'KEY',
      pricing: { input_per_million: 1, output_per_million: 1 } }],
    aliases: { a: ['p/m'] },
  }});
  try {
    for (const [model, status] of [['p/', 404], ['p/m', 200]]) {
      const response = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
        method: 'POST', body: { model, messages: [{role: 'user', content: 'x'}] },
      });
      assert.equal(response.status, status);
    }
    assert.equal(upstream.calls.filter(c => c.url === '/v1/chat/completions').length, 1);
    const { json } = await jsonRequest(`${proxy.base}/admin/usage`, {token: 'adm'});
    assert.equal(json.cost_usd, 0);
    assert.equal(json.input_tokens + json.output_tokens, 0);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('last target preserves HTTP errors and keyless provider indicates unavailability', async () => {
  const upstream = await startServer((req, res, call) => {
    if (req.url === '/v1/models') return res.end('{"data":[]}');
    res.writeHead(Number(call.json.model), { 'content-type': 'application/json' });
    res.end('{"error":{"message":"upstream refused"}}');
  });
  const proxy = await startProxy({
    adminToken: 'adm', env: { KEY: 'k' }, config: {
      providers: [
        { id: 'p', base_url: `${upstream.url}/v1`, api_key_env: 'KEY' },
        { id: 'missing', base_url: `${upstream.url}/v1`, api_key_env: 'MISSING_KEY' },
      ],
      aliases: { a: ['p/401'], b: ['p/403', 'p/429'], c: ['missing/m'] },
    },
  });
  try {
    for (const [model, status] of [['a', 401], ['b', 429], ['c', 503]]) {
      const response = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
        method: 'POST', body: { model, messages: [{ role: 'user', content: 'x' }] },
      });
      assert.equal(response.status, status);
      if (status !== 503) assert.equal(response.json.error.message, 'upstream refused');
    }
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('chat-only provider: /v1/responses client receives converted response', async () => {
  const upstream = await startServer((req, res, call) => {
    assert.equal(req.url, '/v1/chat/completions');
    assert.equal(call.json.model, 'chat-model');
    assert.equal(call.json.reasoning_effort, 'medium');
    assert.equal(call.json.messages[0].role, 'system');
    assert.equal(call.json.messages[0].content, 'sys');
    assert.equal(call.json.messages[1].content, 'hello');
    assert.equal(call.json.messages.at(-1).content, '{"ok":true}');
    assert.equal(call.json.tools[0].function.name, 'do');
    sendChatOk(
      res,
      'answer',
      { prompt_tokens: 9, completion_tokens: 4, total_tokens: 13 },
      {
        tool_calls: [
          { id: 'call_x', type: 'function', function: { name: 'do', arguments: '{"a":2}' } },
        ],
      },
    );
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    env: { CHAT_KEY: 'chat-key' },
    config: {
      providers: [
        { id: 'chatonly', base_url: `${upstream.url}/v1`, wire: 'chat', api_key_env: 'CHAT_KEY' },
      ],
      aliases: { planner: [{ provider: 'chatonly', model: 'chat-model' }] },
    },
  });
  try {
    const request = {
      model: 'planner',
      instructions: 'sys',
      input: [{ type: 'message', role: 'user', content: [{ type: 'input_text', text: 'hello' }] },
        { type: 'function_call_output', call_id: 'previous', output: { ok: true } }],
      tools: [{ type: 'function', name: 'do', description: '', parameters: { type: 'object' } }],
      reasoning: { effort: 'medium' },
    };
    const response = await jsonRequest(`${proxy.base}/v1/responses`, {
      method: 'POST',
      body: request,
    });
    assert.equal(response.status, 200);
    assert.equal(response.json.object, 'response');
    assert.ok(Number.isInteger(response.json.created_at) && response.json.created_at > 0);
    assert.equal(response.json.status, 'completed');
    const message = response.json.output.find((item) => item.type === 'message');
    assert.equal(message.content[0].text, 'answer');
    const toolCall = response.json.output.find((item) => item.type === 'function_call');
    assert.equal(toolCall.name, 'do');
    assert.equal(toolCall.arguments, '{"a":2}');
    assert.equal(toolCall.call_id, 'call_x');
    assert.equal(response.json.usage.input_tokens, 9);
    assert.equal(response.json.usage.output_tokens, 4);

    const streamed = await jsonRequest(`${proxy.base}/v1/responses`, {
      method: 'POST',
      body: { ...request, stream: true },
    });
    assert.equal(streamed.status, 200);
    assert.ok(streamed.text.includes('event: response.created'));
    assert.ok(streamed.text.includes('response.output_text.delta'));
    const args = parseSse(streamed.text).filter(e => e.type.startsWith('response.function_call_arguments.'));
    assert.deepEqual(args.map(e => e.type), ['response.function_call_arguments.delta', 'response.function_call_arguments.done']);
    assert.equal(args[0].delta, '{"a":2}');
    assert.equal(args[1].arguments, args[0].delta);
    assert.equal(args[0].item_id, args[1].item_id);
    assert.ok(streamed.text.includes('event: response.completed'));
    const completed = parseSse(streamed.text)
      .filter((e) => e.type === 'response.completed')
      .at(-1);
    assert.equal(completed.response.status, 'completed');
    assert.ok(completed.response.created_at > 0);
    assert.equal(parseSse(streamed.text)[0].response.created_at, completed.response.created_at);
    assert.equal(completed.response.usage.input_tokens, 9);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('exhausted budget blocks expensive aliases and allows downgrade alias', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          data: [
            {
              id: 'expensive',
              pricing: { input_per_million: 1000000, output_per_million: 1000000 },
            },
          ],
        }),
      );
      return;
    }
    sendChatOk(res, 'ok', { prompt_tokens: 10, completion_tokens: 1000, total_tokens: 1010 });
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    budgetUsd: 100,
    budgetAlias: 'budget',
    env: { KEY: 'k' },
    config: {
      providers: [
        { id: 'p', base_url: `${upstream.url}/v1`, wire: 'chat', api_key_env: 'KEY' },
      ],
      aliases: {
        'worker-fast': ['p/expensive'],
        budget: ['p/expensive'],
      },
    },
  });
  try {
    await jsonRequest(`${proxy.base}/admin/sync-catalog`, { method: 'POST', token: 'adm' });
    const body = {
      model: 'worker-fast',
      max_tokens: 10,
      messages: [{ role: 'user', content: 'x' }],
    };
    const first = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body,
    });
    assert.equal(first.status, 200);

    const blocked = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { ...body, messages: [{ role: 'user', content: 'y' }] },
    });
    assert.equal(blocked.status, 402);
    assert.equal(blocked.json.error.type, 'budget_exhausted');

    const downgraded = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { ...body, model: 'budget', messages: [{ role: 'user', content: 'z' }] },
    });
    assert.equal(downgraded.status, 200);
    const chatCalls = upstream.calls.filter((c) => c.url === '/v1/chat/completions');
    assert.equal(chatCalls.length, 2);

    const status = await jsonRequest(`${proxy.base}/admin/status`, { token: 'adm' });
    assert.equal(status.json.budget.exhausted, true);
    assert.equal(status.json.budget.alias, 'budget');
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('invalid 2xx response from first target falls back without retrying same provider', async () => {
  const badjson = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end('not-json');
  });
  const good = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    sendChatOk(res, 'from fallback');
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    env: { BAD_KEY: 'bad-key', GOOD_KEY: 'good-key' },
    budgetUsd: 1,
    config: {
      providers: [
        { id: 'badjson', base_url: `${badjson.url}/v1`, wire: 'chat', api_key_env: 'BAD_KEY',
          pricing: { input_per_million: 1, output_per_million: 1 } },
        { id: 'good', base_url: `${good.url}/v1`, wire: 'chat', api_key_env: 'GOOD_KEY',
          pricing: { input_per_million: 1, output_per_million: 1 } },
      ],
      aliases: { 'worker-standard': ['badjson/broken', 'good/ok'] },
    },
  });
  try {
    const response = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'worker-standard', messages: [{ role: 'user', content: 'x' }] },
    });
    assert.equal(response.status, 200);
    assert.equal(response.json.choices[0].message.content, 'from fallback');
    const brokenCalls = badjson.calls.filter((c) => c.url === '/v1/chat/completions');
    assert.equal(brokenCalls.length, 1);
    const usage = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.ok(usage.json.by_provider.badjson.cost_usd > 0);
    assert.equal(usage.json.budget_reserved_usd, 0);
  } finally {
    await proxy.close();
    await Promise.all([badjson.close(), good.close()]);
  }
});

test('active budget requires pricing (provider, target or catalog) and blocks unpriced model', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    sendChatOk(res, 'ok', { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 });
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    budgetUsd: 100,
    env: { SHARED_KEY: 'shared-key' },
    config: {
      providers: [
        {
          id: 'plain',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'SHARED_KEY',
        },
        {
          id: 'provider-priced',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'SHARED_KEY',
          pricing: { input_per_million: 1, output_per_million: 2 },
        },
      ],
      aliases: {
        unpriced: ['plain/m'],
        'target-priced': [
          {
            provider: 'plain',
            model: 'm',
            pricing: { input_per_million: 1, output_per_million: 1 },
          },
        ],
        'provider-priced': ['provider-priced/m'],
      },
    },
  });
  try {
    const status = await jsonRequest(`${proxy.base}/admin/status`, { token: 'adm' });
    assert.equal(status.status, 200);
    assert.equal(status.json.aliases.unpriced.available, false);
    assert.equal(status.json.aliases.unpriced.targets[0].pricing_configured, false);
    assert.equal(status.json.aliases['target-priced'].available, true);
    assert.equal(status.json.aliases['target-priced'].targets[0].pricing_configured, true);
    assert.equal(status.json.aliases['provider-priced'].available, true);

    const models = await jsonRequest(`${proxy.base}/v1/models`);
    const unpriced = models.json.data.find((m) => m.id === 'unpriced');
    const priced = models.json.data.find((m) => m.id === 'target-priced');
    assert.equal(unpriced.targets[0].available, false);
    assert.equal(priced.targets[0].available, true);

    const blocked = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'unpriced', messages: [{ role: 'user', content: 'x' }] },
    });
    assert.equal(blocked.status, 402);
    assert.equal(blocked.json.error.type, 'pricing_missing');

    const byTarget = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'target-priced', messages: [{ role: 'user', content: 'x' }] },
    });
    assert.equal(byTarget.status, 200);
    const byProvider = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'provider-priced', messages: [{ role: 'user', content: 'x' }] },
    });
    assert.equal(byProvider.status, 200);

    const usage = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.ok(usage.json.cost_usd > 0);
    assert.ok(usage.json.by_alias['target-priced'].cost_usd > 0);
    assert.ok(usage.json.by_alias['provider-priced'].cost_usd > 0);
    assert.equal(usage.json.unpriced_requests, 0);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('concurrent queued call revalidates budget and does not send after exhaustion', async () => {
  let releaseGate;
  const gate = new Promise(resolve => { releaseGate = resolve; });
  const upstream = await startServer(async (req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    await gate;
    // Actual cost far above the estimate (max_tokens=1 in request):
    // 1,000,000 output tokens * 1 USD/million = 1 USD > 0.5 USD budget.
    sendChatOk(res, 'ok', {
      prompt_tokens: 0,
      completion_tokens: 1000000,
      total_tokens: 1000000,
    });
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    budgetUsd: 0.5,
    budgetAlias: 'budget',
    env: { KEY: 'k' },
    config: {
      providers: [
        {
          id: 'p',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          rate_limit_rpm: 600,
          max_concurrent: 1,
          pricing: { input_per_million: 0, output_per_million: 1 },
        },
      ],
      aliases: {
        'worker-fast': ['p/m'],
        budget: ['p/m'],
      },
    },
  });
  try {
    const body = {
      model: 'worker-fast',
      max_tokens: 1,
      messages: [{ role: 'user', content: 'x' }],
    };
    const first = jsonRequest(`${proxy.base}/v1/chat/completions`, { method: 'POST', body });
    await new Promise((r) => setTimeout(r, 10));
    const second = jsonRequest(`${proxy.base}/v1/chat/completions`, { method: 'POST', body });
    let reserved = 0;
    for (let i = 0; i < 40 && reserved < 0.000002; i++) {
      await new Promise(r => setTimeout(r, 10));
      reserved = (await jsonRequest(`${proxy.base}/admin/status`, { token: 'adm' })).json.budget.reserved_usd;
    }
    releaseGate();
    const [firstRes, secondRes] = await Promise.all([first, second]);
    assert.equal(reserved, 0.000002);
    assert.equal(firstRes.status, 200);
    assert.equal(secondRes.status, 402);
    assert.equal(secondRes.json.error.type, 'budget_exhausted');
    const chatCalls = upstream.calls.filter((c) => c.url === '/v1/chat/completions');
    assert.equal(chatCalls.length, 1);

    const status = await jsonRequest(`${proxy.base}/admin/status`, { token: 'adm' });
    assert.equal(status.json.budget.exhausted, true);
    assert.ok(status.json.budget.spent_usd > 0.5);
    assert.equal(status.json.budget.reserved_usd, 0);

    // Downgrade alias remains allowed even with exhausted budget.
    const downgraded = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { ...body, model: 'budget' },
    });
    assert.equal(downgraded.status, 200);
  } finally {
    releaseGate();
    await proxy.close();
    await upstream.close();
  }
});

test('rate limiter serializes calls respecting the interval', async () => {
  const limiter = createRateLimiter(600, 2);
  const stamps = [];
  const task = (id) =>
    limiter(async () => {
      stamps.push({ id, at: Date.now() });
    });
  await Promise.all([task(1), task(2)]);
  assert.equal(stamps.length, 2);
  assert.equal(stamps[0].id, 1);
  assert.equal(stamps[1].id, 2);
  assert.ok(stamps[1].at - stamps[0].at >= 80, `interval too short: ${stamps[1].at - stamps[0].at}ms`);

  const unlimited = createRateLimiter(0);
  const start = Date.now();
  await Promise.all([unlimited(() => {}), unlimited(() => {})]);
  assert.ok(Date.now() - start < 50);
});

test('partial pricing is rejected in config and ignored in catalog', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          data: [
            {
              id: 'half-priced',
              pricing: { input_per_million: 1, output_per_million: 0.5 },
            },
            {
              id: 'input-only',
              pricing: { input_per_million: 1 },
            },
          ],
        }),
      );
      return;
    }
    sendChatOk(res, 'ok');
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    budgetUsd: 10,
    env: { KEY: 'k' },
    config: {
      providers: [
        { id: 'p', base_url: `${upstream.url}/v1`, wire: 'chat', api_key_env: 'KEY' },
      ],
      aliases: {
        'full-cat': ['p/half-priced'],
        'partial-cat': ['p/input-only'],
      },
    },
  });
  try {
    await jsonRequest(`${proxy.base}/admin/sync-catalog`, { method: 'POST', token: 'adm' });
    const status = await jsonRequest(`${proxy.base}/admin/status`, { token: 'adm' });
    assert.equal(status.json.aliases['full-cat'].available, true);
    assert.equal(status.json.aliases['partial-cat'].available, false);
    assert.equal(status.json.aliases['partial-cat'].targets[0].pricing_configured, false);

    const blocked = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'partial-cat', messages: [{ role: 'user', content: 'x' }] },
    });
    assert.equal(blocked.status, 402);
    assert.equal(blocked.json.error.type, 'pricing_missing');

    const ok = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'full-cat', messages: [{ role: 'user', content: 'x' }] },
    });
    assert.equal(ok.status, 200);
  } finally {
    await proxy.close();
    await upstream.close();
  }

  assert.throws(() =>
    createModelProxy({
      allowInsecure: true,
      syncSecs: 0,
      dataDir: fs.mkdtempSync(path.join(os.tmpdir(), 'model-proxy-partial-')),
      env: { KEY: 'k' },
      config: {
        providers: [
          {
            id: 'p',
            base_url: 'http://127.0.0.1:1/v1',
            wire: 'chat',
            api_key_env: 'KEY',
            pricing: { input_per_million: 1 },
          },
        ],
        aliases: { a: ['p/m'] },
      },
    }),
  );
  for (const bad of [0.5, 0, -1, 1.5, 'abc']) {
    assert.throws(() =>
      createModelProxy({
        allowInsecure: true,
        syncSecs: 0,
        dataDir: fs.mkdtempSync(path.join(os.tmpdir(), 'model-proxy-concurrency-')),
        env: { KEY: 'k' },
        config: {
          providers: [
            {
              id: 'p',
              base_url: 'http://127.0.0.1:1/v1',
              wire: 'chat',
              api_key_env: 'KEY',
              max_concurrent: bad,
            },
          ],
          aliases: { a: ['p/m'] },
        },
      }),
    );
  }
});

test('disconnect mid-stream accounts conservative usage and releases reservation', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write(
      'data: {"id":"chatcmpl-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"hi"}}]}\n\n',
    );
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        if (!res.writableEnded) res.end();
        resolve();
      }, 2000);
      timer.unref?.();
      res.on('close', () => {
        clearTimeout(timer);
        resolve();
      });
    });
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    budgetUsd: 100,
    env: { KEY: 'k' },
    config: {
      providers: [
        {
          id: 'p',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          pricing: { input_per_million: 1, output_per_million: 10 },
        },
      ],
      aliases: { 'worker-fast': ['p/m'] },
    },
  });
  try {
    const controller = new AbortController();
    const response = await fetch(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      signal: controller.signal,
      body: JSON.stringify({
        model: 'worker-fast',
        stream: true,
        max_tokens: 64,
        messages: [{ role: 'user', content: 'hello' }],
      }),
    });
    assert.equal(response.status, 200);
    const reader = response.body.getReader();
    const first = await reader.read();
    assert.equal(first.done, false);
    controller.abort();
    try {
      await reader.read();
    } catch {}
    let usage = null;
    for (let i = 0; i < 100; i += 1) {
      const res = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
      if (res.json.requests >= 1) {
        usage = res.json;
        break;
      }
      await new Promise((r) => setTimeout(r, 20));
    }
    assert.ok(usage, 'usage was not recorded after disconnect');
    assert.ok(usage.cost_usd > 0, 'conservative cost was not charged');
    assert.equal(usage.budget_reserved_usd, 0);
    assert.equal(usage.requests, 1);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('rate limiter queue is bounded and rejects excess with 429 queue_full', async () => {
  const upstream = await startServer(async (req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    await new Promise((r) => setTimeout(r, 120));
    sendChatOk(res, 'ok');
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    maxQueue: 1,
    env: { KEY: 'k' },
    config: {
      providers: [
        {
          id: 'p',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          rate_limit_rpm: 600,
          max_concurrent: 1,
        },
        { id: 'spare', base_url: `${upstream.url}/v1`, wire: 'chat', api_key_env: 'KEY' },
      ],
      aliases: { a: ['p/m'], b: ['p/m', 'spare/backup'] },
    },
  });
  try {
    const request = () =>
      jsonRequest(`${proxy.base}/v1/chat/completions`, {
        method: 'POST',
        body: { model: 'a', messages: [{ role: 'user', content: 'x' }] },
      });
    const first = request();
    for (let i = 0; i < 50; i += 1) {
      if (upstream.calls.some((c) => c.url === '/v1/chat/completions')) break;
      await new Promise((r) => setTimeout(r, 10));
    }
    const second = request();
    await new Promise((r) => setTimeout(r, 10));
    const third = await request();
    assert.equal(third.status, 429);
    assert.equal(third.json.error.type, 'queue_full');
    const fallback = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST', body: { model: 'b', messages: [{ role: 'user', content: 'x' }] },
    });
    const [firstRes, secondRes] = await Promise.all([first, second]);
    assert.equal(fallback.status, 200);
    assert.equal(firstRes.status, 200);
    assert.equal(secondRes.status, 200);
    const chats = upstream.calls.filter(c => c.url === '/v1/chat/completions');
    assert.equal(chats.filter(c => c.json.model === 'm').length, 2);
    assert.equal(chats.filter(c => c.json.model === 'backup').length, 1);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('disconnected client is removed from queue and frees space', async () => {
  const waitUntil = async (predicate, timeoutMs, message) => {
    const deadline = Date.now() + timeoutMs;
    while (!predicate()) {
      if (Date.now() >= deadline) assert.fail(message);
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
  };
  let releaseFirst;
  let firstArrived = false;
  const held = new Promise((resolve) => { releaseFirst = resolve; });
  let chats = 0;
  const upstream = await startServer(async (req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    chats += 1;
    if (chats === 1) {
      firstArrived = true;
      await held;
    }
    sendChatOk(res, 'ok');
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    maxQueue: 1,
    env: { KEY: 'k' },
    config: {
      providers: [
        {
          id: 'p',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          rate_limit_rpm: 600,
          max_concurrent: 1,
        },
      ],
      aliases: { a: ['p/m'] },
    },
  });
  const controllers = [];
  const requests = [];
  const request = (content, controller) => {
    const promise = fetch(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      signal: controller.signal,
      body: JSON.stringify({ model: 'a', messages: [{ role: 'user', content }] }),
    }).then(async (res) => ({ status: res.status, json: await res.json().catch(() => null) }))
      .catch((error) => ({ error }));
    controllers.push(controller);
    requests.push(promise);
    return promise;
  };
  const openPair = (prefix) => {
    const pairControllers = [new AbortController(), new AbortController()];
    const results = [null, null];
    const promises = pairControllers.map((controller, index) =>
      request(`${prefix}-${index}`, controller).then((result) => {
        results[index] = result;
        return result;
      }));
    return { controllers: pairControllers, results, promises };
  };
  try {
    const first = request('x', new AbortController());
    await waitUntil(() => firstArrived, 5000, 'the first request did not reach upstream');
    const queuedPair = openPair('cancelled');
    await waitUntil(
      () => queuedPair.results.some((result) => result?.status === 429) ||
        queuedPair.results.every((result) => result !== null),
      5000,
      'the queued pair did not reach the proxy queue',
    );
    assert.equal(
      queuedPair.results.filter((result) => result?.status === 429).length,
      1,
      `expected one queued request to be rejected: ${JSON.stringify(queuedPair.results)}`,
    );
    assert.ok(
      queuedPair.results.some((result) => result === null),
      'the queued request must remain pending while the first request is held',
    );
    for (const controller of queuedPair.controllers) controller.abort();
    await Promise.all(queuedPair.promises);

    let third;
    const deadline = Date.now() + 5000;
    while (!third) {
      if (Date.now() >= deadline) assert.fail('the queue slot was not released after the disconnect');
      const pair = openPair('third');
      await waitUntil(
        () => pair.results.some((result) => result?.status === 429) ||
          pair.results.every((result) => result !== null),
        5000,
        'the third pair did not complete or reach the queue',
      );
      const pendingIndex = pair.results.findIndex((result) => result === null);
      if (pair.results.filter((result) => result?.status === 429).length === 1 &&
          pendingIndex >= 0) {
        // Give a delayed 429 from a still-closing aborted request time to arrive
        // before treating the pending request as the queue owner.
        await new Promise((resolve) => setTimeout(resolve, 100));
        if (pair.results[pendingIndex] === null) {
          third = pair.promises[pendingIndex];
          break;
        }
      }
      assert.equal(
        pair.results.filter((result) => result?.status === 429).length,
        2,
        `unexpected third pair result: ${JSON.stringify(pair.results)}`,
      );
      for (const controller of pair.controllers) controller.abort();
      await Promise.all(pair.promises);
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
    releaseFirst();
    const firstRes = await first;
    const thirdRes = await third;
    assert.equal(firstRes.status, 200);
    assert.equal(thirdRes.status, 200);
    assert.ok(!upstream.calls.some(c => c.raw.includes('"cancelled-')));
    assert.equal(upstream.calls.filter((c) => c.url === '/v1/chat/completions').length, 2);
  } finally {
    releaseFirst?.();
    for (const controller of controllers) controller.abort();
    await Promise.allSettled(requests);
    await proxy.close();
    await upstream.close();
  }
});

test('limiter applies max_concurrent without RPM and holds slot during streaming', async () => {
  const limiter = createRateLimiter(0, 1);
  const first = await limiter.acquire({});
  let secondResolved = false;
  const secondPromise = limiter.acquire({}).then((slot) => {
    secondResolved = true;
    return slot;
  });
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(secondResolved, false);
  first.release();
  const second = await secondPromise;
  assert.equal(secondResolved, true);
  second.release();

  let active = 0;
  let maxActive = 0;
  const upstream = await startServer(async (req, res, call) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    active += 1;
    maxActive = Math.max(maxActive, active);
    try {
      if (req.url === '/v1/chat/completions' && call.json && call.json.stream === true) {
        res.writeHead(200, { 'content-type': 'text/event-stream' });
        res.write(
          'data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"a"}}]}\n\n',
        );
        await new Promise((r) => setTimeout(r, 120));
        res.end('data: [DONE]\n\n');
      } else {
        await new Promise((r) => setTimeout(r, 40));
        sendChatOk(res, 'ok');
      }
    } finally {
      active -= 1;
    }
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    env: { KEY: 'k' },
    config: {
      providers: [
        {
          id: 'p',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          rate_limit_rpm: 0,
          max_concurrent: 1,
        },
      ],
      aliases: { a: ['p/m'] },
    },
  });
  try {
    const firstStream = jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'a', stream: true, messages: [{ role: 'user', content: 'x' }] },
    });
    for (let i = 0; i < 50; i += 1) {
      if (upstream.calls.some((c) => c.url === '/v1/chat/completions')) break;
      await new Promise((r) => setTimeout(r, 10));
    }
    const secondReq = jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'a', messages: [{ role: 'user', content: 'y' }] },
    });
    const [firstRes, secondRes] = await Promise.all([firstStream, secondReq]);
    assert.equal(firstRes.status, 200);
    assert.equal(secondRes.status, 200);
    assert.equal(maxActive, 1);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

for (const stream of [false, true]) {
  test(`partial usage preserves estimate for missing counter (stream=${stream})`, async () => {
    const upstream = await startServer((req, res) => {
      if (req.url === '/v1/models') return res.end('{"data":[]}');
      if (!stream) return sendChatOk(res, 'hi', { prompt_tokens: 10 });
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      res.end('data: {"choices":[],"usage":{"completion_tokens":7}}\n\ndata: [DONE]\n\n');
    });
    const proxy = await startProxy({
      adminToken: 'adm', budgetUsd: 1, env: { KEY: 'k' },
      config: {
        providers: [{ id: 'p', base_url: `${upstream.url}/v1`, wire: 'chat', api_key_env: 'KEY',
          pricing: { input_per_million: stream ? 1 : 0, output_per_million: stream ? 0 : 1 } }],
        aliases: { a: ['p/m'] },
      },
    });
    try {
      const res = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
        method: 'POST', body: { model: 'a', stream, max_tokens: 32, messages: [{ role: 'user', content: 'hello' }] },
      });
      assert.equal(res.status, 200);
      const { json } = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
      assert.equal(stream ? json.output_tokens : json.input_tokens, stream ? 7 : 10);
      assert.ok(json.cost_usd > 0);
      assert.equal(json.budget_reserved_usd, 0);
    } finally {
      await proxy.close();
      await upstream.close();
    }
  });
}

test('streaming chat with budget requests include_usage and estimates cost if provider omits usage', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write(
      'data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"hi"}}]}\n\n',
    );
    res.end('data: [DONE]\n\n');
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    budgetUsd: 100,
    env: { KEY: 'k' },
    config: {
      providers: [
        {
          id: 'p',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          pricing: { input_per_million: 1, output_per_million: 10 },
        },
      ],
      aliases: { a: ['p/m'] },
    },
  });
  try {
    const res = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: {
        model: 'a',
        stream: true,
        max_tokens: 32,
        messages: [{ role: 'user', content: 'hello world' }],
      },
    });
    assert.equal(res.status, 200);
    assert.ok(res.text.includes('hi'));
    const chatCall = upstream.calls.find((c) => c.url === '/v1/chat/completions');
    assert.ok(chatCall.json.stream_options);
    assert.equal(chatCall.json.stream_options.include_usage, true);

    const usage = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.equal(usage.json.requests, 1);
    assert.ok(usage.json.cost_usd > 0, 'zero cost despite active budget');
    assert.equal(usage.json.budget_reserved_usd, 0);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('upstream stream failure before client headers accounts reservation', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    res.write(
      'data: {"type":"response.output_text.delta","delta":"partial"}\n\n',
    );
    setTimeout(() => res.destroy(), 20);
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    budgetUsd: 100,
    env: { KEY: 'k' },
    config: {
      providers: [
        {
          id: 'resp',
          base_url: `${upstream.url}/v1`,
          wire: 'responses',
          api_key_env: 'KEY',
          pricing: { input_per_million: 1, output_per_million: 10 },
        },
      ],
      aliases: { a: ['resp/m'] },
    },
  });
  try {
    const res = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'a', max_tokens: 32, messages: [{ role: 'user', content: 'hello' }] },
    });
    assert.equal(res.status, 502);
    const usage = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.equal(usage.json.requests, 1);
    assert.ok(usage.json.cost_usd > 0, 'failure before headers was not charged');
    assert.equal(usage.json.budget_reserved_usd, 0);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

for (const [status, wire, stream] of [
  [500, 'chat', false], [502, 'responses', false], [503, 'chat', true],
  [504, 'responses', true], [599, 'chat', false],
]) {
  test(`stop on ambiguous ${status}: ${wire} stream=${stream} charges once without replay`, async (t) => {
    const accepted = [];
    const upstream = await startServer((req, res, call) => {
      if (req.url === '/v1/models') return res.end('{"data":[]}');
      accepted.push([call.method, call.url, call.json.model, !!call.json.stream]);
      if (call.json.model === 'backup') return sendChatOk(res);
      res.writeHead(status, { 'content-type': 'application/json', 'retry-after': '1' });
      res.end('{"error":{"message":"private upstream detail"}}');
    });
    t.after(() => upstream.close());
    const proxy = await startProxy({
      env: { KEY: 'synthetic', MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX: '1' },
      adminToken: 'adm', budgetUsd: 1, maxAttempts: 2,
      config: {
        providers: ['p', 'q'].map(id => ({
          id, wire, base_url: `${upstream.url}/v1`, api_key_env: 'KEY',
          pricing: { input_per_million: 1, output_per_million: 10 },
        })),
        aliases: { a: ['p/primary', 'q/backup'] },
      },
    });
    t.after(() => proxy.close());
    const chat = wire === 'chat';
    const endpoint = chat ? '/v1/chat/completions' : '/v1/responses';
    const prompt = chat ? { messages: [{ role: 'user', content: 'hello' }] } : { input: 'hello' };
    const result = await jsonRequest(proxy.base + endpoint, {
      method: 'POST', body: { model: 'a', stream, ...prompt, [chat ? 'max_tokens' : 'max_output_tokens']: 32 },
    });
    assert.deepEqual(accepted, [['POST', endpoint, 'primary', stream]]);
    assert.equal(result.status, status);
    assert.equal(result.json.error.type, 'upstream_ambiguous');
    assert.match(result.json.error.message, /reconcile/i);
    assert.doesNotMatch(result.text, /private upstream detail/);
    assert.equal(result.headers.get('retry-after'), null);
    const { json: usage } = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.equal(usage.requests, 1);
    assert.equal(usage.by_provider.p.requests, 1);
    assert.equal(usage.by_alias.a.requests, 1);
    const input = Math.ceil(JSON.stringify(prompt).length / 4);
    assert.equal(usage.input_tokens, input);
    assert.equal(usage.output_tokens, 32);
    assert.ok(Math.abs(usage.cost_usd - (input + 320) / 1e6) < 1e-12);
    assert.equal(usage.budget_reserved_usd, 0);
  });
}

for (const [mode, status] of [['0', 503], ['1', 429]]) {
  test(`ambiguous 5xx mode ${mode} preserves retry and fallback for ${status}`, async (t) => {
    const accepted = [];
    const upstream = await startServer((req, res, call) => {
      if (req.url === '/v1/models') return res.end('{"data":[]}');
      accepted.push(call.json.model);
      if (call.json.model === 'backup') return sendChatOk(res);
      res.writeHead(status).end();
    });
    t.after(() => upstream.close());
    const proxy = await startProxy({
      env: { KEY: 'synthetic', MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX: mode }, maxAttempts: 2,
      config: {
        providers: [{ id: 'p', base_url: `${upstream.url}/v1`, api_key_env: 'KEY' }],
        aliases: { a: ['p/primary', 'p/backup'] },
      },
    });
    t.after(() => proxy.close());
    const result = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST', body: { model: 'a', messages: [{ role: 'user', content: 'hello' }] },
    });
    assert.deepEqual(accepted, ['primary', 'primary', 'backup']);
    assert.equal(result.status, 200);
  });
}

test('ambiguous transport failure charges estimate and neither retries nor falls back', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    req.socket.destroy();
  });
  const fallback = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    sendChatOk(res, 'fallback');
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    budgetUsd: 100,
    maxAttempts: 3,
    env: { KEY: 'k' },
    config: {
      providers: [
        {
          id: 'p',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          pricing: { input_per_million: 1, output_per_million: 10 },
        },
        {
          id: 'q',
          base_url: `${fallback.url}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          pricing: { input_per_million: 1, output_per_million: 10 },
        },
      ],
      aliases: { a: ['p/m', 'q/m'] },
    },
  });
  try {
    const res = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: {
        model: 'a',
        max_tokens: 32,
        messages: [{ role: 'user', content: 'hello' }],
      },
    });
    assert.equal(res.status, 502);
    assert.equal(upstream.calls.filter((c) => c.url === '/v1/chat/completions').length, 1);
    assert.equal(fallback.calls.filter((c) => c.url === '/v1/chat/completions').length, 0);
    const usage = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.equal(usage.json.requests, 1);
    assert.ok(usage.json.cost_usd > 0, 'ambiguous failure was not charged');
    assert.equal(usage.json.budget_reserved_usd, 0);
  } finally {
    await proxy.close();
    await Promise.all([upstream.close(), fallback.close()]);
  }
});

test('pre-connection failure does not charge and allows fallback', async () => {
  const dead = http.createServer();
  await new Promise((resolve) => dead.listen(0, '127.0.0.1', resolve));
  const deadPort = dead.address().port;
  await new Promise((resolve) => dead.close(resolve));
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    sendChatOk(res, 'ok', { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 });
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    budgetUsd: 100,
    maxAttempts: 1,
    env: { KEY: 'k' },
    config: {
      providers: [
        {
          id: 'dead',
          base_url: `http://127.0.0.1:${deadPort}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          pricing: { input_per_million: 1, output_per_million: 10 },
        },
        {
          id: 'good',
          base_url: `${upstream.url}/v1`,
          wire: 'chat',
          api_key_env: 'KEY',
          pricing: { input_per_million: 1, output_per_million: 10 },
        },
      ],
      aliases: { a: ['dead/m', 'good/m'] },
    },
  });
  try {
    const res = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { model: 'a', messages: [{ role: 'user', content: 'hello' }] },
    });
    assert.equal(res.status, 200);
    const usage = await jsonRequest(`${proxy.base}/admin/usage`, { token: 'adm' });
    assert.equal(usage.json.requests, 1);
    assert.ok(Math.abs(usage.json.cost_usd - 0.00006) < 1e-8, `unexpected cost: ${usage.json.cost_usd}`);
  } finally {
    await proxy.close();
    await upstream.close();
  }
});

test('SSE parser accepts CRLF terminators in translated responses', async () => {
  const upstream = await startServer((req, res) => {
    if (req.url === '/v1/models') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ data: [] }));
      return;
    }
    const events = [
      { type: 'response.created', response: { id: 'resp_1', status: 'in_progress', output: [] } },
      { type: 'response.output_text.delta', delta: 'hello ' },
      { type: 'response.output_text.delta', delta: 'world' },
      {
        type: 'response.completed',
        response: {
          id: 'resp_1',
          status: 'completed',
          output: [],
          usage: { input_tokens: 12, output_tokens: 7, total_tokens: 19 },
        },
      },
    ];
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    for (const event of events) {
      res.write(`event: ${event.type}\r\ndata: ${JSON.stringify(event)}\r\n\r\n`);
    }
    res.end('data: [DONE]\r\n\r\n');
  });
  const proxy = await startProxy({
    adminToken: 'adm',
    env: { KEY: 'k' },
    config: {
      providers: [
        { id: 'resp', base_url: `${upstream.url}/v1`, wire: 'responses', api_key_env: 'KEY' },
      ],
      aliases: { a: ['resp/m'] },
    },
  });
  try {
    const body = { model: 'a', messages: [{ role: 'user', content: 'hi' }] };
    const collected = await jsonRequest(`${proxy.base}/v1/chat/completions`, { method: 'POST', body });
    assert.equal(collected.status, 200);
    assert.equal(collected.json.choices[0].message.content, 'hello world');
    assert.equal(collected.json.usage.prompt_tokens, 12);
    assert.equal(collected.json.usage.completion_tokens, 7);

    const streamed = await jsonRequest(`${proxy.base}/v1/chat/completions`, {
      method: 'POST',
      body: { ...body, stream: true },
    });
    assert.equal(streamed.status, 200);
    const text = parseSse(streamed.text)
      .filter((e) => e && !e.done)
      .map((e) => e.choices?.[0]?.delta?.content || '')
      .join('');
    assert.equal(text, 'hello world');
  } finally {
    await proxy.close();
    await upstream.close();
  }
});
