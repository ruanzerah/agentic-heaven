import test from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';

// Let Compose resolve anchors, profiles and substitutions using fixtures only.
const agents = {
  'worker-1': 'WORKER1_MODEL_PROXY_TOKEN',
  'worker-2': 'WORKER2_MODEL_PROXY_TOKEN',
  reviewer: 'REVIEWER_MODEL_PROXY_TOKEN',
  pm: 'PM_MODEL_PROXY_TOKEN',
};
const owners = {
  MODEL_PROXY_ADMIN_TOKEN: ['model-proxy', 'orchestrator'],
  MODEL_PROXY_PROJECT_TOKENS: ['model-proxy'],
  MODEL_PROXY_PROJECTS: ['model-proxy'],
  ...Object.fromEntries(Object.entries(agents).map(([service, key]) => [key, [service]])),
};
const fixtures = Object.fromEntries(Object.keys(owners).map(key => [key, `fixture-${key}`]));
function render(extraFiles = [], projects = {}, profile = '*') {
  return JSON.parse(execFileSync('docker', [
    'compose', '--env-file', '/dev/null', '-f', 'docker-compose.yml', ...extraFiles,
    ...(profile ? ['--profile', profile] : []),
    'config', '--format', 'json',
  ], {
    cwd: new URL('../deploy/', import.meta.url),
    env: { PATH: process.env.PATH, HOME: process.env.HOME, ...fixtures, ...projects,
      WORKER1_DB_PASSWORD: 'fixture', WORKER2_DB_PASSWORD: 'fixture', OPENBOT_ACCESS_TOKEN: 'fixture' },
  }));
}
const { services } = render();

for (const profile of [null, 'second']) {
  test(`internal agent networks expose only required peers (${profile ?? 'single'})`, () => {
    checkAgentNetworks(profile);
  });
}

function checkAgentNetworks(profile) {
  const files = ['-f', 'project-networks.yml'];
  for (const extra of [files, ['-f', 'project-cache.yml', ...files]]) {
    const config = render(extra, { WORKER1_PROJECT_ID: 'alpha', WORKER2_PROJECT_ID: 'beta' }, profile);
    const peers = {
      'worker-1': ['model-proxy', 'orchestrator', 'worker-1-db'],
      'worker-2': ['model-proxy', 'orchestrator', 'worker-2-db'],
      'worker-1-db': ['worker-1'],
      'worker-2-db': ['worker-2'],
      validator: ['orchestrator'],
      reviewer: ['model-proxy', 'orchestrator'],
      pm: ['model-proxy', 'orchestrator'],
    };
    for (const [name, expected] of Object.entries(peers)) {
      if (!profile && ['worker-2', 'worker-2-db'].includes(name)) {
        assert.ok(!Object.hasOwn(config.services, name), name);
        continue;
      }
      const attached = Object.keys(config.services[name].networks);
      for (const net of attached) assert.equal(config.networks[net].internal, true, `${name}: ${net}`);
      const actual = Object.keys(config.services).filter(other => other !== name &&
        attached.some(net => Object.hasOwn(config.services[other].networks, net)));
      assert.deepEqual(actual.sort(), expected, name);
    }
    for (const name of ['openbot', 'orchestrator', 'model-proxy']) {
      assert.ok(Object.hasOwn(config.services[name].networks, 'default'), name);
    }
    assert.ok(!config.networks.default.internal);
  }
}

test('project cache mounts expose only the selected repository and preserve private volumes', () => {
  const projects = { WORKER1_PROJECT_ID: 'alpha', WORKER2_PROJECT_ID: 'beta', VALIDATOR_PROJECT_ID: 'gamma' };
  const { services: isolated } = render(['-f', 'project-cache.yml'], {
    ...projects, WORKER_SOURCE_REPO: '/legacy/source',
  });
  for (const [name, id] of [['worker-1', 'alpha'], ['worker-2', 'beta'], ['validator', 'gamma']]) {
    const cache = v => v.source === 'orchestrator-workspace';
    const mounts = isolated[name].volumes.filter(cache);
    assert.equal(mounts.length, 1, name);
    const [mount] = mounts;
    assert.equal(mount.volume.subpath, `repos/${id}`, name);
    assert.equal(mount.target, `/workspace-src/repos/${id}`, name);
    assert.equal(mount.read_only, true, name);
    assert.equal(mount.volume.nocopy, true, name);
    assert.deepEqual(isolated[name].volumes.filter(v => !cache(v)), services[name].volumes.filter(v => !cache(v)));
    if (name !== 'validator') assert.equal(isolated[name].environment.WORKER_SOURCE_REPO, mount.target);
  }
  assert.deepEqual(isolated.orchestrator.volumes, services.orchestrator.volumes);
});

test('only intended services receive each proxy credential', () => {
  for (const [key, expected] of Object.entries(owners)) {
    const actual = Object.keys(services).filter(name => JSON.stringify(services[name]).includes(fixtures[key]));
    assert.deepEqual(actual.sort(), expected, key);
    for (const name of expected) {
      const field = agents[name] ? 'MODEL_PROXY_TOKEN' : key;
      assert.equal(services[name].environment[field], fixtures[key]);
    }
  }
});

test('worker-2 inherits the URL and overrides the project token', () => {
  const first = services['worker-1'].environment;
  const second = services['worker-2'].environment;
  assert.equal(second.MODEL_PROXY_URL, first.MODEL_PROXY_URL);
  assert.notEqual(second.MODEL_PROXY_TOKEN, first.MODEL_PROXY_TOKEN);
});
