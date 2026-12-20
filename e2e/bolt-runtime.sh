#!/usr/bin/env bash
set -euo pipefail
# Private directory on the ephemeral CI runner. See pi-lab/README.md for provenance.
dir=$(mktemp -d "${RUNNER_TEMP:?}/exodus-bolt-XXXXXXXX")
archive="$dir/bolt.tar.xz"
curl --fail --silent --show-error --location --retry 3 -o "$archive" \
  https://github.com/opensec-git/Pi-Bolt/releases/download/bolt-v1.5.0/pi-bolt-linux-x64.tar.xz
echo "2c5c281395fffd58ce4d611c7211bf06fab9457d6b72988b321fa879b73a6a51  $archive" | sha256sum -c - >&2
if [[ ${1:-} == --archive ]]; then
  echo "$archive"
else
  tar --no-same-owner -xf "$archive" -C "$dir"
  echo "$dir/pi-bolt-linux-x64"
fi
