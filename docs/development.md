# Development

pxlspool is built with TAURI® 2, SvelteKit and Rust.
TAURI is a trademark of The Tauri Programme within the Commons Conservancy.

Use pnpm on both platforms. Keep the source checkout on a Linux file system,
including in WSL.

- For Linux and WSLg use Linux Cargo, Node.js and pnpm in the checkout.
- For Windows use the [Windows mirror](#windows-run-from-wsl) and Windows tools
  through WSL interop.
- To package or publish a release, see [Building and publishing releases](releasing.md).

## Linux and WSLg

Install Rust, Node.js, pnpm and the
[Linux prerequisites for Tauri](https://v2.tauri.app/start/prerequisites/),
including GTK 3 and WebKitGTK 4.1 development files. Linux builds use the system
FFmpeg described in the [recording requirements](../README.md#linux-recording-requirements).
Run the development server and GUI from the checkout root in a graphical
session with `DISPLAY` set.

```sh
pnpm install --frozen-lockfile
pnpm tauri dev
```

To build the app and the CLI without the development server, run the following
from the same directory and start the app.

```sh
pnpm tauri build --debug --no-bundle
./src-tauri/target/debug/pxlspool
```

The debug CLI is `./src-tauri/target/debug/pxlspool-cli`. Keep it next to
`pxlspool`, because it starts the app from its own folder.

For Linux verification, run the following from the same directory. The tests
marked as ignored need their own Xvfb display (`xvfb` and `xauth`) because
they create windows, send input or start an app.

```sh
pnpm check
pnpm build
(
  cd src-tauri &&
  cargo check --locked &&
  cargo clippy --locked -- -D warnings &&
  cargo test --locked &&
  xvfb-run -a cargo test --locked --lib x11_region_guide_pixels_input_and_removal -- --ignored &&
  xvfb-run -a cargo test --locked --lib a_reused_xid_cannot_revive_a_closed_window_handle -- --ignored &&
  xvfb-run -a -s '-screen 0 1280x1024x24 -noreset' cargo test --locked --lib input_log::linux -- --ignored --test-threads=1 &&
  xvfb-run -a cargo test --locked --lib update::tests::http -- --ignored
)
pnpm tauri build --debug --no-bundle
```

For a recording check, use a dedicated visible X11 test window with known
content. Follow the Linux [CLI example](../README.md#typical-workflow) from the
checkout root with `CLI=./src-tauri/target/debug/pxlspool-cli`, then check
the streams with `ffprobe` and inspect decoded frames. WSLg and other
XWayland sessions support X11 client windows only, so test monitor and
region capture in a native X11 session. Set `GDK_BACKEND=x11` when launching
a GTK target that would otherwise use native Wayland. Hotkeys depend on X11
key delivery and cannot be relied on while a Windows or native Wayland app
has focus.

## Windows (run from WSL)

The following commands build and test the **Windows** edition in a
**Windows-side build mirror**. Linux and Windows installs cannot share one
`node_modules`, and on the `\\wsl.localhost` share Vite's file watcher fails
and frontend builds are much slower.

- Mirror: `%LOCALAPPDATA%\pxlspool-mirror` (same layout as the WSL repo).
- The WSL repo is the single source of truth. **The mirror is disposable.**
  Sync uses `rsync --delete` and overwrites local edits. Never put a checkout
  or unrelated files there. See `tools/windows/dev.sh` for exclusions.
- Sync refuses a non-empty mirror without the `.pxlspool-build-mirror` marker.
  Create the marker by hand only after checking that the directory is a
  dedicated, disposable copy.
- `CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target` keeps Rust build output
  out of the mirror and preserves the build cache across syncs. A `set` inside
  `cmd.exe /c` applies only to that command and its child processes. Set the
  variable again in the shell you use to [stage a release](releasing.md#update-archive).
- In bash, quote Windows command strings with **single quotes**. Double
  quotes collapse `\\` to `\` and break UNC paths.

Before the first sync, install `rsync` in WSL, set up the
[Windows prerequisites for Tauri](https://v2.tauri.app/start/prerequisites/)
(C++ Build Tools and Windows SDK, WebView2, Rust MSVC), and install Windows
Node.js and pnpm (tested with Node 24 and pnpm 12). Place the FFmpeg
sidecar as described in [FFmpeg sidecar for Windows](#ffmpeg-sidecar-for-windows). Run the following from the WSL checkout root.

Dev (syncs the mirror, installs deps, starts vite + builds and launches the
app; keeps re-syncing WSL edits every 2 s while running so vite HMR works):

```
tools/windows/dev.sh
```

Rust changes are synced but do not trigger a rebuild of the running app —
quit the app and re-run `tools/windows/dev.sh`.

Build gates (run before every commit; run against the mirror after a sync):

```
tools/windows/dev.sh --sync-only
cmd.exe /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror && pnpm install --frozen-lockfile'
cmd.exe /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe check'
cmd.exe /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe clippy -- -D warnings'
cmd.exe /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror && pnpm check'
```

Tests (after the same sync and install):

```
cmd.exe /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe test --locked'
cmd.exe /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror && pnpm test:ui'
```

The browser tests (`pnpm test:ui`) use Node and Microsoft Edge on Windows, and
mock the actual recording. If Edge is not in its standard location, set
`EDGE_PATH` to the path of its executable.

On Windows 11, check the region outline's physical coordinates and capture
exclusion using a hidden window. This test does not capture the desktop.

```
cmd.exe /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe test --locked --lib recording_stroke_is_one_physical_pixel_and_excluded_before_showing -- --ignored --nocapture'
```

After changing Windows capture or encoding, also run the ignored tests on
an interactive Windows desktop with H.264 and HEVC encoders and the FFmpeg
sidecar. They encode synthetic frames and record a test window as it is
resized, minimized and restored. Use a separate desktop session for the
window test so it does not interrupt other work. Use a debug build and
run the tests one at a time because they inject failures into the capture
and encoder APIs.

```
cmd.exe /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror\src-tauri && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& cargo.exe test --locked --lib -- --ignored --test-threads=1 --nocapture'
```

When changing Windows MP4 or audio handling, record the same moving frame
counter at 60 fps with H.264 and HEVC. Use a test window and an isolated
audio device. Compare these runs on the same machine.

- Turn off **Record system audio**.
- Turn it on with nothing playing.
- Leave it on and start and stop a test tone during the recording.

Decode the video and compare how often the counter advances. Watch for
longer freezes during silence, including after the tone stops. Frame counts
and timestamps alone can look normal when the images repeat.

After updating windows-core, Tauri, Wry or windows-capture, also test
repeated recordings in one process. Start with an MP4 with audio, then
record without audio, then with audio again. Check that each file closes
and plays. Run this sequence once from a fresh GUI and once from the CLI
with the GUI closed. For the CLI run, let each recording reach its
`--max-duration` and use `status` to check that it ended. Start the next
recording within 60 seconds. A `stop` command would exit the CLI-only app.
The first WinRT support check runs before the capture and audio threads
start. If only a short-lived thread keeps COM initialized
during that check, a cached WinRT factory can outlive its module. Watch
for a crash at the next start or while closing the previous file.

If cargo changes `src-tauri/Cargo.lock` in the mirror, copy it back to the
WSL repo, or the next sync overwrites it:

```
local_app_data=$(cmd.exe /u /d /c 'echo %LOCALAPPDATA%' 2>/dev/null | iconv -f UTF-16LE -t UTF-8 | tr -d '\r')
rsync -a --chmod=F644 "$(wslpath -u "$local_app_data")/pxlspool-mirror/src-tauri/Cargo.lock" ./src-tauri/Cargo.lock
```

## FFmpeg sidecar for Windows

The Windows build needs the x64 FFmpeg sidecar and its notices even for
`cargo check`. Get the `ffmpeg-windows-x64` artifact from a trusted,
successful **Build and release Windows and Linux** run on `main`, or run
**Build Windows FFmpeg** manually for just the sidecar. Extract its contents
directly into `src-tauri/binaries/` in WSL. You can also
[build it locally](../tools/ffmpeg/README.md).

Check the artifact against your checkout before syncing the mirror.

```sh
sha256sum -c src-tauri/binaries/ffmpeg.sha256
```

Keep the complete artifact there, including `ffmpeg-source.zip`. Reuse it
while the checksums match. Run `node tools/ffmpeg/test.mjs` in the Windows
mirror to exercise the sidecar directly.

## Trying an automatic update

Debug builds and builds with an empty `plugins.updater.pubkey` never look for
updates. To try one, build two release versions with a configuration overlay that
sets a throwaway key and a local server. Do not commit the overlay or the key.

This example uses Linux and needs `jq`. Run the two `export` commands from
[Linux x64](releasing.md#linux-x64) in Bash at the checkout root, then run
the example in that shell. The old overlay sets the version used by the
updater to 0.0.1, so the version of the checkout is newer.

`pxlspool --version` reports Cargo's package version, which the overlay leaves
unchanged. The updater checks that this command exits successfully before it
exchanges files. The command exits before reading settings, serving CLI
requests or opening a window. Launch the app normally to check GUI startup.

```sh
work=$(mktemp -d)
pnpm tauri signer generate --ci -w "$work/test.key"
jq -n --arg key "$(cat "$work/test.key.pub")" '{plugins: {updater: {
  pubkey: $key, endpoints: ["http://127.0.0.1:8765/latest.json"],
  dangerousInsecureTransportProtocol: true}}}' > "$work/new.json"
jq '.version = "0.0.1"' "$work/new.json" > "$work/old.json"
for build in old new; do
  pnpm tauri build --ci --no-bundle --target x86_64-unknown-linux-gnu --config "$work/$build.json" -- --locked
  bash tools/linux/package.sh "$work/$build"
done
```

Sign the new archive, write `latest.json` and serve both.

```sh
pnpm tauri signer sign -f "$work/test.key" -p "" "$work/new/"pxlspool-*-linux-x64.tar.gz
cd "$work/new"
archive=$(ls pxlspool-*-linux-x64.tar.gz)
version=${archive#pxlspool-}
jq -n --arg version "${version%-linux-x64.tar.gz}" --arg url "http://127.0.0.1:8765/$archive" \
  --arg signature "$(cat "$archive.sig")" \
  '{version: $version, platforms: {"linux-x86_64": {url: $url, signature: $signature}}}' > latest.json
python3 -m http.server 8765 --bind 127.0.0.1
```

Close every other pxlspool. In a second terminal, extract the archive from
`old` in an empty folder. Set `XDG_CONFIG_HOME` to a fresh directory and
start the extracted app. Select "Update ready" when it appears
in the title bar, then choose "Restart now". Compare `sha256sum` of the installed
`pxlspool` with that of the executable extracted separately from the new
archive. The hashes should match.

On Windows, pass the overlays to the [release build](releasing.md#windows-x64)
and build each version into its own target directory. Stage the newer build's
[update archive](releasing.md#update-archive) on a clean disposable machine.
Copy `pxlspool-<version>-windows-x64-update.tar.gz` out of `release-prep`
before discarding the machine. Sign that archive with the test key.
In `latest.json`, set `version` to the version from `package.json`. Use the
Windows archive's URL and signature under `platforms.windows-x86_64`.

Use a separate Windows Sandbox session with Python 3 and the WebView2
Runtime. Copy only the archive and `latest.json` into an empty directory
and run `python -m http.server 8765 --bind 127.0.0.1` there. Install the
old setup EXE in that session and open the app. After "Restart now",
use `Get-FileHash` to compare the installed `pxlspool.exe` with the one
extracted separately from the new update archive.

## Vendored dependency: windows-capture

`windows-capture` 2.0.1 is vendored at `src-tauri/vendor/windows-capture`
and routed by `[patch.crates-io]` in `src-tauri/Cargo.toml`. Every local
change is marked `// pxlspool patch:`.

To update it, copy the new release's `Cargo.toml`, `LICENCE`, `README.md`,
`src/` and `examples/` into the vendor directory, re-apply the marked
patches, keep `LICENCE`, and re-verify MP4 recordings (pauses, steady motion,
colors, encoder failure, and the absence of an audio track in audio-off MP4s).
While the patch entry exists, do not run `cargo update -p windows-capture`
expecting it to pick up a registry version.
