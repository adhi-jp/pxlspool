# Building and publishing releases

The [release workflow](../.github/workflows/release.yml) builds, checks and
publishes the packages. To release a version, follow [Publishing a release](#publishing-a-release).
The other sections are for building the packages locally, and for changes to the
signing key, dependencies, the bundle or the packaging tools. To pass on the
packages yourself, see [Redistributing binaries](#redistributing-binaries).

## Publishing a release

[Build and release Windows and Linux](../.github/workflows/release.yml) runs on every
push to `main`, except when only Markdown files or `.vscode/` change.
You can also run it manually on `main`. Both paths build
and test the app and [Windows FFmpeg sidecar](../tools/ffmpeg/README.md), verify
both installers and the extracted Linux archive, and save a `release-prep`
artifact without publishing.

**Pushing a new stable tag such as `v0.5.0` publishes a GitHub Release
automatically after all checks pass.** If one fails, nothing is published.
Restrict who can create `v*` tags and block tag updates and deletions in the
repository rulesets. Only the publish job requests `contents: write`.

1. Match the version in `package.json`, `src-tauri/tauri.conf.json`,
   `src-tauri/Cargo.toml` and the pxlspool entry in `src-tauri/Cargo.lock`.
   Update the release link, archive name and directory name in the
   [Linux install instructions](../README.md#linux-x64) to match.
2. Draft English release notes from the changes since the previous release.
   Summarize what users gain, explain changes that affect existing workflows,
   and use the README at the release commit to check the details.
3. Push to `main` and confirm that the `validate` job of that run has passed.
   It checks the versions and is the first job to finish. If the push skipped
   the workflow, run it manually while `main` points to that commit.
4. Tag that commit and push just the new tag right away.
   For example, use `git tag -a v0.5.0 <commit> -m "pxlspool 0.5.0"`
   followed by `git push origin refs/tags/v0.5.0`.

The tag run builds, tests and publishes the packages. You do not have to wait
for the rest of the run on `main`. A tag run that fails because of the code
uses up that version number, because the tag cannot be moved.

Optionally, try the packages before they are published. Before you tag the
commit, wait until its run on `main` has passed. If the push skipped the
workflow, this is the run you started manually. Download and extract its
`release-prep` artifact (the five downloads and `SHA256SUMS`) and
[check those packages](#checking-the-packages). The tag run builds the packages
anew, so check the published files after publication in any case.

A tag run needs the [signing key for updates](#signing-key-for-updates).
Without its public half in `src-tauri/tauri.conf.json` or its secret half in the
environment `release` on GitHub, the run stops and publishes nothing.

The tag must be `vMAJOR.MINOR.PATCH` and point to a commit on `main`'s
history. The workflow stops if a draft or release already exists for the tag.
If a failed upload left an incomplete draft, review and discard that draft
before retrying the failed job. Use a new version to correct packages after
publication or to fix code that failed a tag run, since the tag cannot be moved.

The tag run rebuilds and verifies the packages, publishes the fixed download
paragraph with GitHub's generated notes, and uploads seven files.
Releases after `v0.1.1` use hyphens in the download names.

- Windows installers — `pxlspool-<version>-windows-x64.exe` and `pxlspool-<version>-windows-x64.msi`
- Linux archive — `pxlspool-<version>-linux-x64.tar.gz`, which extracts to `pxlspool-<version>-linux-x64/`.
  Automatic updates on Linux use the same archive.
- Windows update archive — `pxlspool-<version>-windows-x64-update.tar.gz` with the files of a setup EXE installation.
  Only the app's automatic updates use it.
- FFmpeg source — `ffmpeg-source.zip`
- Checksums of these five files — `SHA256SUMS`
- Update information — `latest.json`, which names the version and holds the download
  addresses and signatures of the two archives for the app's update check

After the tag run publishes the release, add the English notes to its body.
Keep the original download paragraph under `## Downloads`, preserve any
existing human-written notes, and leave the generated compare link on the last
line. Use `gh release edit <tag> --notes-file <file>` to update the body.

Before calling the release complete, open it and check the title
(`pxlspool <tag>`), the tag, the seven uploaded files listed above, and the
published notes and links.

Download the seven published files from that tag and
[check these packages](#checking-the-packages), even if you tried the ones from
`main` before.

### Checking the packages

Run `sha256sum --check --strict SHA256SUMS` in the download directory on
Linux. All five files must pass.

- Install the setup EXE and the MSI in separate clean Windows Sandbox
  sessions. The MSI can reuse the setup EXE installation folder under the
  same account. Open pxlspool and check that the main window responds.
- In a disposable Ubuntu 24.04 X11 session, install the
  [runtime dependencies](../README.md#linux-x64), extract the Linux archive
  into an empty folder and run `./pxlspool` in the extracted directory.
  Check that the main window responds.

For each installation, quit the app completely. From its directory run
`.\pxlspool-cli.exe list monitors` (PowerShell) or
`./pxlspool-cli list monitors` (Linux). Check that it exits with code 0 and
returns `"ok":true` and a monitor list. Run the same CLI with `quit`.

After publication, also check the update from the previous release if it
supports automatic updates. In fresh sessions, open the previous Windows
setup EXE installation and the previous Linux archive installation. Wait for
each to report the new version is ready. Quit, run the same `list monitors`
check with the installed CLI, then open the app and check the window and
installed version.

## Linux x64

Use Ubuntu 24.04. After [installing dependencies](development.md#linux-and-wslg),
build from the checkout root in Bash. Use an absolute Cargo target path and an
empty output directory for the archive.

```sh
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/src-tauri/target}"
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$HOME=."$'\x1f'"--remap-path-prefix=$PWD=."$'\x1f'"--remap-path-prefix=$CARGO_TARGET_DIR=./target"
pnpm tauri build --ci --no-bundle --target x86_64-unknown-linux-gnu -- --locked
bash tools/linux/package.sh /tmp/pxlspool-release
```

The archive contains both executables and Linux-specific notices. The
workflow tests the extracted archive with `tools/linux/test.sh` on a
dedicated Xvfb display. Run this test only in an isolated session with no
other pxlspool instance.

## Windows x64

[Sync the mirror, install dependencies](development.md#windows-run-from-wsl)
and place the [FFmpeg sidecar](development.md#ffmpeg-sidecar-for-windows) first.
Then run this from WSL.

```
cmd.exe /d /c 'cd /d %LOCALAPPDATA%\pxlspool-mirror && set CARGO_TARGET_DIR=%LOCALAPPDATA%\pxlspool-target&& set CARGO_ENCODED_RUSTFLAGS=--remap-path-prefix=%USERPROFILE%=.&& pnpm tauri build --target x86_64-pc-windows-msvc'
```

Use the full command for packaging. A standalone rebundle can reuse old files.
The installers are in `%LOCALAPPDATA%\pxlspool-target\x86_64-pc-windows-msvc\release\bundle`.
The built `pxlspool.exe` and `pxlspool-cli.exe` are in the `release` folder above it.
Reserve this target-specific release directory for packaging. The MSI bundler
can pick up old DLLs such as `pxlspool_lib.dll` left by other builds.

The command assumes the default Cargo home and sets one Rust flag to keep
the Windows profile path out of Rust source locations. If you use a custom
Cargo home or other Rust flags, adjust the mapping and preserve any required
flags.

Before sharing the packages, check the following.

- Both installers contain the files in [Distribution notes](#distribution-notes)
  and no unexpected DLLs.
- The packaged executables contain no local paths.

### Update archive

Automatic updates on Windows use `pxlspool-<version>-windows-x64-update.tar.gz`.
It contains the installed files, including `uninstall.exe`.
`tools/ffmpeg/stage.ps1` checks both installers and installs the setup EXE
silently. It checks the installed files against the build, adds the installed
uninstaller to the checksums, then packs the folder and checks the extracted
archive.

For the MSI, staging checks every file extracted from the cabinet against the
expected checksums, including the number of copies with each checksum. Verify
installation paths and custom actions separately using the MSI's internal tables
or a test installation.

**Run `stage.ps1` only on a disposable Windows machine**, such as the release
runner or a clean build VM that permits PowerShell scripts. Start with no
installed copy and no running pxlspool or CLI commands. The silent installer
can close a running app and registers the new installation for that user.

Use a checkout or build mirror with the sidecar and notices from the same
build. Staging needs 7-Zip in `%ProgramFiles%\7-Zip`, both installers in the
target-specific release folder, and a fresh `RUNNER_TEMP` directory. For the
build paths above, open PowerShell on that disposable machine and run the
following.

```powershell
Set-Location "$env:LOCALAPPDATA\pxlspool-mirror"
$env:CARGO_TARGET_DIR = "$env:LOCALAPPDATA\pxlspool-target"
$env:RUNNER_TEMP = Join-Path $env:TEMP ("pxlspool-release-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $env:RUNNER_TEMP | Out-Null
& .\tools\ffmpeg\stage.ps1
```

Use the actual mirror and target paths if your build is elsewhere. Copy the
Windows release files from `$env:RUNNER_TEMP\release-prep` before discarding
the machine. When the set of installed files changes, update the list in
`stage.ps1` as well.

## Signing key for updates

Installed copies run what this key has signed. They accept an archive only if
its signature fits the public key that they were built with. The key is a
[minisign](https://jedisct1.github.io/minisign/) key pair used for nothing else.

Create it once with the Tauri CLI of this project, and keep it outside the checkout.
The command asks for a password and writes `pxlspool.key` and `pxlspool.key.pub`.

```sh
umask 077
pnpm tauri signer generate -w ~/.tauri/pxlspool.key
```

Use the content of both files as it is. It is already in the Base64 form that the
app and the workflow expect.

| Half | Where it goes |
| --- | --- |
| Public key | The content of `pxlspool.key.pub` in `plugins.updater.pubkey` in `src-tauri/tauri.conf.json` |
| Secret key | The content of `pxlspool.key` in the secret `UPDATER_KEY` of the environment `release` |
| Password | The secret `UPDATER_KEY_PASSWORD` of the same environment, only if the key has one |

Create the environment first and limit it to `v*` tags. A repository secret
would do for the workflow, but anyone who can push a branch could read it with
a changed workflow.

```sh
gh api -X PUT repos/adhi-jp/pxlspool/environments/release \
  -F 'deployment_branch_policy[protected_branches]=false' \
  -F 'deployment_branch_policy[custom_branch_policies]=true'
gh api -X POST repos/adhi-jp/pxlspool/environments/release/deployment-branch-policies \
  -f name='v*' -f type=tag
gh secret set UPDATER_KEY --repo adhi-jp/pxlspool --env release < ~/.tauri/pxlspool.key
gh secret set UPDATER_KEY_PASSWORD --repo adhi-jp/pxlspool --env release
```

Keep a copy of the secret key and its password in a safe place outside GitHub,
because GitHub does not show a secret again. Never commit the secret key.

- **Lost key**: no new release can update the installed copies. Create a new key.
  Every user then has to install the next version by hand.
- **Changed key**: copies built with the old public key refuse the new
  signatures. They show that a new version is available with a link to the
  download page, and need one update by hand.
- **Leaked key**: change it. Installed copies go on trusting the old key until
  they are updated by hand.

Only the `sign` job of a tag run gets the secrets. It checks both signatures
against the public key of the tagged commit before it writes `latest.json`. A
missing or wrong key stops the run before a release exists. Runs on `main` do
not sign and work without a key.

Installed copies read `latest.json` from the release that GitHub marks as
latest, and take only a higher version. To withdraw a faulty version, publish a
higher one.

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

## Distribution notes

The Linux x64 archive includes the GUI, CLI and five documents under
`licenses/`. These are `pxlspool/LICENSE`, `fluentui-system-icons/LICENSE.txt`,
and `Dependencies.txt`, `Rust.html` and `SOURCES.txt` under `application/`.
Linux uses the system FFmpeg.

The Windows installers package the GUI, CLI and FFmpeg. For a portable copy,
keep `pxlspool.exe`, `pxlspool-cli.exe`, `ffmpeg.exe`, and the complete installed
`licenses/` directory together. The CLI launches its sibling GUI, which uses
the adjacent FFmpeg for lossless recording.

The bundle maps the following files into `licenses/`:

- `pxlspool/LICENSE` and `windows-capture/LICENCE`
- `application/Dependencies.txt` for Rust crates, browser code and installer components
- `application/Rust.html` for the Rust standard library
- `application/SOURCES.txt`, `WebView2-LICENSE.txt`, `WebView2-NOTICE.txt`,
  `NSIS.txt` and `WiX.txt` in the same directory
- `fluentui-system-icons/LICENSE.txt` (NSIS) or
  `fluentui-system-icons/LICENSE-fluentui-system-icons.txt` (MSI)
- `ffmpeg/NOTICE.txt`, `ffmpeg/ffmpeg-notices.txt`, `ffmpeg/COPYING.LGPLv3`,
  and `ffmpeg/COPYING.GPLv3`

The [Windows release build](#notices)
generates the application notices. See [SOURCES.txt](../src-tauri/licenses/application/SOURCES.txt)
for their scope and the source of the unmodified MPL 2.0 component.

This repository includes the
[windows-capture license](../src-tauri/vendor/windows-capture/LICENCE) and the
[Fluent UI System Icons license](../src/lib/LICENSE-fluentui-system-icons.txt).

### Redistributing binaries

When distributing either Windows installer, the Windows update archive or a portable Windows copy, offer the matching
**ffmpeg-source.zip** alongside the download at no extra charge. Keep the
source available while distributing the binaries. Use the ZIP and
`SHA256SUMS` from the same run. GitHub Actions artifacts expire.

Adding to PATH and code signing of the Windows programs are not set up yet.
