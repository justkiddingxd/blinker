#!/usr/bin/env bash
# Runs blinker on a virtual X11 screen and uses it the way a person would:
# hotkeys, a capture, recordings, the replay, its windows. Pictures of the
# screen and the log end up in the folder given.
#   scripts/linux-smoke.sh <blinker> <out folder>
# Needs: xvfb openbox picom xterm xdotool wmctrl xclip pulseaudio ffmpeg
# tesseract-ocr python3-dbus python3-gi
set -uo pipefail

if [ -z "${BLINKER_SMOKE_INSIDE:-}" ]; then
  export BLINKER_SMOKE_INSIDE=1
  exec xvfb-run -a -s "-screen 0 1280x800x24 +extension COMPOSITE +extension RANDR" dbus-run-session -- bash "$0" "$@"
fi

bin=$(realpath "$1")
mkdir -p "$2"
out=$(realpath "$2")
home=$(mktemp -d)
export HOME="$home" XDG_CONFIG_HOME="$home/.config" XDG_CACHE_HOME="$home/.cache" XDG_DATA_HOME="$home/.local/share"
export XDG_RUNTIME_DIR="$home/run" LIBGL_ALWAYS_SOFTWARE=1
unset WAYLAND_DISPLAY
mkdir -p "$XDG_CONFIG_HOME/Blinker" "$home/run" "$home/shots"
chmod 700 "$home/run"
log="$XDG_CACHE_HOME/Blinker/logs/blinker.log"
conf="$XDG_CONFIG_HOME/Blinker/config.toml"
failed=0

ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; failed=1; }
check() { local what=$1; shift; if "$@" >/dev/null 2>&1; then ok "$what"; else bad "$what"; fi; }
shot() { ffmpeg -hide_banner -loglevel error -y -f x11grab -video_size 1280x800 -i "$DISPLAY" -frames:v 1 "$out/$1.png"; }
# until <seconds> <command…>
until_() { local n=$(($1 * 5)); shift; for _ in $(seq "$n"); do "$@" >/dev/null 2>&1 && return 0; sleep 0.2; done; return 1; }
newest() { find "$home/shots" -name "$1" -printf '%T@ %p\n' 2>/dev/null | sort -n | tail -n 1 | cut -d' ' -f2-; }
count() { find "$home/shots" -name "$1" | wc -l; }
more() { [ "$(count "$1")" -gt "$2" ]; }
drag() {
  xdotool mousemove "$1" "$2"; sleep 0.3
  xdotool mousedown 1; sleep 0.1
  for i in 1 2 3 4 5 6 7 8; do xdotool mousemove $(($1 + ($3 - $1) * i / 8)) $(($2 + ($4 - $2) * i / 8)); sleep 0.04; done
  xdotool mouseup 1; sleep 0.8
}
secs() { ffprobe -v error -show_entries format=duration -of csv=p=0 "$1" | cut -d. -f1; }

cat > "$conf" <<EOF
save_dir = "$home/shots"
lang = "ru"
tour_done = true
seen_version = "$(sed -n 's/^version = "\(.*\)"/\1/p' "$(dirname "$0")/../Cargo.toml" | head -n 1)"
toast_seconds = 6.0
rec_mic = false
sort_by_date = false
sort_by_game = false
EOF

# a desktop: a window manager, a compositor, something to look at, a tone
xsetroot -solid '#35506b'
# its own PrtSc keys (they start scrot) would be in the way
mkdir -p "$XDG_CONFIG_HOME/openbox"
python3 - /etc/xdg/openbox/rc.xml "$XDG_CONFIG_HOME/openbox/rc.xml" <<'PY'
import re, sys
s = open(sys.argv[1], encoding="utf-8").read()
s = re.sub(r'<keybind key="[^"]*Print">.*?</keybind>', "", s, flags=re.S)
open(sys.argv[2], "w", encoding="utf-8").write(s)
PY
openbox >/dev/null 2>&1 &
python3 "$(dirname "$0")/linux-tray-watcher.py" "$out" >"$out/watcher.txt" 2>&1 &
picom --backend xrender >"$out/picom.log" 2>&1 &
pulseaudio --daemonize=yes --exit-idle-time=-1 --load="module-null-sink sink_name=out" --load="module-native-protocol-unix" >"$out/pulse.log" 2>&1
sleep 1
pactl set-default-sink out
xterm -geometry 80x20+80+80 -fa Monospace -fs 14 -T "sample window" -e 'printf "Hello from blinker 2026\nthe quick brown fox\n\n"; while :; do date +%T.%N; sleep 0.1; done' &
sleep 1

"$bin" --background >"$out/tray.txt" 2>&1 &
tray=$!
check "the tray process starts" until_ 10 test -S "$XDG_RUNTIME_DIR/blinker/blinkershell.sock"
sleep 1.5
check "its icon and menu are in the tray" until_ 5 grep -q "выход" "$out/tray-menu.txt"
check "every hotkey is taken" test ! -s "$XDG_CACHE_HOME/Blinker/hotkeys-failed.txt"

# --- a capture by its hotkey, copied with ctrl+c
xdotool mousemove 640 500
xdotool key Print; sleep 3
shot 01-overlay
drag 100 100 700 420
shot 02-selected
xdotool key ctrl+c; sleep 1.5
shot 03-toast
check "a capture is on the clipboard as a picture" bash -c "timeout 5 xclip -selection clipboard -t image/png -o > '$out/clipboard.png' && [ \$(ffprobe -v error -show_entries stream=width,height -of csv=p=0 '$out/clipboard.png') = 600,320 ]"
check "a capture is saved" until_ 5 more '*.png' 0
sleep 6

