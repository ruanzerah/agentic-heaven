#!/usr/bin/env bash
# Real local (Docker + Compose + SQLite) synthetic exercise of the Phase U.4b
# backup, simulation, restore and legacy named-volume replacement flow.
#
# This script only touches a unique disposable Compose project named below and
# uses the locally available orchestrator image read-only. It never runs
# `docker compose down -v` on anything outside that project, never uses real
# credentials, and only synthetic fixture data.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
MIGRATION="$REPO_ROOT/deploy/u4b-migration.sh"
ORCHESTRATOR_IMAGE="${U4B_REAL_ORCHESTRATOR_IMAGE:-agentic-heaven/orchestrator:local}"

die() {
  echo "error: $*" >&2
  exit 1
}

command -v docker >/dev/null || die "docker is required"
command -v jq >/dev/null || die "jq is required"
command -v tar >/dev/null || die "tar is required"
command -v sha256sum >/dev/null || die "sha256sum is required"
command -v awk >/dev/null || die "awk is required"
docker image inspect "$ORCHESTRATOR_IMAGE" >/dev/null 2>&1 ||
  die "required local image is missing: $ORCHESTRATOR_IMAGE"
[[ -f "$MIGRATION" ]] || die "missing helper: $MIGRATION"

tmp_base="/tmp/opencode"
if [[ ! -d "$tmp_base" || ! -w "$tmp_base" ]]; then
  tmp_base="${TMPDIR:-/tmp}"
fi
RUN_DIR="$(mktemp -d "$tmp_base/u4b-real-backup.XXXXXX")"
PROJECT="u4b-real-${$}-${RANDOM}-$(date -u +%s)"
COMPOSE_FILE="$RUN_DIR/compose.yml"
BACKUP_DIR="$RUN_DIR/backup"
WORK_DIR="$RUN_DIR/work"
CLEANED=0
ORIGINAL_DB_SENTINEL="u4b-original-db-sentinel"
ORIGINAL_WS_SENTINEL="u4b-original-workspace-sentinel"
MUTATED_SENTINEL="u4b-mutated-sentinel"

export COMPOSE_FILE
export COMPOSE_PROJECT_NAME="$PROJECT"
export ORCHESTRATOR_IMAGE
export ORCHESTRATOR_DB="/data/orchestrator.db"
export BACKUP_ROOT="$RUN_DIR/backups"
mkdir -p "$WORK_DIR" "$BACKUP_ROOT"
export TMPDIR="$WORK_DIR"

compose() {
  docker compose -p "$PROJECT" -f "$COMPOSE_FILE" "$@"
}

cleanup_resources() {
  if [[ "$CLEANED" -eq 0 && -n "${PROJECT:-}" ]]; then
    if [[ -f "$COMPOSE_FILE" ]]; then
      # Only our own disposable project. Never targets another project.
      docker compose -p "$PROJECT" -f "$COMPOSE_FILE" down -v --remove-orphans \
        >/dev/null 2>&1 || true
    fi
    # Defensive fallback for resources carrying our unique project label/names.
    local cid vid nid
    while IFS= read -r cid; do
      [[ -n "$cid" ]] && docker rm -f "$cid" >/dev/null 2>&1 || true
    done < <(docker ps -aq --filter "label=com.docker.compose.project=$PROJECT" 2>/dev/null)
    while IFS= read -r vid; do
      [[ -n "$vid" ]] && docker volume rm "$vid" >/dev/null 2>&1 || true
    done < <(docker volume ls -q --filter "label=com.docker.compose.project=$PROJECT" 2>/dev/null)
    for key in orchestrator-data orchestrator-workspace; do
      vid="${PROJECT}_${key}"
      if docker volume inspect "$vid" >/dev/null 2>&1; then
        docker volume rm "$vid" >/dev/null 2>&1 || true
      fi
    done
    while IFS= read -r nid; do
      [[ -n "$nid" ]] && docker network rm "$nid" >/dev/null 2>&1 || true
    done < <(docker network ls -q --filter "label=com.docker.compose.project=$PROJECT" 2>/dev/null)
  fi
  rm -rf -- "$RUN_DIR"
  CLEANED=1
}

