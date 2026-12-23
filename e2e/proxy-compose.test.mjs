import test from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';

// Let Compose resolve anchors and substitutions using fixtures only.
const agents = {
  worker: 'WORKER_MODEL_PROXY_TOKEN',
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
const featureFiles = ['-f', 'features/database.yml', '-f', 'features/visual.yml'];
function render(extraFiles = [], projects = {}, { features = true } = {}) {
  return JSON.parse(execFileSync('docker', [
    'compose', '--env-file', '/dev/null', '-f', 'docker-compose.yml',
    ...(features ? featureFiles : []), ...extraFiles,
    'config', '--format', 'json',
  ], {
    cwd: new URL('../deploy/', import.meta.url),
    env: { PATH: process.env.PATH, HOME: process.env.HOME, ...fixtures, ...projects,
      WORKER_DB_PASSWORD: 'fixture', OPENBOT_ACCESS_TOKEN: 'fixture' },
  }));
}
const { services } = render();

const privateVolumes = {
  worker: ['data', 'db', 'workspace', 'inbox'],
  validator: ['work', 'artifacts'], reviewer: ['work'], pm: ['state', 'work'],
};
const assignments = {
  COMPOSE_PROJECT_NAME: 'fixture_stack', WORKER_PROJECT_ID: 'alpha',
  VALIDATOR_PROJECT_ID: 'gamma', REVIEWER_PROJECT_ID: 'delta', PM_PROJECT_ID: 'epsilon',
  WORKER_AGENT_ID: 'first',
};
const volumeFiles = ['-f', 'project-volumes.yml'];

test('private volumes follow the assigned project', () => {
  for (const extra of [[], ['-f', 'project-cache.yml', '-f', 'project-networks.yml']]) {
    const baseline = render(extra, assignments);
    const config = render([...extra, ...volumeFiles], assignments);
    assert.deepEqual(config.services, baseline.services);
    assert.equal(config.name, assignments.COMPOSE_PROJECT_NAME);
    const expected = structuredClone(baseline.volumes);
    for (const [slot, purposes] of Object.entries(privateVolumes)) {
      const keyName = slot === 'worker' ? 'WORKER' : slot.toUpperCase();
      const id = assignments[`${keyName}_PROJECT_ID`];
      for (const purpose of purposes) {
        const key = `${slot}-${purpose}`;
        assert.equal(expected[key].name, `${config.name}_${key}`);
        expected[key].name = `${config.name}.${key}.${id}`;
      }
    }
    assert.deepEqual(config.volumes, expected);
    const mounts = config.services.orchestrator.volumes;
    for (const [target, source] of [['/inboxes/first', 'worker-inbox'],
      ['/artifacts', 'validator-artifacts']]) {
      const mount = mounts.find(v => v.target === target);
      assert.equal(mount.source, source);
      assert.equal(!!mount.read_only, target === '/artifacts');
    }
  }
});

test('remapping the worker keeps separate storage', () => {
  const initial = render(volumeFiles, assignments);
  const next = render(volumeFiles, { ...assignments, WORKER_PROJECT_ID: 'beta' });
  for (const [key, volume] of Object.entries(initial.volumes)) {
    assert.equal(volume.name !== next.volumes[key].name, key.startsWith('worker-'), key);
  }
  const names = Object.values(next.volumes).map(v => v.name);
  assert.equal(new Set(names).size, names.length);
});

test('default project volumes agree with service environments', () => {
  const config = render(volumeFiles, { WORKER_PROJECT_ID: '', VALIDATOR_PROJECT_ID: '' });
  for (const [slot, purposes] of Object.entries(privateVolumes)) {
    const field = slot === 'worker' ? 'PROJECT_ID' : `${slot.toUpperCase()}_PROJECT_ID`;
    const id = config.services[slot].environment[field];
    assert.equal(id, 'default');
    for (const purpose of purposes) {
      const key = `${slot}-${purpose}`;
      assert.equal(config.volumes[key].name, `${config.name}.${key}.${id}`);
    }
  }
});

test('internal agent networks expose only required peers', () => {
  const files = ['-f', 'project-networks.yml'];
  for (const extra of [files, ['-f', 'project-cache.yml', ...files]]) {
    const config = render(extra, { WORKER_PROJECT_ID: 'alpha' });
    const peers = {
      worker: ['model-proxy', 'orchestrator', 'worker-db'],
      'worker-db': ['worker'],
      validator: ['orchestrator'],
      reviewer: ['model-proxy', 'orchestrator'],
      pm: ['model-proxy', 'orchestrator'],
    };
    for (const [name, expected] of Object.entries(peers)) {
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
});

test('project cache mounts expose only the selected repository and preserve private volumes', () => {
  const projects = { WORKER_PROJECT_ID: 'alpha', VALIDATOR_PROJECT_ID: 'gamma' };
  const { services: isolated } = render(['-f', 'project-cache.yml'], {
    ...projects, WORKER_SOURCE_REPO: '/legacy/source',
  });
  for (const [name, id] of [['worker', 'alpha'], ['validator', 'gamma']]) {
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

test('project logs rotate per container and follow slot assignments', () => {
  const combined = ['-f', 'project-cache.yml', '-f', 'project-networks.yml',
    ...volumeFiles, '-f', 'project-proxy.yml'];
  for (const files of [[], combined]) {
    // Empty and unset assignments share the default project.
    for (const projects of [assignments, { WORKER_PROJECT_ID: '' }]) {
      const expected = render(files, projects);
      const actual = render([...files, '-f', 'project-logs.yml'], projects);
      const slots = ['worker', 'validator', 'reviewer', 'pm'];
      for (const slot of slots) {
        const field = slot === 'worker' ? 'PROJECT_ID' : `${slot.toUpperCase()}_PROJECT_ID`;
        const id = expected.services[slot].environment[field];
        for (const name of [slot]) {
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
  const database = render(['-f', 'project-logs.yml', '-f', '../deploy/features/database.yml'], assignments);
  assert.equal(database.services['worker-db'].logging.driver, 'json-file');
  assert.equal(database.services['worker-db'].logging.options['max-size'], '10m');
});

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

test('single worker baseline stays within the small-host budget', () => {
  assert.ok(!Object.hasOwn(services, 'worker-2'), 'worker-2 must not exist');
  assert.ok(!Object.hasOwn(services, 'worker-2-db'), 'worker-2-db must not exist');
  const limits = Object.entries(services).map(([name, service]) => {
    const value = Number(service.mem_limit);
    assert.ok(Number.isFinite(value) && value > 0, `${name}: mem_limit`);
    return value;
  });
  const total = limits.reduce((sum, value) => sum + value, 0);
  assert.ok(total < 4 * 1024 ** 3, `declared memory ${total} exceeds 4 GiB`);
});
