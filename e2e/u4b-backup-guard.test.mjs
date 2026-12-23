import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const helper = fileURLToPath(new URL('../deploy/u4b-migration.sh', import.meta.url));
const replace = ['restore', '--backup', 'copy.db', '--apply', '--replace-volumes', '--confirm-restore'];

function fixture(t, scenario, args = replace) {
  const cwd = mkdtempSync(join(tmpdir(), 'u4b-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  assert.ok(!cwd.includes(':'), 'fixture PATH must have exactly one directory');
  // No inherited environment or fallback PATH. Never execute container arguments.
  for (const tool of ['dirname', 'basename', 'date', 'grep', 'head', 'jq', 'sed', 'mkdir', 'tr']) {
    symlinkSync(`/usr/bin/${tool}`, join(cwd, tool));
  }
  const volumes = { 'orchestrator-data': { name: 'lab_orchestrator-data' },
    'worker-1-data': { name: 'lab_worker-1-data' } };
  const mount = { type: 'volume', source: 'orchestrator-data', target: '/data' };
  const workspace = { type: 'volume', source: 'orchestrator-workspace', target: '/data/workspace' };
  const mounts = [mount];
  if (scenario !== 'legacy') {
    mounts.push(workspace);
    volumes['orchestrator-workspace'] = { name: 'lab_orchestrator-workspace' };
  }
  const config = { name: 'lab', volumes, services: { orchestrator: { volumes: mounts } } };
  if (scenario === 'no-db-tar') {
    mounts.reverse();
    mounts.push({ type: 'bind', source: '/fixture/cgroup', target: '/ci-cgroup' });
  }
  if (scenario === 'missing-root') mounts.shift();
  if (scenario === 'duplicate-root') mounts.push(mount);
  if (scenario === 'duplicate-workspace') mounts.push(workspace);
  if (scenario === 'undefined-workspace') delete volumes['orchestrator-workspace'];
  if (scenario === 'wrong-workspace') workspace.source = 'worker-1-data';
  if (scenario === 'bind-workspace') workspace.type = 'bind';
  if (scenario.startsWith('/')) mounts.push({ type: 'bind', source: '/fixture', target: scenario });
  if (scenario === 'custom') volumes['worker-1-data'].name = 'lab.worker-1-data.alpha';
  if (scenario === 'external') volumes['worker-1-data'].external = true;
  if (scenario === 'remapped') mount.source = 'worker-1-data';
  const bind = { type: 'none', o: 'bind', device: '/fixture/shared' };
  if (scenario === 'compose-alias') {
    volumes['orchestrator-data'].driver_opts = bind;
    volumes['worker-1-data'].driver_opts = bind;
  }
  if (scenario === 'compose-driver') volumes['orchestrator-workspace'].driver = 'remote';
  if (scenario === 'compose-invalid-options') volumes['worker-1-data'].driver_opts = false;
  if (scenario === 'nested') Object.assign(volumes['worker-1-data'], { driver: 'local', driver_opts: {} });
  const metadata = {};
  for (const [key, { name }] of Object.entries(volumes)) {
    metadata[name] = [{ Name: name, Driver: 'local', Options: null,
      Mountpoint: `/fixture/volumes/${name}/_data`,
      Labels: { 'com.docker.compose.project': 'lab', 'com.docker.compose.volume': key } }];
  }
  const db = metadata['lab_orchestrator-data'][0];
  const worker = metadata[volumes['worker-1-data'].name][0];
  if (scenario === 'nested') worker.Options = {};
  if (scenario === 'inspect-db-options') db.Options = bind;
  if (scenario === 'inspect-worker-options') worker.Options = bind;
  if (scenario === 'inspect-driver') metadata['lab_orchestrator-workspace'][0].Driver = 'remote';
  if (scenario === 'inspect-conflict') worker.Mountpoint = db.Mountpoint;
  if (scenario === 'inspect-name') worker.Name = db.Name;
  if (scenario === 'inspect-label') worker.Labels = db.Labels;
  if (scenario === 'inspect-no-options') delete db.Options;
  if (scenario === 'inspect-missing') metadata[worker.Name] = [];
  if (scenario === 'inspect-duplicate') metadata[worker.Name].push(worker);
  for (const file of ['copy.db', 'copy.db.manifest.json', 'calls', 'orchestrator-data.tar',
    'orchestrator-workspace.tar', 'worker-1-data.tar']) {
    if (scenario === 'no-workspace-tar' && file === 'orchestrator-workspace.tar') continue;
    if (scenario === 'no-archive' && file === 'worker-1-data.tar') continue;
    if (scenario === 'no-db-tar' && file === 'orchestrator-data.tar') continue;
    writeFileSync(join(cwd, file), '');
  }
  writeFileSync(join(cwd, 'docker'), `#!/bin/bash
echo "$*" >> calls
case "$*" in
  'compose ps '*)
    [[ $SCENARIO != ps-error ]] || exit 2
    if [[ $SCENARIO == running ]]; then echo orchestrator; fi ;;
  'compose config --format json') echo "$CONFIG"; [[ $SCENARIO != config-error ]] || exit 2 ;;
  'compose config --volumes') printf 'orchestrator-data\\norchestrator-workspace\\nworker-1-data\\n' ;;
  'volume ls '*)
    [[ $* == *label=com.docker.compose.project=lab* ]] || exit 3
    case "$*" in
      *volume=orchestrator-data*) echo lab_orchestrator-data ;;
      *volume=orchestrator-workspace*) echo lab_orchestrator-workspace ;;
      *volume=worker-1-data*)
        case "$SCENARIO" in
          missing) ;;
          wrong) echo lab.worker-1-data.alpha ;;
          ambiguous) printf 'lab_worker-1-data\\nlab.worker-1-data.alpha\\n' ;;
          list-error) echo lab_worker-1-data; exit 2 ;;
          *) echo lab_worker-1-data ;;
        esac ;;
      *) exit 3 ;;
    esac ;;
  'volume inspect lab_'*)
    if [[ $SCENARIO == inspect-invalid ]]; then echo '{'; exit 0; fi
    jq -c --arg name "$3" '.[$name]' <<< "$METADATA"
    [[ $SCENARIO != inspect-error ]] || exit 2 ;;
  'ps -q --filter volume=lab_'*)
    [[ $SCENARIO != users-error ]] || exit 2
    if [[ $SCENARIO == busy ]]; then echo container; fi ;;
  'compose run '*backup-db*) echo '"/backup/copy.db"' ;;
  'compose run '*restore-backup*) [[ $SCENARIO != db-error ]] || exit 7 ;;
  'compose run '*|'run '*) exit 0 ;;
  *) exit 3 ;;
esac
`, { mode: 0o700 });
  const result = spawnSync('/bin/bash', [helper, ...args], {
    cwd, encoding: 'utf8', env: { PATH: cwd, HOME: cwd, COMPOSE_FILE: 'fixture.yml',
      CONFIG: scenario === 'invalid' ? '{' : JSON.stringify(config), SCENARIO: scenario,
      METADATA: JSON.stringify(metadata) },
  });
  assert.ifError(result.error);
  const calls = readFileSync(join(cwd, 'calls'), 'utf8');
  assert.match(calls, /^compose /);
  return { ...result, calls };
}

for (const scenario of ['custom', 'external', 'remapped', 'missing', 'wrong', 'ambiguous',
  'compose-alias', 'compose-driver', 'compose-invalid-options', 'inspect-db-options',
  'inspect-worker-options', 'inspect-driver', 'inspect-conflict', 'inspect-name', 'inspect-label',
  'inspect-no-options', 'inspect-missing', 'inspect-duplicate', 'inspect-invalid', 'inspect-error',
  'missing-root', 'duplicate-root', 'duplicate-workspace', 'undefined-workspace', 'wrong-workspace',
  'bind-workspace', 'no-workspace-tar', '/', '/data/orchestrator.db', '/data/orchestrator.db-wal',
  '/data/other', '/backup', '/backup/copy.db', '/other/../backup', '//data/orchestrator.db',
  'invalid', 'config-error', 'list-error', 'ps-error', 'running', 'users-error', 'busy', 'no-archive']) {
  test(`reject ${scenario} before any container run`, t => {
    const { status, calls } = fixture(t, scenario);
    assert.doesNotMatch(calls, /^(compose )?run /m);
    assert.equal(status, 1);
  });
}

for (const scenario of ['legacy', 'nested', 'no-db-tar']) {
  test(`${scenario}: leave orchestrator-data to SQLite alone`, t => {
    const { status, calls, stderr } = fixture(t, scenario);
    assert.equal(status, 0, stderr);
    const preflight = calls.split('compose run ')[0];
    assert.match(preflight, /^volume inspect lab_orchestrator-data$/m);
    assert.match(preflight, /^volume inspect lab_worker-1-data$/m);
    if (scenario !== 'legacy') assert.match(preflight, /^volume inspect lab_orchestrator-workspace$/m);
    assert.match(calls, /restore-backup .*--replace\nrun /);
    assert.match(calls, /^run .*lab_worker-1-data:\/restore/m);
    if (scenario !== 'legacy') {
      assert.match(calls, /^run .*lab_orchestrator-workspace:\/restore .*\/orchestrator-workspace.tar:\/archive.tar:ro/m);
    }
    assert.equal(calls.match(/^run /gm).length, scenario === 'legacy' ? 1 : 2);
    assert.doesNotMatch(calls, /orchestrator-data\.tar|orchestrator-data:\/restore/);
  });
}

test('failed SQLite restore stops before extraction', t => {
  const { status, calls } = fixture(t, 'db-error');
  assert.equal(status, 7);
  assert.match(calls, /restore-backup/);
  assert.doesNotMatch(calls, /^run /m);
});

for (const [command, args] of [['backup', ['--backup-dir', '.']], ['simulate', ['--backup', 'copy.db', '--work-dir', '.']],
  ['restore', ['--backup', 'copy.db']], ['restore', ['--backup', 'copy.db', '--apply']]]) {
  test(`SQLite only: ${command} ${args.join(' ')}`, t => {
    const { status, calls, stderr } = fixture(t, 'custom', [command, ...args]);
    assert.equal(status, 0, stderr);
    assert.match(calls, /^compose run /m);
    assert.doesNotMatch(calls, /^(run |volume )/m);
    assert.equal(calls.includes('--dry-run'), command === 'restore' && !args.includes('--apply'));
  });
}
