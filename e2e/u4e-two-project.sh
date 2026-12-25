#!/usr/bin/env bash
# Synthetic two-project Compose acceptance harness (Phase U.4e).
#
# Starts two isolated Compose projects: alpha (sample profile, database and
# visual overlays) and beta (core profile, base stack only). Proves equal ticket
# IDs, cross-stack token/network/volume/repo isolation, stop/switch persistence
# and local SQLite backup/restore on alpha.
#
# Only touches its own unique disposable Compose projects and cgroup subpaths.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

die() {
  echo "error: $*" >&2
  exit 1
}
assert() {
  local message=$1
  shift
  if ! "$@"; then
    die "assertion failed: $message"
  fi
}

for command in docker jq openssl curl; do
  command -v "$command" >/dev/null || die "missing required command: $command"
done

tmp_base="/tmp/opencode"
if [[ ! -d "$tmp_base" || ! -w "$tmp_base" ]]; then
  tmp_base="${TMPDIR:-/tmp}"
fi
RUN_DIR="$(mktemp -d "$tmp_base/u4e-two-project.XXXXXX")"
suffix="$$-$RANDOM-$(date -u +%s)"
PROJECT_ALPHA="u4e-alpha-$suffix"
PROJECT_BETA="u4e-beta-$suffix"
PROJECT_ID_ALPHA="alpha"
PROJECT_ID_BETA="beta"
ALPHA_ENV="$RUN_DIR/alpha.env"
BETA_ENV="$RUN_DIR/beta.env"
CGROUP_BASE="${CI_CGROUP_ROOT:-/sys/fs/cgroup/agentic-heaven-ci}"
CGROUP_ALPHA="$CGROUP_BASE/$PROJECT_ALPHA"
CGROUP_BETA="$CGROUP_BASE/$PROJECT_BETA"

ALPHA_DB_PASSWORD="$(openssl rand -hex 24)"
BETA_DB_PASSWORD="$(openssl rand -hex 24)"
ALPHA_PROXY_TOKEN="u4e-alpha-$(openssl rand -hex 24)"
BETA_PROXY_TOKEN="u4e-beta-$(openssl rand -hex 24)"
FIXTURE_IMAGE="${E2E_FIXTURE_IMAGE:-agentic-heaven/e2e-fixture:local}"
SKIP_BUILD="${U4E_TWO_PROJECT_SKIP_BUILD:-0}"

ALPHA_FILES=(-f deploy/docker-compose.yml -f deploy/features/database.yml -f deploy/features/visual.yml -f e2e/compose.yml)
BETA_FILES=(-f deploy/docker-compose.yml -f e2e/compose.yml)
if [[ ${E2E_APPARMOR:-0} == 1 ]]; then
  ALPHA_FILES+=(-f e2e/apparmor.yml)
  BETA_FILES+=(-f e2e/apparmor.yml)
fi

dc_alpha() {
  docker compose --env-file "$ALPHA_ENV" -p "$PROJECT_ALPHA" "${ALPHA_FILES[@]}" "$@"
}
dc_beta() {
  docker compose --env-file "$BETA_ENV" -p "$PROJECT_BETA" "${BETA_FILES[@]}" "$@"
}
stack_dc() {
  local stack=$1
  shift
  case "$stack" in
    alpha) dc_alpha "$@" ;;
    beta) dc_beta "$@" ;;
    *) die "unknown stack: $stack" ;;
  esac
}
stack_project() {
  case "$1" in
    alpha) echo "$PROJECT_ID_ALPHA" ;;
    beta) echo "$PROJECT_ID_BETA" ;;
    *) die "unknown stack: $1" ;;
  esac
}
stack_orch() {
  local stack=$1
  shift
  stack_dc "$stack" exec -T orchestrator orchestrator "$@"
}
stack_token() {
  local stack=$1
  shift
  stack_orch "$stack" "$@" | stack_dc "$stack" run --rm -T --no-deps provider token
}
stack_role() {
  local stack=$1 role=$2 id=$3
  stack_token "$stack" issue-worker-token \
    --project-id "$(stack_project "$stack")" \
    --role "$role" --worker-id "$id" --agent-id "$id"
}
stack_check() {
  local stack=$1 admin=$2 owner=$3 step=$4
  printf '%s\n%s\n' "$admin" "$owner" |
    stack_dc "$stack" run --rm -T --no-deps provider check "$step"
}
stack_init_repo() {
  local stack=$1 project_id
  project_id="$(stack_project "$stack")"
  stack_dc "$stack" exec -T orchestrator bash -ec "
    git init -b main /data/workspace/repos/$project_id
    cd /data/workspace/repos/$project_id
    git -c user.name=Fixture -c user.email=test@localhost commit --allow-empty -m init
  "
}
stack_up() {
  local stack=$1
  case "$stack" in
    alpha) dc_alpha up -d --wait orchestrator worker-db ;;
    beta) dc_beta up -d --wait orchestrator ;;
  esac
}

