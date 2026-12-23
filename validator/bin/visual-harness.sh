#!/bin/bash
# Visual infrastructure harness (outside the project repository): starts Xvfb + lightweight XFCE WM
# (xfwm4), exports DISPLAY, captures initial/final screenshots via scrot and runs
# the project's scenario/assertion command. Scenarios can call
# $VALIDATOR_SCREENSHOT_HELPER <name> for additional screenshots.
set -u
if [ "${1:-}" != "--" ]; then
  echo "usage: visual-harness.sh -- <command...>" >&2
  exit 2
fi
shift
if [ "$#" -eq 0 ]; then
  echo "visual-harness: scenario command missing" >&2
  exit 2
fi
: "${VALIDATOR_SCREENSHOT_DIR:?VALIDATOR_SCREENSHOT_DIR missing}"
: "${VALIDATOR_SCREENSHOT_HELPER:?VALIDATOR_SCREENSHOT_HELPER missing}"
screen="${VALIDATOR_VISUAL_SCREEN:-1280x800x24}"
settle="${VALIDATOR_WM_SETTLE_SECS:-1}"
screenshots="${VALIDATOR_SCREENSHOTS:-1}"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/validator-visual.XXXXXX")"
xvfb_pid=""
wm_pid=""
wm_grouped=0
cleanup() {
  status=$?
  trap - EXIT TERM INT
  if [ -n "$wm_pid" ]; then
    if [ "$wm_grouped" = "1" ]; then
      kill -- "-$wm_pid" 2>/dev/null || kill "$wm_pid" 2>/dev/null || true
    else
      kill "$wm_pid" 2>/dev/null || true
    fi
    wait "$wm_pid" 2>/dev/null || true
  fi
  if [ -n "$xvfb_pid" ]; then
    kill "$xvfb_pid" 2>/dev/null || true
    wait "$xvfb_pid" 2>/dev/null || true
  fi
  rm -rf -- "$tmp"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT

export XDG_RUNTIME_DIR="$tmp/runtime"
mkdir -p "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"

Xvfb -displayfd 3 -screen 0 "$screen" -nolisten tcp -ac 3>"$tmp/display" 2>"$tmp/xvfb.log" &
xvfb_pid=$!
display=""
for _ in $(seq 1 100); do
  if [ -s "$tmp/display" ]; then
    display="$(tr -d '[:space:]' < "$tmp/display")"
    break
  fi
  if ! kill -0 "$xvfb_pid" 2>/dev/null; then
    echo "Xvfb exited before starting:" >&2
    cat "$tmp/xvfb.log" >&2 || true
    exit 1
  fi
  sleep 0.05
done
if [ -z "$display" ]; then
  echo "timeout waiting for Xvfb" >&2
  cat "$tmp/xvfb.log" >&2 || true
  exit 1
fi
export DISPLAY=":$display"
for _ in $(seq 1 100); do
  if xdpyinfo -display "$DISPLAY" >/dev/null 2>&1; then
    break
  fi
  if ! kill -0 "$xvfb_pid" 2>/dev/null; then
    echo "Xvfb died before display became ready" >&2
    cat "$tmp/xvfb.log" >&2 || true
    exit 1
  fi
  sleep 0.05
done
if ! xdpyinfo -display "$DISPLAY" >/dev/null 2>&1; then
  echo "display $DISPLAY did not become ready" >&2
  exit 1
fi

wm_cmd="${VALIDATOR_WM_CMD:-}"
if [ -z "$wm_cmd" ]; then
  if command -v xfwm4 >/dev/null 2>&1; then
    if command -v dbus-run-session >/dev/null 2>&1; then
      # xfwm4 uses Xfconf via session D-Bus; the bus is private to the WM.
      wm_cmd="dbus-run-session -- xfwm4"
    else
      wm_cmd="xfwm4"
    fi
  fi
fi
if [ -n "$wm_cmd" ]; then
  # The Rust helper terminates the whole group, including if cleanup hangs.
  if [ "${VALIDATOR_GROUP_MANAGED:-0}" != 1 ] && command -v setsid >/dev/null 2>&1; then
    setsid bash -c "$wm_cmd" >"$tmp/wm.log" 2>&1 &
    wm_grouped=1
  else
    bash -c "$wm_cmd" >"$tmp/wm.log" 2>&1 &
  fi
  wm_pid=$!
  sleep "$settle"
  if ! kill -0 "$wm_pid" 2>/dev/null; then
    echo "warning: WM exited early" >&2
    cat "$tmp/wm.log" >&2 || true
    wm_pid=""
    wm_grouped=0
  fi
fi

initial_rc=0
if [ "$screenshots" = "1" ]; then
  if ! "$VALIDATOR_SCREENSHOT_HELPER" "00-initial" >/dev/null; then
    echo "failed to capture initial screenshot" >&2
    initial_rc=1
  fi
fi

"$@"
status=$?

final_rc=0
if [ "$screenshots" = "1" ]; then
  if ! "$VALIDATOR_SCREENSHOT_HELPER" "99-final" >/dev/null; then
    echo "failed to capture final screenshot" >&2
    final_rc=1
  fi
fi
if [ "$status" -eq 0 ] && { [ "$initial_rc" -ne 0 ] || [ "$final_rc" -ne 0 ]; }; then
  status=1
fi
exit "$status"
