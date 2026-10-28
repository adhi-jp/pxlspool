# pixelspool

A screen and app recorder for Windows. Select a monitor, an app window, or a
rectangular region of the screen,
and it records with GPU hardware encoding (H.264 / HEVC → MP4) or lossless compression
(Ut Video, RGB, no quality loss → MKV).
Built with Tauri 2 + SvelteKit + Rust.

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
   - **Codec**: H.264 (MP4) / HEVC (MP4) / Lossless (MKV)
   - **Quality preset** (H.264/HEVC only): Low / Standard / High
     - H.264: 8 / 15 / 30 Mbps, HEVC: 5 / 10 / 20 Mbps
   - **Frame rate**: 30 / 60 fps
   - **Save folder**: by default, `pixelspool` in the `Videos` folder (created automatically if missing)
   - **Include cursor** / **Record system audio** (WASAPI loopback)
   - **Minimize when recording starts** / **Enable hotkey**
3. "Start recording" or **Ctrl+Shift+F9** (the hotkey) starts and stops recording.
   After stopping, the saved path is shown, and "Open folder" opens File Explorer.
4. File names are `pixelspool_YYYYMMDD_HHMMSS.mp4/.mkv`.

Audio is 48kHz stereo, recorded as AAC in MP4 and as FLAC (lossless) in MKV,
in the same file. In a lossless recording with audio ON, the audio mux runs after the
stop, so there is a "Processing…" time of a few seconds or more, depending on the recording length.

Settings changes are saved immediately (only the save folder is applied with the "Apply" button).

Recordings can also be started and stopped from the command line (for AI agents and scripts;
see "CLI" below). A recording started from the CLI can also
be stopped with the record button in the app or the hotkey.

## CLI (for AI agents and scripts)

`pixelspool-cli.exe` is a console app that tells the running pixelspool to start and stop
recording, among other things. The recording itself is always done by the pixelspool app, and
the CLI only returns the result as JSON. It works from bash in WSL and from PowerShell.

`pixelspool-cli.exe` is built in the same folder as `pixelspool.exe` and is included in the
installer together with the GUI. It is not added to PATH, so take its location in the install folder and
call it by its full path.

### Commands

```
pixelspool-cli start --max-duration <SECONDS>
                     [--monitor <N> | --window <HWND> | --window-title <TEXT> [--process <NAME>] | --process <NAME>]
                     [--codec h264|hevc|lossless] [--preset low|standard|high]
                     [--fps 30|60] [--audio on|off] [--cursor on|off]
                     [--output <FILE>]
pixelspool-cli stop
pixelspool-cli status
pixelspool-cli list monitors
pixelspool-cli list windows
pixelspool-cli --help
```

- `start`: starts recording. `--max-duration` (an integer of 1 or more, in seconds) is required and
  specifies "how long to record this task at most". Without a target, the primary monitor is recorded.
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
    - An existing file is never overwritten. If it already exists, the result is `ok:false` and
      recording does not start. For a lossless recording, temporary files in the same place
      (`<FILE>.video.tmp.mkv` / `<FILE>.audio.tmp.wav` /
      `<FILE>.finalizing.tmp.mkv`; for example: `demo.mkv.audio.tmp.wav`) that are left over also give `ok:false`.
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
      network share (`\\server\share\...`) or an extended UNC path (`\\?\UNC\...`).
      UNC destinations, including WSL, are rejected both as the save folder setting and with `--output`
      before recording starts, and the CLI `start` returns `ok:false` immediately.
      Save on a Windows drive, or use lossless. When the CLI runs in a folder on the Linux side, a relative
      `--output` resolves to `\\wsl.localhost\...`, so with H.264 / HEVC it is
      rejected.
    - Even where the encoder cannot start (for example, HEVC is unavailable), `start`
      returns `ok:true`. The encoder is created at the first frame, so the recording
      ends right away, and the error is returned by `status` / `stop` (or once by the next `start`).
      The file claimed for `--output` remains, so before retrying with the same name,
      delete it.
    - It does not wait for a window that is not open yet. Run `start` again after
      the window appears.
- `stop`: stops recording, waits for the file to be finalized, and returns the saved path.
  ```
  {"ok":true,"saved_path":"C:\\Users\\me\\Videos\\pixelspool\\pixelspool_20261017_103000.mp4","stopped_by_time_limit":false}
  ```
  For a recording stopped because `--max-duration` elapsed, `stopped_by_time_limit`
  is `true`. A failed `stop` (`ok:false`) does not include this field.