write_env_file() {
  local file=$1 project_id=$2 db_password=$3 proxy_token=$4 cgroup_root=$5 profile=$6
  {
    printf 'WORKER_DB_PASSWORD=%s\n' "$db_password"
    printf 'CONSOLE_ACCESS_TOKEN=ui-test\n'
    printf 'MODEL_PROXY_ADMIN_TOKEN=fixture\n'
    printf 'MODEL_PROXY_REQUIRE_PROJECT_TOKEN=1\n'
    printf 'MODEL_PROXY_PROJECT_TOKENS={"%s":"%s"}\n' "$project_id" "$proxy_token"
    printf 'MODEL_PROXY_PROJECTS={}\n'
    printf 'WORKER_PROJECT_ID=%s\n' "$project_id"
    printf 'VALIDATOR_PROJECT_ID=%s\n' "$project_id"
    printf 'REVIEWER_PROJECT_ID=%s\n' "$project_id"
    printf 'PM_PROJECT_ID=%s\n' "$project_id"
    printf 'CONSOLE_PROJECT_ID=%s\n' "$project_id"
    printf 'WORKER_SOURCE_REPO=/workspace-src/repos/%s\n' "$project_id"
    printf 'E2E_FIXTURE_PROJECT_ID=%s\n' "$project_id"
    printf 'E2E_FIXTURE_PROFILE=%s\n' "$profile"
    printf 'E2E_FIXTURE_IMAGE=%s\n' "$FIXTURE_IMAGE"
    printf 'CI_CGROUP_ROOT=%s\n' "$cgroup_root"
    printf 'WORKER_MODEL_PROXY_TOKEN=%s\n' "$proxy_token"
    printf 'REVIEWER_MODEL_PROXY_TOKEN=%s\n' "$proxy_token"
    printf 'PM_MODEL_PROXY_TOKEN=%s\n' "$proxy_token"
  } > "$file"
}

write_env_file "$ALPHA_ENV" "$PROJECT_ID_ALPHA" "$ALPHA_DB_PASSWORD" "$ALPHA_PROXY_TOKEN" "$CGROUP_ALPHA" sample
write_env_file "$BETA_ENV" "$PROJECT_ID_BETA" "$BETA_DB_PASSWORD" "$BETA_PROXY_TOKEN" "$CGROUP_BETA" core
case "$PROJECT_ID_ALPHA" in
  sample|core|default) die "reserved project id" ;;
esac

cg_helper() {
  docker run --rm --network none --cgroupns host --read-only --cap-drop ALL --cap-add DAC_OVERRIDE \
    --mount "type=bind,src=$CGROUP_BASE,dst=/ci" debian:bookworm-slim "$@"
}
cg_create() {
  local path=$1 rel=$2
  cg_helper mkdir "/ci/$rel"
  cg_helper sh -ec 'echo "+cpu +memory +pids" > "$1/cgroup.subtree_control"' sh "/ci/$rel"
}
cg_remove() {
  local rel=$1
  if [[ -n $rel ]]; then
    cg_helper rmdir "/ci/$rel" >/dev/null 2>&1 || true
  fi
}

refute() {
  local message=$1
  shift
  if "$@"; then
    die "assertion failed: expected failure: $message"
  fi
}

# Compose interpolation normally reads exported operator variables before the
# --env-file. Drop every variable referenced by the Compose files so each stack
# is configured only by its own generated env file.
sanitize_compose_env() {
  local var vars
  vars="$(grep -hoE '\$\{[A-Za-z_][A-Za-z0-9_]*' \
    deploy/docker-compose.yml deploy/features/database.yml deploy/features/visual.yml \
    e2e/compose.yml e2e/apparmor.yml | sed 's/^\${//' | sort -u)"
  while IFS= read -r var; do
    [[ -n $var ]] || continue
    unset "$var" || true
  done <<<"$vars"
  unset COMPOSE_FILE COMPOSE_PROJECT_NAME COMPOSE_ENV_FILES COMPOSE_PROFILES || true
}

