#!/usr/bin/env bash
# Phase U.4b backup/simulate/restore helper for the orchestrator SQLite database.
# Never runs `docker compose down -v`.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"

# Compose selection: COMPOSE_FILE defaults to deploy/docker-compose.yml (falling
# back to the script directory when run outside the repository root).
if [[ -z "${COMPOSE_FILE:-}" ]]; then
  if [[ -f "deploy/docker-compose.yml" ]]; then
    COMPOSE_FILE="deploy/docker-compose.yml"
  else
    COMPOSE_FILE="$SCRIPT_DIR/docker-compose.yml"
  fi
fi
export COMPOSE_FILE

ORCHESTRATOR_SERVICE="${ORCHESTRATOR_SERVICE:-orchestrator}"
ORCHESTRATOR_DB="${ORCHESTRATOR_DB:-/data/orchestrator.db}"
ORCHESTRATOR_IMAGE="${ORCHESTRATOR_IMAGE:-agentic-heaven/orchestrator:local}"
BACKUP_ROOT="${BACKUP_ROOT:-$REPO_ROOT/backups/u4b}"
TIMESTAMP="$(date -u +%Y%m%dT%H%M%SZ)"

compose() {
  if [[ -n "${COMPOSE_PROJECT_NAME:-}" ]]; then
    docker compose -p "$COMPOSE_PROJECT_NAME" "$@"
  else
    docker compose "$@"
  fi
}

die() {
  echo "error: $*" >&2
  exit 1
}

