# pixelspool

A screen and app recorder for Windows. Select a monitor or an app window,
and it records with GPU hardware encoding (H.264 / HEVC → MP4) or lossless compression
(Ut Video, RGB, no quality loss → MKV).
Built with Tauri 2 + SvelteKit + Rust.

## Usage

1. Launch the app and choose the recording target (Monitor / Window).
   The "Refresh window list" button gets the window list again.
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

`pixelspool-cli.exe` is built in the same folder as `pixelspool.exe`
(for a release build, `%LOCALAPPDATA%\pixelspool-target\release\`;
for a debug build, `...\debug\`). The installer and adding to PATH are not set up yet, so
call it by its full path.

### Commands

```
pixelspool-cli start --max-duration <SECONDS> [--monitor <N> | --window <HWND>]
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
- `stop`: stops recording, waits for the file to be finalized, and returns the saved path.
  ```
  {"ok":true,"saved_path":"C:\\Users\\me\\Videos\\pixelspool\\pixelspool_20261017_103000.mp4"}
  ```
- `status`: returns the current status. `recording` tells whether a recording is running, `saved_path` /
  `error` are the result of the latest recording (`null` if none), `saved_by_hotkey` tells
  whether it was stopped with the hotkey, and `warning` is the size warning described below (`null` if none).
  ```
  {"ok":true,"recording":false,"saved_path":"C:\\...\\pixelspool_20261017_103000.mp4","error":null,"saved_by_hotkey":false,"warning":null}
  ```
- `list monitors` / `list windows`: the list of targets that can be passed to `start`.
  ```
  {"ok":true,"monitors":[{"index":1,"name":"...","width":1920,"height":1080}]}
  {"ok":true,"windows":[{"hwnd":1234567,"title":"..."}]}
  ```
  The monitor `index` is the Windows display number (it starts at 1, and
  numbers can be skipped). Pass the value shown to `--monitor` as is.
- `--help` or no arguments: prints the usage to stderr and exits with code 2.

### Output and exit codes

- A call whose arguments were parsed successfully writes exactly one JSON object
  to stdout. Non-ASCII characters are escaped as `\uXXXX`, so in any shell
  code page the output is not garbled and can be read directly with `jq` or `ConvertFrom-Json`.
- Success is `{"ok":true,...}`, and failure is `{"ok":false,"error":"<message>"}`.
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
- **Telling why a recording ended early**: if, before you run `stop` yourself, `status`
  returns `recording:false`, the recording has ended early (`--max-duration`
  elapsed, the target window was closed, or a person stopped it with the record button in the app or
  the hotkey. When it was stopped with the hotkey, `status` shows
  `saved_by_hotkey:true`). The saved path is available from `status` or
  from a later `stop` (`stop` returns the same path).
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
- **Settings come from the saved GUI settings**: the codec, frame rate, audio,
  cursor, save folder, and others use the app settings as they are. There are no CLI options to
  override them individually.
- **Security**: the CLI and the app communicate over the local named pipe
  `\\.\pipe\pixelspool`. Any process running as the same Windows user
  can start and stop recording through this pipe. It cannot be controlled by another user
  or from other machines.

## Build and run

The repository lives in WSL, and builds use the Windows-side toolchain through WSL
interop. See [AGENTS.md](AGENTS.md) for the canonical commands and constraints.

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
- **Hotkey conflicts**: if Ctrl+Shift+F9 is used by another app,
  pxlspool launches without the hotkey (the record button still works).
- Recovering recording files after a crash, pause/resume, rectangular region selection, and
  microphone recording are not supported.

## Distribution notes

When distributing with ffmpeg (LGPL) bundled, the ffmpeg license documents and
a statement of where to get its source code are required. See AGENTS.md for details.
The installer, code signing, and automatic updates are not set up yet.
