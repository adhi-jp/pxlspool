#!/usr/bin/env bash
# Run from the repository root after the Linux x64 Tauri release build.
set -euo pipefail
umask 022
output=${1:?output directory}
release=${CARGO_TARGET_DIR:-src-tauri/target}/x86_64-unknown-linux-gnu/release
version=$(node -p 'require("./package.json").version')
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
name=pxlspool_${version}_linux_x64
work=$(mktemp -d)
trap 'rm -r -- "$work"' EXIT
root=$work/$name
licenses=$root/licenses
mkdir -p "$output" "$licenses/application"

for binary in pxlspool pxlspool-cli; do
  strip --strip-unneeded -o "$root/$binary" "$release/$binary"
  chmod 755 "$root/$binary"
  file -b "$root/$binary" | grep -E '^ELF 64-bit LSB .*x86-64'
  if grep -aFq -e '/home/' -e "$PWD/" -e "$HOME/" "$root/$binary"; then
    echo "Local path in $binary" >&2
    exit 1
  fi
done

node scripts/notices.mjs --linux "$licenses/application"
install -m 644 src-tauri/licenses/linux/SOURCES.txt "$licenses/application/"
install -Dm 644 LICENSE "$licenses/pxlspool/LICENSE"
install -Dm 644 src/lib/LICENSE-fluentui-system-icons.txt "$licenses/fluentui-system-icons/LICENSE.txt"

# Keep executable permissions through Actions artifact uploads. Include only
# the named files, and omit local ownership, timestamps and build directories.
tar -C "$work" --owner=0 --group=0 --numeric-owner --mtime=@0 -cf - \
  "$name"/{pxlspool,pxlspool-cli} \
  "$name"/licenses/application/{Dependencies.txt,Rust.html,SOURCES.txt} \
  "$name"/licenses/pxlspool/LICENSE "$name"/licenses/fluentui-system-icons/LICENSE.txt |
  gzip -n > "$output/$name.tar.gz"
