#!/usr/bin/env bash
# Prepares a delegated cgroup v2 on the host for the orchestrator CI sandbox.
# Run as root (sudo) before starting the container; the compose file mounts this
# directory at /ci-cgroup and the orchestrator creates sub-cgroups per run.
set -euo pipefail

ROOT="${1:-/sys/fs/cgroup/agentic-heaven-ci}"
CGROUP_FS="${CGROUP_FS:-/sys/fs/cgroup}"

if [[ "$(id -u)" -ne 0 ]]; then
  echo "run as root: sudo $0 [cgroup-path]" >&2
  exit 1
fi

if [[ ! -f "$CGROUP_FS/cgroup.controllers" ]]; then
  echo "$CGROUP_FS is not a mounted cgroup v2" >&2
  exit 1
fi

for controller in cpu memory pids; do
  if ! grep -qw "$controller" "$CGROUP_FS/cgroup.controllers"; then
    echo "controller $controller unavailable in $CGROUP_FS/cgroup.controllers" >&2
    exit 1
  fi
done

# Ensures the root cgroup distributes the required controllers.
if [[ -w "$CGROUP_FS/cgroup.subtree_control" ]]; then
  for controller in cpu memory pids; do
    if ! grep -qw "$controller" "$CGROUP_FS/cgroup.subtree_control"; then
      echo "+$controller" > "$CGROUP_FS/cgroup.subtree_control"
    fi
  done
fi

mkdir -p "$ROOT"
# A new directory has no processes; enable the controllers for the
# sub-cgroups created by the orchestrator.
echo "+cpu +memory +pids" > "$ROOT/cgroup.subtree_control"

# In the container the orchestrator runs as root; in CI/dev hosts, when the
# script is called with sudo, the original user must be able to create/remove
# the sub-cgroups for each run.
if [[ -n "${CI_CGROUP_OWNER:-}" ]]; then
  owner="$CI_CGROUP_OWNER"
elif [[ -n "${SUDO_UID:-}" ]]; then
  owner="$SUDO_UID:${SUDO_GID:-$(id -g "$SUDO_UID")}"
elif [[ -n "${SUDO_USER:-}" ]]; then
  owner="$(id -u "$SUDO_USER"):$(id -g "$SUDO_USER")"
else
  owner="0:0"
fi
chown "$owner" "$ROOT"
chmod 0755 "$ROOT"

echo "delegated cgroup v2 ready: $ROOT (owner $owner)"
