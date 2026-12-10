# pxlspool — development notes

pxlspool is a Windows screen/app recorder (Tauri 2 + SvelteKit + Rust).
The repository lives in WSL, but all
builds and the app itself run on **Windows** through WSL interop. Do not use
Linux cargo/node for this project.

## Canonical build/dev commands (run from WSL)

Package manager is **pnpm** (the convention across neighboring repos).
pnpm cannot operate directly on the `\\wsl.localhost` UNC share — it silently
fails to create `node_modules/.bin` shims (verified on pnpm 10.30.1 and
11.11.0), and pnpm 11's store project registry breaks on junctions to UNC.
Builds therefore run in a **Windows-side build mirror**:

- Mirror: `C:\Development\tools\pxlspool` (same layout as the WSL repo).
- The WSL repo is the single source of truth. Never edit the mirror; it is
  overwritten by sync (`rsync -a --delete`, excluding `node_modules`, `.git`,
  `.claude`, `.agents`, `build`, `.svelte-kit`, `src-tauri/target`, `docs`).
- `CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target` keeps Rust build output
  out of the mirror (and preserves the build cache across mirror re-syncs).
  `CARGO_INCREMENTAL=0` is no longer needed — that was a 9P-share limitation.

Dev (syncs the mirror, installs deps, starts vite + builds and launches the
app; keeps re-syncing WSL edits every 2 s while running so vite HMR works):

```
./dev.sh
```

Rust changes are synced but do not trigger a rebuild of the running app —
quit the app and re-run `./dev.sh`.

Build gates (run before every commit; run against the mirror after a sync):

```
rsync -a --delete --exclude node_modules --exclude .git --exclude .claude --exclude .agents --exclude build --exclude .svelte-kit --exclude src-tauri/target --exclude docs "${REPO_ROOT:?Set REPO_ROOT to the WSL checkout}"/ /mnt/c/Development/tools/pxlspool/
cmd.exe /c 'cd /d C:\Development\tools\pxlspool\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe check'
cmd.exe /c 'cd /d C:\Development\tools\pxlspool\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe clippy -- -D warnings'
cmd.exe /c 'cd /d C:\Development\tools\pxlspool && pnpm check'
```

Release build:

```
cmd.exe /c 'cd /d C:\Development\tools\pxlspool && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& pnpm tauri build'
```

The build produces two binaries next to each other in the cargo target dir:
the GUI `pxlspool.exe` and the console `pxlspool-cli.exe` (built from
`src-tauri/src/bin/pxlspool-cli.rs`). `src-tauri/Cargo.toml` sets
`default-run = "pxlspool"` so `cargo run` still starts the GUI.

If cargo changes `src-tauri/Cargo.lock` in the mirror, copy it back to the
WSL repo (the repo is the source of truth, and the next sync would overwrite
the mirror's copy):

```
rsync -a /mnt/c/Development/tools/pxlspool/src-tauri/Cargo.lock "${REPO_ROOT:?Set REPO_ROOT to the WSL checkout}"/src-tauri/Cargo.lock
```

## Known interop constraints

- Toolchain: Windows-side `cargo` (`stable-x86_64-pc-windows-msvc`),
  `node.exe` / `pnpm` (11.x installed globally via npm). All reachable from
  WSL via interop.
- In bash, quote Windows command strings with **single quotes** — double
  quotes collapse `\\` to `\` and break UNC paths.
- pnpm on the UNC share is broken (no `.bin`, store registry EPERM) — that is
  why the mirror exists. npm does work over UNC, but pnpm is the repo
  convention.
- `pnpm-workspace.yaml` sets `nodeLinker: hoisted` and denies the esbuild
  build script (`allowBuilds: esbuild: false`); the esbuild binary comes from
  the `@esbuild/win32-x64` optional dependency, so the script is unnecessary.
- `vite.config.js` enables `usePolling` (a leftover 9P accommodation; it
  works on NTFS too, just less efficient). WSL symlinks (e.g. under
  `.claude/`, `.agents/`) are excluded from sync and the vite watcher.

## Sidecar binaries

`src-tauri/binaries/ffmpeg-x86_64-pc-windows-msvc.exe` is required to
build at all (`bundle.externalBin` in `tauri.conf.json` makes `tauri-build`
fail in `cargo check`/`clippy`/`build` when it is missing), not only for
lossless recording, and is not committed (~130MB). Use an **LGPL** build of
the FFmpeg 9.1 release branch so the app can be distributed without GPL
obligations: download `ffmpeg-n9.1-<version>-win64-lgpl-9.1.zip` from a dated
`autobuild-*` release at https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases
(formerly BtbN/FFmpeg-Builds) and place `bin/ffmpeg.exe` from the archive at
that path. pxlspool only needs ffmpeg-native components (Ut Video, FLAC,
rawvideo, MKV mux); the LGPL build was verified to include them
(`ffmpeg -encoders` shows `utvideo` and `flac`, `ffmpeg -L` reports LGPL v3).
Re-verify those two commands when switching builds, and follow the
replacement steps in `src-tauri/licenses/ffmpeg/NOTICE.txt`, which records the
bundled version, hashes, source revision and build origin.

## Vendored dependency: windows-capture

`windows-capture` 2.0.1 is vendored at `src-tauri/vendor/windows-capture`
and routed by `[patch.crates-io]` in `src-tauri/Cargo.toml`. The local
changes in `src/encoder.rs` are marked `// pxlspool patch:`. They give
each video sample a one-frame duration, limit keep-alive copies when the
video consumer stalls, and surface transcoder exits during recording.
To update windows-capture, copy the new
release's `Cargo.toml`, `LICENCE`, `README.md`, `src/` and `examples/` into
the vendor directory, re-apply the marked patch, keep `LICENCE`, and
re-verify MP4 recordings (pauses, steady motion, and encoder failure). While the patch entry
exists, do not run `cargo update -p windows-capture` expecting it to pick up
a registry version.

## Repository conventions

- `docs/` is intentionally untracked (kept out of git).
- Rust code: `cargo clippy -- -D warnings` must stay clean.
- Frontend: `pnpm check` (svelte-check) must stay clean.
