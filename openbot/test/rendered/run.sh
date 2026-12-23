#!/bin/sh
set -eu
ulimit -c 0
cd "$(dirname "$0")/../.."
: "${OPENBOT_BIN:?Set OPENBOT_BIN to the native OpenBot executable}"
exec bwrap --unshare-all --die-with-parent --clearenv \
  --ro-bind /usr /usr --ro-bind /etc/fonts /etc/fonts --symlink usr/bin /bin \
  --symlink usr/lib /lib --symlink usr/lib /lib64 --proc /proc --dev /dev \
  --tmpfs /tmp --dir /tmp/home --dir /tmp/.X11-unix --symlink /tmp /var/lib/xkb \
  --setenv HOME /tmp/home --setenv PATH /usr/bin \
  --setenv __EGL_VENDOR_LIBRARY_FILENAMES /usr/share/glvnd/egl_vendor.d/50_mesa.json \
  --ro-bind "$OPENBOT_BIN" /openbot --setenv OPENBOT_BIN /openbot \
  --ro-bind "$PWD/public" /app/public --ro-bind "$PWD/test" /app/test \
  --ro-bind "$PWD/package.json" /app/package.json --chdir /app \
  timeout 45s xvfb-run -e /dev/stderr -a electron44 --enable-sandbox --disable-gpu \
  --user-data-dir=/tmp/profile test/rendered/main.cjs
