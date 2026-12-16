#!/bin/sh
# Dev launch script for the Windows edition (run from WSL: tools/windows/dev.sh)
#
# The repository on the WSL side is the source of truth. Builds and runs happen on Windows
# in the %LOCALAPPDATA%\pxlspool-mirror build mirror, so this syncs the repository there first,
# then starts pnpm tauri dev. Linux and Windows installs cannot share one node_modules, and
# Vite's file watcher fails on the \\wsl.localhost share (checked with pnpm 12.23 and Vite 6.4).
# Do not edit files in the mirror (sync overwrites them).
#
# CARGO_TARGET_DIR is %LOCALAPPDATA%\pxlspool-target (local NTFS).
# This preserves the build cache and keeps the mirror sync light.
set -eu
case ${1-} in
  ''|--sync-only) ;;
  *) echo "Usage: tools/windows/dev.sh [--sync-only]" >&2; exit 2 ;;
esac
src=$(CDPATH= cd -P -- "$(dirname -- "$0")/../.." && pwd -P)
cmd=/mnt/c/Windows/System32/cmd.exe
marker=.pxlspool-build-mirror

fail() {
  echo "$*" >&2
  exit 1
}

# /u prints UTF-16, so a user name outside the console code page survives.
local_app_data=$("$cmd" /u /d /c 'echo %LOCALAPPDATA%' 2>/dev/null | iconv -f UTF-16LE -t UTF-8 | tr -d '\r')
case $local_app_data in
  [A-Za-z]:\\*) ;;
  *) fail "Cannot read %LOCALAPPDATA% from Windows." ;;
esac
mirror=$(wslpath -u "$local_app_data")/pxlspool-mirror

# rsync --delete is safe only in a dedicated, disposable mirror. Check
# again on each pass in case the directory was moved while Vite ran.
sync_mirror() (
  case "$src/" in "$mirror/"*) fail "Source is inside the build mirror." ;; esac
  case "$mirror/" in "$src/"*) fail "Build mirror is inside the source." ;; esac
  if [ "$1" = init ]; then
    mkdir -p "$mirror" || fail "Cannot create $mirror"
  fi
  CDPATH= cd -P "$mirror" || fail "Cannot enter $mirror"
  [ "$(pwd -P)" = "$mirror" ] || fail "Refusing a symlinked build mirror."
  [ ! -e .git ] && [ ! -L .git ] || fail "Refusing to sync into a Git checkout."

  if [ "$1" = init ] && [ ! -e "$marker" ] && [ ! -L "$marker" ]; then
    entry=$(find . -mindepth 1 -print -quit) || fail "Cannot inspect $mirror"
    [ -z "$entry" ] || fail "Refusing to overwrite $mirror without $marker. See docs/development.md."
    (set -C; : > "$marker") || fail "Cannot mark $mirror"
  fi
  [ -f "$marker" ] && [ ! -L "$marker" ] || fail "Missing or invalid mirror marker."
  rsync -a --delete --exclude "/$marker" \
    --exclude node_modules --exclude .git --exclude .claude \
    --exclude .agents --exclude .codex --exclude .aws --exclude '.env*' \
    --exclude /src-tauri/licenses/application/Dependencies.txt \
    --exclude /src-tauri/licenses/application/Rust.html \
    --exclude build --exclude .svelte-kit --exclude src-tauri/target --exclude docs \
    "$src/" ./
)

sync_mirror init
if [ "${1-}" = --sync-only ]; then exit 0; fi

# Bring dependencies up to date (takes a few seconds when the lockfile is current).
# If the lockfile was updated, copy it back to the WSL side (the source of truth).
"$cmd" /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror && pnpm install'
rsync -a --chmod=F644 "$mirror/pnpm-lock.yaml" "$src/pnpm-lock.yaml"

# While dev runs, keep syncing WSL-side edits to the mirror (for vite HMR).
# Rust changes are synced but do not trigger an automatic rebuild, so re-run dev.sh.
(
  while sleep 2; do
    # A source file may disappear during rsync. Recheck the mirror and
    # retry on the next pass without stopping the development watcher.
    sync_mirror reuse || true
  done
) &
sync_loop=$!
trap 'kill "$sync_loop" 2>/dev/null || true' EXIT INT TERM

"$cmd" /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& pnpm tauri dev'
