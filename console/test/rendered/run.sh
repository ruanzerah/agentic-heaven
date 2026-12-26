#!/bin/sh
set -eu
ulimit -c 0
cd "$(dirname "$0")/../.."
: "${CONSOLE_BIN:?Set CONSOLE_BIN to the native Console executable}"
case "${1:-full}" in
  full) entry=main.cjs ;;
  token-upgrade) entry=token-upgrade.cjs ;;
  *) echo 'usage: run.sh [full|token-upgrade]' >&2; exit 2 ;;
esac
exec bwrap --unshare-all --die-with-parent --clearenv \
  --ro-bind /usr /usr --ro-bind /etc/fonts /etc/fonts --symlink usr/bin /bin \
  --symlink usr/lib /lib --symlink usr/lib /lib64 --proc /proc --dev /dev \
  --tmpfs /tmp --dir /tmp/home --dir /tmp/.X11-unix --symlink /tmp /var/lib/xkb \
  --setenv HOME /tmp/home --setenv PATH /usr/bin \
  --setenv __EGL_VENDOR_LIBRARY_FILENAMES /usr/share/glvnd/egl_vendor.d/50_mesa.json \
  --ro-bind "$CONSOLE_BIN" /console --setenv CONSOLE_BIN /console \
  --ro-bind "$PWD/public" /app/public --ro-bind "$PWD/test" /app/test \
  --chdir /app \
  timeout 45s xvfb-run -e /dev/stderr -a electron44 --enable-sandbox --disable-gpu \
  --user-data-dir=/tmp/profile "test/rendered/$entry"
