# pxlspool

A screen and app recorder for Windows. Select a monitor, an app window, or a
rectangular region of the screen,
and it records with GPU hardware encoding (H.264 / HEVC → MP4) or lossless compression
(Ut Video, RGB, no quality loss → MKV).
Built with TAURI® 2 + SvelteKit + Rust.

## Usage

1. Launch the app and choose the recording target (Monitor / Window / Region).
   The "Refresh window list" button gets the window list again.
   - **Region**: choose a monitor and press "Select region", and the screen of that monitor
     dims. Drag to draw a region, drag inside it to move it, and use the corner and edge
     handles to resize it (arrow keys move it by 1px, with Shift by 10px, and
     Ctrl+arrow keys extend or shrink the right and bottom edges). "Confirm" or Enter confirms,
     Esc cancels. The region width and height are made even (in physical pixels).
     The selected region is kept until the app exits.
2. If needed, change settings in "Settings" (changes are saved immediately and kept after a restart):
   - **Language** defaults to System, which follows the Windows display language and
     falls back to English. You can select English or Japanese directly.
   - **Codec**: H.264 (MP4) / HEVC (MP4) / Lossless (MKV)
   - **Quality preset** (H.264/HEVC only): Low / Standard / High
     - H.264: 8 / 15 / 30 Mbps, HEVC: 5 / 10 / 20 Mbps
   - **Frame rate**: 30 / 60 fps
   - **Save folder**: by default, `pxlspool` in the `Videos` folder (created automatically if missing)
   - **Include cursor** / **Record system audio** (WASAPI loopback)
   - **Minimize when recording starts** / **Enable hotkey**
   - **Start/stop recording hotkey**: Ctrl+Shift+F9 by default. Press the key button, then
     press new keys to change it, and "Reset to default" changes it back
3. "Start recording" or the hotkey (**Ctrl+Shift+F9** by default; it can be changed in the settings)
   starts and stops recording.
   After stopping, the saved path is shown, and "Open folder" opens File Explorer.
4. File names are `pxlspool_YYYYMMDD_HHMMSS.mp4` or `pxlspool_YYYYMMDD_HHMMSS.mkv`.
   A collision adds `_2`, `_3`, and so on before the extension. For lossless recordings
   this also skips names with temporary files left by an earlier recording.

pxlspool runs as a single instance per Windows user. Launching it again while it is running
for the same user brings the running window to the front, and the new process exits
(a `--background` launch from the CLI exits without showing anything).

While recording, pxlspool requests that the system not enter idle sleep (the display may
still turn off; manual sleep and closing the lid are not prevented).

Audio is 48kHz stereo, recorded as AAC in MP4 and as FLAC (lossless) in MKV,
in the same file. In a lossless recording with audio ON, the audio mux runs after the
stop, so there is a "Processing…" time of a few seconds or more, depending on the recording length.

Settings changes are saved immediately (only the save folder is applied with the "Apply" button).

Recordings can also be started and stopped from the command line (for AI agents and scripts;
see "CLI" below). A recording started from the CLI can also
be stopped with the record button in the app or the hotkey.

## CLI (for AI agents and scripts)

`pxlspool-cli.exe` is a console app that tells the running pxlspool to start and stop
recording, among other things. The recording itself is always done by the pxlspool app, and
the CLI only returns the result as JSON. It works from bash in WSL and from PowerShell.

`pxlspool-cli.exe` is built in the same folder as `pxlspool.exe` and is included in the
installer together with the GUI. It is not added to PATH, so take its location in the install folder and
call it by its full path.

### Commands

```
pxlspool-cli start --max-duration <SECONDS>
                     [--monitor <N> | --window <HWND> | --window-title <TEXT> [--process <NAME>] | --process <NAME>]
                     [--codec h264|hevc|lossless] [--preset low|standard|high]
                     [--fps 30|60] [--audio on|off] [--cursor on|off]
                     [--output <FILE>]
pxlspool-cli stop
pxlspool-cli status
pxlspool-cli list monitors
pxlspool-cli list windows
pxlspool-cli --help
```