usage() {
  cat <<EOF
Usage: $(basename "$0") <backup|simulate|restore> [options]

Phase U.4b orchestrator backup/restore helper.
Environment:
  COMPOSE_FILE           compose file(s), default deploy/docker-compose.yml
  COMPOSE_PROJECT_NAME   optional compose project name
  BACKUP_ROOT            backup root, default <repo>/backups/u4b
  ORCHESTRATOR_DB        database path in container, default $ORCHESTRATOR_DB

Commands:
  backup [--backup-dir DIR]
      Runs online-safe SQLite backup via the orchestrator container into a
      host directory (no downtime). Default dir: $BACKUP_ROOT/$TIMESTAMP

  simulate --backup FILE [--work-dir DIR]
      Verifies FILE and runs database migrations on a disposable copy.

  restore --backup FILE [--apply] [--replace-volumes --confirm-restore]
      Defaults to dry-run. Requires --apply to write the target database.
      Refuses while the orchestrator container is running.
      --replace-volumes only works with --apply and --confirm-restore and
      restores existing legacy volumes except orchestrator-data (requires jq).
      Never uses \`docker compose down -v\`.

Examples:
  $0 backup
  $0 simulate --backup backups/u4b/<stamp>/orchestrator-*.db
  $0 restore --backup backups/u4b/<stamp>/orchestrator-*.db
  $0 restore --backup backups/u4b/<stamp>/orchestrator-*.db --apply
EOF
}

abs_dir() {
  local dir="$1"
  mkdir -p "$dir"
  (cd "$dir" && pwd -P)
}

abs_file() {
  local file="$1"
  [[ -f "$file" ]] || die "file not found: $file"
  local dir base
  dir="$(cd "$(dirname -- "$file")" && pwd -P)"
  base="$(basename -- "$file")"
  echo "$dir/$base"
}

legacy_volume_inventory() {
  # Emit only validated names. The full Compose model can contain secrets.
  compose config --format json | jq -ers --arg service "$ORCHESTRATOR_SERVICE" '
    select(length == 1) | .[0] | .name as $project
    | select($project | test("^[a-z0-9][a-z0-9_-]*\\z"))
    | select(.volumes | type == "object" and has("orchestrator-data"))
    | .services[$service].volumes as $mounts
    # Require canonical targets and reserve /backup for the read-only backup bind.
    | select(all($mounts[].target; startswith("/") and . != "/" and . != "/backup"
        and (startswith("/backup/") or test("//|/\\.{1,2}(/|$)") | not)))
    | ([$mounts[] | select(.target == "/data" or (.target | startswith("/data/")))
        | [.target, .type, .source]] | sort) as $data
    | select($data[0] == ["/data", "volume", "orchestrator-data"])
    | select(($data | length) == 1 or (($data | length) == 2
        and $data[1] == ["/data/workspace", "volume", "orchestrator-workspace"]
        and (.volumes | has("orchestrator-workspace"))))
    | .volumes | to_entries
    | select(all(.[]; (.key | test("^[a-zA-Z0-9][a-zA-Z0-9_.-]*\\z"))
        and (.value.external | not) and .value.name == ($project + "_" + .key)
        and (.value.driver == null or .value.driver == "local")
        and (.value.driver_opts == null or .value.driver_opts == {})))
    | .[] | [$project, .key, .value.name] | @tsv
  ' 2>/dev/null
}

legacy_volume_mountpoint() {
  # Existing volumes may predate the Compose model. Never print driver options.
  docker volume inspect "$3" | jq -ers --arg project "$1" --arg key "$2" --arg name "$3" '
    select(length == 1) | .[0] | select(type == "array" and length == 1) | .[0]
    | select(.Name == $name and .Driver == "local" and has("Options")
        and (.Options == null or .Options == {})
        and .Labels["com.docker.compose.project"] == $project
        and .Labels["com.docker.compose.volume"] == $key)
    | .Mountpoint | select(startswith("/") and (endswith("/") or
        test("[[:cntrl:]]|//|/\\.{1,2}(/|$)") | not))
  ' 2>/dev/null
}

cmd_backup() {
  local backup_dir=""
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --backup-dir)
        [[ $# -ge 2 ]] || die "--backup-dir requires a value"
        backup_dir="$2"
        shift 2
        ;;
      --backup-dir=*)
        backup_dir="${1#*=}"
        shift
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        die "unknown backup option: $1"
        ;;
    esac
  done
  backup_dir="${backup_dir:-$BACKUP_ROOT/$TIMESTAMP}"
  backup_dir="$(abs_dir "$backup_dir")"

  echo "backing up orchestrator database into $backup_dir"
  local output
  output="$(compose run --rm --no-deps \
    -v "$backup_dir:/backup" \
    "$ORCHESTRATOR_SERVICE" \
    --db "$ORCHESTRATOR_DB" backup-db --out-dir /backup)"
  printf '%s\n' "$output"

  local container_file
  container_file="$(printf '%s\n' "$output" \
    | grep -o '"/backup/[^"]*\.db"' | head -n1 | tr -d '"' || true)"
  [[ -n "$container_file" ]] || die "could not determine backup file from orchestrator output"
  local backup_file="$backup_dir/$(basename -- "$container_file")"
  [[ -f "$backup_file" ]] || die "backup file missing on host: $backup_file"
  [[ -f "$backup_file.manifest.json" ]] || die "backup manifest missing: $backup_file.manifest.json"

  # Record the compose volume inventory for operators archiving named volumes.
  compose config --volumes > "$backup_dir/volumes.txt" 2>/dev/null || true
  echo "backup ready: $backup_file"
  echo "manifest: $backup_file.manifest.json"
  echo "compose volumes listed in: $backup_dir/volumes.txt"
}

cmd_simulate() {
  local backup_file="" work_dir="" created_work=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --backup|--file)
        [[ $# -ge 2 ]] || die "$1 requires a value"
        backup_file="$2"
        shift 2
        ;;
      --backup=*|--file=*)
        backup_file="${1#*=}"
        shift
        ;;
      --work-dir)
        [[ $# -ge 2 ]] || die "--work-dir requires a value"
        work_dir="$2"
        shift 2
        ;;
      --work-dir=*)
        work_dir="${1#*=}"
        shift
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        die "unknown simulate option: $1"
        ;;
    esac
  done
  [[ -n "$backup_file" ]] || die "simulate requires --backup FILE"
  backup_file="$(abs_file "$backup_file")"
  local backup_dir backup_base
  backup_dir="$(dirname -- "$backup_file")"
  backup_base="$(basename -- "$backup_file")"
  [[ -f "$backup_file.manifest.json" ]] || die "backup manifest missing: $backup_file.manifest.json"

  if [[ -z "$work_dir" ]]; then
    work_dir="$(mktemp -d "${TMPDIR:-/tmp}/u4b-simulate.XXXXXX")"
    created_work=1
  else
    work_dir="$(abs_dir "$work_dir")"
  fi

  local status=0
  compose run --rm --no-deps \
    -v "$backup_dir:/backup:ro" \
    -v "$work_dir:/work" \
    "$ORCHESTRATOR_SERVICE" \
    --db /tmp/u4b-simulate-unused.db \
    simulate-restore --file "/backup/$backup_base" --work-dir /work || status=$?

  if [[ "$created_work" -eq 1 ]]; then
    rm -rf -- "$work_dir"
  fi
  return "$status"
}

cmd_restore() {
  local backup_file="" apply=0 replace_volumes=0 confirm_restore=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --backup|--file)
        [[ $# -ge 2 ]] || die "$1 requires a value"
        backup_file="$2"
        shift 2
        ;;
      --backup=*|--file=*)
        backup_file="${1#*=}"
        shift
        ;;
      --apply)
        apply=1
        shift
        ;;
      --replace-volumes)
        replace_volumes=1
        shift
        ;;
      --confirm-restore)
        confirm_restore=1
        shift
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        die "unknown restore option: $1"
        ;;
    esac
  done
  [[ -n "$backup_file" ]] || die "restore requires --backup FILE"
  if [[ "$replace_volumes" -eq 1 ]]; then
    [[ "$confirm_restore" -eq 1 ]] || die "--replace-volumes requires --confirm-restore"
    [[ "$apply" -eq 1 ]] || die "--replace-volumes requires --apply (dry-run cannot modify volumes)"
  fi
  if [[ "$confirm_restore" -eq 1 && "$replace_volumes" -eq 0 ]]; then
    die "--confirm-restore is only valid with --replace-volumes"
  fi

  backup_file="$(abs_file "$backup_file")"
  local backup_dir backup_base
  backup_dir="$(dirname -- "$backup_file")"
  backup_base="$(basename -- "$backup_file")"
  [[ -f "$backup_file.manifest.json" ]] || die "backup manifest missing: $backup_file.manifest.json"

  # Refuse to restore while the orchestrator container is running.
  local running
  running="$(compose ps --status running --services)" || die "cannot determine running services"
  if grep -Fxq -- "$ORCHESTRATOR_SERVICE" <<< "$running"; then
    die "orchestrator container is running; stop it first: docker compose stop $ORCHESTRATOR_SERVICE (then verify with: docker compose ps) and retry"
  fi

  local volumes=() archives=()
  if [[ "$replace_volumes" -eq 1 ]]; then
    local inventory project vol actual found users mountpoint previous
    local mountpoints=()
    [[ "$ORCHESTRATOR_DB" == /data/orchestrator.db ]] || die "volume replacement requires the default database path"
    command -v jq >/dev/null || die "volume replacement requires jq"
    inventory="$(legacy_volume_inventory)" || die "volume replacement requires a valid legacy Compose model; custom or external volumes are unsupported"
    while IFS=$'\t' read -r project vol actual; do
      found="$(docker volume ls -q \
        --filter "label=com.docker.compose.project=$project" \
        --filter "label=com.docker.compose.volume=$vol")" || die "cannot list volumes for $vol"
      [[ "$found" == "$actual" ]] || die "missing, mismatched or ambiguous volume: $vol"
      mountpoint="$(legacy_volume_mountpoint "$project" "$vol" "$actual")" ||
        die "cannot verify an option-free local volume: $vol"
      for previous in "${mountpoints[@]}"; do
        [[ "$mountpoint/" != "$previous/"* && "$previous/" != "$mountpoint/"* ]] ||
          die "overlapping volume mountpoints: $vol"
      done
      mountpoints+=("$mountpoint")
      users="$(docker ps -q --filter "volume=$actual")" || die "cannot check users of $actual"
      [[ -z "$users" ]] || die "stop all containers using $actual before volume replacement"
      # SQLite owns this volume, including the pre-restore copy.
      [[ "$vol" != orchestrator-data ]] || continue
      local archive=""
      if [[ -f "$backup_dir/volumes/$vol.tar" ]]; then
        archive="$backup_dir/volumes/$vol.tar"
      elif [[ -f "$backup_dir/$vol.tar" ]]; then
        archive="$backup_dir/$vol.tar"
      else
        die "missing volume archive for $vol: expected $backup_dir/volumes/$vol.tar"
      fi
      volumes+=("$actual")
      archives+=("$archive")
    done <<< "$inventory"
    [[ "${#volumes[@]}" -gt 0 ]] || die "no eligible legacy volumes to replace"
  fi

  local run_args=(--rm --no-deps -v "$backup_dir:/backup:ro" "$ORCHESTRATOR_SERVICE"
    --db "$ORCHESTRATOR_DB" restore-backup
    --file "/backup/$backup_base" --target "$ORCHESTRATOR_DB" --replace)
  if [[ "$apply" -eq 0 ]]; then
    run_args+=(--dry-run)
  fi

  local status=0
  compose run "${run_args[@]}" || status=$?
  [[ "$status" -eq 0 ]] || return "$status"

  if [[ "$apply" -eq 0 ]]; then
    echo "dry-run complete; re-run with --apply to restore (service must stay stopped)"
    return 0
  fi

  if [[ "$replace_volumes" -eq 1 ]]; then
    local i
    for i in "${!volumes[@]}"; do
      actual="${volumes[$i]}"
      archive="${archives[$i]}"
      echo "restoring volume $actual from $archive"
      docker run --rm --user 0:0 \
        -v "$actual:/restore" \
        -v "$archive:/archive.tar:ro" \
        --entrypoint bash "$ORCHESTRATOR_IMAGE" \
        -c 'set -euo pipefail; find /restore -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +; tar -C /restore -xf /archive.tar'
    done
  fi
  echo "restore complete; inspect the pre-restore copy next to $ORCHESTRATOR_DB before starting services"
}

main() {
  [[ $# -ge 1 ]] || { usage >&2; exit 2; }
  local cmd="$1"
  shift
  case "$cmd" in
    backup) cmd_backup "$@" ;;
    simulate) cmd_simulate "$@" ;;
    restore) cmd_restore "$@" ;;
    -h|--help|help) usage ;;
    *) usage >&2; die "unknown command: $cmd" ;;
  esac
}

main "$@"
