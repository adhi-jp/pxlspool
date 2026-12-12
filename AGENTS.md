# pxlspool — development notes

pxlspool is a Windows screen/app recorder (TAURI® 2 + SvelteKit + Rust).
Keep the checkout on the WSL file system. All
builds and the app itself run on **Windows** through WSL interop. Do not use
Linux cargo/node for this project.

## Canonical build/dev commands (run from WSL)

Package manager is **pnpm** (the convention across neighboring repos).
pnpm cannot operate directly on the `\\wsl.localhost` UNC share — it silently
fails to create `node_modules/.bin` shims (verified on pnpm 10.30.1 and
11.11.0), and pnpm 11's store project registry breaks on junctions to UNC.
Builds therefore run in a **Windows-side build mirror**:

- Mirror: `C:\Development\tools\pxlspool` (same layout as the WSL repo).
- The WSL repo is the single source of truth. **The mirror is disposable.**
  Sync uses `rsync --delete` and overwrites local edits. Never put a checkout
  or unrelated files there. See `dev.sh` for exclusions.
- The first sync marks an empty mirror with `.pxlspool-build-mirror`.
  For a mirror created by an older version, inspect its contents first.
  Only if it is already a dedicated, disposable copy, run
  `touch /mnt/c/Development/tools/pxlspool/.pxlspool-build-mirror` once.
  Never mark a checkout or a directory containing work you need to keep.
- `CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target` keeps Rust build output
  out of the mirror (and preserves the build cache across mirror re-syncs).
  `CARGO_INCREMENTAL=0` is no longer needed — that was a 9P-share limitation.

Before the first sync, install `rsync` in WSL, set up the
[Windows prerequisites for Tauri](https://v2.tauri.app/start/prerequisites/)
(C++ Build Tools and Windows SDK, WebView2, Rust MSVC), and install Windows
Node.js and pnpm (tested with Node 24 and pnpm 12). Place the FFmpeg
sidecar as described below. Run the following from the WSL checkout root.

Dev (syncs the mirror, installs deps, starts vite + builds and launches the
app; keeps re-syncing WSL edits every 2 s while running so vite HMR works):

```
./dev.sh
```

Rust changes are synced but do not trigger a rebuild of the running app —
quit the app and re-run `./dev.sh`.

Build gates (run before every commit; run against the mirror after a sync):

```
./dev.sh --sync-only
cmd.exe /c 'cd /d C:\Development\tools\pxlspool && pnpm install --frozen-lockfile'
cmd.exe /c 'cd /d C:\Development\tools\pxlspool\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe check'
cmd.exe /c 'cd /d C:\Development\tools\pxlspool\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe clippy -- -D warnings'
cmd.exe /c 'cd /d C:\Development\tools\pxlspool && pnpm check'
```

Tests (after the same sync and install):

```
cmd.exe /c 'cd /d C:\Development\tools\pxlspool\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe test --locked'
cmd.exe /c 'cd /d C:\Development\tools\pxlspool && pnpm test:ui'
```

Release build (Windows x64, after the same sync and install):

```
cmd.exe /d /c 'cd /d C:\Development\tools\pxlspool && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& set CARGO_ENCODED_RUSTFLAGS=--remap-path-prefix=%USERPROFILE%=.&& pnpm tauri build --target x86_64-pc-windows-msvc'
```

Use `%LOCALAPPDATA%\pxlspool-target\x86_64-pc-windows-msvc\release\bundle`
for installers. Reserve this target-specific release directory for packaging.
The MSI bundler can pick up old DLLs such as `pxlspool_lib.dll` left by other
builds. Inspect both packages for the files in [Distribution notes](README.md#distribution-notes)
and unexpected DLLs before publishing.

The release command builds the client, then runs `node scripts/notices.mjs`
in the mirror. Use the full command for packaging. A standalone rebundle
can reuse old files. Install the `rust-docs` component for the active Windows
Rust toolchain so its standard library notices are available. The script
checks locked Windows x64 crates and browser modules and generates
`licenses/application/Dependencies.txt` and `Rust.html` under `src-tauri`.
Inspect the generated files when changing dependencies, features or targets.
Check [SOURCES.txt](src-tauri/licenses/application/SOURCES.txt) and refresh
the SDK, installer and supplemental texts when upgrading the tools.
Build success does not clear the FFmpeg redistribution checks.

The command assumes the default Cargo home and sets one Rust flag to keep
the Windows profile path out of Rust source locations. If you use a custom
Cargo home or other Rust flags, adjust the mapping and preserve any required
flags. Check the packaged executables for local paths after building.

The build produces two binaries next to each other in the cargo target dir:
the GUI `pxlspool.exe` and the console `pxlspool-cli.exe` (built from
`src-tauri/src/bin/pxlspool-cli.rs`). `src-tauri/Cargo.toml` sets
`default-run = "pxlspool"` so `cargo run` still starts the GUI.

If cargo changes `src-tauri/Cargo.lock` in the mirror, copy it back to the
WSL repo (the repo is the source of truth, and the next sync would overwrite
the mirror's copy):

```
rsync -a --chmod=F644 /mnt/c/Development/tools/pxlspool/src-tauri/Cargo.lock ./src-tauri/Cargo.lock
```

## Known interop constraints

- Toolchain: Windows-side `cargo` (`stable-x86_64-pc-windows-msvc`),
  `node.exe` / `pnpm` (12.x). All reachable from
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
lossless recording, and is not committed (~130 MB). For the reviewed build:

1. Download the Windows x64 LGPL archive named in
   [NOTICE.txt](src-tauri/licenses/ffmpeg/NOTICE.txt) from the dated release
   linked there. The release's source archives contain build recipes.
2. Compare the archive's SHA-256 with the notice. Extract `bin/ffmpeg.exe`
   and place it in the WSL checkout at the path above, creating
   `src-tauri/binaries/` if needed.
3. Run `sha256sum src-tauri/binaries/ffmpeg-x86_64-pc-windows-msvc.exe`.
   Compare it with the **executable** hash in the notice before syncing.

If that archive is unavailable or you change builds, use a Windows x64 LGPL
build of FFmpeg 9.1. Follow the replacement checks in the notice, including
`-L`, `-encoders` (Ut Video and FLAC), and updated provenance. See the
[distribution notes](README.md#distribution-notes) before sharing binaries.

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

TAURI is a trademark of The Tauri Programme within the Commons Conservancy.
