#!/bin/bash
set -eu
if [[ -n ${DISPLAY:-} ]]; then
  [[ $DISPLAY =~ ^:[0-9]+$ ]] || exit 2
  child=(env -i PATH=/usr/local/bin:/usr/bin:/bin HOME=/tmp DISPLAY="$DISPLAY"
         setpriv --reuid=10001 --regid=10001 --clear-groups --)
  "${child[@]}" Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset &
  for i in {1..100}; do
    if "${child[@]}" xdpyinfo >/dev/null 2>&1; then break; fi
    sleep 0.05
  done
  "${child[@]}" xdpyinfo >/dev/null
  "${child[@]}" dbus-run-session -- xfwm4 --compositor=off &
fi
exec /usr/local/bin/worker
