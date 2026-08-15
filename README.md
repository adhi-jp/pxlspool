# pixelspool

A screen and app recorder for Windows. Select a monitor or an app window,
and it records with GPU hardware encoding (H.264 / HEVC → MP4) or lossless compression
(Ut Video, RGB, no quality loss → MKV).
Built with Tauri 2 + SvelteKit + Rust.

## Usage

1. Launch the app and choose the recording target (Monitor / Window).
   The "Refresh" button gets the window list again.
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
