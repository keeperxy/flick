#!/usr/bin/env bash
set -e

backend=$1
profile=$2
out=$3
case "$backend" in
  wayland)
    unset_var=DISPLAY
    capture=(grim)
    presentation='Presenting video on the GPU, on a Wayland subsurface'
    diagnostic=sway.log
    ;;
  x11)
    unset_var=WAYLAND_DISPLAY
    capture=(import -window root)
    presentation='Presenting video through a shared GPU texture on X11'
    diagnostic='flick-stderr.log'
    ;;
  *) exit 2 ;;
esac

show_controls() {
  if [[ $backend == wayland ]]; then
    command -v wlrctl >/dev/null && wlrctl pointer move 200 150
  else
    xdotool mousemove 640 400 && sleep 0.3 && xdotool mousemove 660 420
  fi
}

printf '%s\n' '{"remote":{"setup_done":true},"transfers":{"seed_completed":true},"appearance":{"language":"en"}}' > "$profile/settings.json"
log="$profile/data/logs/flick.log"
env -u "$unset_var" LIBGL_ALWAYS_SOFTWARE=1 RUST_LOG=flick=debug \
  FLICK_SETTINGS_PATH="$profile/settings.json" FLICK_DATA_DIR="$profile/data" \
  FLICK_DOWNLOAD_DIR="$profile/downloads" FLICK_LOCAL_TRANSFERS=1 FLICK_AUDIO=null \
  flick "$RUNNER_TEMP/flick-test.mp4" > "$out/flick-stderr.log" 2>&1 &
flick=$!
for _ in $(seq 60); do
  grep -q 'First video presentation submitted' "$log" 2>/dev/null && break
  kill -0 "$flick" 2>/dev/null || break
  sleep 0.5
done
sleep 1
"${capture[@]}" "$out/1-first-picture.png" || true
sleep 5
"${capture[@]}" "$out/2-playing.png" || true
if show_controls; then
  sleep 1
  "${capture[@]}" "$out/3-controls.png" || true
fi
sleep 2
kill "$flick" 2>/dev/null || true
wait "$flick" || true
cp "$profile"/data/logs/*.log "$out/" 2>/dev/null || true
cat "$log" || true
tail -n 40 "$profile/data/logs/mpv.log" || true
tail -n 20 "$out/$diagnostic" || true

status=0
if grep -qi 'in software' "$log"; then
  echo '::error::Flick fell back to drawing video in software'
  grep -i -B1 'in software' "$log" | head -n 6
  status=1
fi
for marker in "$presentation" 'First video presentation submitted' 'Presented video frames on the GPU'; do
  if ! grep -q "$marker" "$log"; then
    echo "::error::Missing $backend log entry: $marker"
    status=1
  fi
done
if [[ $backend == wayland ]] && grep -q 'Could not present a video frame' "$log"; then
  echo '::error::eglSwapBuffers failed'
  status=1
elif [[ $backend == x11 ]] && grep -q 'Every video texture is still being painted' "$log"; then
  echo '::warning::Some video frames were skipped while GPUI still painted every texture'
fi
exit "$status"
