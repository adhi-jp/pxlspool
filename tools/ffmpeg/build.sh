#!/usr/bin/env bash
set -euo pipefail

if (( $# < 1 || $# > 2 )); then
    printf 'Usage: bash tools/ffmpeg/build.sh OUTDIR [SOURCE_TAR_GZ]\n' >&2
    exit 2
fi

export LC_ALL=C TZ=UTC
umask 022

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)
out=$(realpath -m -- "$1")
# shellcheck source=tools/ffmpeg/versions.env
source "$repo/tools/ffmpeg/versions.env"

work=$(mktemp -d)
work=$(realpath -- "$work")
trap 'rm -rf -- "$work"' EXIT

archive=$work/source.tar.gz
source_url=https://codeload.github.com/FFmpeg/FFmpeg/tar.gz/$FFMPEG_COMMIT
if (( $# == 2 )); then
    cp -- "$2" "$archive"
else
    curl --disable --fail --silent --show-error --location --retry 3 \
        --output "$archive" "$source_url"
fi
printf '%s  %s\n' "$FFMPEG_SHA256" "$archive" | sha256sum --check --status || {
    printf 'FFmpeg source archive SHA-256 mismatch\n' >&2
    exit 1
}

recipe_files=(
    tools/ffmpeg/Dockerfile
    tools/ffmpeg/Dockerfile.dockerignore
    tools/ffmpeg/build.sh
    tools/ffmpeg/configure.sh
    tools/ffmpeg/versions.env
)
license_files=(NOTICE.txt COPYING.GPLv3 COPYING.LGPLv3)
license_dir='src-tauri/licenses/ffmpeg'
source_files=("${recipe_files[@]}")
for license in "${license_files[@]}"; do
    source_files+=("$license_dir/$license")
done
source_files+=(LICENSE)

src=$work/src
bundle=$work/bundle
stage=$work/out
mkdir -p -- "$src" "$bundle" "$stage/licenses"
tar -xzf "$archive" --strip-components=1 -C "$src"
(
    cd -- "$repo"
    cp --parents -- "${source_files[@]}" "$bundle"
)
cp -- "$archive" "$bundle/source.tar.gz"
for license in COPYING.GPLv3 COPYING.LGPLv3; do
    cmp -- "$src/$license" "$bundle/$license_dir/$license"
done
for license in "${license_files[@]}"; do
    install -m 0644 -- "$bundle/$license_dir/$license" "$stage/licenses/$license"
done

cd -- "$src"
if [[ $(<RELEASE) != "$FFMPEG_RELEASE" ]]; then
    printf 'FFmpeg source archive RELEASE mismatch\n' >&2
    exit 1
fi
export SOURCE_DATE_EPOCH
SOURCE_DATE_EPOCH=$(stat -c %Y RELEASE)

# pxlspool, 2026-12-20. Ut Video rounds each Huffman slice up to a 32-bit
# boundary. The upstream allocation allows four bytes for each slice offset
# but none for padding. A full-entropy plane can exhaust the packet before
# the last slice or frame header is written. Reserve one more word per slice.
encoder=libavcodec/utvideoenc.c
if [[ $(grep -Fc 'ff_alloc_packet(avctx, pkt, (256 + 4 * c->slices + width * height)' "$encoder") != 1 ]]; then
    printf 'Review the Ut Video slice allocation for this FFmpeg revision\n' >&2
    exit 1
fi
sed -i '/ff_alloc_packet(avctx, pkt,/s/256 + 4 \* c->slices/256 + (4 + 4) * c->slices/' "$encoder"

# Use the verified release string when FFmpeg's version script looks for a Git revision.
export revision=$FFMPEG_RELEASE
bash "$bundle/tools/ffmpeg/configure.sh" "$FFMPEG_COMMIT"
make -j"$(nproc)" ffmpeg.exe

binary=ffmpeg-x86_64-pc-windows-msvc.exe
install -m 0755 -- ffmpeg.exe "$stage/$binary"
imports=$work/imports.txt
x86_64-w64-mingw32-objdump -p ffmpeg.exe \
    | awk '$1 == "DLL" && $2 == "Name:" { print toupper($3) }' \
    | sort -u > "$imports"
if [[ ! -s $imports ]]; then
    printf 'FFmpeg executable has no PE imports\n' >&2
    exit 1
fi
while IFS= read -r dll; do
    case "$dll" in
        BCRYPT.DLL|KERNEL32.DLL|MSVCRT.DLL|SHELL32.DLL) ;;
        *) printf 'Unexpected FFmpeg DLL import: %s\n' "$dll" >&2; exit 1 ;;
    esac
done < "$imports"

notices=ffmpeg-notices.txt
{
    cat "$stage/licenses/NOTICE.txt"
    printf '\nFFmpeg upstream license summary\n\n'
    cat LICENSE.md
    printf '\nFFmpeg source notices\n'
    for file in compat/getopt.c libavformat/oggparsevorbis.c \
        libavutil/adler32.c libavutil/avsscanf.c \
        libavutil/fixed_dsp.c libavutil/fixed_dsp.h libavutil/sha.c \
        libavutil/softfloat_tables.h libavutil/uuid.c; do
        printf '\n%s\n\n' "$file"
        awk '/^#include|^#ifndef/ { exit } { print }' "$file"
    done
    printf '\nlibavutil/x86/x86inc.asm\n\n'
    awk '/^$/ { exit } { print }' libavutil/x86/x86inc.asm
    # Read the GCC runtime terms from the owning package. Minimal images
    # can omit the runtime package's documentation symlink.
    for package in mingw-w64-x86-64-dev gcc-mingw-w64-base; do
        printf '\n%s\n\n' "$package"
        cat "/usr/share/doc/$package/copyright"
    done
} > "$stage/$notices"
cp -- "$stage/$notices" "$bundle/$notices"

{
    printf 'FFmpeg source: %s\nSHA-256: %s\n\n' "$source_url" "$FFMPEG_SHA256"
    printf 'Local change on 2026-12-20 in tools/ffmpeg/build.sh\n'
    printf 'Reserve alignment padding for each Ut Video slice in libavcodec/utvideoenc.c.\n\n'
    printf 'Rebuild from this directory on Ubuntu 24.04 with the tools below:\n'
    printf '  bash tools/ffmpeg/build.sh src-tauri/binaries source.tar.gz\n\n'
    printf 'Executable SHA-256\n'
    (cd -- "$stage" && sha256sum "$binary")
    printf '\nToolchain\n'
    dpkg-query -W -f='${binary:Package} ${Version}\n' \
        binutils-mingw-w64-x86-64 gcc-mingw-w64-x86-64-win32 \
        gcc-mingw-w64-x86-64-win32-runtime mingw-w64-x86-64-dev gcc libc6-dev make zip
    nasm -v
    printf '\nFFmpeg configure options\n'
    grep '^#define FFMPEG_CONFIGURATION ' config.h
    printf '\nWindows DLL imports\n'
    cat "$imports"
    printf '\nFFmpeg archive members selected by the linker\n'
    awk '$1 ~ /^lib[^/]+\/lib[^/]+\.a\([^)]+\.o\)$/ { print $1 }' ffmpeg.map | sort -u
} > "$bundle/BUILD.txt"
grep -q '^libavcodec/libavcodec.a(utvideoenc.o)' "$bundle/BUILD.txt" || {
    printf 'Missing Ut Video encoder in FFmpeg linker report\n' >&2
    exit 1
}

cd -- "$bundle"
zip_files=("${source_files[@]}" BUILD.txt source.tar.gz "$notices")
touch -d "@$SOURCE_DATE_EPOCH" -- "${zip_files[@]}"
zip -q -X -D "$stage/ffmpeg-source.zip" "${zip_files[@]}"

{
    cd -- "$stage"
    sha256sum "$binary" ffmpeg-source.zip "$notices" | sed 's,  ,  src-tauri/binaries/,'
    cd -- "$bundle"
    sha256sum "${source_files[@]}"
} > "$stage/ffmpeg.sha256"

mkdir -p -- "$out/licenses"
for file in "$binary" ffmpeg-source.zip "$notices" ffmpeg.sha256; do
    cp -- "$stage/$file" "$out/$file"
done
cp -- "$stage/licenses/"* "$out/licenses/"
