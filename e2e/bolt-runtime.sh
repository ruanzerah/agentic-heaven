#!/usr/bin/env bash
set -euo pipefail
# Private directory on the ephemeral CI runner. See pi-lab/README.md for provenance.
dir=$(mktemp -d "${RUNNER_TEMP:?}/exodus-bolt-XXXXXXXX")
archive="$dir/bolt.tar.xz"
curl --fail --silent --show-error --location --retry 3 -o "$archive" \
  https://github.com/opensec-git/Pi-Bolt/releases/download/bolt-v1.5.0/pi-bolt-linux-x64-jit.tar.xz
echo "1f38578bde17bedac314fe6e3d71f245ede7dcb7bbe397c227e6df0bd533bd1c  $archive" | sha256sum -c - >&2
if [[ ${1:-} == --archive ]]; then
  echo "$archive"
else
  tar --no-same-owner -xf "$archive" -C "$dir"
  echo "$dir/pi-bolt-linux-x64-jit"
fi