cleanup() {
  local status=$?
  set +e
  if (( status != 0 )); then
    echo "u4e-two-project failed (status $status); logs under $RUN_DIR" >&2
    for stack in alpha beta; do
      stack_dc "$stack" logs --no-color orchestrator model-proxy provider \
        >"$RUN_DIR/$stack-failure.log" 2>&1 || true
    done
  fi
  stack_dc beta down -t 1 -v --remove-orphans >/dev/null 2>&1 || true
  stack_dc alpha down -t 1 -v --remove-orphans >/dev/null 2>&1 || true
  cg_remove "$PROJECT_BETA" || true
  cg_remove "$PROJECT_ALPHA" || true
  if (( status == 0 )); then
    rm -rf -- "$RUN_DIR"
  fi
  exit "$status"
}

trap cleanup EXIT

sanitize_compose_env

if [[ $SKIP_BUILD != 1 ]]; then
  dc_alpha build orchestrator worker reviewer validator pm console model-proxy provider
fi
cg_create "$CGROUP_BASE" "$PROJECT_ALPHA"
cg_create "$CGROUP_BASE" "$PROJECT_BETA"

stack_up alpha
stack_up beta

stack_init_repo alpha
stack_init_repo beta

admin_alpha="$(stack_token alpha issue-admin-token)"
admin_beta="$(stack_token beta issue-admin-token)"

stack_check alpha "$admin_alpha" "" start
stack_check beta "$admin_beta" "" start

stack_apply_profile() {
  local stack=$1 profile=$2 admin=$3
  local project_id body args project
  project_id="$(stack_project "$stack")"
  body="$(cat "profiles/$profile/1.json")"
  args="$(jq -nc --arg project_id "$project_id" --arg profile_id "$profile" \
    --argjson version 1 --argjson profile "$body" \
    '{project_id:$project_id, profile_id:$profile_id, version:$version, profile:$profile}')"
  stack_orch "$stack" call-tool --token "$admin" --name register_profile --args-json "$args" >/dev/null
  args="$(jq -nc --arg project_id "$project_id" --arg profile_id "$profile" --argjson version 1 \
    '{project_id:$project_id, profile_id:$profile_id, version:$version}')"
  stack_orch "$stack" call-tool --token "$admin" --name approve_profile --args-json "$args" >/dev/null
  stack_orch "$stack" call-tool --token "$admin" --name select_project_profile --args-json "$args" >/dev/null
  project="$(stack_orch "$stack" call-tool --token "$admin" --name get_project \
    --args-json "$(jq -nc --arg project_id "$project_id" '{project_id:$project_id}')")"
  assert "$stack selected approved $profile snapshot" jq -e --arg profile "$profile" '
    .effective_profile.profile_id == $profile
    and .effective_profile.version == 1
    and .effective_profile.status == "approved"
    and .effective_profile.source == "snapshot"
    and ((.effective_profile.content_hash | type) == "string")
    and ((.effective_profile.content_hash | length) == 64)
  ' <<<"$project"
  if [[ $profile == sample ]]; then
    assert "$stack sample snapshot keeps sample phases and CI command" jq -e '
      (.effective_profile.validation.phases | length) == 5
      and .effective_profile.validation.required == true
      and .effective_profile.database.required == true
      and ((.effective_profile.commands.ci | type) == "string")
      and ((.effective_profile.commands.ci | length) > 0)
    ' <<<"$project"
  else
    assert "$stack core snapshot has no sample phases, commands or database" jq -e '
      (.effective_profile.validation.phases | length) == 0
      and .effective_profile.validation.required == false
      and .effective_profile.database.required == false
      and .effective_profile.commands == {}
    ' <<<"$project"
  fi
}

stack_apply_profile alpha sample "$admin_alpha"
stack_apply_profile beta core "$admin_beta"

tickets_alpha="$(stack_orch alpha get-tickets --token "$admin_alpha" --project-id alpha)"
tickets_beta="$(stack_orch beta get-tickets --token "$admin_beta" --project-id beta)"
assert "alpha First ticket is T-0001" jq -e '
  length == 1 and .[0].title == "First" and .[0].ticket_id == "T-0001"
