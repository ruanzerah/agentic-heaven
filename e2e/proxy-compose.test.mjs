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

const privateVolumes = {
  'worker-1': ['data', 'db', 'workspace', 'inbox'],
  'worker-2': ['data', 'db', 'workspace', 'inbox'],
  validator: ['work', 'artifacts'], reviewer: ['work'], pm: ['state', 'work'],
};
const assignments = {
  COMPOSE_PROJECT_NAME: 'fixture_stack', WORKER1_PROJECT_ID: 'alpha', WORKER2_PROJECT_ID: 'beta',
  VALIDATOR_PROJECT_ID: 'gamma', REVIEWER_PROJECT_ID: 'delta', PM_PROJECT_ID: 'epsilon',
  WORKER1_AGENT_ID: 'first', WORKER2_AGENT_ID: 'second',
};
const volumeFiles = ['-f', 'project-volumes.yml'];

for (const profile of [null, 'second']) {
  test(`private volumes follow the assigned project (${profile ?? 'single'})`, () => {
    for (const extra of [[], ['-f', 'project-cache.yml', '-f', 'project-networks.yml']]) {
      const baseline = render(extra, assignments, profile);
      const config = render([...extra, ...volumeFiles], assignments, profile);
      assert.deepEqual(config.services, baseline.services);
      assert.equal(config.name, assignments.COMPOSE_PROJECT_NAME);
      const expected = structuredClone(baseline.volumes);
      for (const [slot, purposes] of Object.entries(privateVolumes)) {
        const id = assignments[`${slot.toUpperCase().replace('-', '')}_PROJECT_ID`];
        for (const purpose of purposes) {
          const key = `${slot}-${purpose}`;
          // The control plane mounts both inboxes even with worker 2 disabled.
          if (!profile && slot === 'worker-2' && purpose !== 'inbox' && !expected[key]) continue;
          assert.equal(expected[key].name, `${config.name}_${key}`);
          expected[key].name = `${config.name}.${key}.${id}`;
        }
      }
      assert.deepEqual(config.volumes, expected);
      const mounts = config.services.orchestrator.volumes;
      for (const [target, source] of [['/inboxes/first', 'worker-1-inbox'],
        ['/inboxes/second', 'worker-2-inbox'], ['/artifacts', 'validator-artifacts']]) {
        const mount = mounts.find(v => v.target === target);
        assert.equal(mount.source, source);
        assert.equal(!!mount.read_only, target === '/artifacts');
      }
    }
  });
}

test('remapping one worker to the same project as another keeps separate storage', () => {
  const initial = render(volumeFiles, assignments, 'second');
  const next = render(volumeFiles, { ...assignments, WORKER1_PROJECT_ID: 'beta' }, 'second');
  for (const [key, volume] of Object.entries(initial.volumes)) {
    assert.equal(volume.name !== next.volumes[key].name, key.startsWith('worker-1-'), key);
  }
  const names = Object.values(next.volumes).map(v => v.name);
  assert.equal(new Set(names).size, names.length);
});

test('default project volumes agree with service environments', () => {
  const config = render(volumeFiles, { WORKER2_PROJECT_ID: '' }, 'second');
  for (const [slot, purposes] of Object.entries(privateVolumes)) {
    const field = slot.startsWith('worker') ? 'PROJECT_ID' : `${slot.toUpperCase()}_PROJECT_ID`;
    const id = config.services[slot].environment[field];
    assert.equal(id, 'exodus');
    for (const purpose of purposes) {
      const key = `${slot}-${purpose}`;
      assert.equal(config.volumes[key].name, `${config.name}.${key}.${id}`);
    }
  }
});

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

for (const profile of [null, 'second']) {
  test(`project logs rotate per container and follow slot assignments (${profile ?? 'single'})`, () => {
    const combined = ['-f', 'project-cache.yml', '-f', 'project-networks.yml',
      ...volumeFiles, '-f', 'project-proxy.yml'];
    for (const files of [[], combined]) {
      // Empty and unset assignments share the default project.
      const shared = { ...assignments, WORKER2_PROJECT_ID: assignments.WORKER1_PROJECT_ID };
      for (const projects of [assignments, shared, { WORKER2_PROJECT_ID: '' }]) {
        const expected = render(files, projects, profile);
        const actual = render([...files, '-f', 'project-logs.yml'], projects, profile);
        const slots = ['worker-1', 'validator', 'reviewer', 'pm'];
        if (profile) slots.push('worker-2');
        for (const slot of slots) {
          const worker = slot.startsWith('worker');
          const field = worker ? 'PROJECT_ID' : `${slot.toUpperCase()}_PROJECT_ID`;
          const id = expected.services[slot].environment[field];
          for (const name of worker ? [slot, `${slot}-db`] : [slot]) {
            const service = expected.services[name];
            assert.equal(service.logging, undefined, name);
            service.labels = { 'io.agentic-heaven.project': id };
            service.logging = {
              driver: 'json-file',
              options: {
                'max-size': '10m', 'max-file': '3',
                labels: 'io.agentic-heaven.project,com.docker.compose.project,com.docker.compose.service',
              },
            };
          }
        }
        assert.deepEqual(actual, expected);
      }
    }
  });
}

test('the authenticated proxy override only changes proxy enforcement', () => {
  const files = ['-f', 'project-cache.yml', '-f', 'project-networks.yml', '-f', 'project-volumes.yml'];
  const baseline = render(files, assignments);
  assert.equal(baseline.services['model-proxy'].environment.MODEL_PROXY_REQUIRE_PROJECT_TOKEN, undefined);
  baseline.services['model-proxy'].environment.MODEL_PROXY_REQUIRE_PROJECT_TOKEN = '1';
  assert.deepEqual(render([...files, '-f', 'project-proxy.yml'], assignments), baseline);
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
