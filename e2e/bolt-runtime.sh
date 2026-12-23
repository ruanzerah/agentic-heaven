#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf 'Usage: %s [--archive|--sha|--tag]\n' "${0##*/}" >&2
}

mode=install
if (( $# > 1 )); then
  usage
  exit 2
fi
if (( $# == 1 )); then
  case "$1" in
    --archive) mode=archive ;;
    --sha) mode=sha ;;
    --tag) mode=tag ;;
    *)
      usage
      exit 2
      ;;
  esac
fi

variant="${BOLT_VARIANT:-jit}"
case "$variant" in
  jit)
    asset=pi-bolt-linux-x64-jit.tar.xz
    dir_name=pi-bolt-linux-x64-jit
    ;;
  default)
    asset=pi-bolt-linux-x64.tar.xz
    dir_name=pi-bolt-linux-x64
    ;;
  *)
    printf 'Invalid BOLT_VARIANT: %s (expected jit or default)\n' "$variant" >&2
    exit 1
    ;;
esac

# Non-version trust anchor: SHA-256 of Pi-Bolt's release signing key (keys/release.pub).
expected_key_sha="${PI_BOLT_RELEASE_KEY_SHA256:-ca62e43535443d2bb7235c954d565ec843dabf58a457e4bfaf27de5df4594a51}"
expected_key_sha="${expected_key_sha,,}"
if [[ ! $expected_key_sha =~ ^[0-9a-f]{64}$ ]]; then
  printf 'Invalid PI_BOLT_RELEASE_KEY_SHA256: %s\n' "$expected_key_sha" >&2
  exit 1
fi

work=
keep_work=0
cleanup() {
  if [[ -n $work && $keep_work -ne 1 ]]; then
    rm -rf -- "$work"
  fi
}
trap cleanup EXIT

fetch() {
  curl --fail --silent --show-error --location --retry 3 -o "$2" "$1"
}

latest_url=$(curl --fail --silent --show-error --location --retry 3 \
  -o /dev/null -w '%{url_effective}' \
  https://github.com/opensec-git/Pi-Bolt/releases/latest)
if [[ ! $latest_url =~ ^https://github\.com/opensec-git/Pi-Bolt/releases/tag/([^/?#]+)$ ]]; then
  printf 'Refusing unexpected Pi-Bolt release URL: %s\n' "$latest_url" >&2
  exit 1
fi
tag="${BASH_REMATCH[1]}"
if [[ ! $tag =~ ^(pi-bolt-|bolt-)v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  printf 'Refusing unexpected Pi-Bolt release tag: %s\n' "$tag" >&2
  exit 1
fi

printf 'Using Pi-Bolt %s (%s)\n' "$tag" "$variant" >&2

if [[ $mode == tag ]]; then
  printf '%s\n' "$tag"
  exit 0
fi

work_base="${RUNNER_TEMP:-${TMPDIR:-/tmp}}"
work_base="${work_base%/}"
work=$(mktemp -d "${work_base:-/}/agentic-heaven-bolt-XXXXXXXX")

fetch "https://raw.githubusercontent.com/opensec-git/Pi-Bolt/$tag/keys/release.pub" "$work/release.pub"
fetch "https://github.com/opensec-git/Pi-Bolt/releases/download/$tag/SHA256SUMS" "$work/SHA256SUMS"
fetch "https://github.com/opensec-git/Pi-Bolt/releases/download/$tag/SHA256SUMS.sig" "$work/SHA256SUMS.sig"

key_sha=$(sha256sum "$work/release.pub" | awk '{print $1}')
key_sha="${key_sha,,}"
if [[ $key_sha != "$expected_key_sha" ]]; then
  printf 'Pi-Bolt release key SHA-256 mismatch: expected %s, got %s\n' "$expected_key_sha" "$key_sha" >&2
  exit 1
fi

if ! openssl pkeyutl -verify -pubin -inkey "$work/release.pub" -rawin \
    -in "$work/SHA256SUMS" -sigfile "$work/SHA256SUMS.sig" >/dev/null; then
  printf 'Pi-Bolt release checksum signature verification failed for %s\n' "$tag" >&2
  exit 1
fi

expected_sha=$(awk -v name="$asset" '
  /^#/ { next }
  NF >= 2 {
    file = $2
    sub(/^\*/, "", file)
    if (file == name) {
      print $1
      matches++
    }
  }
  END {
    if (matches != 1) exit 1
  }
' "$work/SHA256SUMS") || {
  printf 'Signed SHA256SUMS has no unique entry for %s\n' "$asset" >&2
  exit 1
}
expected_sha="${expected_sha,,}"
if [[ ! $expected_sha =~ ^[0-9a-f]{64}$ ]]; then
  printf 'Invalid SHA-256 for %s in signed SHA256SUMS\n' "$asset" >&2
  exit 1
fi

if [[ $mode == sha ]]; then
  printf '%s\n' "$expected_sha"
  exit 0
fi

archive="$work/bolt.tar.xz"
fetch "https://github.com/opensec-git/Pi-Bolt/releases/download/$tag/$asset" "$archive"
if ! printf '%s  %s\n' "$expected_sha" "$archive" | sha256sum -c - >&2; then
  printf 'Pi-Bolt archive checksum mismatch for %s\n' "$asset" >&2
  exit 1
fi

if [[ $mode == archive ]]; then
  keep_work=1
  printf '%s\n' "$archive"
  exit 0
fi

tar --no-same-owner -xf "$archive" -C "$work"
extracted="$work/$dir_name"
if [[ ! -d $extracted ]]; then
  printf 'Expected extracted directory missing: %s\n' "$extracted" >&2
  exit 1
fi
if [[ ! -x $extracted/pi ]]; then
  printf 'Expected executable pi missing in %s\n' "$extracted" >&2
  exit 1
fi
keep_work=1
printf '%s\n' "$extracted"
