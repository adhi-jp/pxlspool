# Windows x64 FFmpeg sidecar

[versions.env](versions.env) pins the upstream commit and the SHA-256 of its
source archive. [configure.sh](configure.sh) selects native FFmpeg codecs
under LGPL v3 or later and limits I/O to files and pipes. The recorder
writes BGRA frames to Ut Video in Matroska. A second inherited pipe carries
48 kHz stereo PCM with a streaming WAV header for live FLAC encoding. If the
pipe cannot keep up, the recorder replaces that track from a temporary WAV
after capture.
The test suite also needs RGB and PCM output, frame timestamps and MP4
decoding for H.264 and HEVC. Windows handles MP4 encoding.

[build.sh](build.sh) patches the Ut Video encoder's packet allocation to
allow for 32-bit padding at the end of each slice. The source ZIP includes
the original archive, the patch in the build script and a description in
`BUILD.txt`. Review the allocation when changing the pinned revision.

## Get the sidecar

For normal development, use the [prebuilt artifact](../../docs/development.md#ffmpeg-sidecar-for-windows).
**Build and release Windows and Linux** calls **Build Windows FFmpeg** on pushes to
`main` and on release tags. You can also run the sidecar workflow manually.
Use artifacts from successful runs you trust. The manifest detects
mismatches and assumes a trusted producer.

To build from the repository root with Docker BuildKit on Linux x64, run
the following command. The output replaces any previous sidecar in the
checkout. Back up custom builds first.

```sh
docker build --file tools/ffmpeg/Dockerfile --output type=local,dest=src-tauri/binaries .
sha256sum -c src-tauri/binaries/ffmpeg.sha256
```

On Ubuntu 24.04 x64 or WSL with the packages listed in the [Dockerfile](Dockerfile),
you can instead run `bash tools/ffmpeg/build.sh src-tauri/binaries`.
The normal build downloads the pinned archive and verifies it before extraction.

## Verify and distribute

After [syncing the mirror](../../docs/development.md#windows-run-from-wsl),
run these commands in its root with Windows Node.js 24.

```sh
node tools/ffmpeg/verify.mjs
node tools/ffmpeg/test.mjs
```

The first command checks the manifest against the recipe, licenses, executable,
notices and source ZIP. The second tests the recording and finalization
commands with synthetic pixels and samples. It compares RGB bytes, frame
timestamps and decoded PCM, including the RGB round trip for incompressible
frames with partial 32-bit words. Windows Rust tests also exercise the two
simultaneous input pipes and the recovery path.

[Build and release Windows and Linux](../../.github/workflows/release.yml) builds and
tests the sidecar in the same run as the installers. It checks both payloads
with 7-Zip. A [new stable tag](../../README.md#automated-windows-and-linux-releases)
publishes both installers, their matching source ZIP, the Linux x64 archive
and a shared `SHA256SUMS`. Linux uses the system FFmpeg.

## Rebuild from ffmpeg-source.zip

Extract the ZIP on Linux and enter the directory containing `BUILD.txt`.
It lists the executable hash, tool versions, configuration, DLLs and linked
FFmpeg objects. With the build packages installed, run the following command
to use the enclosed archive without a source download.

```sh
bash tools/ffmpeg/build.sh src-tauri/binaries source.tar.gz
(cd src-tauri/binaries && grep '  ffmpeg-x86_64-pc-windows-msvc.exe$' ../../BUILD.txt | sha256sum -c -)
```

Toolchain updates can affect the binary hash. For a source update, review the
upstream commit and archive, update both pins and the release in `versions.env`,
and refresh [the notices and license texts](../../src-tauri/licenses/ffmpeg/).
Review the selected objects, attribution list in `build.sh`, toolchain notices
and DLL imports before distributing a new build. A checksum failure on an
unchanged commit also needs investigation before changing the pin.
