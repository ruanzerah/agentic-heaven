import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const scriptSource = fileURLToPath(new URL('./u4b-backup-restore-real.sh', import.meta.url));
const defaultImage = 'agentic-heaven/orchestrator:local';
const tools = ['dirname', 'basename', 'date', 'grep', 'head', 'jq', 'sed', 'mkdir', 'tr', 'tar',
  'sha256sum', 'awk', 'stat', 'find', 'mktemp', 'cat', 'rm'];

const fakeDocker = `#!/bin/bash
set -euo pipefail
printf '%s\\n' "$*" >> "$DOCKER_CALLS"

case "$1" in
  image)
    [[ "\${2:-}" == inspect ]] || exit 91
    [[ -z "\${FAKE_IMAGE_INSPECT_FAIL:-}" ]] || exit 1
    exit 0
    ;;
  compose)
    shift
    while [[ $# -gt 0 ]]; do
      case "$1" in
        -p|-f|--env-file) shift 2 ;;
        --*) shift ;;
        *) break ;;
      esac
    done
    sub="\${1:-}"
    shift || true
    case "$sub" in
      config)
        [[ "\${1:-}" == --images ]] || exit 92
        if [[ -n "\${FAKE_COMPOSE_IMAGE:-}" ]]; then
          printf '%s\\n' "$FAKE_COMPOSE_IMAGE"
          exit 0
        fi
        raw=""
        while IFS= read -r line; do
          if [[ "$line" =~ ^[[:space:]]*image:[[:space:]]*(.+)$ ]]; then
            raw="\${BASH_REMATCH[1]}"
            break
          fi
        done < "$COMPOSE_FILE"
        while [[ "$raw" =~ \\$\\{([A-Za-z_][A-Za-z0-9_]*)\\} ]]; do
          var="\${BASH_REMATCH[1]}"
          value="\${!var:-}"
          raw="\${raw//\\$\\{$var\\}/$value}"
        done
        printf '%s\\n' "$raw"
        ;;
      run)
        joined=" $* "
        case "$joined" in
          *" init "*) ;;
          *" issue-admin-token "*) printf '%s\\n' '{"token":"fixture-token"}' ;;
          *" register-project "*) ;;
          *" get-project "*) printf '%s\\n' '{"project_id":"synthetic-project","status":"active"}' ;;
          *" --entrypoint bash "*) ;;
          *" archive-project "*) ;;
          *" list-projects "*) printf '%s\\n' '[{"project_id":"synthetic-project","status":"active"}]' ;;
          *) echo "unexpected compose run: $*" >&2; exit 96 ;;
        esac
        ;;
      down) ;;
      *) echo "unexpected compose command: $sub" >&2; exit 97 ;;
    esac
    ;;
  run)
    shift
    to_dir=""
    volume=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --rm) shift ;;
        --user) shift 2 ;;
        -v)
          spec="$2"
          shift 2
          case "$spec" in
            *:/from:ro) volume="\${spec%:/from:ro}" ;;
            *:/to) to_dir="\${spec%:/to}" ;;
          esac
          ;;
        --entrypoint) shift 2 ;;
        -c) shift 2 ;;
        *) shift ;;
      esac
    done
    key="\${volume##*_}"
    [[ -n "$to_dir" && -n "$key" ]] || exit 93
    tar -C "$FAKE_ARCHIVE_SRC" -cf "$to_dir/$key.tar" .
    ;;
  ps) ;;
  volume)
    case "\${2:-}" in
      ls) ;;
      inspect) exit 1 ;;
      rm) ;;
      *) exit 94 ;;
    esac
    ;;
  network)
    [[ "\${2:-}" == ls ]] || exit 95
    ;;
  *) echo "unexpected docker command: $*" >&2; exit 90 ;;
esac
`;

const stubMigration = `#!/bin/bash
set -euo pipefail
cmd="\${1:-}"
case "$cmd" in
  backup)
    shift
    dir=""
    while [[ $# -gt 0 ]]; do
      case "$1" in
        --backup-dir) dir="$2"; shift 2 ;;
        *) echo "unexpected backup argument: $1" >&2; exit 80 ;;
      esac
    done
    mkdir -p "$dir"
    db="$dir/orchestrator-20261223T000000Z.db"
    printf 'fixture-sqlite-db\\n' > "$db"
    size="$(stat -c '%s' "$db")"
    sha="$(sha256sum "$db" | awk '{print $1}')"
    printf '{"integrity_check":"ok","size_bytes":%s,"sha256":"%s"}\\n' "$size" "$sha" > "$db.manifest.json"
    printf 'orchestrator-data\\norchestrator-workspace\\n' > "$dir/volumes.txt"
    ;;
  simulate)
    [[ "\${2:-}" == --backup && -n "\${3:-}" ]] || { echo "unexpected simulate arguments" >&2; exit 81; }
    printf '%s\\n' '{"ok":true}'
    ;;
  restore) ;;
  *) echo "unexpected migration command: $cmd" >&2; exit 82 ;;
esac
`;

