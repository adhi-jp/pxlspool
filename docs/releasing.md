# Building release packages

The [release workflow](../.github/workflows/release.yml) builds, checks and
publishes the packages. See [Automated Windows and Linux releases](../README.md#automated-windows-and-linux-releases)
for the version, tag and publishing steps. Use this page to build the packages
locally, or when changing dependencies, the bundle or the packaging tools.

## Linux x64

Use Ubuntu 24.04 with the Rust `rust-docs` component. After
[installing dependencies](development.md#linux-and-wslg), build from the
checkout root. Use an empty output directory.

```sh
export RUSTFLAGS="--remap-path-prefix=$HOME=. --remap-path-prefix=$PWD=."
pnpm tauri build --ci --no-bundle --target x86_64-unknown-linux-gnu -- --locked
bash tools/linux/package.sh /tmp/pxlspool-release
```

The archive contains both executables and Linux-specific notices. The
workflow tests the extracted archive with `tools/linux/test.sh` on a
dedicated Xvfb display. Run this test only in an isolated session with no
other pxlspool instance.

## Windows x64

[Sync the mirror, install dependencies](development.md#windows-run-from-wsl)
and place the [FFmpeg sidecar](development.md#ffmpeg-sidecar-for-windows) first. Install the
`rust-docs` component for the active Windows Rust toolchain so its standard
library notices are available. Then run this from WSL.

```
cmd.exe /d /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& set CARGO_ENCODED_RUSTFLAGS=--remap-path-prefix=%USERPROFILE%=.&& pnpm tauri build --target x86_64-pc-windows-msvc'
```

Use the full command for packaging. A standalone rebundle can reuse old files.
The installers are in `%LOCALAPPDATA%\pxlspool-target\x86_64-pc-windows-msvc\release\bundle`.
Reserve this target-specific release directory for packaging. The MSI bundler
can pick up old DLLs such as `pxlspool_lib.dll` left by other builds.

The command assumes the default Cargo home and sets one Rust flag to keep
the Windows profile path out of Rust source locations. If you use a custom
Cargo home or other Rust flags, adjust the mapping and preserve any required
flags.

Before sharing the installers, check the following.

- Both packages contain the files in [Distribution notes](../README.md#distribution-notes)
  and no unexpected DLLs.
- The packaged executables contain no local paths.

## Notices

The Windows build settings and bundled files are in `src-tauri/tauri.windows.conf.json`.
After the client build, the Windows release command runs `node scripts/notices.mjs`
in the mirror. It checks locked Windows x64 crates and browser modules and
generates `Dependencies.txt` and `Rust.html` under `src-tauri/licenses/application`.
It also verifies the FFmpeg binary, corresponding source archive, notices and
build inputs against the sidecar manifest, and stops the build if any are
missing or do not match.

Inspect the generated files when changing dependencies, features or targets.
Check [SOURCES.txt](../src-tauri/licenses/application/SOURCES.txt) and refresh
the SDK, installer and supplemental texts when upgrading the tools.