# --- the whole screen
n=$(count '*.png')
xdotool key ctrl+Print
check "the whole screen by its hotkey" until_ 6 more '*.png' "$n"
f=$(newest '*.png'); check "it is 1280x800" test "$(ffprobe -v error -show_entries stream=width,height -of csv=p=0 "$f")" = 1280,800
[ -n "$f" ] && cp "$f" "$out/04-screen.png"
sleep 1; shot 05-toast-screen; sleep 7

# --- an area, recorded with sound
ffmpeg -hide_banner -loglevel error -re -f lavfi -i sine=frequency=440 -f pulse -device out -buffer_duration 40 tone >/dev/null 2>&1 &
tone=$!
sleep 1
xdotool key ctrl+shift+Print; sleep 3
drag 100 100 740 460
shot 06-record-select
xdotool key Return; sleep 1.5
xdotool mousemove 300 300
sleep 2
shot 07-recording
sleep 3
xdotool key ctrl+shift+Print
check "a recording is saved" until_ 20 more '*.mp4' 0
sleep 1; shot 08-toast-video
f=$(newest '*.mp4')
if [ -n "$f" ]; then
  cp "$f" "$out/recording.mp4"
  ffprobe -v error -show_entries stream=codec_name,width,height,nb_frames,duration -of csv=p=0 "$f"
  check "it is some 6 s long" test "$(secs "$f")" -ge 4
  check "its sound is heard" bash -c "ffmpeg -hide_banner -i '$f' -map 0:a:0 -af volumedetect -f null - 2>&1 | grep max_volume | grep -vE '\-(9|[5-8])[0-9]\.'"
  # where the silence at the start ends
  quiet=$(ffmpeg -hide_banner -i "$f" -map 0:a:0 -af silencedetect=noise=-50dB:d=0.05 -f null - 2>&1 | sed -n 's/.*silence_end: \([0-9.]*\).*/\1/p' | head -n 1)
  echo "      sound from ${quiet:-0} s on"
  check "its sound starts with it" awk "BEGIN { exit !(${quiet:-0} < 0.6) }"
fi
sleep 7

# --- a GIF, started from the command line
"$bin" --gif; sleep 3
drag 100 100 500 340
xdotool key Return; sleep 4
"$bin" --gif
check "a GIF is saved" until_ 30 more '*.gif' 0
sleep 8

# --- text
"$bin" --read-text; sleep 3
drag 85 85 640 190
sleep 5
shot 09-text
xdotool key Escape; sleep 1

# --- the windows
for tab in capture record hotkeys text system; do
  "$bin" --settings $tab >>"$out/windows.txt" 2>&1 &
  sleep 3; shot "10-settings-$tab"
done
wmctrl -l > "$out/windows-open.txt"
wmctrl -c blinker; sleep 2; shot 10-settings-closed
"$bin" --history >>"$out/windows.txt" 2>&1 & sleep 4; shot 11-history
pkill -f -- '--history'
f=$(newest '*.png'); [ -n "$f" ] && { "$bin" --edit "$f" >>"$out/windows.txt" 2>&1 & sleep 4; shot 12-editor; pkill -f -- '--edit'; }
f=$(newest '*.mp4'); [ -n "$f" ] && { "$bin" --video "$f" >>"$out/windows.txt" 2>&1 & sleep 5
  kill $tone; sleep 1
  parec --device=out.monitor --raw --format=s16le --rate=48000 --channels=2 > "$home/played.pcm" & rec=$!
  xdotool key space; sleep 3; shot 13-video; kill $rec; pkill -f -- '--video'
  check "the video editor plays its sound" bash -c "ffmpeg -hide_banner -f s16le -ar 48000 -ac 2 -i '$home/played.pcm' -af volumedetect -f null - 2>&1 | tee '$out/played.txt' | grep max_volume | grep -vE '\-(9|[5-8])[0-9]\.'"
  echo "      sound errors while it played: $(grep -c 'audio stream error' "$out/windows.txt")"; }

# --- the tray menu
n=$(count '*.png')
echo "снимок экрана" > "$out/press"
check "the whole screen from the tray menu" until_ 8 more '*.png' "$n"
sleep 7

# --- the replay: turned on in the settings file, the tray told to look again
n=$(count '*.mp4')
rm -f "$out/tray-menu.txt"
"$bin" --quit; until_ 5 bash -c "! kill -0 $tray"
check "it quits when asked" bash -c "! kill -0 $tray"
echo 'replay_enabled = true' > "$home/r"; grep -v '^replay_enabled' "$conf" >> "$home/r"; cp "$home/r" "$conf"
"$bin" --background >>"$out/tray.txt" 2>&1 &
tray=$!
sleep 12
"$bin" --replay
check "a replay is saved" until_ 20 more '*.mp4' "$n"
sleep 1
f=$(newest '*.mp4')
if more '*.mp4' "$n"; then
  cp "$f" "$out/replay.mp4"
  ffprobe -v error -show_entries stream=codec_name,width,height,nb_frames,duration -of csv=p=0 "$f"
  check "the replay is some 10 s long" test "$(secs "$f")" -ge 7
fi
top -b -n 1 -c -w 160 | head -n 20 > "$out/top.txt"
"$bin" --quit; sleep 2
check "nothing of it is left running" bash -c "! pgrep -x blinker"

cp "$log" "$out/blinker.log" 2>/dev/null
check "no errors in the log" bash -c "[ -s '$log' ] && ! grep -E ' error: ' '$log'"
echo "--- the log"; cat "$log"
echo "--- what the tray said"; tail -n 40 "$out/tray.txt"
echo "--- what the windows said"; tail -n 40 "$out/windows.txt"
find "$home/shots" -type f -printf '%s %p\n'
exit $failed
