#!/bin/sh
# pixelspool dev launch script (run from WSL: ./dev.sh)
#
# The repository on the WSL side (this directory) is the source of truth. Builds and runs
# happen on Windows, but pnpm cannot create node_modules/.bin on the \\wsl.localhost UNC share
# (verified with both pnpm 10.x and 11.x), so this syncs to the C:\Development\tools\pixelspool
# build mirror first, then starts pnpm tauri dev.
# Do not edit files in the mirror (sync overwrites them).
#
# CARGO_TARGET_DIR is %LOCALAPPDATA%\pixelspool-target (local NTFS).
# This preserves the build cache and keeps the mirror sync light.
set -eu
src=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
mirror=/mnt/c/Development/tools/pixelspool

sync_mirror() {
  rsync -a --delete \
    --exclude node_modules --exclude .git --exclude .claude \
    --exclude .agents --exclude build --exclude .svelte-kit \
    --exclude src-tauri/target --exclude docs \
    "$src/" "$mirror/"
}

mkdir -p "$mirror"
sync_mirror

# Bring dependencies up to date (takes a few seconds when the lockfile is current).
# If the lockfile was updated, copy it back to the WSL side (the source of truth).
/mnt/c/Windows/System32/cmd.exe /c 'cd /d C:\Development\tools\pixelspool && pnpm install'
rsync -a "$mirror/pnpm-lock.yaml" "$src/pnpm-lock.yaml"

# While dev runs, keep syncing WSL-side edits to the mirror (for vite HMR).
# Rust changes are synced but do not trigger an automatic rebuild, so re-run dev.sh.
(
  while sleep 2; do
    sync_mirror || true
  done
) &
sync_loop=$!
trap 'kill "$sync_loop" 2>/dev/null || true' EXIT INT TERM

/mnt/c/Windows/System32/cmd.exe /c 'cd /d C:\Development\tools\pixelspool && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pixelspool-target&& pnpm tauri dev'
