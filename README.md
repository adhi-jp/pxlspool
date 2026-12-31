# pxlspool

A screen and app recorder for Windows and Linux. Save H.264 or HEVC video
as MP4, or lossless RGB video (Ut Video) as MKV.

Download the [latest release](https://github.com/adhi-jp/pxlspool/releases/latest)
for [Windows x64](#windows) (setup EXE or MSI) or [Linux x64](#linux-x64) (tar.gz).

| Environment | What you can record |
| --- | --- |
| Windows | A monitor, a window or a region of one monitor |
| Linux on X11 | A monitor, an X11 window or a region of one monitor |
| WSLg and other XWayland sessions | Individual Linux X11 windows |

In WSL, choose the edition based on what you want to record. Run the
[Linux edition](#linux-x64) for Linux apps on WSLg. Use the Windows
edition for the Windows desktop and Windows apps. The Linux edition cannot
capture native Wayland windows or desktops.

## Install

### Windows

Check the [Windows recording requirements](#windows-recording-requirements),
then run the setup EXE or the MSI. Only an installation by the setup EXE
[updates itself](#automatic-updates). The Windows programs are not code-signed.

To update an existing setup EXE installation by hand, stop any recording, let
it finish saving and wait for all `pxlspool-cli.exe` commands to finish before
running Setup over it. Setup closes pxlspool for you, but not while it is
recording or saving. The uninstaller of 0.4.1 and earlier closes it even then.
If Setup offers Retry, stop the recording, wait for any other update to finish
and make sure the app and CLI have closed before choosing it. If you cancel,
run Setup again before opening pxlspool.

Use the same installer type for updates. To switch types, quit pxlspool,
wait for all CLI commands to finish and uninstall the current version before
running the other installer. To keep your settings, leave the option to
delete app data unchecked when uninstalling the setup EXE installation.

If you installed both types in the same folder under one Windows account,
remove the MSI first, regardless of which you installed first. Use the
original MSI file to uninstall it. If needed, download the same file again
from its release. Removing the MSI can leave the Setup entry and
`uninstall.exe` even though the app is gone. Run that `uninstall.exe`,
then reinstall pxlspool using just one installer.

For a portable copy, keep `pxlspool.exe`, `pxlspool-cli.exe`, `ffmpeg.exe` and the
complete `licenses/` folder of an installation together. The PC also needs the
[Microsoft Edge WebView2 Runtime](https://developer.microsoft.com/en-us/microsoft-edge/webview2/)
to open the app window.

### Linux x64

The Linux x64 build is tested on Ubuntu 24.04. Download
`pxlspool-0.5.2-linux-x64.tar.gz` and `SHA256SUMS` from the
[same release](https://github.com/adhi-jp/pxlspool/releases/tag/v0.5.2).
In the download directory, install the runtime dependencies and check the archive.

```sh
sudo apt install libwebkit2gtk-4.1-0 libgtk-3-0t64 ffmpeg
sha256sum --check --ignore-missing SHA256SUMS
```

Once the Linux archive reports `OK`, extract it and start the app.

```sh
tar -xzf pxlspool-0.5.2-linux-x64.tar.gz
cd pxlspool-0.5.2-linux-x64
./pxlspool
```

Keep both executables and the `licenses/` directory together. Use a writable
folder you own for [automatic updates](#automatic-updates).
Use `./pxlspool-cli` in the same directory for the [CLI](#typical-workflow).
See the [Linux recording requirements](#linux-recording-requirements) for
X11, XWayland and system audio. The app uses the system FFmpeg. No Linux
installer is provided.

## Usage

1. Launch the app and choose the recording target (Monitor / Window / Region).
   WSLg and other XWayland sessions offer only Window capture.
   The monitor list shows the number of each monitor and marks the primary one,
   which is selected at the start. The window list is reloaded when you choose
   Window or return to pxlspool. If an app is missing, open a visible window
   with a title and press "Refresh window list". For a GTK app that starts on Wayland, try
   launching the target with `GDK_BACKEND=x11`, then refresh the list.
   If the selected window disappears from the refreshed list, choose another
   window. The record button is available once you select a target.
   After you connect, remove or change a monitor, press "Refresh monitor list" in
   Monitor or Region mode, and choose again if the selected monitor is gone or replaced.
   On Windows, the app also checks that the selection still matches the connected
   display when you press "Select region" or start recording.
   In a window-only session, "Refresh window list" also looks for monitors.
   - **Region**: choose a monitor and press "Select region", and the screen of that monitor
     dims. Drag to draw a region, drag inside it to move it, and use the corner and edge
     handles to resize it. With no selection, the first arrow key creates a centered region
     about half the monitor's width and height. Arrow keys move it by 1 physical pixel,
     or 10 with Shift+arrow. Ctrl+arrow resizes the right or bottom edge by 2 physical pixels,
     or 20 with Ctrl+Shift+arrow. "Confirm" or Enter confirms, and Esc cancels.
     The region width and height are made even (in physical pixels).

     A black and white outline marks the confirmed region. Clicks pass through to
     the desktop. Choose **Adjust region** to move or resize it before recording.
     Drag outside the rectangle to draw another one, or press Delete to clear the
     selection and start again. Esc keeps the last confirmed region.

     Hold **Z** while dragging or using the arrow keys to magnify the top-left
     corner 8×. The crosshair marks the corner of the first pixel to record.
     The magnifier uses a snapshot taken when the picker opens. Reopen the picker
     to refresh it, including after a CLI recording interrupts magnification.
     If the snapshot is unavailable, you can still adjust the region.

     During a region recording started with the button or hotkey, the outline is
     fixed outside the video. Edges touching the screen boundary disappear, so
     recording the whole screen leaves no region outline. CLI recordings hide the
     preview outline. Close the picker before starting a CLI recording to keep
     the selection controls out of the video. If the picker cannot confirm
     that it hid the magnifier within two seconds, the CLI start fails.
     Close the picker and retry. Switch to another capture mode to hide
     the outline while idle.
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
   - **Minimize when recording starts** (on by default): pxlspool requests minimization before
     capture on Linux and for screen and region recordings on Windows. For a window recording on
     Windows, it makes the request after capture starts. The minimize animation can still appear
     at the start of the video. When you start and stop with the button or the hotkey, the window
     pxlspool minimized comes back to the front. A window that was already minimized or in the
     tray before the start stays there.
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
   - **Start/stop recording hotkey**: click the key button and press the new key or
     combination. Esc cancels. "Reset to default" restores Ctrl+Shift+F9.
     You can use F1–F24, Home, End, Page Up, Page Down, the arrow keys, Insert,
     Delete, Backspace, Pause, Print Screen, Scroll Lock, volume and media keys
     on their own. Other supported keys need Ctrl, Alt, Shift or Win.
     [Check for conflicts](#hotkey-conflicts) before choosing a key you use elsewhere.
   - **Update automatically** (on by default, see [Automatic updates](#automatic-updates))
3. "Start recording" or the hotkey (**Ctrl+Shift+F9** by default; it can be changed in the settings)
   starts and stops recording. When the hotkey is enabled and registered, the hint
   beside the button shows the start key for a selected target and the stop key
   while recording. After changing targets, wait for the start hint to return
   or use the record button immediately. The hotkey starts recording only if
   the app window confirms the selection. If you see "Hotkey target not updated",
   refresh the list to retry. You can refresh even if the previous update
   hasn't finished. A successful refresh of the same target keeps a pending start.
   If the app cannot confirm the target within two seconds, it reports that
   recording did not start. A timeout or a press without a selected target
   keeps the previous result, including recovery paths from a failed start.
   Check the target and press the hotkey again. Changing or disabling the
   hotkey cancels a pending start. You can still stop an active
   recording with the hotkey even if the app window is unresponsive.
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

pxlspool normally runs once per user on Windows and once per user on each
Linux system. Copies in different folders on the same system share the
running instance.
Launching it again in the same session asks the running app to come to the
front, also from the tray. A second `--background` launch from the CLI exits without showing anything.

On Windows, pxlspool requests that the system stay awake during recording.
The display may still turn off, and manual sleep and closing the lid still work.
On Linux, check your desktop's sleep settings before a long recording.
A suspend or a pause of the app of 30 seconds or more ends the recording there.
The video up to that point is normally kept. A shorter gap usually shows as a still picture.
On Windows, if a pause lasts at least 1 second but less than 30 seconds,
lossless recording fills the gap with the last image from before the pause
if that image is still available.
While the app catches up after resuming, screen changes can still be skipped
or appear early. If you stop right after a pause, the app reports an error
when it is still at least 2 seconds behind, even if it then catches up.
The end of the video can be missing if it cannot catch up in time.
On Linux, a clock change of 30 seconds or more ends the recording. If it happens
while the app waits for the first video frame, the recording fails to start.
A smaller step forward shows as a still picture. A smaller step back loses as much
footage as the clock was set back.

A recording also ends with an error shortly before its drive is full. The app keeps
64 MB plus about 5 seconds of recording free, so that it can finish the file. While
other programs fill the drive quickly, it keeps up to about 1 GB free.
On Windows, a lossless recording cannot start if the drive reports less than
64 MB free.

Audio is 48 kHz stereo, recorded as AAC in MP4 and as FLAC (lossless) in MKV.
On Windows, lossless recording normally writes both tracks into the MKV as
it records. It also keeps a temporary WAV for recovery. If the live audio
queue fills up, "Processing…" can take longer while the app combines the
saved video with the WAV.

Settings changes are saved immediately, except for the video bitrate and the
save folder, which are saved with "Apply" or Enter. The Linux edition keeps its own settings in
`$XDG_CONFIG_HOME/app.adhi.pxlspool/settings.json` (normally
`~/.config/app.adhi.pxlspool/settings.json`). Its default output directory
is `pxlspool` under the configured videos folder or `~/Videos`.
If the app cannot read `settings.json`, it starts with the default settings and
keeps the original contents in `settings.json.broken` when it next saves the settings.
Settings from v0.3.0 and earlier are moved from `jp.adhi.pxlspool` to
`app.adhi.pxlspool` at the first start. If the move and the fallback copy
both fail, the app reads the old file when it can and saves changes under
the new name. If settings already exist under the
new name, the app keeps them even if you later change settings in an older
version. If you return to v0.3.0 by hand, it may use its defaults again,
including system audio on. Check the settings before recording.

Recordings can also be started and stopped from the command line (for AI agents and scripts;
see "CLI" below). Open the app during a CLI recording to stop it with
the record button or the configured hotkey.

## Automatic updates

pxlspool prepares updates in the background. Select "Update ready" in the title
bar (the circular arrow in narrow windows) to see the version. Choose
"Restart now" to install it, or wait until the next time you
start the app. This includes a background start, such as when the CLI
launches the app for `start` or `list`.

During a recording, "Restart now" is disabled. The app can save the download,
but waits for recording to end before it unpacks it. If you start recording
while it unpacks, the app stops unpacking and tries again later. Only a startup
can replace the installed files.

- **Requests** go to GitHub at startup and every 6 hours, or 30 minutes after
  a failed attempt. For an automatic update the app downloads the newer
  version from the GitHub Release. The requests carry no settings or
  recordings. As with any download, GitHub sees your IP address.
- **Download checks** use the signing key built into the app. If the signature
  fails, the app keeps any version already prepared or offers a download link
  if none is ready. The app also checks that the new program can run
  `--version` before it replaces any files.
- **Turning it off** in "Settings" by clearing "Update automatically" stops
  further requests and discards unused downloads. If an update was interrupted
  while replacing files, the next start can still restore the previous version.
- **Manual updates** are needed for Windows MSI and portable installations,
  and when the app cannot use its update folder. With update checks enabled,
  select "Update available" in the title bar, then "Open download page".
  The app can also offer the link if space is low, the download exceeds 256 MiB or
  installation fails three times. Quit the app and let any CLI commands
  finish before updating.
  - For an MSI installation, run the new MSI. To update a portable copy,
    put the [complete set of files](#windows) from an updated installation
    into an empty folder.
  - On Linux, extract the new archive as your user into an empty folder.
  - If you changed folders, update your shortcuts and scripts to use the
    new app and CLI.
- **Recovery** is automatic if the new program starts three times without
  finishing setup. The next start tries to restore the previous version.
  A background start can finish setup without opening the window. After
  that, a failure to open the window will not restore the previous version.
- **If an update was interrupted**, open pxlspool again to let it recover.
  If Windows Setup was interrupted, run Setup again first.
- **If the app still won't open**, quit any running copy. If you used the
  setup EXE or MSI, uninstall and reinstall pxlspool. For a portable Windows
  copy or a Linux archive, follow the manual steps above in a new, empty
  folder. If you return to an earlier release that supports automatic updates,
  turn off "Update automatically" in Settings until a fixed version is available.
- **v0.3.0 and earlier** cannot update themselves. Install a newer version by
  hand once.

The app keeps updates in `.update` inside the installation folder. After
a successful automatic update and cleanup, only a lock file remains.
On Windows, stop any recording, let it finish saving and let any CLI commands
finish before uninstalling so that the uninstaller can remove this folder. The
uninstaller of Setup closes the app for you, but not while it is recording or
saving. Quit the app yourself before you remove an MSI installation.

On Linux, a complete copy of the extracted archive can also update itself.
Keep the installation folder and its `.update` contents under your account.
If other users or groups have more write access to the update files than
to the installation folder, the app can skip automatic installation.
An automatic update leaves the folder name unchanged, even when the name
contains an older version number. The system FFmpeg is unchanged.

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
  On Windows `scan` is 0 for a key without a scan code.
- A held key gives one `key_down`, one `key_repeat` and one `key_up`, or
  another `key_repeat` each time focus leaves and returns during the hold.
  `key_repeat` counts the repeats from `from` to `to`. It is written when
  the key is released, when the window loses focus, or before `end`, with
  that time as `t`. On X11 the log cannot see autorepeat, so Linux logs
  have none.
- A `key_up` without a `key_down` means the key was held before the log
  covers it. A `key_down` without a `key_up` means the key was still held
  at `end`. In a window recording, a logged key's `key_up` is kept even
  after focus moves away. If Windows does not report a release, for example
  because an elevated window took the focus, the `key_up` is written at the
  next press of that key if it comes more than 2.5 seconds after the last
  press or repeat the recorder received for that key. A press at or before
  that limit is treated as a repeat of the old hold. The `key_up` can be
  missing if there is no such press or if focus is outside the recorded
  window and its dialogs at that press.
- `focus` appears only in window recordings, at 0 ms and on each change.
  Keys typed while it is `false` are not logged. A press just as the window
  gets focus back can be missing because the logger must have seen the
  window focused before the press. If the recorder falls more than 50 ms
  behind, a window recording also skips the delayed keys, because it can no
  longer tell which app they were typed in.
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

Both Windows installers put `pxlspool-cli.exe` next to `pxlspool.exe`, by default in
`%LOCALAPPDATA%\pxlspool` (setup EXE) or `%ProgramFiles%\pxlspool` (MSI). It is not
added to PATH, so call it by its full path in the actual installation folder.
A silent MSI install under the same Windows account can reuse the previous
setup EXE folder even after you uninstall that version and specify a
different `INSTALLDIR`. On Linux, `pxlspool-cli` is in the extracted folder.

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
    An encoder can still refuse a value inside the range. `start` then fails. On
    Windows, `start` can reply before the encoder has started (see **Choosing the
    output file** below). The failure then appears in `status` or `stop`.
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
      On Windows, pxlspool reserves each temporary file before writing a
      lossless video, WAV or muxed copy. If a name is taken, the existing file
      stays in place. On drives where Windows cannot confirm a file's identity,
      temporary files can remain even after a successful recording. Check the
      finished video and its audio before removing them.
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
      You can save an absolute network path in Settings. The app checks the
      saved folder or `--output` before creating the output folder or file.
      If the path is rejected, CLI `start` returns `ok:false`.
      Save on a local drive, or use lossless. When the CLI runs in a folder on the Linux side, a relative
      `--output` resolves to `\\wsl.localhost\...`, so with H.264 / HEVC it is
      rejected.
    - On Linux, `start` waits for FFmpeg to report video frames and write a nonempty
      file. The wait lasts up to 10 seconds, even with a longer `--max-duration`.
      The time limit starts when FFmpeg starts, after preparation, and includes
      the wait. If either limit expires before video is ready, `start` fails and
      the reserved file may be incomplete.
      On Windows, `start` waits up to 2 seconds for the encoder to take the first
      image. H.264 and HEVC encoder setup can extend the wait to 10 seconds in
      total. During the wait, `start` fails if capture ends without an image or
      the encoder fails (for example, if HEVC is unavailable). The wait counts
      toward `--max-duration` and is capped by the time left. Video that
      starts during audio setup counts toward the limit. Setup and
      finalization can delay the reply. With a short limit, the recording
      may already be over when `start` returns. A delay in reading the first
      image can make a lossless video longer than the limit.
      If the wait expires without a result, `start` reports success and the
      encoder can still fail later. Use `status` to check whether recording
      is still in progress and `status` or `stop` for the result.
      If startup fails on Windows, check the `error` from `start` for a video
      or temporary file path.
      The app removes a reserved MP4 only if it can verify that the file is
      still the same empty file.
    - It does not wait for a window that is not open yet. Run `start` again after
      the window appears.
- `stop`: stops recording, waits for the file to be finalized, and returns the saved path.
  It also cancels a hotkey start waiting for confirmation. If no recording is
  running, it returns the previous result or reports an error if none is available.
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
  before the first recording and if setup failed, even if the app saved
  some video during setup. Otherwise it belongs to the recording whose `saved_path` or `error`
  `status` shows.
  ```
  {"error":null,"ok":true,"recording":false,"saved_by_hotkey":false,"saved_path":"C:\\...\\pxlspool_20261017_103000.mp4","settings":{"audio_bitrate_kbps":192,"codec":"h264","fps":60,"video_bitrate_kbps":15000,"with_audio":true,"with_cursor":true,"with_input_log":false},"stopped_by_time_limit":false,"warning":null}
  ```
- `quit` closes the app and returns `{"ok":true}` once the app process has exited.
  If the app is already closing, `quit` waits for that exit. Use `stop` to get
  the recording's save result.
  If the app has yet to begin closing and a recording is running or still needs
  to be finalized, `quit` is refused. Run `stop` first, then `quit`.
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
  to `--monitor` as is. Pass the numeric `hwnd` from `list windows` to
  `--window`. List the windows again after closing and reopening the target.
  Windows can reuse a handle for another window. On Linux, the running app
  assigns handles because X11 can reuse a window ID. List the windows again
  after restarting pxlspool on Linux.
- `--help` or no arguments: prints the usage to stderr and exits with code 2.

Use `pxlspool --help` (`-h`) or `pxlspool --version` for the app's help
or version. Use `pxlspool-cli` to control the app. On Windows,
`pxlspool.exe` is a windowed program, so you only see its help and version
text when you redirect stdout, for example through a pipe.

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

On **Linux and WSLg**, run the CLI from the
[extracted folder](#linux-x64). List windows and replace `5123456789123456` with
the `hwnd` of your target. This example uses a relative output path and
turns off audio for this recording.

```bash
CLI=./pxlspool-cli
"$CLI" list windows
if "$CLI" start --max-duration 120 --window 5123456789123456 --codec h264 --audio off --output ./demo.mp4
then
  "$CLI" status
  # Perform the task in the selected window.
  "$CLI" stop
fi
```

The **Windows** examples below use the default folder of the setup EXE.
For the MSI or another folder,
set `CLI` or `$cli` to the full path of the installed `pxlspool-cli.exe`.
Replace the sample HWND with one from `list windows`.

From bash in WSL:

```bash
local_app_data=$(cmd.exe /u /d /c 'echo %LOCALAPPDATA%' |
  iconv -f UTF-16LE -t UTF-8 | tr -d '\r')
CLI="$(wslpath -u "$local_app_data")/pxlspool/pxlspool-cli.exe"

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
$cli = "$env:LOCALAPPDATA\pxlspool\pxlspool-cli.exe"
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
  meanwhile, they fail at once with its exit status. If the CLI cannot connect
  during Windows Setup, finish Setup before retrying the command. If you
  canceled Setup, run it again first. Opening the app normally at any point
  shows the window, enables the configured hotkey and keeps the app open
  after `stop`. An already open app also stays open.
- Wait for the `start` response. If the app detects that the CLI has fully
  disconnected before it reserves the output file, it can cancel the start.
  Recording can continue if the CLI disconnects after that check. Use `status`
  before retrying.
- A CLI-only instance exits on `stop`. The CLI waits up to 10 seconds for
  exit after receiving the result. If it cannot confirm exit, it warns on
  stderr and still prints the recording result on stdout.
- Without `stop`, a CLI-only instance exits after 60 seconds with no recording
  and no requests. This gives you time to use Linux window handles after
  `list windows` or collect a result after an automatic stop. A later `stop`
  cannot return the result, so keep the `output` path from `start`. Each request
  resets the idle timer. After exit, list windows again for fresh handles.
  `stop`, `status`, and `quit` require a running app.
- On **Linux**, use the same `DISPLAY` as the running app. A local display
  such as `:0` can also be written `:0.0` for its default screen. Supplying a
  different display prevents listing targets, starting a recording or bringing
  the GUI to the front. You can still use `status`, `stop`, and `quit`.
- For a CLI recording, the GUI stays minimized if it was minimized for that start, even if
  startup fails after the minimize request. On **Windows**, minimizing for a CLI start keeps
  the focus where it is. When a CLI `stop`, `status` or `start` ends a recording, it leaves the
  window where it is, also for recordings started with the record button or hotkey.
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
  with an error. On Windows, so does a lossless encoder that takes no frame for
  90 seconds. On Linux, losing the capture target is an error too, and so is a
  recording that gets no new video frames for about 30 seconds. Check `status.error`
  before using the file.
- **When ok:false still leaves a file** on Windows, check `error` in the
  `start`, `stop` or `status` result. If the app saved the video despite an
  error, `saved_path` in `status` is `null` and the message contains
  `Video saved: <path>`. For example, if audio setup fails after capture
  begins, the app stops and tries to save the video already recorded.
  If the message ends with `Output reserved` and a path, the MP4 may be
  incomplete. Check the file and retry with another name.
  You can also get `Video saved` if the audio device is removed or stops
  responding during recording, if the video ends early but the encoder finishes the file, or
  if lossless encoding falls behind (`Lossless encoding could not keep up
  with the recording`). If the app saves the video but cannot add the
  lossless audio track, look for `Audio left as WAV: <path>`.
  If the app could not verify the temporary audio file,
  `Check for a WAV file: <path>` indicates where to look for recoverable audio.
  If the WAV header declares less audio than the file contains, the video
  may include only that portion. The app keeps the existing audio track if
  it is longer or if a pipe error prevents the app from ruling that out.
  In either case it keeps the original WAV and reports its path. Keep it for
  recovery even if the video plays with sound.
  `Temporary files kept` lists one to three paths when the app cannot move
  the finished recording to the output path. Keep those files. They may
  hold the only copy of the recording. The video is in the listed
  `.tmp.mkv` file or files, and a listed `.tmp.wav` file holds the sound.
  If lossless encoding fails, `Check for temporary files` lists possible
  recovery paths. The app tries to remove an empty video or a WAV with only
  a header. A failure on the first frame can leave just the recorded audio.
- **On Linux**, `error` can end with `Video saved: <path>` even when FFmpeg
  itself failed. For MP4, the app checks for a complete, nonempty index
  (`moov`) and at least one complete, nonempty media data box (`mdat`).
  A later fragment may be incomplete. The app does not decode the MP4.
  For a failed MKV recording, if FFmpeg returned an exit code after
  recording started, the app gives FFmpeg up to 3 seconds to decode one
  video frame. It reports `Video saved` only if this check succeeds.
  Neither check guarantees the whole file will play. If `error` ends
  with `Output reserved` and a path, check the file before retrying with
  another name. It may contain recoverable footage.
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
- **Who can control recording**: any process running as the same Windows user, or
  as the same user of the same Linux installation, can start and stop recording.
  Other users and other machines cannot.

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
- Enough free processor time. If the encoder falls behind on a busy PC, frames
  can be missing from the video without an error. In a test at 1080p and 60 fps,
  HEVC used almost 4 processor cores, H.264 about 1.6 and lossless about 0.8. If
  the motion is not smooth, record at 30 fps, choose a smaller region or use
  lossless.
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
- H.264 / HEVC recording requires Windows 11 24H2 (build 26100) or later.
  On earlier builds, starting an H.264 / HEVC recording fails with an error.
  Lossless recording does not need that version.
- The Windows installers include `ffmpeg.exe` for lossless recording.
- "Record system audio" is on by default. With it on, a recording needs a
  default audio output device at startup. Without one, the start fails with
  `Could not start recording: Could not get the default audio output device`
  followed by the device error. Disable "Record system audio" or pass
  `--audio off` to record video alone.

## Known constraints

Neither platform repairs an unfinished recording after a crash or supports pause/resume
or microphone recording.

### Hotkey conflicts

The hotkey works even when another app has focus. For example, if you assign
Page Down, pressing it may start recording instead of scrolling. Some keys
are reserved by the system, such as F12 on Windows.
On Linux, the combined Play/Pause key (`MediaPlayPause`) cannot be
registered. Use a separate Play or Pause key if available, or choose
another shortcut.

If another app uses the default Ctrl+Shift+F9 or the key you set, pxlspool launches
without the hotkey. The record button still works and Settings shows the error.
A recording hotkey assigned to a region editing shortcut, such as Ctrl+Right
Arrow, can prevent that shortcut from reaching the region selector. Change the
recording hotkey or use the mouse to adjust the region.
During region selection, the hotkey can stop an ongoing CLI recording. The record
button can too if the region selector does not cover it. Starting a new recording
with either is blocked until selection ends.

### Linux capture

While listing targets or resolving the target for recording, pxlspool reports a
timeout after five seconds of waiting without a response on a connected X11
socket. A request can involve several waits and take longer than five seconds.
After the server responds again, refresh the window list in the app or run
`pxlspool-cli list windows` and select a fresh window handle before retrying.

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
the frames. Check the path reported in the error and try playing the file
before relying on it, even if the message says `Video saved`.

Closing the GUI waits for FFmpeg to finish. A failed recording can also leave
a partial file. If the app crashes, is killed or loses the X server, a second
process named `pxl-keeper`, which runs during each recording, still gives
FFmpeg up to 10 seconds to finish the file. If that process or FFmpeg is killed
as well, FFmpeg does not respond, or the power fails, the file stays unfinished.
With FFmpeg 7.1 or later, an unfinished MP4 normally stays playable except for
about the last second. Some players show only its first second.
`ffmpeg -i <file> -c copy <new file>.mp4` turns it into a regular MP4.
With an older FFmpeg the unfinished file is unplayable.

### Windows capture

- **Yellow border**: while recording, by Windows design (Windows Graphics Capture),
  a yellow border is shown around the recording target. pxlspool cannot remove it.
- **Small recording areas** may be rejected by H.264 or HEVC encoders.
  The minimum width and height depend on the encoder. If it fails to start,
  enlarge the window or recording region, or choose Lossless.
- **Minimized windows** may deliver no images until you restore them.
  For predictable dimensions, restore the window and finish resizing it
  before you start recording. If the window keeps growing during startup,
  an MP4 can be cropped from the first frame.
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
  Lossless recording can briefly skip changes at startup without a warning,
  especially when recording audio.
- **Lossless recordings are huge**: in one measured example, a 1080p60 recording of about 2 min 9 s
  was about 7.4GB (about 57MB/s). The size depends strongly on the screen content and can in theory
  approach the uncompressed size (about 370MB/s at 1080p60; Ut Video stores 3 bytes per pixel).
  Allow space for the video and, with audio on, the temporary WAV. If the
  app needs to rebuild the audio track from that WAV, it also needs room
  for a second copy of the video.
  If space is short or recovery fails, the app tries to save the video at the
  output path and leaves the WAV alongside it. The video may already contain part of the audio.
  If encoding cannot keep up, the app saves what it can. It reports an error
  if it is at least 2 seconds behind at stop, if a screen change appears
  at least 2 seconds early, or if any frames are missing from the end.
  If the app paused briefly, the message mentions it. The app also reports
  possible missing screen changes if it had to repeat an image after
  discarding a frame captured at least 2 seconds before the pause.
  If the encoder takes no frame for 90 seconds, for example because the drive or
  the audio device stopped responding, the recording ends with an error. The
  video up to that point is kept if the file can still be finished.
  See "When ok:false still leaves a file" above.
- **Long lossless recordings with audio** use a temporary 48 kHz, 16-bit stereo
  PCM WAV. Allow about 691 MB per hour for this file in addition to the video.
  If it outgrows the 4 GiB limit of standard WAV (about 6 hours and 13 minutes),
  pxlspool finalizes it as RF64. If you need to recover audio from a file
  this large, open it in an application that supports RF64.
- **Audio timing** can shift around a silent interval if the device or
  pxlspool falls behind. Audio can also start later than the video while
  the device opens. Start recording before the sound you need and leave
  a margin after it ends. Audio that pxlspool has yet to read when you stop
  is lost.
  On Windows, the clock of the audio device can run slightly faster or slower
  than that of the PC. pxlspool then repeats or drops single samples to keep the
  sound in time with the video, also in lossless recordings. At a difference
  of 20 parts per million that is about one sample a second.
- **Resizing the recording target** can delay the first image. Lossless
  window recording starts with an image that matches the current window
  size. If you stop before the first usable image, there is no video to save.
  Once recording has started, resizing the window ends a lossless recording
  normally and saves the video up to that point. H.264 / HEVC keeps
  recording at the size of the first frame (any growth is cropped, anchored at the top left,
  and any shrinkage is padded with black). For a window with an odd width or height,
  H.264 / HEVC drops the last column or row on Windows to keep the encoded dimensions
  even, while Linux pads to the next even size.
- **Region recording**: Windows shows its yellow capture border around the whole
  monitor in addition to the app's outline around the selected area.
  If the monitor resolution changes during recording, a lossless recording ends normally at that point.
  H.264 / HEVC ends with an error when the region no longer fits on the screen. If the video up to that point
  was saved, the error names it. Select the region within one monitor (a region spanning multiple monitors
  cannot be selected).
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
  is silent until recording continues from the new default. If the device is still unavailable
  at stop, or the gaps from device changes or failures total 2 seconds or more, stopping reports
  an error and the video is still saved. An app set to play on a device other than the default
  is not recorded.

## Development

To build pxlspool from source, see [Development](docs/development.md).

## License

pxlspool is distributed under the [MIT License](LICENSE).
Third-party components retain their own terms. Each package has the license
texts and notices in its `licenses/` folder.

The Windows packages include FFmpeg under the GNU LGPL version 3 or later. Its
source is `ffmpeg-source.zip` on the same release page. If you redistribute the
packages, see [Redistributing binaries](docs/releasing.md#redistributing-binaries).