' <<<"$tickets_alpha"
assert "beta First ticket is T-0001" jq -e '
  length == 1 and .[0].title == "First" and .[0].ticket_id == "T-0001"
' <<<"$tickets_beta"

proxy_status() {
  local stack=$1 token=${2:-}
  if [[ -n $token ]]; then
    stack_dc "$stack" exec -T orchestrator curl -sS --max-time 10 -o /dev/null -w '%{http_code}' \
      -X POST http://model-proxy:4000/v1/chat/completions \
      -H 'Content-Type: application/json' -H "Authorization: Bearer $token" \
      -d '{"model":"worker-fast","messages":[{"role":"user","content":"ping"}]}'
  else
    stack_dc "$stack" exec -T orchestrator curl -sS --max-time 10 -o /dev/null -w '%{http_code}' \
      -X POST http://model-proxy:4000/v1/chat/completions \
      -H 'Content-Type: application/json' \
      -d '{"model":"worker-fast","messages":[{"role":"user","content":"ping"}]}'
  fi
}

assert_isolation() {
  local alpha_vols beta_vols overlap alpha_net beta_net beta_services beta_config
  local status mcp_cross
  alpha_vols="$(docker volume ls -q --filter label=com.docker.compose.project="$PROJECT_ALPHA" | sort)"
  beta_vols="$(docker volume ls -q --filter label=com.docker.compose.project="$PROJECT_BETA" | sort)"
  assert "alpha has project volumes" test -n "$alpha_vols"
  assert "beta has project volumes" test -n "$beta_vols"
  overlap="$(comm -12 <(printf '%s\n' "$alpha_vols") <(printf '%s\n' "$beta_vols"))"
  assert "alpha and beta volumes are disjoint" test -z "$overlap"
  alpha_net="$(docker network ls -q --filter label=com.docker.compose.project="$PROJECT_ALPHA" | head -n1)"
  beta_net="$(docker network ls -q --filter label=com.docker.compose.project="$PROJECT_BETA" | head -n1)"
  assert "alpha has a project network" test -n "$alpha_net"
  assert "beta has a project network" test -n "$beta_net"
  assert "alpha and beta networks are distinct" test "$alpha_net" != "$beta_net"

  assert "alpha cannot see beta repository" \
    stack_dc alpha exec -T orchestrator test ! -e /data/workspace/repos/beta
  assert "beta cannot see alpha repository" \
    stack_dc beta exec -T orchestrator test ! -e /data/workspace/repos/alpha

  beta_services="$(dc_beta config --services)"
  refute "beta stack omits worker-db service" grep -qx worker-db <<<"$beta_services"
  beta_config="$(dc_beta config --format json)"
  assert "beta worker has no database environment or service" jq -e '
    (.services | has("worker-db") | not)
    and (.services.worker.environment | has("WORKER_DB_HOST") | not)
    and (.services.worker.environment | has("WORKER_DB_PASSWORD") | not)
  ' <<<"$beta_config"
  assert "alpha stack includes worker-db service" grep -qx worker-db <<<"$(dc_alpha config --services)"

  assert "alpha proxy accepts its own token" test "$(proxy_status alpha "$ALPHA_PROXY_TOKEN")" = 200
  assert "beta proxy accepts its own token" test "$(proxy_status beta "$BETA_PROXY_TOKEN")" = 200
  assert "alpha proxy rejects beta token" test "$(proxy_status alpha "$BETA_PROXY_TOKEN")" = 401
  assert "beta proxy rejects alpha token" test "$(proxy_status beta "$ALPHA_PROXY_TOKEN")" = 401
  assert "beta proxy rejects missing token" test "$(proxy_status beta "")" = 401

  mcp_cross="$(stack_dc beta exec -T orchestrator curl -sS --max-time 10 -X POST \
    http://orchestrator:8765/mcp \
    -H "Authorization: Bearer $admin_alpha" -H 'Content-Type: application/json' \
    -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}')"
  assert "beta orchestrator rejects alpha admin token" jq -e '.error.code == -32001' <<<"$mcp_cross"
  echo "E2E_U4E_ISOLATION_OK"
}

assert_isolation

