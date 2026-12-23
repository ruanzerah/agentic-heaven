#!/usr/bin/env bash
# Diagnostic on an empty image: no project, credentials, agent output or volumes.
set -euo pipefail
cd "$(dirname "$0")/.."
image="agentic-heaven-bwrap-check:$$"
trap 'docker image rm "$image" >/dev/null || true' EXIT
docker build -t "$image" - <<'EOF'
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends bubblewrap util-linux
EOF
docker run --rm --network none --read-only --user 10001:10001 \
  --security-opt apparmor=agentic-heaven-e2e-bwrap \
  --security-opt no-new-privileges:true --security-opt "seccomp=$PWD/deploy/seccomp-bubblewrap.json" \
  --cap-drop ALL "$image" /bin/bash -ec '
    grep -Fqx "agentic-heaven-e2e-bwrap (enforce)" /proc/self/attr/current
    bwrap --version
    exec bwrap --unshare-all --die-with-parent --new-session --uid 0 --gid 0 \
      --cap-drop ALL --cap-add CAP_SYS_ADMIN --cap-add CAP_SETPCAP \
      --size 16777216 --tmpfs / --ro-bind /usr /usr --ro-bind /lib /lib \
      --ro-bind /lib64 /lib64 --ro-bind /bin /bin --ro-bind /etc /etc \
      --tmpfs /tmp --dev /dev --clearenv -- /bin/mount -t tmpfs \
      -o remount,size=8388608,nr_inodes=128 tmpfs /
  '
