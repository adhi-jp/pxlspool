# pixelspool — development notes

pixelspool is a Windows screen/app recorder (Tauri 2 + SvelteKit + Rust).
The repository lives in WSL, but all
builds and the app itself run on **Windows** through WSL interop. Do not use
Linux cargo/node for this project.

## Canonical build/dev commands (run from WSL)

The repo is reached from Windows via the UNC path
`\\wsl.localhost\DISTRO\path\to\pixelspool`. `cmd.exe`
cannot use a UNC path as a working directory, so every command uses `pushd`,
which maps a temporary drive letter automatically.

Two environment variables are required:

- `CARGO_INCREMENTAL=0` — incremental compilation lock files fail on the
  `\\wsl.localhost` 9P share ("function incorrect", os error -2147024895).
- `CARGO_TARGET_DIR=%LOCALAPPDATA%\pixelspool-target` — keeps Rust build
  output on the Windows filesystem (much faster than the 9P share and avoids
  further lock issues).

Dev (starts vite + builds and launches the app):

```
cmd.exe /c 'pushd \\wsl.localhost\DISTRO\path\to\pixelspool && set CARGO_INCREMENTAL=0&& set CARGO_TARGET_DIR=%LOCALAPPDATA%\pixelspool-target&& npm.cmd run tauri dev'
```

Build gates (run before every commit):

```
cmd.exe /c 'pushd \\wsl.localhost\DISTRO\path\to\pixelspool\src-tauri && set CARGO_INCREMENTAL=0&& set CARGO_TARGET_DIR=%LOCALAPPDATA%\pixelspool-target&& cargo.exe check'
cmd.exe /c 'pushd \\wsl.localhost\DISTRO\path\to\pixelspool\src-tauri && set CARGO_INCREMENTAL=0&& set CARGO_TARGET_DIR=%LOCALAPPDATA%\pixelspool-target&& cargo.exe clippy -- -D warnings'
cmd.exe /c 'pushd \\wsl.localhost\DISTRO\path\to\pixelspool && npm.cmd run check'
```

Release build:

```
cmd.exe /c 'pushd \\wsl.localhost\DISTRO\path\to\pixelspool && set CARGO_INCREMENTAL=0&& set CARGO_TARGET_DIR=%LOCALAPPDATA%\pixelspool-target&& npm.cmd run tauri build'
```

## Known interop constraints

- Toolchain: Windows-side `cargo` (`stable-x86_64-pc-windows-msvc`),
  `node.exe` / `npm.cmd`. All reachable from WSL via interop.
- In bash, quote Windows command strings with **single quotes** — double
  quotes collapse `\\` to `\` and break UNC paths.
- Node's `fs.watch` fails with `EISDIR` on the 9P share, so
  `vite.config.js` enables `usePolling`. WSL symlinks (e.g. under
  `.claude/`, `.agents/`) are unreadable from Windows; those directories are
  excluded from the vite watcher.
- npm 12 blocks postinstall scripts by default (`install-scripts` warning
  for esbuild). The platform binaries are installed as optional
  dependencies, so this is harmless.
- `tauri dev`'s src-tauri file watcher does not receive change events over
  the 9P share, so editing Rust code does NOT trigger a rebuild/restart of
  the running app. After changing Rust sources, quit and relaunch
  `npm run tauri dev` (vite's frontend watcher works because it polls).

## Sidecar binaries

`src-tauri/binaries/ffmpeg-x86_64-pc-windows-msvc.exe` is required for
lossless recording but is not committed (~100MB). Use an **LGPL** build so
the app can be distributed without GPL obligations: download
`ffmpeg-master-latest-win64-lgpl.zip` from
https://github.com/BtbN/FFmpeg-Builds/releases and place `bin/ffmpeg.exe`
from the archive at that path. pixelspool only needs ffmpeg-native
components (Ut Video, FLAC, rawvideo, MKV mux); the BtbN LGPL build was
verified to include them (`ffmpeg -encoders` shows `utvideo` and `flac`,
`ffmpeg -L` reports LGPL v3). Re-verify those two commands if switching
to a different build. When packaging for distribution, bundle ffmpeg's
LGPL license text and a pointer to its source (the BtbN release page
links it).

## Repository conventions

- `docs/` is intentionally untracked (kept out of git).
- Rust code: `cargo clippy -- -D warnings` must stay clean.
- Frontend: `npm run check` (svelte-check) must stay clean.
