#!/usr/bin/env bash
# blinker in a Wayland session: sway without a screen of its own, a picture of
# everything through grim, the capture's window through XWayland.
#   scripts/linux-smoke-wayland.sh <blinker> <out folder>
# Needs: sway xwayland grim
set -uo pipefail
if [ -z "${BLINKER_SMOKE_INSIDE:-}" ]; then
  export BLINKER_SMOKE_INSIDE=1
  exec dbus-run-session -- bash "$0" "$@"
fi
bin=$(realpath "$1"); mkdir -p "$2"; out=$(realpath "$2")
home=$(mktemp -d)
export HOME="$home" XDG_CONFIG_HOME="$home/.config" XDG_CACHE_HOME="$home/.cache" XDG_DATA_HOME="$home/.local/share"
export XDG_RUNTIME_DIR="$home/run" XDG_SESSION_TYPE=wayland XDG_CURRENT_DESKTOP=sway LIBGL_ALWAYS_SOFTWARE=1
export WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
unset DISPLAY WAYLAND_DISPLAY
mkdir -p "$XDG_CONFIG_HOME/Blinker" "$home/run" "$home/shots"; chmod 700 "$home/run"
log="$XDG_CACHE_HOME/Blinker/logs/blinker.log"
printf 'save_dir = "%s"\nlang = "ru"\ntour_done = true\nsort_by_date = false\nsort_by_game = false\n' "$home/shots" > "$XDG_CONFIG_HOME/Blinker/config.toml"
cat > "$home/sway" <<EOF
output HEADLESS-1 resolution 1280x800 position 0,0
output HEADLESS-1 background #35506b solid_color
xwayland force
exec env > "$home/env"
EOF
sway -c "$home/sway" >"$out/sway.txt" 2>&1 &
for _ in $(seq 40); do [ -s "$home/env" ] && break; sleep 0.25; done
export DISPLAY=$(sed -n 's/^DISPLAY=//p' "$home/env") WAYLAND_DISPLAY=$(sed -n 's/^WAYLAND_DISPLAY=//p' "$home/env")
echo "DISPLAY=$DISPLAY WAYLAND_DISPLAY=$WAYLAND_DISPLAY"
failed=0
"$bin" --background >"$out/tray-wayland.txt" 2>&1 &
sleep 3
"$bin" --screen; sleep 3
f=$(find "$home/shots" -name '*.png' | head -n 1)
if [ -n "$f" ]; then echo "ok    the whole screen, saved"; cp "$f" "$out/20-wayland-screen.png"; else echo "FAIL  the whole screen, saved"; failed=1; fi
grim "$out/21-wayland-toast.png"; sleep 5
"$bin" --capture; sleep 4
grim "$out/22-wayland-overlay.png"
"$bin" --settings >>"$out/tray-wayland.txt" 2>&1 & sleep 4
grim "$out/23-wayland-settings.png"
"$bin" --quit; sleep 2
if pgrep -x blinker >/dev/null; then echo "FAIL  it quits"; failed=1; else echo "ok    it quits"; fi
cp "$log" "$out/blinker-wayland.log"; cat "$log"
# this desktop has no portal and the runner no gstreamer: said in the log
grep -vE ' error: (hotkeys|not installed): ' "$log" | grep ' error: ' && failed=1
swaymsg exit >/dev/null 2>&1
exit $failed