- `start`: starts recording. `--max-duration` (an integer of 1 or more, in seconds) is required and
  specifies "the maximum recording time for this task". Without a target, the primary monitor is recorded.
  `--monitor` and `--window` cannot be given together.
  Use the values that `list` returns.
  ```
  {"ok":true}
  ```
  - **Choosing a window by name**: `--window-title <TEXT>` selects the window whose title
    contains that text (case-insensitive), and `--process <NAME>`
    selects the window whose executable name matches (case-insensitive;
    the match is exact, but `.exe` can be omitted). When both are given, only windows that match
    both are targets. They cannot be combined with `--monitor` / `--window`
    (exit code 2). When there are zero or several matches, recording does not
    start, and `ok:false` and `candidates` are returned (see below).
    A window whose process cannot be opened (such as an app running as administrator)
    has `process` set to `null` and does not match `--process`. Select such
    windows by title or with `--window`.
    `--window-title` can also match a console (such as cmd.exe) whose title shows
    the running command line. Combine it with `--process`, or
    check `candidates` and specify the hwnd with `--window`.
  - **Per-recording setting overrides**: `--codec` (`h264` / `hevc` / `lossless`),
    `--preset` (`low` / `standard` / `high`), `--fps` (`30` / `60`),
    `--audio` (`on` / `off`), and `--cursor` (`on` / `off`) give that recording alone
    values different from the app settings. Omitted items use the saved settings.
    The saved settings (`settings.json`) are not changed. The settings row in the GUI does
    not reflect the overrides and keeps showing the saved settings.
    The size warning estimate uses the overridden values. An invalid value gives exit code 2.
  - **Choosing the output file**: `--output <FILE>` lets you specify the file to create
    directly. When it is omitted, the file is named automatically in the save folder,
    as before.
    - The extension must match the codec actually used (`.mp4` for H.264 / HEVC,
      `.mkv` for lossless; case-insensitive). Otherwise the result is `ok:false`.
    - If the output file already exists, the result is `ok:false` and
      recording does not start. For a lossless recording, temporary files in the same place
      (`<FILE>.video.tmp.mkv` / `<FILE>.audio.tmp.wav` /
      `<FILE>.finalizing.tmp.mkv`; for example: `demo.mkv.audio.tmp.wav`) that are left over also give `ok:false`.
      Leave the output and temporary paths alone until finalization completes.
      Creating or replacing files there during recording can cause data loss.
    - Missing folders are created.
    - A relative path is resolved against the folder the CLI was run from. A path with no drive
      letter and no UNC prefix that starts with `/` or `\` (such as `/home/u/x.mp4`) is a usage error
      (exit code 2).
    - **Pass a Windows path**. From WSL, convert absolute paths with `wslpath -w`,
      as in `--output "$(wslpath -w /mnt/c/Users/<you>/Videos/demo.mp4)"`.
      `wslpath -w` does not convert relative paths (`./demo.mp4` is printed as plain `demo.mp4`,
      without conversion).
    - Lossless can save to locations on the WSL side such as `\\wsl.localhost\...`.
      H.264 / HEVC, because of a limitation of the current encoder, also cannot save directly to a regular
      network share (`\\server\share\...`), an extended UNC path (`\\?\UNC\...`),
      a mapped network drive, or a link that resolves to
      a network location.
      These destinations are rejected both as the save folder setting and with `--output`
      before recording starts, and the CLI `start` returns `ok:false` immediately.
      Save on a local drive, or use lossless. When the CLI runs in a folder on the Linux side, a relative
      `--output` resolves to `\\wsl.localhost\...`, so with H.264 / HEVC it is
      rejected.
    - A successful `start` means capture has started. The MP4 encoder is initialized
      on the first frame, so it can still fail (for example, if HEVC is unavailable).
      Check `status` or `stop` for the recording result. On startup failure the app
      tries to remove the reserved MP4 only if it can verify that the file is still
      the same empty file. A file with content is kept.
    - It does not wait for a window that is not open yet. Run `start` again after
      the window appears.
- `stop`: stops recording, waits for the file to be finalized, and returns the saved path.
  ```
  {"ok":true,"saved_path":"C:\\Users\\me\\Videos\\pxlspool\\pxlspool_20261017_103000.mp4","stopped_by_time_limit":false}
  ```
  For a recording stopped because `--max-duration` elapsed, `stopped_by_time_limit`
  is `true`. A failed `stop` (`ok:false`) does not include this field.
- `status`: returns the current status. `recording` tells whether a recording is running, `saved_path` /
  `error` are the result of the latest recording (`null` if none), `saved_by_hotkey` tells
  whether it was stopped with the hotkey, `stopped_by_time_limit` tells whether the latest recording
  stopped because `--max-duration` elapsed, and `warning` is the size warning described below
  (`null` if none).
  ```
  {"ok":true,"recording":false,"saved_path":"C:\\...\\pxlspool_20261017_103000.mp4","error":null,"saved_by_hotkey":false,"stopped_by_time_limit":false,"warning":null}
  ```
- `list monitors` / `list windows`: the list of targets that can be passed to `start`.
  ```
  {"ok":true,"monitors":[{"index":1,"name":"...","width":1920,"height":1080}]}
  {"ok":true,"windows":[{"hwnd":1234567,"title":"...","process":"notepad.exe"}]}
  ```
  `process` is the executable name of the process of the window. For a window whose process
  cannot be opened (such as an app running as administrator), it is `null`.
  The monitor `index` is the Windows display number (it starts at 1, and
  numbers can be skipped). Pass the value shown to `--monitor` as is.
- `--help` or no arguments: prints the usage to stderr and exits with code 2.

### Output and exit codes

- A call whose arguments were parsed successfully writes exactly one JSON object
  to stdout. Non-ASCII characters are escaped as `\uXXXX`, so in any shell
  code page the output is not garbled and can be read directly with `jq` or `ConvertFrom-Json`.
- Success is `{"ok":true,...}`, and failure is `{"ok":false,"error":"<message>"}`.
- A failure because `--window-title` / `--process` matched zero or several windows includes
  `candidates` (an array of `{"hwnd","title","process"}`). With zero matches it holds
  all windows, and with several matches only the matching windows. Recording does not start.
  ```
  {"ok":false,"error":"<message>","candidates":[{"hwnd":1234567,"title":"...","process":"notepad.exe"}]}
  ```
- Exit codes: `0` success / `1` the operation failed or the app cannot be reached /
  `2` usage error (nothing is printed to stdout, and the usage is printed to stderr).

### Typical workflow

`start` → task → `stop`. Pass the longest time the task can take as `--max-duration`.
When that time has passed, the app stops and saves the recording by itself (even if `stop` is forgotten,
the recording does not keep running).

The examples below use the Windows x64 release build from [AGENTS.md](AGENTS.md).
For an installed copy,
set `CLI` or `$cli` to the full path of the installed `pxlspool-cli.exe`.
Replace the sample HWND with one from `list windows`.

From bash in WSL:

```bash
CLI="$(wslpath -u "$(cmd.exe /c 'echo %LOCALAPPDATA%' | tr -d '\r')")/pxlspool-target/x86_64-pc-windows-msvc/release/pxlspool-cli.exe"