cleanup_trap() {
  local rc=$?
  set +e
  cleanup_resources
  exit "$rc"
}
trap cleanup_trap EXIT INT TERM

run_in_orchestrator() {
  compose run --rm --no-deps -T orchestrator "$@"
}

write_compose() {
  cat > "$COMPOSE_FILE" <<'YAML'
services:
  orchestrator:
    image: ${ORCHESTRATOR_IMAGE}
    user: "0:0"
    environment:
      ORCHESTRATOR_WORKSPACE_ROOT: /data/workspace
    volumes:
      - orchestrator-data:/data
      - orchestrator-workspace:/data/workspace
volumes:
  orchestrator-data:
  orchestrator-workspace:
YAML
}

verify_cleanup() {
  local residual=""
  residual="$(docker ps -aq --filter "label=com.docker.compose.project=$PROJECT")" || return 1
  [[ -z "$residual" ]] || { echo "residual containers: $residual" >&2; return 1; }
  residual="$(docker volume ls -q --filter "label=com.docker.compose.project=$PROJECT")" || return 1
  [[ -z "$residual" ]] || { echo "residual volumes: $residual" >&2; return 1; }
  for key in orchestrator-data orchestrator-workspace; do
    if docker volume inspect "${PROJECT}_${key}" >/dev/null 2>&1; then
      echo "residual volume: ${PROJECT}_${key}" >&2
      return 1
    fi
  done
  residual="$(docker network ls -q --filter "label=com.docker.compose.project=$PROJECT")" || return 1
  [[ -z "$residual" ]] || { echo "residual networks: $residual" >&2; return 1; }
}

echo "project: $PROJECT"
echo "temp root: $RUN_DIR"
write_compose
resolved_image="$(compose config --images | head -n1)"
[[ "$resolved_image" == "$ORCHESTRATOR_IMAGE" ]] ||
  die "compose config resolved unexpected orchestrator image: $resolved_image"

echo "1. initialize synthetic orchestrator database and sentinels"
run_in_orchestrator --db /data/orchestrator.db init >/dev/null
TOKEN_JSON="$(run_in_orchestrator --db /data/orchestrator.db issue-admin-token)"
TOKEN="$(jq -er '.token' <<< "$TOKEN_JSON")"
run_in_orchestrator --db /data/orchestrator.db register-project \
  --token "$TOKEN" \
  --project-id synthetic-project \
  --repo-path /data/workspace/synthetic-repo \
  --ci-cmd "true" \
  --no-human-approval-required >/dev/null
compose run --rm --no-deps -T --entrypoint bash orchestrator -c "
  set -euo pipefail
  printf '%s\n' '$ORIGINAL_DB_SENTINEL' > /data/sentinel
  printf '%s\n' '$ORIGINAL_WS_SENTINEL' > /data/workspace/repo-file
"
run_in_orchestrator --db /data/orchestrator.db get-project \
  --token "$TOKEN" --project-id synthetic-project |
  jq -er 'select(.project_id == "synthetic-project" and .status == "active")' >/dev/null

echo "2. backup SQLite database through deploy/u4b-migration.sh"
"$MIGRATION" backup --backup-dir "$BACKUP_DIR" >/dev/null
backup_file="$(find "$BACKUP_DIR" -maxdepth 1 -type f -name 'orchestrator-*.db' | head -n1)"
[[ -n "$backup_file" && -f "$backup_file" ]] || die "backup .db file missing"
[[ -f "$backup_file.manifest.json" ]] || die "backup manifest missing"
[[ -f "$BACKUP_DIR/volumes.txt" ]] || die "volumes.txt missing"
grep -Fxq 'orchestrator-data' "$BACKUP_DIR/volumes.txt" || die "volumes.txt missing orchestrator-data"
grep -Fxq 'orchestrator-workspace' "$BACKUP_DIR/volumes.txt" || die "volumes.txt missing orchestrator-workspace"
jq -er --argjson size "$(stat -c '%s' "$backup_file")" \
  'select(.integrity_check == "ok" and .size_bytes == $size and (.sha256 | length) == 64)' \
  "$backup_file.manifest.json" >/dev/null
