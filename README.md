# pxlspool

A screen and app recorder for Windows and Linux. Save H.264 or HEVC video
as MP4, or lossless RGB video (Ut Video) as MKV.
Built with TAURI® 2 + SvelteKit + Rust.

Download the [latest release](https://github.com/adhi-jp/pxlspool/releases/latest)
for Windows x64 (setup EXE or MSI) or [Linux x64](#download-the-linux-release) (tar.gz).

| Environment | What you can record |
| --- | --- |
| Windows | A monitor, a window or a region of one monitor |
| Linux on X11 | A monitor, an X11 window or a region of one monitor |
| WSLg and other XWayland sessions | Individual Linux X11 windows |

In WSL, choose the edition based on what you want to record. Run the
[Linux build](#linux-and-wslg) for Linux apps on WSLg. Use the Windows
edition for the Windows desktop and Windows apps. The Linux build cannot
capture native Wayland windows or desktops.

## Usage

1. Launch the app and choose the recording target (Monitor / Window / Region).
   WSLg and other XWayland sessions offer only Window capture.
   The monitor list shows the number of each monitor and marks the primary one,
   which is selected at the start. The window list is reloaded when you choose
   Window or return to pxlspool. If an app is missing, open a visible window
   with a title and press "Refresh window list". For a GTK app that starts on Wayland, try
   launching the target with `GDK_BACKEND=x11`, then refresh the list.
   If the selected window disappears from the refreshed list, choose another
   window. Neither the button nor the hotkey starts without a selected target.
   After you connect, remove or change a monitor, press "Refresh monitor list" in
   Monitor or Region mode, and choose again if the selected monitor is gone or replaced.
   In a window-only session, "Refresh window list" also looks for monitors.
   - **Region**: choose a monitor and press "Select region", and the screen of that monitor
     dims. Drag to draw a region, drag inside it to move it, and use the corner and edge
     handles to resize it (arrow keys move it by 1px, with Shift by 10px, and
     Ctrl+arrow keys extend or shrink the right and bottom edges). "Confirm" or Enter confirms,
     Esc cancels. The region width and height are made even (in physical pixels).
     The selected region is kept until the app exits, or until a refresh finds that its
     monitor is gone or replaced, or that the region no longer fits.
2. If needed, change settings in "Settings". Changes are kept after a restart.
   Selectors and checkboxes save immediately. For the video bitrate and save
   folder, use "Apply" or press Enter to save an edit. Until then the field is
   marked "(not applied)".
   - **Language** defaults to System, which follows the Windows display language
     or the Linux message locale, with English as the fallback. You can select
     English or Japanese directly.
   - **Codec**: H.264 (MP4) / HEVC (MP4) / Lossless (MKV)
   - **Quality preset** (H.264/HEVC only) offers Low / Standard / High / Custom.
     - Low, Standard and High target 8 / 15 / 30 Mbps for H.264 and 5 / 10 / 20 Mbps for HEVC.
     - Choosing Custom saves the current preset's bitrate immediately. Enter a whole
       number from 500 to 200000 kbps and apply it to change the target for both codecs.
       Lossless ignores the saved bitrate. Choosing a named preset clears it.
   - **Frame rate**: 30 / 60 fps
   - **Save folder**: by default, `pxlspool` in the `Videos` folder (created automatically if missing)
   - **Include cursor** / **Record system audio** (WASAPI loopback on Windows,
     a PulseAudio playback monitor on Linux)
   - **Log keyboard and mouse input** (off by default, see [Input log](#input-log))
   - **3-second countdown on record button** (off by default) gives you time to
     switch to the app you want to record. Click Cancel, press Esc in pxlspool,
     or open Settings to cancel. The hotkey and CLI still start immediately.
   - **Minimize when recording starts** (on by default): the window comes back to the front when
     you stop the recording with the button or the hotkey. A window that was already minimized or
     in the tray before the start stays there.
     If a recording that you started with the button or the hotkey ends by itself, for example
     because the drive is almost full, a window that is minimized or in the tray always comes to
     the front, also with this setting off.
   - **Enable hotkey**
   - **Minimize to the system tray** (Windows only, off by default): a minimized window
     leaves the taskbar and waits behind a pxlspool icon in the notification area.
     Click the icon, or choose "Show pxlspool" from its right-click menu, to bring the
     window back. "Exit" in the menu closes the app like the close button. Windows may
     put a new icon in the overflow area behind the arrow. The window is not stored
     while you select a recording region.
   - **Start/stop recording hotkey**: Ctrl+Shift+F9 by default. Press the key button, then
     press new keys to change it, and "Reset to default" changes it back
   - **Update automatically** (on by default, see [Automatic updates](#automatic-updates))
3. "Start recording" or the hotkey (**Ctrl+Shift+F9** by default; it can be changed in the settings)
   starts and stops recording. The hotkey is shown beside the button while it is
   enabled and registered.
   During recording the summary shows the requested settings for that session,
   including CLI overrides. When idle it shows the saved settings.
   When the CLI started the recording, the target selected in the window is
   labeled "Target for the next recording".
   After stopping, the saved path is shown, and "Open folder" opens the file manager.
   If an error is reported but the video was saved, "Open folder" appears beside the error.
   Linux shortcuts depend on X11 key delivery. When a Windows or native Wayland
   app has focus, use the GUI button or CLI because the shortcut may never reach X11.
4. File names are `pxlspool_YYYYMMDD_HHMMSS.mp4` or `pxlspool_YYYYMMDD_HHMMSS.mkv`.
   A collision adds `_2`, `_3`, and so on before the extension. On Windows,
   lossless recordings also skip names with temporary files from an earlier recording.

pxlspool runs once per Windows user or per Linux user and installation.
Launching it again in the same session asks the running app to come to the
front, also from the tray. A second `--background` launch from the CLI exits without showing anything.

On Windows, pxlspool requests that the system stay awake during recording.
The display may still turn off, and manual sleep and closing the lid still work.
On Linux, check your desktop's sleep settings before a long recording.
A suspend or a pause of the app of 30 seconds or more ends the recording there.
The video up to that point is normally kept. A shorter gap shows as a still picture.
On Linux, a clock change of 30 seconds or more also ends the recording. A smaller step
forward shows as a still picture. A smaller step back loses as much footage as the clock
was set back.

A recording also ends with an error shortly before its drive is full. The app keeps
64 MB plus about 5 seconds of recording free, so that it can finish the file. While
other programs fill the drive quickly, it keeps up to about 1 GB free.

Audio is 48 kHz stereo, recorded as AAC in MP4 and as FLAC (lossless) in MKV.
On Windows, lossless recording normally writes both tracks into the MKV as
it records. It also keeps a temporary WAV for recovery. If the live audio
pipe falls behind, "Processing…" can take longer while the app combines
the saved video with the WAV.

Settings changes are saved immediately, except for the video bitrate and the
save folder, which are saved with "Apply" or Enter. The Linux edition keeps its own settings in
`$XDG_CONFIG_HOME/app.adhi.pxlspool/settings.json` (normally
`~/.config/app.adhi.pxlspool/settings.json`). Its default output directory
is `pxlspool` under the configured videos folder or `~/Videos`.
If the app cannot read `settings.json`, it starts with the default settings and
renames the file to `settings.json.broken` when it next saves the settings.
Settings from v0.3.0 and earlier are moved from `jp.adhi.pxlspool` to
`app.adhi.pxlspool` at the first start.

Recordings can also be started and stopped from the command line (for AI agents and scripts;
see "CLI" below). Open the app during a CLI recording to stop it with
the record button or the configured hotkey.

## Automatic updates

pxlspool downloads and prepares a new version while you work. The next start
puts the new files in place and opens the new version, also when the CLI starts
the app. The window shows when a version is ready. "Restart now" opens it at once.

An update never ends or delays a recording. During a recording, "Restart now"
is disabled and only the download is saved. The files of the installation change
only at a start, before the app opens.

- **Requests**: the app asks GitHub for the latest version at each start and
  every 6 hours, or 30 minutes after a failed attempt. If there is a newer one,
  it downloads the archive from the GitHub Release. The requests carry no
  settings, recordings or other data about you or your computer. As with any
  download, GitHub sees your IP address.
- **Check of the download**: the app uses an archive only if its signature fits
  the key built into the app. Otherwise it changes nothing and shows only the
  link described under "Update by hand".
- **Turning it off**: clear "Update automatically" in "Settings". The app then
  sends no request and deletes an update that is not in use yet.
- **Update by hand**: an MSI installation, a copied program folder and a folder
  that you cannot write to are not changed. The window shows that a new version
  is available, with a link to the download page. The same happens when an
  update cannot be put in place after three starts. The old version keeps working.
- **A new version that does not start**: if three starts of a new version end
  before its window is ready, the next start brings the old version back. With
  updates on, its window shows the link.
- **v0.3.0 and earlier** cannot update themselves. Install a newer version by
  hand once.

The app keeps the prepared files in the folder `.update` inside the installation
folder. After the first start of the new version only a lock file remains there.
The Windows uninstaller removes the folder. On Linux the update replaces the
files in the folder that you extracted. That folder keeps its name, even if the
name contains the older version. The system FFmpeg is not updated.

## Input log

The log contains everything typed, including passwords. Keep it private.

Turn on **Log keyboard and mouse input** or pass `--input-log on` for one
recording. This works even with **Include cursor** off. A monitor or region
recording logs keys typed in every app. A window recording logs keys only
while that window or one of its dialogs has focus. Clicks and positions are
logged outside the recorded area too, even when another app has focus.
On Windows the log inherits the save folder's access rights. On Linux only
the owner can read and write a new log.

For `demo.mp4`, the file is `demo.mp4.input.jsonl`. Each line is one UTF-8
JSON object. For example, a click and a held key during a short window
recording on Windows might look like this.

```json
{"type":"header","version":1,"video":"demo.mp4","move_tolerance_px":1}
{"t":0.0,"type":"move","x":10,"y":20}
{"t":0.0,"type":"focus","focused":true}
{"t":100.0,"type":"button_down","button":"left","x":60,"y":20}
{"t":180.0,"type":"button_up","button":"left","x":60,"y":20}
{"t":200.0,"type":"key_down","code":"KeyA","vk":65}
{"t":240.0,"type":"wheel","dx":0.0,"dy":1.0,"x":60,"y":20}
{"t":1100.0,"type":"key_repeat","code":"KeyA","vk":65,"from":700.0,"to":1067.0,"count":12}
{"t":1100.0,"type":"key_up","code":"KeyA","vk":65}
{"t":1200.0,"type":"end"}
```

- `t` is milliseconds from the first video frame, rounded to 0.1 ms.
  Read ties in file order. The last `end` marks the recording cutoff.
  The video can be a few frames shorter or longer. A missing `end` means the
  log is incomplete. On Linux, `t` follows the system clock like the video
  does. While the clock is being set back, several events can share one time.
  If a suspend, pause, clock change or failure ends the recording, the log can go on
  after the last video frame.
- `x` and `y` are video pixels from the top left of the monitor, region or
  current window. Interpolate each axis linearly in time between consecutive
  positions, including buttons and wheel steps. In the example, at 50 ms
  the pointer is at (35, 20). The error is at most one pixel per axis at
  each sample's logged time. Positions are sampled on mouse events and at
  the recording frame rate. A quick jump before an event is processed can
  change its position. A locked cursor gives no relative motion.
- Buttons are `left`, `middle`, `right`, `back` and `forward`. Wheel values
  are notches, positive to the right (`dx`) and down (`dy`). Windows can
  report fractions. X11 reports whole steps.
- `code` names the physical key as in the web's `KeyboardEvent.code`, after
  its place on a US keyboard, such as `KeyA`. On Windows `vk` is the
  virtual-key code. On Linux `keysym` is the X keysym of the key without
  Shift in the first layout. A key without a name has the code
  `Unidentified` and its scan code (Windows) or X keycode (Linux) in `scan`.
- A held key gives one `key_down`, one `key_repeat` and one `key_up`, or
  another `key_repeat` each time focus leaves and returns during the hold.
  `key_repeat` counts the repeats from `from` to `to`. It is written when
  the key is released, when the window loses focus, or before `end`, with
  that time as `t`. On X11 the log cannot see autorepeat, so Linux logs
  have none.
- A `key_up` without a `key_down` means the key was held before the log
  covers it. A `key_down` without a `key_up` means the key was still held
  at `end`. In a window recording, a logged key's `key_up` is kept even
  after focus moves away.
- `focus` appears only in window recordings, at 0 ms and on each change.
  Keys typed while it is `false` are not logged. If the recorder falls more
  than 50 ms behind, a window recording also skips the delayed keys, because
  it can no longer tell which app they were typed in.
- Only keys are logged, not the text they produce. Text composed with an
  input method (IME) is not recorded.

Windows may miss input from elevated apps. Linux requires XInput 2.1 or
later. On XWayland only X11 input is available. On X11 a window recording
can log keys while a program that grabs the keyboard without taking focus,
such as some screen lockers, is active. If FFmpeg omits the X11
start time, the log fails. If the video succeeds but the log fails,
`stop` reports an error with the saved video path in `Video saved`.

## CLI (for AI agents and scripts)

The CLI returns JSON and shares one recorder with the desktop app.
If the app is closed, the recorder starts without a window or global hotkey.
Use `pxlspool-cli` for the Linux app and `pxlspool-cli.exe` for the Windows
app. Both can be run from bash in WSL. The Windows CLI also works from PowerShell.

`pxlspool-cli.exe` is built in the same folder as `pxlspool.exe` and is included in the
installer together with the GUI. It is not added to PATH, so take its location in the install folder and
call it by its full path.

### Commands

```
pxlspool-cli start --max-duration <SECONDS>
                     [--monitor <N> [--region <X,Y,WIDTH,HEIGHT>]
                      | --window <HWND> | --process <NAME>
                      | --window-title <TEXT> [--process <NAME>]
                      | --window-title-exact <TEXT> [--process <NAME>]]
                     [--codec h264|hevc|lossless]
                     [--preset low|standard|high | --video-bitrate <KBPS>]
                     [--fps 30|60] [--audio on|off|on:<KBPS>] [--cursor on|off]
                     [--input-log on|off] [--output <FILE>]
pxlspool-cli stop
pxlspool-cli status
pxlspool-cli quit
pxlspool-cli list monitors
pxlspool-cli list windows
pxlspool-cli --help
```

- `start`: starts recording. `--max-duration` (an integer of 1 or more, in seconds) is required and
  specifies the recording time limit. With no target, recording uses the primary
  monitor on Windows or native X11 (the first active output if X11 has no primary).
  On XWayland, including WSLg, `list monitors` is empty and you must select a window.
  `--monitor` and `--window` cannot be given together.
  Use the values that `list` returns.
  Add `--region` to `--monitor` to crop one monitor without opening the picker.
  Coordinates are physical pixels from its top-left corner. Width and height
  must be even and at least 2. The entire rectangle must fit on the monitor.
  For example, `pxlspool-cli start --max-duration 15 --monitor 1 --region 100,200,1280,720`
  records a 1280 × 720 area starting at (100, 200) on monitor 1.
  On success, `output` is the full path of the file the recording is written to.
  It does not mean that the recording succeeds. `settings` gives the targets
  the app requested after applying overrides. These values neither measure the
  result nor confirm that the encoder accepted the targets. Both bitrates are
  `null` for lossless.
  `audio_bitrate_kbps` is also `null` when audio is off.
  ```
  {"ok":true,"output":"C:\\Users\\me\\Videos\\pxlspool\\pxlspool_20261017_103000.mp4","settings":{"audio_bitrate_kbps":192,"codec":"h264","fps":60,"video_bitrate_kbps":15000,"with_audio":true,"with_cursor":true,"with_input_log":false}}
  ```
  - **Choosing a window by name**: `--window-title <TEXT>` matches any title that
    contains the text. `--window-title-exact <TEXT>` matches the whole title.
    Both ignore case. Empty title and process filters are usage errors (exit code 2).
    `--process <NAME>` matches the executable name exactly,
    ignoring case, and `.exe` can be omitted. You can combine either title filter
    with `--process` to select a window that matches both. Using both title filters
    together or combining any of these filters with `--monitor` or `--window` is a
    usage error (exit code 2). When there are zero or several matches, recording does not
    start, and `ok:false` and `candidates` are returned (see below).
    A window whose process cannot be opened (such as an app running as administrator)
    has `process` set to `null` and does not match `--process`. Select such
    windows by title or with `--window`.
    `--window-title` can also match a console (such as cmd.exe) whose title shows
    the running command line. Combine it with `--process`, or
    check `candidates` and specify the hwnd with `--window`.
  - **Per-recording setting overrides**: `--codec` (`h264` / `hevc` / `lossless`),
    `--preset` (`low` / `standard` / `high`), `--fps` (`30` / `60`),
    `--audio` (`on` / `off` / `on:<KBPS>`), and `--cursor` and `--input-log` (each `on` / `off`)
    override the app settings for one recording. Omitted items use the saved settings.
    `--preset` selects the named preset for that recording even when a custom video
    bitrate is saved.
    The saved settings (`settings.json`) are not changed. During the recording the
    summary in the GUI shows that recording's settings, and the overrides do not
    change the controls in "Settings".
    The size warning estimate uses the overridden values. An invalid value gives exit code 2.
  - **Explicit video bitrate**: `--video-bitrate <KBPS>` sets the target video bitrate
    of that H.264 / HEVC recording in place of the saved preset or custom bitrate, as a
    whole number of kilobits per second (1 kbps = 1000 bit/s) from 500 to 200000. It is a target the
    encoder aims for, not a measurement: the bitrate of the file depends on the content.
    It cannot be combined with `--preset` or with `--codec lossless` (exit code 2).
    When the saved codec is lossless, give `--codec h264` or `--codec hevc` as well;
    otherwise `start` returns `ok:false` and nothing is recorded.
    An encoder can still refuse a value inside the range. On Linux, `start` then
    fails. On Windows, the failure appears in `status` or `stop` after `start`
    has succeeded.
  - **Audio bitrate** for H.264 and HEVC only. Use `--audio on:96`, `on:128`,
    `on:160` or `on:192` to record system audio at the chosen AAC target in kbps.
    The measured bitrate can differ. `--audio on` keeps 192 kbps. The bitrate form
    is refused with `--codec lossless` (exit code 2) or when the saved lossless
    codec still applies (exit code 1).
  - **Choosing the output file**: `--output <FILE>` lets you specify the file to create
    directly. When it is omitted, the file is named automatically in the save folder,
    as before.
    - The extension must match the codec actually used (`.mp4` for H.264 / HEVC,
      `.mkv` for lossless; case-insensitive). Otherwise the result is `ok:false`.
    - With input logging on, an existing `<FILE>.input.jsonl` also blocks
      that name. Automatic naming skips it.
    - If the output file already exists, the result is `ok:false` and
      recording does not start. For a lossless recording on Windows, temporary files in the same place
      (`<FILE>.video.tmp.mkv` / `<FILE>.audio.tmp.wav` /
      `<FILE>.finalizing.tmp.mkv`; for example: `demo.mkv.audio.tmp.wav`) that are left over also give `ok:false`.
      Leave the output and temporary paths alone until finalization completes.
      Creating or replacing files there during recording can cause data loss.
    - Missing folders are created.
    - A relative path is resolved against the folder where you ran the CLI.
    - **Linux** accepts UTF-8 paths such as `./demo.mp4` and `/home/me/Videos/demo.mp4`.
      FFmpeg writes directly to the file reserved by the app. Keep its name and location
      unchanged until `stop` finishes. If startup fails and the file is still empty, the app
      removes it, and you can use the name again. On some file systems, such as a Windows
      drive under WSL, the empty file stays. If `error` names a file, check it and choose
      another filename for the retry.
    - **Windows** requires a Windows path. A path with no drive letter and no UNC
      prefix that starts with `/` or `\` (such as `/home/u/x.mp4`) is a usage error
      (exit code 2). From WSL, convert absolute paths with `wslpath -w`,
      as in `--output "$(wslpath -w /mnt/c/Users/<you>/Videos/demo.mp4)"`.
      `wslpath -w` does not convert relative paths (`./demo.mp4` is printed as plain `demo.mp4`,
      without conversion).
    - On Windows, lossless can save to locations on the WSL side such as `\\wsl.localhost\...`.
      H.264 / HEVC, because of a limitation of the current encoder, also cannot save directly to a regular
      network share (`\\server\share\...`), an extended UNC path (`\\?\UNC\...`),
      a mapped network drive, or a link that resolves to
      a network location.
      These destinations are rejected both as the save folder setting and with `--output`
      before recording starts, and the CLI `start` returns `ok:false` immediately.
      Save on a local drive, or use lossless. When the CLI runs in a folder on the Linux side, a relative
      `--output` resolves to `\\wsl.localhost\...`, so with H.264 / HEVC it is
      rejected.
    - On Linux, `start` waits for FFmpeg to report video frames and write a nonempty
      file. This wait counts toward `--max-duration`. If the time limit expires
      before video is ready, `start` fails and the reserved file may be incomplete.
      On Windows, `start` waits for the encoder to take the first image, and fails if the
      encoder does (for example, if HEVC is unavailable). After 2 seconds without an image,
      for example from a minimized window, or when the encoder is very slow to start, the
      reply comes first and the encoder can still fail later.
      Check `status` or `stop` for the recording result. On Windows startup failure the app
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
  (`null` if none). `settings` keeps the same targets during and after the
  recording, including recordings started from the GUI or hotkey. It is `null`
  before the first recording and after a start that failed before recording
  began. Otherwise it belongs to the recording whose `saved_path` or `error`
  `status` shows.
  ```
  {"error":null,"ok":true,"recording":false,"saved_by_hotkey":false,"saved_path":"C:\\...\\pxlspool_20261017_103000.mp4","settings":{"audio_bitrate_kbps":192,"codec":"h264","fps":60,"video_bitrate_kbps":15000,"with_audio":true,"with_cursor":true,"with_input_log":false},"stopped_by_time_limit":false,"warning":null}
  ```
- `quit` closes the app and returns `{"ok":true}` once the app process has exited.
  If a recording is running or has ended but has yet to be finalized, the app
  refuses to quit and leaves the recording alone. Run `stop` first, then `quit`.
  If the app accepts the request but has not exited after 10 seconds, the CLI
  returns `ok:false` with exit code 1. The app may still be closing.
  `quit` never launches the app. If it is closed, the CLI returns
  `{"ok":false,"error":"pxlspool is not running"}` with exit code 1.
- `list monitors` / `list windows`: the list of targets that can be passed to `start`.
  ```
  {"ok":true,"monitors":[{"index":1,"name":"...","primary":true,"width":1920,"height":1080}]}
  {"ok":true,"windows":[{"hwnd":1234567,"title":"...","process":"notepad.exe"}]}
  ```
  `process` is the executable name or `null` if unavailable (for example, a
  Windows app running as administrator or an X11 window without a process ID).
  On Linux, a window reporting a different host name also has `process: null`.
  X11 clients supply their own process IDs and may omit the host name.
  If clients share a display across machines or PID namespaces, check the
  window title and use the listed handle to select the intended window.
  The monitor `index` is the Windows display number (starting at 1) or the
  Linux X11 output identifier. Numbers can be skipped. Pass the value shown
  to `--monitor` as is. On Linux, pass the numeric `hwnd` from `list windows`
  to `--window`. The running app assigns this handle to a particular window
  because X11 can reuse a window ID. List the windows again after reopening
  the target or restarting pxlspool.
- `--help` or no arguments: prints the usage to stderr and exits with code 2.

The app itself (`pxlspool`) only answers `--help` (`-h`) and `--version`.
Use `pxlspool-cli` for all other commands. On Windows, `pxlspool.exe` is a
windowed program, so you only see its help and version text when you redirect
stdout, for example through a pipe.

### Output and exit codes

- A call whose arguments were parsed successfully writes exactly one JSON object
  to stdout. Non-ASCII characters are escaped as `\uXXXX`, so in any shell
  code page the output is not garbled and can be read directly with `jq` or `ConvertFrom-Json`.
- Success is `{"ok":true,...}`, and failure is `{"ok":false,"error":"<message>"}`.
- If title or process filters match zero or several windows, recording does not start.
  The failure response includes `candidates` (an array of `{"hwnd","title","process"}`).
  With zero matches it holds all windows, and with several matches only the matching windows.
  If several windows match, narrow the filter with `--window-title-exact` or `--process`,
  or pass the hwnd from `candidates` with `--window`.
  ```
  {"ok":false,"error":"<message>","candidates":[{"hwnd":1234567,"title":"...","process":"notepad.exe"}]}
  ```
- Exit codes: `0` success / `1` the operation failed or the app cannot be reached /
  `2` usage error (nothing is printed to stdout, and the usage is printed to stderr).

### Typical workflow

`start` → task → `stop`. Pass the longest time the task can take as `--max-duration`.
When that time has passed, the app stops and saves the recording by itself (even if `stop` is forgotten,
the recording does not keep running).

Save the result of `stop`. It closes a CLI-only instance after finalization,
including on failure. A later `status` or `stop` then reports that pxlspool
is not running. Scripts should omit `quit` because it can close a user's app.

On **Linux and WSLg**, run the CLI from the checkout root after the
[Linux build](#linux-and-wslg). List windows and replace `5123456789123456` with
the `hwnd` of your target. This example uses a relative output path and
turns off audio for this recording.

```bash
CLI=./src-tauri/target/debug/pxlspool-cli
"$CLI" list windows
if "$CLI" start --max-duration 120 --window 5123456789123456 --codec h264 --audio off --output ./demo.mp4
then
  "$CLI" status
  # Perform the task in the selected window.
  "$CLI" stop
fi
```

The **Windows** examples below use the [x64 release build](docs/releasing.md#windows-x64).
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

- `start` and `list` launch the adjacent `pxlspool` or `pxlspool.exe` if needed
  and wait up to about 10 seconds to connect. If the app ends with an error
  meanwhile, they fail at once with its exit status. Opening the app normally at
  any point shows the window, enables the configured hotkey and keeps the
  app open after `stop`. An already open app also stays open.
- A CLI-only instance exits on `stop`. The CLI waits up to 10 seconds for
  exit after receiving the result. If it cannot confirm exit, it warns on
  stderr and still prints the recording result on stdout.
- Without `stop`, a CLI-only instance exits after 60 seconds with no recording
  and no requests. This gives you time to use Linux window handles after
  `list windows` or collect a result after an automatic stop. A later `stop`
  cannot return the result, so keep the `output` path from `start`. Each request
  resets the idle timer. After exit, list windows again for fresh handles.
  `stop`, `status`, and `quit` require a running app.
- On **Linux**, use the same `DISPLAY` as the running app. A different
  supplied value prevents listing targets, starting a recording or bringing
  the GUI to the front. You can still use `status`, `stop`, and `quit`.
- On **Windows**, when the GUI is open and a recording starts from the CLI,
  if "Minimize when recording starts" is ON, the window is minimized without activating another
  window, and however the recording stops, the window is not restored or brought to the front.
  Even when a recording started with the record button in the app or the hotkey is ended by the CLI `stop`,
  `status`, or `start`, the window is neither restored nor brought to the front.
  A recording both started and stopped with the record button in the app or the hotkey brings back
  the window that it minimized.
- **Telling why a recording ended early**: if, before you run `stop` yourself, `status`
  returns `recording:false`, the recording has ended early (`--max-duration`
  elapsed, the target window was closed, or a person stopped it with the record button in the app or
  the hotkey). When it stopped because `--max-duration` elapsed,
  `stopped_by_time_limit:true` is shown, and when it was stopped with the hotkey,
  `saved_by_hotkey:true` is shown in `status`, so the cause of the stop can be told apart
  directly (when the window was closed and when it was stopped with the record button in the app,
  both are `false`). After a successful recording, `status` and a later
  `stop` return the same saved path and `stopped_by_time_limit` value.
  A CLI-only instance forgets them when it exits after 60 idle seconds, but the file
  remains at the `output` path that `start` returned.
  A suspend of 30 seconds or more and an almost full drive also end a recording,
  with an error. On Linux, losing the capture target is an error too, and so is a
  recording that gets no new video frames for about 30 seconds. Check `status.error`
  before using the file.
- **When ok:false still leaves a file** on Windows, check `error` in the
  `stop` or `status` result. If the app saved the video despite an error,
  the message contains `Video saved: <path>`. When the lossless
  audio mux failed, it also contains `Audio left as WAV: <path>`.
  This applies to a failure to capture system audio during an MP4 or lossless recording (the audio device
  was removed, for example), an MP4 recording that ended early with an error but whose file was completed,
  a failed lossless audio mux, and lossless encoding that could not keep up
  (the message contains `Lossless encoding could not keep up with the recording`).
  If the app could not check the temporary audio file after an audio error,
  `Check for a WAV file: <path>` indicates where to look for recoverable audio.
  If the WAV header declares less audio than the file contains, the video
  may include only that portion. If the video already has a longer audio
  track, the app keeps that track. In either case it keeps the original WAV
  and reports its path. Keep it for recovery even if the video plays with sound.
  If capture fails before muxing, `Check for temporary files` lists possible
  recovery paths. A failure on the first frame can leave no video file.
  Even on `ok:false`, check whether a file exists at this path.
- **On Linux**, `error` ends with `Video saved: <path>` if a failed recording left a
  readable file, even when FFmpeg itself failed. It holds the footage up to that
  point. If `error` ends with `Output reserved` and a path instead, that file can be
  empty, partial or, as an MP4, unplayable. The app checks that an MP4 has its
  index, not the footage itself.
- **When a recording ends on its own**, the first operation to finalize it reports
  any error. If that operation is `start`, it returns the failure once. If the GUI,
  `status`, or `stop` already finalized the recording, the next `start` can proceed.
  A successful `status` request returns `ok:true` and exits with code 0 even if
  the recording failed. Check its `error` field before starting another recording.
- **One recording at a time**: `start` while recording gives `{"ok":false,"error":"Already recording"}`
  (exit code 1).
- **Size warning**: if, at `start`, the estimated file size for recording the full `--max-duration`
  exceeds 4 GiB, recording starts, but the JSON includes `warning`.
  If the GUI is open, it also shows the warning. On Windows the taskbar button flashes. A window in the
  tray comes back to the taskbar, minimized and without taking focus, and stays there until you open it.
  For H.264/HEVC the estimate adds the audio target (192 kbps by default) to the video
  bitrate when audio is on. For lossless it uses about 0.46 bytes/pixel/frame
  (about 75 seconds at 1080p60 as a rule of thumb). On Linux the estimate
  adds 0.125 bytes/pixel/frame for sizes that need an opaque alpha channel.
  The lossless estimate is a rough figure that depends on the screen content. After seeing the warning,
  you can review `--max-duration`. A recording started with the record button in the app or the hotkey
  shows no warning.
- **Settings come from the saved GUI settings** unless overridden with `start`
  options. The app uses the saved codec, frame rate, audio, cursor, input log, save folder
  and other settings by default.
  Without `--preset` or `--video-bitrate`, H.264 and HEVC use the saved custom
  bitrate if set, otherwise the saved preset. Lossless ignores both. Overrides
  apply only to that recording and leave the saved settings unchanged. Use
  `--output` to specify the complete file path for one recording.
- The **Linux CLI** uses an abstract Unix domain socket named for the
  effective user ID and root filesystem identity. The CLI and GUI both check
  the peer's user ID. Other processes running as your Linux user can control recording.
- The **Windows CLI** communicates with the app over the local named pipe
  `\\.\pipe\pxlspool-<user SID>`. The pipe is owned by that Windows
  user, and only that user can access it. The CLI does not communicate with a pipe owned
  by another user. Any process running as the same Windows user
  can start and stop recording through this pipe. It cannot be controlled from
  other machines.

## Build and run

### Linux and WSLg

#### Download the Linux release

The Linux x64 build is tested on Ubuntu 24.04. Download
`pxlspool-0.3.0-linux-x64.tar.gz` and `SHA256SUMS` from the
[same release](https://github.com/adhi-jp/pxlspool/releases/tag/v0.3.0).
In the download directory, install the runtime dependencies and check the archive.

```sh
sudo apt install libwebkit2gtk-4.1-0 libgtk-3-0t64 ffmpeg
sha256sum --check --ignore-missing SHA256SUMS
```

Once the Linux archive reports `OK`, extract it and start the app.

```sh
tar -xzf pxlspool-0.3.0-linux-x64.tar.gz
cd pxlspool-0.3.0-linux-x64
./pxlspool
```

Keep both executables and the `licenses/` directory together. In a folder that
you can write to, the app [updates itself](#automatic-updates).
Use `./pxlspool-cli` in the same directory for the [CLI](#typical-workflow).
See the [Linux recording requirements](#linux-recording-requirements) for
X11, XWayland and system audio.

#### Build from source

Install Rust, Node.js, pnpm and the
[Linux prerequisites for Tauri](https://v2.tauri.app/start/prerequisites/),
including GTK 3 and WebKitGTK 4.1 development files. Check the
[Linux recording requirements](#linux-recording-requirements) below.
Use Linux tools from the checkout root in a graphical Linux or WSLg session.

```sh
pnpm install --frozen-lockfile
pnpm tauri build --debug --no-bundle
./src-tauri/target/debug/pxlspool
```

Keep `pxlspool-cli` next to `pxlspool` for [CLI startup](#typical-workflow).
For development, use `pnpm tauri dev` after installing dependencies.
See [Development](docs/development.md#linux-and-wslg) for Linux build checks.
Linux builds use the system FFmpeg. No Linux installer is provided.

### Windows

Clone the repository into the WSL file system and install the Windows toolchain.
Set up the FFmpeg sidecar before building, including for `cargo check`. See
[FFmpeg sidecar for Windows](docs/development.md#ffmpeg-sidecar-for-windows) for artifact installation and verification
or [build FFmpeg locally](tools/ffmpeg/README.md).

Run `tools/windows/dev.sh` from WSL for development. It syncs the checkout into
`%LOCALAPPDATA%\pxlspool-mirror`, installs dependencies, and launches the app.
**Reserve that Windows folder for the build mirror.** Sync overwrites files
and removes files that have disappeared from the checkout.

Run the browser tests with `pnpm test:ui` in the Windows build mirror.
They use Node and Microsoft Edge on Windows, and mock the actual recording.
If Edge is not in its standard location, set `EDGE_PATH` to the path of its executable.

## Requirements

### Linux recording requirements

- A graphical X11 session with `DISPLAY` set, or XWayland for individual
  X11 windows. The GUI and recording target must share an X display.
- System `ffmpeg` on the GUI's `PATH` (tested with FFmpeg 6.1.1, 7.1.6, 8.0.1 and 9.1;
  7.1 or later also protects MP4 files [when a recording is cut off](#linux-capture)), with
  `x11grab` including `window_id`, the seekable `fd` output protocol,
  and the encoder for your chosen format. H.264 and HEVC use the software
  encoders `libx264` and `libx265` respectively. Lossless uses `utvideo`
  with `gbrp` and median prediction. If the pixel count is not divisible
  by four, it uses `gbrap` with opaque alpha to avoid truncated frames in
  system FFmpeg. This preserves the exact width, height and RGB values.
  Resize a 1×2 or 2×1 window before recording it in lossless mode.
- "Record system audio" is on by default. It requires FFmpeg with PulseAudio
  input and an AAC (MP4) or FLAC (MKV) encoder. pxlspool requests only the
  Linux playback monitor `@DEFAULT_MONITOR@`. If your PulseAudio-compatible
  server has no usable monitor, recording fails. Disable "Record system audio"
  or pass `--audio off` to record video alone. The recorder never falls back
  to a microphone.

Check local FFmpeg support with `ffmpeg -hide_banner -h demuxer=x11grab`,
`ffmpeg -hide_banner -h protocol=fd`, `ffmpeg -hide_banner -devices`
and `ffmpeg -hide_banner -encoders`.

### Windows recording requirements

- Windows 11 (tested on the development machine, build 26200; other environments are untested)
- A GPU with hardware encoding (verified on one development machine only;
  without an H.264/HEVC encoder, starting a recording fails with an error)
- H.264 / HEVC recording requires Windows 11 24H2 (build 26100) or later
  because it uses `GraphicsCaptureSession.MinUpdateInterval`. On earlier builds,
  starting an H.264 / HEVC recording fails with an error. Lossless recording
  uses this API when available and still works without it.
- The Windows installers include `ffmpeg.exe` for lossless recording.

## Known constraints

Neither platform repairs an unfinished recording after a crash or supports pause/resume
or microphone recording.

### Linux capture

Keep the target window visible, unobscured and at its original size.
X11 window capture depends on the display server and compositor. Covering,
minimizing, resizing or closing the window can affect the image or end
capture. Moving any part of the window past the edge of the screen or making
the window smaller ends the recording with an error. A region must fit within
one monitor. To see the desktop through the selection overlay, enable
compositing in your X11 session. H.264 and HEVC pad odd window dimensions to
the next even size. Check `status` or `stop` for errors before using the output.

Stop recording before closing the target. pxlspool watches for the window's
destruction and reports an error if it disappears during capture. If another
window receives the same X11 ID immediately, a partial file may contain frames
from that window before the recorder receives the notification.

For monitor and region recording, stop before disconnecting the selected
monitor or changing its position or resolution. The recorder stops with an
error if it detects that the selected output has changed. A few frames from
the new layout may be captured before the change is detected.

If the target is lost, or no new video frames arrive for about 30 seconds,
the recorder ends with an error and gives FFmpeg up to 10 seconds to finish
the file. The system clock being set back or a stalled audio server can stop
the frames. If the file is readable afterwards, the error ends with
`Video saved: <path>`. The same applies when FFmpeg itself fails.

Closing the GUI waits for FFmpeg to finish. A failed recording can also leave
a partial file. With FFmpeg 7.1 or later, an MP4 that FFmpeg could not
finish, for example because the app crashed or was killed, normally stays playable
except for about the last second. Some players show only its first second.
`ffmpeg -i <file> -c copy <new file>.mp4` turns it into a regular MP4.
With an older FFmpeg the unfinished file is unplayable.

### Windows capture

- **Yellow border**: while recording, by Windows design (Windows Graphics Capture),
  a yellow border is shown around the recording target. Unpackaged apps cannot remove it.
- **MP4 file size and motion**: pxlspool requests variable bitrate for H.264 and HEVC
  so that simple scenes can take less space. It uses the selected target for both the
  average and requested peak. Actual rates depend on the encoder and can exceed
  the target, especially during rapid changes. H.264 also requests a keyframe
  every 60 frames. During setup, pxlspool can retry without that interval and
  fall back to the encoder's default rate control if needed.
- **Frame timing** depends on how often Windows delivers new images. MP4
  recording starts its clock when the encoder is ready. The recorder can
  place two closely timestamped updates in adjacent frames when the display
  is updating at the recording rate. If capture or encoding falls behind,
  the video may repeat images or skip intermediate changes.
- **Lossless recordings are huge**: in one measured example, a 1080p60 recording of about 2 min 9 s
  was about 7.4GB (about 57MB/s). The size depends strongly on the screen content and can in theory
  approach the uncompressed size (about 370MB/s at 1080p60; Ut Video stores 3 bytes per pixel).
  Allow space for the video and, with audio on, the temporary WAV. If the
  app needs to rebuild the audio track from that WAV, it also needs room
  for a second copy of the video.
  If recovery fails, the app tries to save the video at the output path and
  leaves the WAV alongside it. The video may already contain part of the audio.
  If encoding cannot keep up (high resolution or frame rate), the video stays saved. An error is reported
  at stop when the recording ended up 2 seconds or more off (see "When ok:false still leaves a file" above).
- **Long lossless recordings with audio** use a temporary 48 kHz, 16-bit stereo
  PCM WAV. Its 4 GiB limit is reached after about 6 hours and 13 minutes. Video continues, but
  no more audio is written and stopping reports the audio error.
- **Audio at recording boundaries**: about 0.4 seconds at the start and about 0.3 seconds at the end
  of a recording may have silent audio (the sync between video and audio itself is preserved).
- **Resizing the recording target**: if the target window is resized during a lossless recording,
  the recording ends normally at that point and what was recorded until then is saved. H.264 / HEVC
  keeps recording at the size of the first frame (any growth is cropped, anchored at the top left,
  and any shrinkage is padded with black). For a window with an odd width or height,
  H.264 / HEVC drops the last column or row on Windows to keep the encoded dimensions
  even, while Linux pads to the next even size.
- **Region recording**: the yellow border is shown around the whole monitor, not the region.
  If the monitor resolution changes during recording, a lossless recording ends normally at that point.
  H.264 / HEVC ends with an error when the region no longer fits on the screen. If the video up to that point
  was saved, the error names it. Select the region within one monitor (a region spanning multiple monitors
  cannot be selected).
- **Hotkey conflicts**: if the default Ctrl+Shift+F9 (or the key you set) is used by another app,
  pxlspool launches without the hotkey (the record button still works). "Settings" shows the error.
- **Closing the window and signing out**: closing the window while recording
  finalizes the recording, then the app exits. The window disappears immediately, and for a lossless
  recording with audio a recovery mux may continue in the background. If finalization
  fails, a message box reports it. On Linux, Ctrl+C, closing the terminal that runs the
  app, and `kill` (SIGTERM) do the same, but report a failure only on stderr. An app
  started with `nohup` keeps running when the terminal closes. A Windows sign-out, restart, or
  shutdown also finalizes the recording, but a long finalization (lossless with audio)
  may not finish before Windows ends the process.
- **Audio device**: system audio recording follows the default output device. If the default
  changes or the device is disconnected during recording, a short gap (usually under a second)
  is silent until recording continues from the new default. If system audio is still unavailable
  at stop, or was unavailable for 2 seconds or more in total, stopping reports it as an error and
  the video is still saved. An app set to play on a device other than the default is not recorded.

## License

pxlspool is distributed under the [MIT License](LICENSE).
Third-party components retain their own terms. This repository includes the
[windows-capture license](src-tauri/vendor/windows-capture/LICENCE) and the
[Fluent UI System Icons license](src/lib/LICENSE-fluentui-system-icons.txt).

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

The [Windows release build](docs/releasing.md#notices)
generates the application notices. See [SOURCES.txt](src-tauri/licenses/application/SOURCES.txt)
for their scope and the source of the unmodified MPL 2.0 component.

### Automated Windows and Linux releases

[Build and release Windows and Linux](.github/workflows/release.yml) runs on every
push to `main`. You can also run it manually on `main`. Both paths build
and test the app and [Windows FFmpeg sidecar](tools/ffmpeg/README.md), verify
both installers and the extracted Linux archive, and save a `release-prep`
artifact without publishing.

Releases after `v0.1.1` use hyphens in the download names.

- Windows installers — `pxlspool-<version>-windows-x64.exe` and `pxlspool-<version>-windows-x64.msi`
- Linux archive — `pxlspool-<version>-linux-x64.tar.gz`, which extracts to `pxlspool-<version>-linux-x64/`.
  Automatic updates on Linux use the same archive.
- Windows update archive — `pxlspool-<version>-windows-x64-update.tar.gz` with the files of a setup EXE installation.
  Only the app's automatic updates use it.

**Pushing a new stable tag such as `v0.3.0` publishes a GitHub Release
automatically after all checks pass.** Restrict who can create `v*` tags
and block tag updates and deletions in the repository rulesets. Only
the publish job requests `contents: write`.

1. Match the version in `package.json`, `src-tauri/tauri.conf.json`,
   `src-tauri/Cargo.toml` and the pxlspool entry in `src-tauri/Cargo.lock`.
2. Push to `main` and check both installers and the Linux archive for that commit.
3. When ready to publish, tag that commit and push just the new tag.
   For example, use `git tag -a v0.3.0 <commit> -m "pxlspool 0.3.0"`
   followed by `git push origin refs/tags/v0.3.0`.

A tag run needs the [signing key for updates](docs/releasing.md#signing-key-for-updates).
Without its public half in `src-tauri/tauri.conf.json` or its secret half in the
environment `release` on GitHub, the run stops and publishes nothing.

The tag must be `vMAJOR.MINOR.PATCH` and point to a commit on `main`'s
history. The tag run rebuilds and verifies the Windows MSI and NSIS installer,
the Windows update archive, the Linux x64 archive and `ffmpeg-source.zip`. It
generates release notes and uploads those five files with a shared `SHA256SUMS`
and `latest.json`, seven files in all. `latest.json` names the version and holds
the download addresses and signatures of the two archives for the app's update check.
The workflow stops if a draft or release
already exists for the tag. If a failed upload left an incomplete draft,
review and discard that draft before retrying the failed job. Use a new
version for corrections to an already published release.

### Redistributing binaries

When distributing either Windows installer, the Windows update archive or a portable Windows copy, offer the matching
**ffmpeg-source.zip** alongside the download at no extra charge. Keep the
source available while distributing the binaries. Use the ZIP and
`SHA256SUMS` from the same run. GitHub Actions artifacts expire.

Adding to PATH and code signing of the Windows programs are not set up yet.

TAURI is a trademark of The Tauri Programme within the Commons Conservancy.
