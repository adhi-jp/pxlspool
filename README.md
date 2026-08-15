# pixelspool

A screen and app recorder for Windows. Select a monitor or an app window,
and it records with GPU hardware encoding (H.264 / HEVC → MP4) or lossless compression
(Ut Video → MKV). It is a personal desktop app.
Built with Tauri 2 + SvelteKit + Rust.

## Build / Run

The repository lives in WSL and is built with the Windows toolchain through
WSL interop. See [AGENTS.md](AGENTS.md) for the canonical dev/build commands
and the interop constraints (drive mapping, cargo/vite workarounds).

Usage and known constraints will be added as the implementation progresses.
