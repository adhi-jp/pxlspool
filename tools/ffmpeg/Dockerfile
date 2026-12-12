FROM ubuntu:24.04@sha256:168a88cc61bdd95c8f871e3903d4e0a525e340c2b28a70dadd6d1503ecc7c391 AS build

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl gcc gcc-mingw-w64-x86-64-win32 libc6-dev make nasm zip \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /recipe
COPY LICENSE .
COPY tools/ffmpeg/ tools/ffmpeg/
COPY src-tauri/licenses/ffmpeg/ src-tauri/licenses/ffmpeg/
RUN bash tools/ffmpeg/build.sh /out

FROM scratch
COPY --from=build /out/ /
