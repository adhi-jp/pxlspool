// Exercise the actual Windows sidecar with the arguments used by lossless.rs.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { parseEnv } from "node:util";

const executable = fileURLToPath(
  new URL("../../src-tauri/binaries/ffmpeg-x86_64-pc-windows-msvc.exe", import.meta.url),
);

function ffmpeg(operation, args, input) {
  const result = spawnSync(executable, args, { input, timeout: 30_000, windowsHide: true });
  if (result.error) throw result.error;
  const stderr = result.stderr.toString();
  assert.equal(result.status, 0, operation + " failed\n" + stderr);
  return { stdout: result.stdout, stderr };
}

const { FFMPEG_COMMIT } = parseEnv(readFileSync(new URL("versions.env", import.meta.url), "utf8"));
const marker = "pxlspool-" + FFMPEG_COMMIT.slice(0, 12);
const version = ffmpeg("Version check", ["-version"]).stdout.toString();
assert.ok(version.split("\n")[0].includes(marker), "Expected version marker " + marker);
const configuration = version.match(/^configuration: (.+)$/m)?.[1] ?? "";
const flags = configuration.split(/\s+/);
for (const flag of [
  "--extra-version=" + marker, "--disable-autodetect", "--disable-network", "--enable-version3",
]) {
  assert.ok(flags.includes(flag), "Missing configure flag " + flag);
}
assert.doesNotMatch(configuration, /--enable-(?:gpl|nonfree)\b/);
const license = ffmpeg("License check", ["-hide_banner", "-L"]).stdout.toString();
assert.match(license, /GNU Lesser General Public License[\s\S]*?\beither version 3\b/i);

const protocols = ffmpeg("Protocol check", ["-hide_banner", "-protocols"]).stdout.toString();
const [, inputs, outputs] = protocols.split(/^(?:Input|Output):[ \t]*\r?$/m);
assert.deepEqual(inputs?.trim().split(/\s+/).sort(), ["file", "pipe"], "Input protocols");
assert.deepEqual(outputs?.trim().split(/\s+/).sort(), ["file", "pipe"], "Output protocols");

const width = 16;
const height = 16;
const fps = 60;
const frames = 12;
const pixels = width * height * frames;
const bgra = Buffer.alloc(pixels * 4);
const rgb = Buffer.alloc(pixels * 3);
for (let pixel = 0; pixel < pixels; pixel++) {
  const x = pixel % width;
  const y = Math.floor(pixel / width) % height;
  const frame = Math.floor(pixel / (width * height));
  const red = x * 31 + y * 7 + frame * 13;
  const green = x * 11 + y * 29 + frame * 17;
  const blue = x * 19 + y * 13 + frame * 23;
  bgra.set([blue, green, red, x * 41 + y * 43 + frame * 47], pixel * 4);
  rgb.set([red, green, blue], pixel * 3);
}

const sampleRate = 48_000;
const samples = sampleRate * frames / fps;
const wav = Buffer.alloc(44 + samples * 4);
const pcm = wav.subarray(44);
wav.write("RIFF", 0);
wav.writeUInt32LE(wav.length - 8, 4);
wav.write("WAVEfmt ", 8);
wav.writeUInt32LE(16, 16);
wav.writeUInt16LE(1, 20);
wav.writeUInt16LE(2, 22);
wav.writeUInt32LE(sampleRate, 24);
wav.writeUInt32LE(sampleRate * 4, 28);
wav.writeUInt16LE(4, 32);
wav.writeUInt16LE(16, 34);
wav.write("data", 36);
wav.writeUInt32LE(pcm.length, 40);
for (let sample = 0; sample < samples; sample++) {
  pcm.writeInt16LE(sample * 29 % 65_536 - 32_768, sample * 4);
  pcm.writeInt16LE(32_767 - sample * 53 % 65_536, sample * 4 + 2);
}