- `status`: returns the current status. `recording` tells whether a recording is running, `saved_path` /
  `error` are the result of the latest recording (`null` if none), `saved_by_hotkey` tells
  whether it was stopped with the hotkey, `stopped_by_time_limit` tells whether the latest recording
  stopped because `--max-duration` elapsed, and `warning` is the size warning described below
  (`null` if none).
  ```
  {"ok":true,"recording":false,"saved_path":"C:\\...\\pixelspool_20261017_103000.mp4","error":null,"saved_by_hotkey":false,"stopped_by_time_limit":false,"warning":null}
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

Example of calling the `.exe` through interop from bash in WSL:

```bash
CLI="$(wslpath -u "$(cmd.exe /c 'echo %LOCALAPPDATA%' | tr -d '\r')")/pixelspool-target/release/pixelspool-cli.exe"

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
$cli = "$env:LOCALAPPDATA\pixelspool-target\release\pixelspool-cli.exe"
$r = & $cli start --max-duration 120 --window 1234567 | ConvertFrom-Json
if (-not $r.ok) { throw $r.error }
# ... the task you want to record ...
$r = & $cli stop | ConvertFrom-Json
if (-not $r.ok) { throw $r.error }
$r.saved_path
```

### Things to know

- **Automatic app launch**: if pixelspool is not running, `start` and `list`
  launch `pixelspool.exe` (from the same folder as the CLI) and wait up to about 10 seconds
  before running the command. `stop` and `status` do not launch it; if the app is not running, they
  return `ok:false` with exit code 1.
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
- **When a naturally ended recording failed**: the next `start` returns that failure
  once. Running `start` again starts the recording.
- **One recording at a time**: `start` while recording gives `{"ok":false,"error":"Already recording"}`
  (exit code 1).
- **Size warning**: if, at `start`, the estimated file size for recording the full `--max-duration`
  exceeds 4GB, recording starts, but the JSON includes `warning`.
  The warning also appears in the app, and the taskbar button flashes.
  For H.264/HEVC the size is estimated from the configured bitrate (+192kbps with audio),
  and for lossless from about 0.46 bytes/pixel/frame (about 75 seconds at 1080p60 as a rule of thumb).
  The lossless estimate is a rough figure that depends on the screen content. After seeing the warning,
  you can review `--max-duration`. A recording started with the record button in the app or the hotkey
  shows no warning.
- **Settings come from the saved GUI settings**: the codec, preset, frame rate,
  audio, cursor, save folder, and others, unless overridden with `start` options,
  use the saved settings of the app. An override applies only to that recording,
  and the settings are not changed. With `--output`, the save folder can be specified
  per recording.
- **Security**: the CLI and the app communicate over the local named pipe
  `\\.\pipe\pixelspool`. Any process running as the same Windows user
  can start and stop recording through this pipe. It cannot be controlled by another user
  or from other machines.

## Build and run

The repository lives in WSL, and builds use the Windows-side toolchain through WSL
interop. See [AGENTS.md](AGENTS.md) for the canonical commands and constraints.

Run the browser tests for recording controls and the settings page after following AGENTS.md to sync the
Windows-side build mirror and install the dependencies:

```bash
cmd.exe /c 'cd /d C:\Development\tools\pixelspool && pnpm test:ui'
```

They use Node and Microsoft Edge on Windows, and mock the actual recording.
If Edge is not in its standard location, set `EDGE_PATH` to the path of its executable.

## Requirements

- Windows 11 (tested on the development machine, build 26200; other environments are untested)
- A GPU with hardware encoding (verified on one development machine only;
  without an H.264/HEVC encoder, starting a recording fails with an error)
- Lossless recording requires `ffmpeg.exe` (an LGPL build). For getting and placing it, see
  Sidecar binaries in [AGENTS.md](AGENTS.md).

## Known constraints

- **Yellow border**: while recording, by Windows design (Windows Graphics Capture),
  a yellow border is shown around the recording target. Unpackaged apps cannot remove it.
- **Lossless recordings are huge**: in one measured example, a 1080p60 recording of about 2 min 9 s
  was about 7.4GB (about 57MB/s). The size depends strongly on the screen content and can in theory
  approach the uncompressed size (about 500MB/s at 1080p60). Mind the free disk space.
  The encoding itself was measured with about 2.4x real-time headroom at 1080p60.
  Resolutions and refresh rates well beyond that are untested.
- **Audio at recording boundaries**: about 0.4 seconds at the start and about 0.3 seconds at the end
  of a recording may have silent audio (the sync between video and audio itself is preserved).
- **Resizing the recording target**: if the target window is resized during a lossless recording,
  the recording ends normally at that point and what was recorded until then is saved.
- **Region recording**: the yellow border is shown around the whole monitor, not the region.
  If the monitor resolution changes during recording, a lossless recording ends normally at that point.
  H.264 / HEVC ends with an error when the region no longer fits on the screen. Select the region within one
  monitor (a region spanning multiple monitors cannot be selected).
- **Hotkey conflicts**: if Ctrl+Shift+F9 is used by another app,
  pxlspool launches without the hotkey (the record button still works).
- Recovering recording files after a crash, pause/resume, and microphone recording are
  not supported.

## Distribution notes

For a portable distribution, put `pixelspool.exe`, `pixelspool-cli.exe`, `ffmpeg.exe`, and the
`licenses/` directory in the same folder. Lossless recording uses the
`ffmpeg.exe` next to the GUI, and the CLI connects to the GUI to control recording.

The Tauri bundle settings include `licenses/ffmpeg/NOTICE.txt`, `COPYING.LGPLv3`,
`COPYING.GPLv3`, and `licenses/fluentui-system-icons/LICENSE.txt`.
When replacing FFmpeg, update the version, hash, source, and license information
following the steps in [NOTICE.txt](src-tauri/licenses/ffmpeg/NOTICE.txt), and
confirm that the distribution includes these documents.
For the current FFmpeg, the original distribution archive and the versions of the build recipe and dependency sources
have not been matched against each other, so license compliance for distribution cannot be called complete with this bundle alone.

Adding to PATH, code signing, and automatic updates are not set up yet.