run_stack_flow() {
  local stack=$1 admin=$2
  local project owner pm worker validator reviewer
  project="$(stack_project "$stack")"
  owner="$(stack_role "$stack" owner owner)"
  pm="$(stack_role "$stack" pm pm-agent)"
  worker="$(stack_role "$stack" worker worker)"
  validator="$(stack_role "$stack" validator validator-1)"
  reviewer="$(stack_role "$stack" reviewer reviewer-1)"

  OWNER_TOKEN="$owner" stack_dc "$stack" up -d --wait --no-deps console
  stack_check "$stack" "$admin" "$owner" chat
  PM_TOKEN="$pm" stack_dc "$stack" run --rm -T --no-deps -e PM_ONCE=1 pm
  stack_check "$stack" "$admin" "$owner" reply
  stack_dc "$stack" stop -t 1 console

  WORKER_TOKEN="$worker" stack_dc "$stack" run --rm -T --no-deps -e WORKER_ONCE=1 worker
  stack_dc "$stack" exec -T -e ORCHESTRATOR_TOKEN="$admin" orchestrator \
    orchestrator tick --project-id "$project"
  stack_check "$stack" "$admin" "$owner" validate
  if [[ $stack == alpha ]]; then
    VALIDATOR_TOKEN="$validator" stack_dc "$stack" run --rm -T --no-deps -e VALIDATOR_ONCE=1 validator
  fi
  REVIEWER_TOKEN="$reviewer" stack_dc "$stack" run --rm -T --no-deps -e REVIEWER_ONCE=1 reviewer
  stack_check "$stack" "$admin" "$owner" merge
  WORKER_TOKEN="$worker" stack_dc "$stack" run --rm -T --no-deps -e WORKER_ONCE=1 worker
  WORKER_TOKEN="$worker" stack_dc "$stack" run --rm -T --no-deps -e WORKER_ONCE=1 worker
  stack_check "$stack" "$admin" "$owner" queue
}

run_stack_flow alpha "$admin_alpha"
run_stack_flow beta "$admin_beta"

assert_alpha_persisted() {
  local admin=$1 project tickets prs chat
  project="$(stack_orch alpha call-tool --token "$admin" --name get_project \
    --args-json '{"project_id":"alpha"}')"
  assert "alpha keeps sample snapshot" jq -e '
    .effective_profile.profile_id == "sample" and .effective_profile.source == "snapshot"
  ' <<<"$project"
  tickets="$(stack_orch alpha get-tickets --token "$admin" --project-id alpha)"
  assert "alpha keeps First done and generated tickets" jq -e '
    length == 3
    and ([.[] | select(.title == "First" and .ticket_id == "T-0001" and .status == "done")] | length) == 1
  ' <<<"$tickets"
  prs="$(stack_orch alpha list-prs --token "$admin" --project-id alpha --status open)"
  assert "alpha keeps two open queue PRs" jq -e 'length == 2' <<<"$prs"
  chat="$(stack_orch alpha call-tool --token "$admin" --name read_chat \
    --args-json '{"project_id":"alpha"}')"
  assert "alpha keeps PM chat reply" jq -e '
    any(.[]; .sender == "pm" and .message == "PM_OK")
  ' <<<"$chat"
}

persistence_and_switch() {
  local beta_tickets
  stack_dc alpha stop -t 1
  beta_tickets="$(stack_orch beta get-tickets --token "$admin_beta" --project-id beta)"
  assert "beta remains available while alpha is stopped" jq -e '
    length == 3
    and ([.[] | select(.title == "First" and .ticket_id == "T-0001" and .status == "done")] | length) == 1
  ' <<<"$beta_tickets"
  stack_up alpha
  assert_alpha_persisted "$admin_alpha"
  beta_tickets="$(stack_orch beta get-tickets --token "$admin_beta" --project-id beta)"
  assert "beta state survives alpha switch" jq -e '
    length == 3
    and ([.[] | select(.title == "First" and .ticket_id == "T-0001" and .status == "done")] | length) == 1
  ' <<<"$beta_tickets"
  echo "E2E_U4E_SWITCH_OK"
}

persistence_and_switch

