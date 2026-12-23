#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
project="agentic-heaven-e2e-$$-$RANDOM"
# Isolate the tests also from values exported in the operator's shell.
WORKER_DB_PASSWORD="$(openssl rand -hex 24)"
export WORKER_DB_PASSWORD
export OPENBOT_ACCESS_TOKEN=ui-test
parent=${CI_CGROUP_ROOT:-/sys/fs/cgroup/agentic-heaven-ci}
export CI_CGROUP_ROOT="$parent/$project"
cg() {
  docker run --rm --network none --cgroupns host --read-only --cap-drop ALL --cap-add DAC_OVERRIDE \
    --mount "type=bind,src=$parent,dst=/ci" node:22-bookworm-slim "$@"
}
files=(-f deploy/docker-compose.yml -f deploy/features/database.yml -f deploy/features/visual.yml -f e2e/compose.yml)
if [[ ${E2E_APPARMOR:-0} == 1 ]]; then files+=(-f e2e/apparmor.yml); fi
dc() {
  docker compose --env-file /dev/null -p "$project" "${files[@]}" "$@"
}
cleanup() {
  if (( $? != 0 )); then dc logs model-proxy orchestrator >&2 || true; fi
  dc down -t 1 -v --remove-orphans
  cg rmdir "/ci/$project"
  if [[ -n ${bolt_tmp:-} ]]; then rm -rf -- "$bolt_tmp"; fi
}
bolt_tmp=
dc build orchestrator worker reviewer validator pm openbot model-proxy
cg mkdir "/ci/$project"
trap cleanup EXIT
cg sh -ec 'echo "+cpu +memory +pids" > "$1/cgroup.subtree_control"' sh "/ci/$project"
dc up -d --wait orchestrator worker-db
orch() { dc exec -T orchestrator orchestrator "$@"; }
token() {
  orch "$@" | dc run --rm -T --no-deps provider node -e 'console.log(JSON.parse(require("fs").readFileSync(0)).token)'
}
role() {
  token issue-worker-token --project-id default --role "$1" --worker-id "$2" --agent-id "$2"
}
admin=$(token issue-admin-token)
owner=
check() {
  printf '%s\n%s\n' "$admin" "$owner" | dc run --rm -T --no-deps provider node /e2e/check.mjs "$1"
}
dc exec -T orchestrator bash -ec '
  git init -b main /data/workspace/repos/default
  cd /data/workspace/repos/default
  git -c user.name=Fixture -c user.email=test@localhost commit --allow-empty -m init
'
check start
owner=$(role owner owner)
PM_TOKEN=$(role pm pm-agent)
export PM_TOKEN
OWNER_TOKEN="$owner" dc up -d --wait --no-deps openbot
check chat
dc run --rm -T --no-deps -e PM_ONCE=1 pm
check reply
dc stop -t 1 openbot
WORKER_TOKEN=$(role worker worker)
REVIEWER_TOKEN=$(role reviewer reviewer-1)
VALIDATOR_TOKEN=$(role validator validator-1)
export WORKER_TOKEN REVIEWER_TOKEN VALIDATOR_TOKEN
worker() { dc run --rm -T --no-deps -e WORKER_ONCE=1 worker; }
worker
ORCHESTRATOR_TOKEN="$admin" dc exec -T -e ORCHESTRATOR_TOKEN orchestrator orchestrator tick --project-id default
check validate
dc run --rm -T --no-deps -e VALIDATOR_ONCE=1 validator
dc run --rm -T --no-deps -e REVIEWER_ONCE=1 reviewer
check merge
# One worker drains the remaining queue tickets sequentially.
worker
worker
check queue
if [[ -n ${BOLT_ARCHIVE:-} ]]; then
  bolt_tmp=$(mktemp -d)
  cp -- "$BOLT_ARCHIVE" "$bolt_tmp/bolt.tar.xz"
  variant="${BOLT_VARIANT:-jit}"
  case "$variant" in
    default) bolt_dir=pi-bolt-linux-x64 ;;
    jit) bolt_dir=pi-bolt-linux-x64-jit ;;
    *) echo "invalid BOLT_VARIANT" >&2; exit 1 ;;
  esac
  expected_sha=$(BOLT_VARIANT="$variant" bash e2e/bolt-runtime.sh --sha) || {
    echo "failed to resolve expected Pi-Bolt checksum" >&2
    exit 1
  }
  if [[ ! $expected_sha =~ ^[0-9a-f]{64}$ ]]; then
    echo "invalid expected Pi-Bolt checksum" >&2
    exit 1
  fi
  echo "$expected_sha  $bolt_tmp/bolt.tar.xz" | sha256sum -c -
  tar --no-same-owner -xf "$bolt_tmp/bolt.tar.xz" -C "$bolt_tmp"
  check bolt-start
  bolt_worker() {
    dc run --rm -T --no-deps -e WORKER_ONCE=1 -e WORKER_EXECUTOR=bolt \
      -e WORKER_BOLT_WAIT_CI_SECONDS=1 \
      -v "$bolt_tmp/$bolt_dir:/opt/pi-bolt:ro" worker
  }
  bolt_worker
  bolt_worker
  check bolt-check
  dc run --rm -T --no-deps --user 10001:10001 --entrypoint /bin/sh worker -ec '
    for f in /data/agent/ci-*.sqlite*; do
      if [ -e "$f" ]; then
        echo "unexpected CI database: $f" >&2
        exit 1
      fi
    done
  '
fi