function checkVideo(path, withAudio) {
  const operation = withAudio ? "Muxed video" : "Video-only recording";
  const { stdout, stderr } = ffmpeg(operation, [
    "-hide_banner", "-nostdin", "-loglevel", "info", "-xerror", "-i", path,
    "-map", "0:v:0", "-vf", "showinfo", "-fps_mode", "passthrough",
    "-c:v", "rawvideo", "-threads:v", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1",
  ]);
  const input = stderr.split("Stream mapping:")[0];
  const streams = [...input.matchAll(/^[ \t]*Stream #0:\d+.*?: (Video|Audio): (.+)$/gm)];
  assert.deepEqual(streams.map(([, kind]) => kind), withAudio ? ["Video", "Audio"] : ["Video"], operation);
  assert.match(streams[0][2], /^utvideo\b.*\bgbrp\b/);
  if (withAudio) assert.match(streams[1][2], /^flac\b.*\b48000 Hz, stereo, s16\b/);
  assert.ok(stdout.equals(rgb), operation + " RGB bytes differ from the fixture");

  const timestamps = [...stderr.matchAll(/\bn:\s*(\d+)\s+pts:\s*-?\d+\s+pts_time:\s*(\S+)/g)];
  assert.equal(timestamps.length, frames, operation + " timestamp count");
  for (const [index, [, frame, time]] of timestamps.entries()) {
    assert.equal(Number(frame), index, operation + " frame index");
    assert.ok(Math.abs(Number(time) - index / fps) <= 0.001, operation + " frame " + index + " PTS " + time);
  }
}

// Incompressible slices can each need up to 31 padding bits. A truncated
// packet can still be muxed successfully, so check the decoded pixels.
function checkSlicePadding(path, w, h) {
  const size = w + "x" + h;
  const input = Buffer.alloc(w * h * 3);
  let state = 771;
  for (let i = 0; i < input.length; i++) {
    state ^= state << 13;
    state ^= state >>> 17;
    state ^= state << 5;
    input[i] = state >>> 24;
  }
  ffmpeg("Ut Video encode " + size, [
    "-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "rgb24",
    "-video_size", size, "-i", "pipe:0", "-pix_fmt", "gbrp", "-c:v", "utvideo",
    "-pred:v", "median", "-threads:v", "4", "-filter_threads", "4", "-y", path,
  ], input);
  const { stdout } = ffmpeg("Ut Video decode " + size, [
    "-hide_banner", "-nostdin", "-loglevel", "error", "-xerror", "-i", path,
    "-map", "0:v:0", "-c:v", "rawvideo", "-threads:v", "1", "-pix_fmt", "rgb24",
    "-f", "rawvideo", "pipe:1",
  ]);
  assert.ok(stdout.equals(input), size + " RGB bytes differ from the fixture");
}

const directory = mkdtempSync(join(tmpdir(), "pxlspool 📼 "));
try {
  const videoPath = join(directory, "fixture.mkv.video.tmp.mkv");
  const audioPath = join(directory, "fixture.mkv.audio.tmp.wav");
  const muxedPath = join(directory, "fixture.mkv.finalizing.tmp.mkv");
  ffmpeg("Ut Video encode", [
    "-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "bgra",
    "-video_size", width + "x" + height, "-framerate", String(fps),
    "-i", "pipe:0", "-pix_fmt", "gbrp", "-c:v", "utvideo", "-pred:v", "median", "-y", videoPath,
  ], bgra);
  checkVideo(videoPath, false);

  writeFileSync(audioPath, wav);
  ffmpeg("FLAC mux", [
    "-hide_banner", "-loglevel", "error", "-f", "matroska", "-i", videoPath,
    "-f", "wav", "-i", audioPath, "-map", "0:v", "-map", "1:a",
    "-c:v", "copy", "-c:a", "flac", "-frame_size:a", "4608", "-y", muxedPath,
  ]);
  checkVideo(muxedPath, true);

  const audio = ffmpeg("FLAC decode", [
    "-hide_banner", "-nostdin", "-loglevel", "error", "-xerror", "-i", muxedPath,
    "-map", "0:a:0", "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1",
  ]).stdout;
  assert.ok(audio.equals(pcm), "Decoded PCM bytes differ from the fixture");
  checkSlicePadding(videoPath, 641, 361);
  checkSlicePadding(videoPath, 642, 362);
} finally {
  rmSync(directory, { recursive: true, force: true });
}

console.log(marker + " passed FFmpeg sidecar checks");