backup_restore_alpha() {
  local admin=$1 backup_out backup_file manifest_file manifest_json verify_out simulate_out
  local restore_out pre_restore payload tickets
  stack_dc alpha exec -T orchestrator mkdir -p /data/u4e-backup
  backup_out="$(stack_dc alpha run --rm -T --no-deps orchestrator \
    --db /data/orchestrator.db backup-db --out-dir /data/u4e-backup)"
  assert "alpha backup succeeds with integrity ok" jq -e '
    .ok == true and .integrity_check == "ok" and (.tables | type) == "object"
  ' <<<"$backup_out"
  backup_file="$(jq -r '.backup_file' <<<"$backup_out")"
  manifest_file="$(jq -r '.manifest_file' <<<"$backup_out")"
  assert "alpha backup file and manifest paths are present" test -n "$backup_file" -a -n "$manifest_file"
  manifest_json="$(stack_dc alpha run --rm -T --no-deps --entrypoint cat orchestrator "$manifest_file")"
  assert "alpha backup manifest is version 1 and valid" jq -e '
    .format_version == 1 and .integrity_check == "ok"
    and ((.sha256 | type) == "string") and ((.sha256 | length) == 64)
  ' <<<"$manifest_json"

  verify_out="$(stack_dc alpha run --rm -T --no-deps orchestrator \
    --db /data/orchestrator.db verify-backup --file "$backup_file")"
  assert "alpha verify-backup succeeds" jq -e '.ok == true and .integrity_check == "ok"' <<<"$verify_out"
  simulate_out="$(stack_dc alpha run --rm -T --no-deps orchestrator \
    --db /data/orchestrator.db simulate-restore --file "$backup_file" --work-dir /tmp)"
  assert "alpha simulate-restore succeeds" jq -e '
    .ok == true and .pre_integrity_check == "ok" and .post_integrity_check == "ok"
  ' <<<"$simulate_out"

  payload="$(jq -nc '{project_id:"alpha", payload:{type:"feature", title:"AfterBackup", description:"mutation", acceptance_criteria:["mutated"], depends_on:[], status:"ready"}}')"
  stack_orch alpha call-tool --token "$admin" --name create_ticket --args-json "$payload" >/dev/null
  tickets="$(stack_orch alpha get-tickets --token "$admin" --project-id alpha)"
  assert "post-backup mutation is visible" jq -e '
    any(.[]; .title == "AfterBackup")
  ' <<<"$tickets"

  stack_dc alpha stop -t 5 orchestrator
  restore_out="$(stack_dc alpha run --rm -T --no-deps orchestrator \
    --db /data/orchestrator.db restore-backup --file "$backup_file" --replace)"
  assert "alpha restore-backup replaces the database with pre-restore backup" jq -e '
    .ok == true and .restored == true and .pre_restore_backup_created == true
    and (.pre_restore_backup | endswith(".bak"))
  ' <<<"$restore_out"
  pre_restore="$(jq -r '.pre_restore_backup' <<<"$restore_out")"
  stack_up alpha
  assert "pre-restore backup exists in alpha volume" \
    stack_dc alpha exec -T orchestrator test -f "$pre_restore"
  tickets="$(stack_orch alpha get-tickets --token "$admin" --project-id alpha)"
  assert "alpha restore removes post-backup mutation and keeps First" jq -e '
    length == 3
    and ([.[] | select(.title == "AfterBackup")] | length) == 0
    and ([.[] | select(.title == "First" and .ticket_id == "T-0001" and .status == "done")] | length) == 1
  ' <<<"$tickets"
  echo "E2E_U4E_BACKUP_RESTORE_OK"
}

backup_restore_alpha "$admin_alpha"

dc_beta down -t 1 -v --remove-orphans
dc_alpha down -t 1 -v --remove-orphans
cg_remove "$PROJECT_BETA"
cg_remove "$PROJECT_ALPHA"
assert "no residual beta containers" test -z "$(docker ps -aq --filter label=com.docker.compose.project="$PROJECT_BETA")"
assert "no residual alpha containers" test -z "$(docker ps -aq --filter label=com.docker.compose.project="$PROJECT_ALPHA")"
assert "no residual beta volumes" test -z "$(docker volume ls -q --filter label=com.docker.compose.project="$PROJECT_BETA")"
assert "no residual alpha volumes" test -z "$(docker volume ls -q --filter label=com.docker.compose.project="$PROJECT_ALPHA")"
assert "no residual beta networks" test -z "$(docker network ls -q --filter label=com.docker.compose.project="$PROJECT_BETA")"
assert "no residual alpha networks" test -z "$(docker network ls -q --filter label=com.docker.compose.project="$PROJECT_ALPHA")"
echo "E2E_U4E_TWO_PROJECT_OK"
