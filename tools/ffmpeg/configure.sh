#!/usr/bin/env bash
set -euo pipefail

exec ./configure \
    --target-os=mingw32 --arch=x86_64 --enable-cross-compile \
    --cross-prefix=x86_64-w64-mingw32- --cc=x86_64-w64-mingw32-gcc-win32 \
    --extra-ldflags='-static -Wl,--no-insert-timestamp,-Map,ffmpeg.map' \
    --extra-version="pxlspool-${1:0:12}" \
    --disable-autodetect --disable-everything --disable-network \
    --enable-version3 --enable-static --disable-shared \
    --disable-pthreads --enable-w32threads \
    --disable-debug --disable-doc --disable-avdevice \
    --disable-programs --enable-ffmpeg \
    --enable-protocol=file,pipe \
    --enable-demuxer=matroska,mov,rawvideo,wav \
    --enable-muxer=matroska,null,rawvideo,pcm_s16le \
    --enable-decoder=flac,h264,hevc,pcm_s16le,rawvideo,utvideo \
    --enable-encoder=flac,pcm_s16le,rawvideo,utvideo,wrapped_avframe \
    --enable-parser=flac,h264,hevc \
    --enable-filter=aresample,scale,showinfo
