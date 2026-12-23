'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const token = 'fixture-project';
const admin = 'fixture-admin';

// Run the same rejection matrix against both CLIs. A regression that starts
// serving must fail promptly instead of hanging the suite.
function reject(tokens = {}, policies = {}, extra = {}, expectedError) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'proxy-config-'));
  try {
    const seed = path.join(dir, 'seed.json');
    fs.writeFileSync(seed, '{"providers":[],"aliases":{}}');
    const bin = process.env.PROXY_BIN;
    const result = spawnSync(bin || process.execPath, bin ? [] : [require.resolve('../server')], {
      encoding: 'utf8', timeout: 5000, killSignal: 'SIGKILL',
      env: {
        MODEL_PROXY_CONFIG_FILE: seed, MODEL_PROXY_DATA_DIR: dir,
        MODEL_PROXY_BIND: '127.0.0.1', MODEL_PROXY_ADMIN_TOKEN: admin,
        MODEL_PROXY_PROJECT_TOKENS: typeof tokens === 'string' ? tokens : JSON.stringify(tokens),
        MODEL_PROXY_PROJECTS: typeof policies === 'string' ? policies : JSON.stringify(policies),
        ...extra,
      },
    });
    assert.ifError(result.error);
    assert.equal(result.status, bin ? 1 : 2);
    assert.equal(result.stdout, '');
    assert.match(result.stderr, expectedError ?? (bin ? /^Error: invalid project (map|policy|token( source)?|limits?)\n$/
      : /^model-proxy: failed to start: invalid model proxy project configuration\n$/));
  } finally {
    fs.rmSync(dir, {recursive: true, force: true});
  }
}

test('invalid ambiguous 5xx modes fail startup without echoing the value', () => {
  for (const mode of ['', 'true', 'fixture-secret']) {
    reject({}, {}, { MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX: mode },
      /^(Error: |model-proxy: failed to start: )invalid MODEL_PROXY_STOP_ON_AMBIGUOUS_5XX\n$/);
  }
});

test('required project authentication rejects missing projects and invalid modes', () => {
  reject({}, {}, {MODEL_PROXY_REQUIRE_PROJECT_TOKEN: '1'});
  for (const mode of ['', 'true', 'fixture-secret']) {
    reject({alpha: token}, {}, {MODEL_PROXY_REQUIRE_PROJECT_TOKEN: mode});
  }
});

test('malformed maps fail startup without disclosing their contents', () => {
  for (const raw of ['{"alpha":"fixture-secret"', '["fixture-secret"]', '"fixture-secret"', 'null']) {
    reject(raw);
    reject({}, raw);
  }
});

test('project IDs cannot escape their usage namespace', () => {
  for (const id of ['', 'Alpha', 'alpha-UP', '-a', '_a', '.a', '../a', 'a b', 'é', 'a'.repeat(64)]) {
    reject({[id]: token});
  }
});

test('project credentials are unique, explicit and distinct from reserved values', () => {
  for (const value of [123, null, '', 'a b', 'a\nb', 'é', 'x'.repeat(1025), admin, 'local']) {
    reject({alpha: value});
  }
  reject({alpha: token, beta: token});
  reject({alpha: token}, {alpha: {token: 'fixture-inline'}});
  reject({}, {alpha: {budget_usd: 1}});
  for (const value of [null, [], token, {token, extra: 'fixture-secret'}]) reject({}, {alpha: value});
  for (const value of [null, []]) reject({alpha: token}, {alpha: value});
});

test('invalid project limits fail startup', () => {
  for (const [field, bounds] of Object.entries({
    budget_usd: [-0.01], rate_limit_rpm: [-1, 0, 0.0009, 1e9 + 1], max_concurrent: [-1, 0, 1.5, 1e6 + 1],
  })) {
    for (const value of [...bounds, null, true, 'fixture-secret']) reject({}, {alpha: {token, [field]: value}});
  }
});
