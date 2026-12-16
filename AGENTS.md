# pxlspool — development notes

pxlspool is a screen and app recorder for Windows and Linux
(TAURI® 2 + SvelteKit + Rust). Use pnpm on both platforms. Keep the source
checkout on a Linux file system, including in WSL.

- For Linux and WSLg use Linux Cargo, Node.js and pnpm in the checkout.
- For Windows use the [Windows mirror](#canonical-builddev-commands-run-from-wsl)
  and Windows tools through WSL interop. The Windows FFmpeg sidecar is
  cross-compiled on Linux.

## Native Linux and WSLg

Install Rust, Node.js, pnpm and the
[Linux prerequisites for Tauri](https://v2.tauri.app/start/prerequisites/)
including GTK 3 and WebKitGTK 4.1 development files. Use a graphical session
with `DISPLAY` set. Linux uses the system `ffmpeg` on `PATH`. See the
[Linux recording requirements](README.md#linux-recording-requirements)
for the required devices and encoders. Windows resources and the notices
hook are scoped to `src-tauri/tauri.windows.conf.json`.

Run the development server and GUI from the checkout root.

```sh
pnpm install --frozen-lockfile
pnpm tauri dev
```

For Linux verification, run the following from the same directory after
installing dependencies. The browser fixture (`pnpm test:ui`) uses Edge
in the Windows mirror.

```sh
pnpm check
pnpm build
(
  cd src-tauri &&
  cargo check --locked &&
  cargo clippy --locked -- -D warnings &&
  cargo test --locked &&
  cargo build --locked
)
pnpm tauri build --debug --no-bundle
```

The Tauri build embeds the frontend. By default the Linux executables are
`src-tauri/target/debug/pxlspool` and `src-tauri/target/debug/pxlspool-cli`.
Keep them together for CLI startup. There is no Linux installer.

For [Linux x64 releases](README.md#download-the-linux-release), use Ubuntu
24.04 with the Rust `rust-docs` component. After installing dependencies,
build from the checkout root. Use an empty output directory.

```sh
export RUSTFLAGS="--remap-path-prefix=$HOME=. --remap-path-prefix=$PWD=."
pnpm tauri build --ci --no-bundle --target x86_64-unknown-linux-gnu -- --locked
bash tools/linux/package.sh /tmp/pxlspool-release
```

The archive contains both executables and Linux-specific notices. The
[release workflow](.github/workflows/release.yml) tests the extracted
archive with `tools/linux/test.sh` on a dedicated Xvfb display. Run this
test only in an isolated session with no other pxlspool instance.

The Linux `hwnd` is a numeric handle from the running GUI. X11 can reuse
an ID after a window closes. To check that an old handle stays invalid
when this happens, run the display-dependent test with Xvfb and xauth.

```sh
(cd src-tauri && xvfb-run -a cargo test --locked --lib a_reused_xid_cannot_revive_a_closed_window_handle -- --ignored)
```

Run the input capture tests on their own Xvfb display. They use XTEST to
move the pointer and click while another client has a pointer grab, and to
type and hold keys while focus moves between a test window, its dialog and
another window.

```sh
(cd src-tauri && xvfb-run -a cargo test --locked --offline --lib input_log::linux -- --ignored)
```

For a recording check, use a dedicated visible X11 test window with known
content. Follow the [CLI example](README.md#typical-workflow), then check
the streams with `ffprobe` and inspect decoded frames. A native X11 session
also supports monitor and region capture. WSLg and other XWayland sessions
support X11 client windows only. Set `GDK_BACKEND=x11` when launching a GTK
target that would otherwise use native Wayland. Use the Windows build to
record the Windows desktop. Hotkeys depend on X11 key delivery and cannot
be relied on while a Windows or native Wayland app has focus.

## Canonical build/dev commands (run from WSL)

The following commands build and test the **Windows** edition.
Windows pnpm cannot operate directly on the `\\wsl.localhost` UNC share — it silently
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
The same step verifies the FFmpeg binary, corresponding source archive,
notices and build inputs against the sidecar manifest.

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

The Windows build needs the x64 FFmpeg sidecar and its notices even for
`cargo check`. Get the `ffmpeg-windows-x64` artifact from a trusted,
successful **Build and release Windows and Linux** run on `main`, or run
**Build Windows FFmpeg** manually for just the sidecar. Extract its contents
directly into `src-tauri/binaries/` in WSL. Before the first workflow run,
use the [local build instructions](tools/ffmpeg/README.md).

Check the artifact against your checkout before syncing the mirror.

```sh
sha256sum -c src-tauri/binaries/ffmpeg.sha256
```

Keep the complete artifact there, including `ffmpeg-source.zip`. Reuse it
while the checksums match. The Tauri release build rejects missing or
mismatched inputs. Run `node tools/ffmpeg/test.mjs` in the Windows mirror
to exercise the sidecar directly. See the [distribution notes](README.md#distribution-notes)
before sharing installers.

## Vendored dependency: windows-capture

`windows-capture` 2.0.1 is vendored at `src-tauri/vendor/windows-capture`
and routed by `[patch.crates-io]` in `src-tauri/Cargo.toml`. The local
changes in `src/encoder.rs` and `src/graphics_capture_api.rs` are marked
`// pxlspool patch:`. They give
each video sample a one-frame duration, limit keep-alive copies when the
video consumer stalls, and surface transcoder exits during recording.
They also request limited-range BT.709 output metadata for H.264 and HEVC
and use two capture buffers to reduce skipped refreshes.
To update windows-capture, copy the new
release's `Cargo.toml`, `LICENCE`, `README.md`, `src/` and `examples/` into
the vendor directory, re-apply the marked patches, keep `LICENCE`, and
re-verify MP4 recordings (pauses, steady motion, and encoder failure). While the patch entry
exists, do not run `cargo update -p windows-capture` expecting it to pick up
a registry version.

## Repository conventions

- `docs/` is intentionally untracked (kept out of git).
- Rust code: `cargo clippy -- -D warnings` must stay clean.
- Frontend: `pnpm check` (svelte-check) must stay clean.

TAURI is a trademark of The Tauri Programme within the Commons Conservancy.
