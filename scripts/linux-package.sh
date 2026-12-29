#!/usr/bin/env bash
# Packs a built Linux binary into target/linux/blinker-linux-x86_64.tar.gz
# (what the updater in src/update.rs downloads).
#   scripts/linux-package.sh [binary]
set -euo pipefail
cd "$(dirname "$0")/.."
bin="${1:-target/x86_64-unknown-linux-gnu/release/blinker}"
out=target/linux
rm -rf "$out/blinker-linux-x86_64"
mkdir -p "$out/blinker-linux-x86_64"
cp "$bin" "$out/blinker-linux-x86_64/blinker"
cp assets/linux/README.txt LICENSE "$out/blinker-linux-x86_64/"
(
  cd "$out"
  # the modes by hand: a Windows disk keeps none
  tar --owner=0 --group=0 --mode=755 -cf blinker-linux-x86_64.tar blinker-linux-x86_64/blinker
  tar --owner=0 --group=0 --mode=644 -rf blinker-linux-x86_64.tar blinker-linux-x86_64/README.txt blinker-linux-x86_64/LICENSE
  gzip -9 -f blinker-linux-x86_64.tar
)
ls -l "$out/blinker-linux-x86_64.tar.gz"
