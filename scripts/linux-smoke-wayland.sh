#!/usr/bin/env bash
# blinker in a Wayland session: sway without a screen of its own, a picture of
# everything through grim, the capture's window through XWayland.
#   scripts/linux-smoke-wayland.sh <blinker> <out folder>
# Needs: sway xwayland grim, python3-dbus and python3-gi for the stand-in
# portal, gsettings with GNOME's schemas for its shortcuts
here=$(dirname "$(realpath "$0")")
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
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml" | tr -d '\r' | head -n 1)
log="$XDG_CACHE_HOME/Blinker/logs/blinker.log"
printf 'save_dir = "%s"\nlang = "ru"\ntour_done = true\nsort_by_date = false\nsort_by_game = false\nseen_version = "%s"\n' "$home/shots" "$version" > "$XDG_CONFIG_HOME/Blinker/config.toml"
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
"$bin" --settings hotkeys >>"$out/tray-wayland.txt" 2>&1 & sleep 4
grim "$out/23-wayland-settings.png"
check() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; failed=1; fi; }
bad="$XDG_CACHE_HOME/Blinker/hotkeys-failed.txt"
check "no portal: the settings know the desktop gives no keys" 'grep -qx "!none" "$bad"'
"$bin" --quit; sleep 2
if pgrep -x blinker >/dev/null; then echo "FAIL  it quits"; failed=1; else echo "ok    it quits"; fi

# what niri's users read there
XDG_CURRENT_DESKTOP=niri "$bin" --settings hotkeys >>"$out/tray-wayland.txt" 2>&1 & page=$!
sleep 4; grim "$out/24-niri-hotkeys.png"; kill $page; sleep 1

# a desktop with a portal that wants to know who asks
python3 "$here/linux-portal.py" >"$out/portal.txt" 2>&1 & portal=$!
sleep 1.5
"$bin" --background >>"$out/tray-wayland.txt" 2>&1 & sleep 4
cat "$out/portal.txt"
check "portal: it takes blinker's name" 'grep -q "^registered blinker" "$out/portal.txt"'
check "portal: the keys are asked for" 'grep -qx "asked for capture Print" "$out/portal.txt"'
check "portal: only the key it didn't give is marked" '[ "$(cat "$bad")" = "Shift+PrintScreen" ]'
before=$(find "$home/shots" -name '*.png' | wc -l)
python3 "$here/linux-portal.py" press screen; sleep 3
check "portal: a pressed key takes a picture" '[ "$(find "$home/shots" -name "*.png" | wc -l)" -gt "$before" ]'
"$bin" --quit; sleep 2; kill $portal; sleep 0.5

# GNOME before 48: no such portal, the keys go among its own shortcuts
# (the settings' service starts with the session's folders, not these)
dbus-update-activation-environment HOME XDG_CONFIG_HOME XDG_CACHE_HOME XDG_DATA_HOME XDG_RUNTIME_DIR
export XDG_CURRENT_DESKTOP=ubuntu:GNOME
media=org.gnome.settings-daemon.plugins.media-keys
mine=/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings
gsettings set $media custom-keybindings "['$mine/custom0/']"
"$bin" --background >>"$out/tray-wayland.txt" 2>&1 & sleep 5
list=$(gsettings get $media custom-keybindings); echo "$list"; echo "marked: $(tr '\n' ' ' < "$bad")"
record=$(grep -o "$mine/blinker-record[^']*" <<<"$list" | head -n 1)
check "gnome: the keys are among its shortcuts, the user's stays" '[ -n "$record" ] && [[ "$list" == *"$mine/custom0/"* ]]'
check "gnome: the combination" '[ "$(gsettings get $media.custom-keybinding:$record binding)" = "'"'<Control><Shift>Print'"'" ]'
command=$(gsettings get $media.custom-keybinding:$record command); echo "$command"
check "gnome: the command" '[[ "$command" == *"$bin"*" --record"* ]]'
check "gnome: a key the desktop has itself is marked and left alone" 'grep -qx PrintScreen "$bad" && ! grep -q blinker-capture <<<"$list"'
"$bin" --quit; sleep 3
check "gnome: they go when blinker quits" '[ "$(gsettings get $media custom-keybindings)" = "['"'$mine/custom0/'"']" ]'
cp "$log" "$out/blinker-wayland.log"; cat "$log"
# this desktop has no portal and the runner no gstreamer: said in the log
grep -vE ' error: (hotkeys|not installed): ' "$log" | grep ' error: ' && failed=1
swaymsg exit >/dev/null 2>&1
exit $failed