function fixture(t, { image, composeImage, inspectFail = false } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'u4b-real-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  assert.ok(!root.includes(':'), 'fixture PATH must have exactly one directory');
  const repo = join(root, 'repo');
  const scriptDir = join(repo, 'e2e');
  const deployDir = join(repo, 'deploy');
  mkdirSync(scriptDir, { recursive: true });
  mkdirSync(deployDir, { recursive: true });
  writeFileSync(join(scriptDir, 'u4b-backup-restore-real.sh'), readFileSync(scriptSource));
  writeFileSync(join(deployDir, 'u4b-migration.sh'), stubMigration, { mode: 0o700 });

  const bin = join(root, 'bin');
  mkdirSync(bin);
  for (const tool of tools) symlinkSync(`/usr/bin/${tool}`, join(bin, tool));
  writeFileSync(join(bin, 'docker'), fakeDocker, { mode: 0o700 });

  const archiveSrc = join(root, 'archive-src');
  mkdirSync(archiveSrc);
  writeFileSync(join(archiveSrc, 'sentinel'), 'u4b-original-db-sentinel\n');
  writeFileSync(join(archiveSrc, 'repo-file'), 'u4b-original-workspace-sentinel\n');

  const callsFile = join(root, 'docker-calls');
  writeFileSync(callsFile, '');
  const env = {
    PATH: bin,
    HOME: root,
    TMPDIR: root,
    DOCKER_CALLS: callsFile,
    FAKE_ARCHIVE_SRC: archiveSrc,
  };
  if (image !== undefined) env.U4B_REAL_ORCHESTRATOR_IMAGE = image;
  if (composeImage !== undefined) env.FAKE_COMPOSE_IMAGE = composeImage;
  if (inspectFail) env.FAKE_IMAGE_INSPECT_FAIL = '1';

  const result = spawnSync('/bin/bash', [join(scriptDir, 'u4b-backup-restore-real.sh')], {
    encoding: 'utf8',
    env,
  });
  assert.ifError(result.error);
  return { ...result, calls: readFileSync(callsFile, 'utf8') };
}

test('honors U4B_REAL_ORCHESTRATOR_IMAGE in image inspection, compose interpolation and volume archive runs', t => {
  const image = 'registry.example.invalid/agentic-heaven/orchestrator:u4b-override';
  const { status, stdout, stderr, calls } = fixture(t, { image });
  assert.equal(status, 0, stderr);
  assert.match(stdout, /^U4B_REAL_BACKUP_RESTORE_OK$/m);
  assert.ok(calls.split('\n').includes(`image inspect ${image}`), 'image inspect must use the override');
  assert.match(calls, /^compose -p \S+ -f \S+ config --images$/m);
  assert.equal(calls.split(`--entrypoint bash ${image} -c`).length - 1, 2,
    'both volume archive runs must use the override image');
});

test('defaults to the local orchestrator image when the override is unset', t => {
  const { status, stdout, stderr, calls } = fixture(t);
  assert.equal(status, 0, stderr);
  assert.match(stdout, /^U4B_REAL_BACKUP_RESTORE_OK$/m);
  assert.ok(calls.split('\n').includes(`image inspect ${defaultImage}`));
  assert.match(calls, /^compose -p \S+ -f \S+ config --images$/m);
  assert.equal(calls.split(`--entrypoint bash ${defaultImage} -c`).length - 1, 2);
});

test('fails closed before any container run when compose resolves a different image', t => {
  const image = 'registry.example.invalid/agentic-heaven/orchestrator:u4b-override';
  const { status, stderr, calls } = fixture(t, { image, composeImage: defaultImage });
  assert.equal(status, 1);
  assert.match(stderr, new RegExp(`compose config resolved unexpected orchestrator image: ${defaultImage}`));
  assert.ok(calls.split('\n').includes(`image inspect ${image}`));
  assert.match(calls, /^compose -p \S+ -f \S+ config --images$/m);
  assert.doesNotMatch(calls, /^compose .* run /m);
  assert.doesNotMatch(calls, /^run /m);
});

test('fails before compose when the requested local image is missing', t => {
  const image = 'registry.example.invalid/agentic-heaven/orchestrator:missing';
  const { status, stderr, calls } = fixture(t, { image, inspectFail: true });
  assert.equal(status, 1);
  assert.match(stderr, new RegExp(`required local image is missing: ${image}`));
  assert.doesNotMatch(calls, /^compose /m);
});