"$CLI" list windows | jq -r '.windows[] | "\(.hwnd)\t\(.title)"'

out=$("$CLI" start --max-duration 120 --window 1234567) || { echo "$out" >&2; exit 1; }
echo "$out" | jq -r '.warning // empty'   # show the size warning, if any

# ... the task you want to record ...

out=$("$CLI" stop) || { echo "$out" >&2; exit 1; }
saved=$(echo "$out" | jq -r .saved_path)    # Windows-style path
wslpath -u "$saved"                         # convert to a path that WSL can open
```

PowerShell example:

```powershell
$cli = "$env:LOCALAPPDATA\pxlspool-target\x86_64-pc-windows-msvc\release\pxlspool-cli.exe"
$r = & $cli start --max-duration 120 --window 1234567 | ConvertFrom-Json
if (-not $r.ok) { throw $r.error }
# ... the task you want to record ...
$r = & $cli stop | ConvertFrom-Json
if (-not $r.ok) { throw $r.error }
$r.saved_path
```

### Things to know

- **Automatic app launch**: if pxlspool is not running, `start` and `list`
  launch `pxlspool.exe` (from the same folder as the CLI) and wait up to about 10 seconds
  before running the command. `stop` and `status` do not launch it; if the app is not running, they
  return `ok:false` with exit code 1. If the app is already running,
  they use it (and do not launch a new one).
- **No focus stealing**: operating through the CLI does not move focus away from the window
  you are working in. An app launched by the CLI opens minimized without being
  activated (it can be opened from the taskbar). For a recording started from the CLI,
  if "Minimize when recording starts" is ON, the window is minimized without activating another
  window, and however the recording stops, the window is not restored or brought to the front.
  Even when a recording started with the record button in the app or the hotkey is ended by the CLI `stop`,
  `status`, or `start`, the window is neither restored nor brought to the front.
  A recording both started and stopped with the record button in the app or the hotkey behaves as before.
- **Telling why a recording ended early**: if, before you run `stop` yourself, `status`
  returns `recording:false`, the recording has ended early (`--max-duration`
  elapsed, the target window was closed, or a person stopped it with the record button in the app or
  the hotkey). When it stopped because `--max-duration` elapsed,
  `stopped_by_time_limit:true` is shown, and when it was stopped with the hotkey,
  `saved_by_hotkey:true` is shown in `status`, so the cause of the stop can be told apart
  directly (when the window was closed and when it was stopped with the record button in the app,
  both are `false`). The saved path is available from `status` or
  from a later `stop` (`stop` returns the same path, and
  `stopped_by_time_limit` has the same value too).
- **When ok:false still leaves a file**: if saving succeeded but a problem occurred along the way,
  `stop` returns `ok:false` (in `status` it is in `error`), and
  the error text contains `Video saved: <path>`. When the lossless
  audio mux failed, it also contains `Audio left as WAV: <path>`.
  This applies to a failure to capture system audio during an MP4 or lossless recording (the audio device
  was removed, for example), a failed lossless audio mux, and lossless encoding that could not keep up
  (the message contains `Lossless encoding could not keep up with the recording`).
  Even on `ok:false`, check whether a file exists at this path.
- **When a recording ends on its own**, the first operation to finalize it reports
  any error. If that operation is `start`, it returns the failure once. If the GUI,
  `status`, or `stop` already finalized the recording, the next `start` can proceed.
  A successful `status` request returns `ok:true` and exits with code 0 even if
  the recording failed. Check its `error` field before starting another recording.
- **One recording at a time**: `start` while recording gives `{"ok":false,"error":"Already recording"}`
  (exit code 1).
- **Size warning**: if, at `start`, the estimated file size for recording the full `--max-duration`
  exceeds 4 GiB, recording starts, but the JSON includes `warning`.
  The warning also appears in the app, and the taskbar button flashes.
  For H.264/HEVC the size is estimated from the configured bitrate (+192kbps with audio),
  and for lossless from about 0.46 bytes/pixel/frame (about 75 seconds at 1080p60 as a rule of thumb).
  The lossless estimate is a rough figure that depends on the screen content. After seeing the warning,
  you can review `--max-duration`. A recording started with the record button in the app or the hotkey
  shows no warning.
- **Settings come from the saved GUI settings**: the codec, preset, frame rate,
  audio, cursor, save folder, and others, unless overridden with `start` options,
  use the saved settings of the app. An override applies only to that recording,
  and the settings are not changed. Use `--output` to specify the complete file path
  for one recording.
- **Security**: the CLI and the app communicate over the local named pipe
  `\\.\pipe\pxlspool-<user SID>`. The pipe is owned by that Windows
  user, and only that user can access it. The CLI does not communicate with a pipe owned
  by another user. Any process running as the same Windows user
  can start and stop recording through this pipe. It cannot be controlled from
  other machines.

## Build and run

Clone the repository into the WSL file system and install the Windows toolchain.
Set up the FFmpeg sidecar before building, including for `cargo check`. See
[AGENTS.md](AGENTS.md#sidecar-binaries) for artifact installation and verification
or [build FFmpeg locally](tools/ffmpeg/README.md).

Run `./dev.sh` from WSL for development. It syncs the checkout into
`C:\Development\tools\pxlspool`, installs dependencies, and launches the app.
**Reserve that Windows folder for the build mirror.** Sync overwrites files
and removes files that have disappeared from the checkout.

Run the browser tests with `pnpm test:ui` in the Windows build mirror.
They use Node and Microsoft Edge on Windows, and mock the actual recording.
If Edge is not in its standard location, set `EDGE_PATH` to the path of its executable.

## Requirements

- Windows 11 (tested on the development machine, build 26200; other environments are untested)
- A GPU with hardware encoding (verified on one development machine only;
  without an H.264/HEVC encoder, starting a recording fails with an error)
- H.264 / HEVC recording requires Windows 11 24H2 (build 26100) or later
  (it uses `GraphicsCaptureSession.MinUpdateInterval`; on earlier builds,
  starting an H.264 / HEVC recording fails with an error. Lossless does not use this API)
- The Windows installers include `ffmpeg.exe` for lossless recording.

## Known constraints

- **Yellow border**: while recording, by Windows design (Windows Graphics Capture),
  a yellow border is shown around the recording target. Unpackaged apps cannot remove it.
- **Lossless recordings are huge**: in one measured example, a 1080p60 recording of about 2 min 9 s
  was about 7.4GB (about 57MB/s). The size depends strongly on the screen content and can in theory
  approach the uncompressed size (about 370MB/s at 1080p60; Ut Video stores 3 bytes per pixel).
  Mind the free disk space. The mux after a stop with audio needs free space about the size
  of the video file once more. If the mux fails, the video is still placed at the output path, and
  the audio is left as WAV.
  The encoding itself was measured with about 2.4x real-time headroom at 1080p60.
  Resolutions and refresh rates well beyond that are untested. If encoding
  cannot keep up (high resolution or frame rate), the video stays saved and
  the problem is reported as an error at stop (see "When ok:false still leaves a file" above).
- **Long lossless recordings with audio** use a temporary 48 kHz, 16-bit stereo
  PCM WAV. Its 4 GiB limit is reached after about 6 hours and 13 minutes. Video continues, but
  no more audio is written and stopping reports the audio error.
- **Audio at recording boundaries**: about 0.4 seconds at the start and about 0.3 seconds at the end
  of a recording may have silent audio (the sync between video and audio itself is preserved).
- **Resizing the recording target**: if the target window is resized during a lossless recording,
  the recording ends normally at that point and what was recorded until then is saved. H.264 / HEVC
  keeps recording at the size of the first frame (any growth is cropped, anchored at the top left,
  and any shrinkage is padded with black).
- **Region recording**: the yellow border is shown around the whole monitor, not the region.
  If the monitor resolution changes during recording, a lossless recording ends normally at that point.
  H.264 / HEVC ends with an error when the region no longer fits on the screen. Select the region within one
  monitor (a region spanning multiple monitors cannot be selected).
- **Hotkey conflicts**: if the default Ctrl+Shift+F9 (or the key you set) is used by another app,
  pxlspool launches without the hotkey (the record button still works).
- **Closing the window and signing out**: closing the window while recording
  finalizes the recording, then the app exits. The window disappears immediately, and for a lossless
  recording with audio the mux may continue in the background for a while. If finalization
  fails, a message box reports it. A Windows sign-out, restart, or
  shutdown also finalizes the recording, but a long finalization (lossless with audio)
  may not finish before Windows ends the process.
- **Audio device**: system audio is recorded from the default output device at the start of recording.
  If the default output device is switched during recording, the audio after that is silent.
- Recovering recording files after a crash, pause/resume, and microphone recording are
  not supported.

## License

pxlspool is distributed under the [MIT License](LICENSE).
Third-party components retain their own terms. This repository includes the
[windows-capture license](src-tauri/vendor/windows-capture/LICENCE) and the
[Fluent UI System Icons license](src/lib/LICENSE-fluentui-system-icons.txt).

## Distribution notes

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

The [Windows build](AGENTS.md#canonical-builddev-commands-run-from-wsl)
generates the application notices. See [SOURCES.txt](src-tauri/licenses/application/SOURCES.txt)
for their scope and the source of the unmodified MPL 2.0 component.

### Automated Windows releases

[Build and release Windows](.github/workflows/release.yml) runs on every
push to `main`. You can also run it manually on `main`. Both paths build
and test the [FFmpeg sidecar](tools/ffmpeg/README.md) and the app, check
both installers and save a `release-prep` artifact without publishing.

**Pushing a new stable tag such as `v0.1.0` publishes a GitHub Release
automatically after all checks pass.** Restrict who can create `v*` tags
and block tag updates and deletions in the repository rulesets. Only
the publish job requests `contents: write`.

1. Match the version in `package.json`, `src-tauri/tauri.conf.json`,
   `src-tauri/Cargo.toml` and the pxlspool entry in `src-tauri/Cargo.lock`.
2. Push to `main` and check the build and installers for that commit.
3. When ready to publish, tag that commit and push just the new tag.
   For example, use `git tag -a v0.1.0 <commit> -m "pxlspool 0.1.0"`
   followed by `git push origin refs/tags/v0.1.0`.

The tag must be `vMAJOR.MINOR.PATCH` and point to a commit on `main`'s
history. The tag run rebuilds and verifies the MSI, NSIS installer,
`ffmpeg-source.zip` and `SHA256SUMS` together. It generates release notes
and uploads all four files. The workflow stops if a draft or release
already exists for the tag. If a failed upload left an incomplete draft,
review and discard that draft before retrying the failed job. Use a new
version for corrections to an already published release.

### Redistributing binaries

When distributing either installer or a portable copy, offer the matching
**ffmpeg-source.zip** alongside the download at no extra charge. Keep the
source available while distributing the binaries. Use the ZIP and
`SHA256SUMS` from the same run. GitHub Actions artifacts expire.

Adding to PATH, code signing, and automatic updates are not set up yet.

TAURI is a trademark of The Tauri Programme within the Commons Conservancy.