expected_sha="$(jq -er '.sha256' "$backup_file.manifest.json")"
actual_sha="$(sha256sum "$backup_file" | awk '{print $1}')"
[[ "$actual_sha" == "$expected_sha" ]] || die "backup sha256 mismatch"

echo "3. archive real named volumes"
mkdir -p "$BACKUP_DIR/volumes"
for key in orchestrator-data orchestrator-workspace; do
  actual_volume="${PROJECT}_${key}"
  docker run --rm --user 0:0 \
    -v "$actual_volume:/from:ro" \
    -v "$BACKUP_DIR/volumes:/to" \
    --entrypoint bash "$ORCHESTRATOR_IMAGE" \
    -c "set -euo pipefail; tar -C /from -cf /to/$key.tar ."
  [[ -f "$BACKUP_DIR/volumes/$key.tar" ]] || die "missing volume archive for $key"
done
# Prove the orchestrator-data archive carries the original sentinel, so the
# post-restore check below really proves that archive is deliberately ignored.
[[ "$(tar -xOf "$BACKUP_DIR/volumes/orchestrator-data.tar" ./sentinel)" == "$ORIGINAL_DB_SENTINEL" ]] ||
  die "orchestrator-data archive does not contain original sentinel"

echo "4. mutate live state after backup"
run_in_orchestrator --db /data/orchestrator.db archive-project \
  --token "$TOKEN" \
  --project-id synthetic-project \
  --confirm-project-id synthetic-project >/dev/null
run_in_orchestrator --db /data/orchestrator.db register-project \
  --token "$TOKEN" \
  --project-id post-backup-project \
  --repo-path /data/workspace/post-backup-repo \
  --ci-cmd "true" \
  --no-human-approval-required >/dev/null
compose run --rm --no-deps -T --entrypoint bash orchestrator -c "
  set -euo pipefail
  printf '%s\n' '$MUTATED_SENTINEL' > /data/sentinel
  printf '%s\n' '$MUTATED_SENTINEL' > /data/workspace/repo-file
  printf '%s\n' 'extra' > /data/workspace/extra-mutated
"

echo "5. simulate restore"
simulate_out="$("$MIGRATION" simulate --backup "$backup_file")"
jq -er 'select(.ok == true)' <<< "$simulate_out" >/dev/null ||
  die "simulate output did not report ok"

echo "6. apply restore with legacy volume replacement"
"$MIGRATION" restore --backup "$backup_file" \
  --apply --replace-volumes --confirm-restore >/dev/null

echo "7. verify restored database and volumes"
projects_json="$(run_in_orchestrator --db /data/orchestrator.db list-projects --token "$TOKEN")"
jq -er \
  'select((map(select(.project_id == "synthetic-project" and .status == "active")) | length) == 1)
   | select((map(select(.project_id == "post-backup-project")) | length) == 0)' \
  <<< "$projects_json" >/dev/null ||
  die "restored database does not contain the pre-backup project state"
compose run --rm --no-deps -T --entrypoint bash orchestrator -c "
  set -euo pipefail
  got_ws=\"\$(cat /data/workspace/repo-file)\"
  test \"\$got_ws\" = '$ORIGINAL_WS_SENTINEL'
  test ! -e /data/workspace/extra-mutated
  got_db_sentinel=\"\$(cat /data/sentinel)\"
  test \"\$got_db_sentinel\" = '$MUTATED_SENTINEL'
  ls /data/orchestrator.db.pre-restore-*.bak >/dev/null
"

echo "8. clean up disposable project and verify"
cleanup_resources
verify_cleanup

echo "U4B_REAL_BACKUP_RESTORE_OK"
