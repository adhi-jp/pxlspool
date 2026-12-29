#!/usr/bin/env bash
# Run on a dedicated Xvfb display. Only the test window is recorded.
set -euo pipefail
dir=$(realpath "${1:?extracted package directory}")
work=$(mktemp -d)
gui=
fixture=
cleanup() {
  if [[ -n $fixture ]]; then kill "$fixture" 2>/dev/null || true; fi
  if [[ -n $gui ]]; then kill "$gui" 2>/dev/null || true; fi
  rm -r -- "$work"
}
trap cleanup EXIT
cd "$work"
unset WAYLAND_DISPLAY
export GDK_BACKEND=x11 GDK_SCALE=1 GDK_DPI_SCALE=1 WEBKIT_DISABLE_DMABUF_RENDERER=1
export XDG_CONFIG_HOME=$work/config XDG_CACHE_HOME=$work/cache XDG_DATA_HOME=$work/data
mkdir -p "$XDG_CONFIG_HOME/app.adhi.pxlspool"
printf '%s\n' '{"auto_update":false}' > "$XDG_CONFIG_HOME/app.adhi.pxlspool/settings.json"
cli() { timeout 20 "$dir/pxlspool-cli" "$@"; }
check_video() {
  ffprobe -v error -select_streams v:0 -count_frames \
    -show_entries stream=codec_name,nb_read_frames -of json "$1" |
    jq -e --arg codec "$2" '.streams[0] | .codec_name == $codec and (.nb_read_frames | tonumber > 0)'
}
if cli status >/dev/null; then
  echo "Another recorder is already running" >&2
  exit 1
fi

xmessage -title 'Recording fixture' -geometry 320x180+800+400 'Test frame' &
fixture=$!
start_gui() {
  "$dir/pxlspool" &
  gui=$!
  for _ in {1..100}; do
    kill -0 "$gui"
    if cli status | jq -e '.ok and .recording == false' >/dev/null; then break; fi
    sleep 0.1
  done
  cli status | jq -e '.ok and .recording == false'
}
start_gui
# The fixture window can appear after the app answers.
for _ in {1..100}; do
  kill -0 "$fixture"
  if cli list windows | jq -e '.windows | any(.title == "Recording fixture")' >/dev/null; then break; fi
  sleep 0.1
done
cli list windows | jq -e '.windows | any(.title == "Recording fixture")'
cli start --max-duration 15 --window-title 'Recording fixture' --codec h264 \
  --fps 30 --audio off --cursor off --output "$work/test.mp4" | jq -e '.ok'
cli stop | jq -e --arg path "$work/test.mp4" '.ok and .saved_path == $path'
check_video test.mp4 h264

# When the app is killed, the keeper process still lets FFmpeg finish the file.
cli start --max-duration 15 --window-title 'Recording fixture' --codec h264 \
  --fps 30 --audio off --cursor off --output "$work/killed.mp4" | jq -e '.ok'
sleep 1
keeper=$(pgrep -P "$gui" -x pxl-keeper)
encoder=$(pgrep -P "$keeper" -x ffmpeg)
kill -KILL "$gui"
wait "$gui" || true
gui=
# An ended process can stay listed as a zombie until its new parent collects it.
alive() { [[ $(ps -o stat= -p "$1") == [!Z]* ]]; }
for _ in {1..150}; do
  if ! alive "$keeper" && ! alive "$encoder"; then break; fi
  sleep 0.1
done
if alive "$keeper" || alive "$encoder"; then
  echo "The recording processes outlived the app" >&2
  exit 1
fi
check_video killed.mp4 h264
start_gui

# Losing the target ends the recording with an error and keeps the captured video.
cli start --max-duration 20 --window-title 'Recording fixture' --codec lossless \
  --fps 30 --audio off --cursor off --output "$work/test.mkv" | jq -e '.ok'
kill "$fixture"
wait "$fixture" || true
fixture=
for _ in {1..150}; do
  if cli status | jq -e '.ok and .recording == false' >/dev/null; then break; fi
  sleep 0.1
done
cli status | jq -e --arg path "$work/test.mkv" \
  '.ok and .recording == false and (.error | endswith("Video saved: " + $path))'
check_video test.mkv utvideo

# Closing before the GUI has shown the target-loss error opens a dialog.
# Quit through the CLI and test the Close button in a fresh instance.
cli quit | jq -e '.ok'
wait "$gui"
gui=
start_gui

# The undecorated window's Close button is rendered by the embedded client.
window=$(timeout 10 xdotool search --sync --onlyvisible --all --pid "$gui" --name '^pxlspool$')
width=$(xdotool getwindowgeometry --shell "$window" | sed -n 's/^WIDTH=//p')
for _ in {1..50}; do
  xdotool mousemove --window "$window" "$((width - 23))" 16 click 1
  sleep 0.2
  if ! kill -0 "$gui" 2>/dev/null; then
    wait "$gui"
    gui=
    echo "The packaged GUI closed successfully."
    exit 0
  fi
done
echo "The GUI did not respond to Close" >&2
exit 1
