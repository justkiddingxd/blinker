#!/usr/bin/env bash
# An older release updates itself to the latest one, the way the settings'
# button does; and the readme's commands over a running blinker.
#   scripts/linux-update.sh <from: v0.4.10> <out folder>
# Needs: xvfb-run dbus-run-session curl tar, a GL driver
set -uo pipefail
from=$1; mkdir -p "$2"; out=$(realpath "$2")
if [ -z "${BLINKER_UPDATE_INSIDE:-}" ]; then
  export BLINKER_UPDATE_INSIDE=1
  exec xvfb-run -a -s "-screen 0 1280x800x24" dbus-run-session -- bash "$0" "$from" "$out"
fi
home=$(mktemp -d); export HOME="$home" XDG_RUNTIME_DIR="$home/run" LIBGL_ALWAYS_SOFTWARE=1
unset XDG_CONFIG_HOME XDG_CACHE_HOME XDG_DATA_HOME WAYLAND_DISPLAY
mkdir -p "$home/run" "$home/get" "$home/.config/Blinker"; chmod 700 "$home/run"
printf 'lang = "en"\ntour_done = true\nauto_update = false\n' > "$home/.config/Blinker/config.toml"
base=https://github.com/justkiddingxd/blinker/releases; name=blinker-linux-x86_64
log="$home/.cache/Blinker/logs/blinker.log"; bin="$home/.local/bin/blinker"
failed=0
check() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; failed=1; fi; }
cd "$home/get" || exit 1
curl -fsSL "$base/download/$from/$name.tar.gz" -o $name.tar.gz || exit 1
tar xzf $name.tar.gz && mkdir -p ~/.local/bin && cp $name/blinker ~/.local/bin/ || exit 1
was=$(sha256sum < "$bin")
"$bin" --background >"$out/update.txt" 2>&1 & sleep 4
"$bin" blinker://update >>"$out/update.txt" 2>&1 & 
for _ in $(seq 40); do sleep 1; [ "$(sha256sum < "$bin")" != "$was" ] && break; done
sleep 5
check "$from updates itself" '[ "$(sha256sum < "$bin")" != "$was" ]'
check "the new one runs" '[ "$(grep -c "tray\] info: start" "$log")" -ge 1 ] && pgrep -x blinker >/dev/null'
echo "--- log"; cat "$log"; echo "--- output"; cat "$out/update.txt"; ls -la "$home/.local/bin" "$home/.cache/Blinker/update" 2>&1
echo "--- by hand, with blinker running"
curl -fsSL "$base/latest/download/$name.tar.gz" -o $name.tar.gz && tar xzf $name.tar.gz
"$bin" --background >>"$out/update.txt" 2>&1 & sleep 3
cp $name/blinker ~/.local/bin/ && echo "cp: went" || echo "cp: refused"
check "install over a running blinker" 'install -Dm755 $name/blinker ~/.local/bin/blinker'
"$bin" --quit
cp "$log" "$out/update.log"
exit $failed
