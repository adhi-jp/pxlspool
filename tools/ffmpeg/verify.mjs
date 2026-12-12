// Check the complete set of inputs and outputs before executing or bundling FFmpeg.
import { hash } from "node:crypto";
import { readFileSync } from "node:fs";
import { parseEnv } from "node:util";

const root = new URL("../../", import.meta.url);
const read = (path, encoding) => readFileSync(new URL(path, root), encoding);
const manifest = "src-tauri/binaries/ffmpeg.sha256";
const remaining = new Set([
  "src-tauri/binaries/ffmpeg-x86_64-pc-windows-msvc.exe",
  "src-tauri/binaries/ffmpeg-source.zip",
  "src-tauri/binaries/ffmpeg-notices.txt",
  "tools/ffmpeg/Dockerfile",
  "tools/ffmpeg/Dockerfile.dockerignore",
  "tools/ffmpeg/build.sh",
  "tools/ffmpeg/configure.sh",
  "tools/ffmpeg/versions.env",
  "src-tauri/licenses/ffmpeg/NOTICE.txt",
  "src-tauri/licenses/ffmpeg/COPYING.GPLv3",
  "src-tauri/licenses/ffmpeg/COPYING.LGPLv3",
  "LICENSE",
]);

const rows = read(manifest, "utf8").replace(/\r?\n$/, "").split(/\r?\n/);
for (const [index, row] of rows.entries()) {
  const [, expected, path] = /^([a-f0-9]{64})  (.+)$/.exec(row) ?? [];
  if (!remaining.delete(path)) {
    throw new Error("Invalid or duplicate entry in " + manifest + " at line " + (index + 1));
  }
  if (hash("sha256", read(path)) !== expected) throw new Error("FFmpeg checksum mismatch for " + path);
}
if (remaining.size) throw new Error("Missing entries in " + manifest + " for " + [...remaining].join(", "));

const { FFMPEG_RELEASE, FFMPEG_COMMIT, FFMPEG_SHA256 } = parseEnv(read("tools/ffmpeg/versions.env", "utf8"));
const notice = read("src-tauri/licenses/ffmpeg/NOTICE.txt", "utf8");
if (!notice.includes("FFmpeg " + FFMPEG_RELEASE + " sources") ||
    !notice.includes("https://github.com/FFmpeg/FFmpeg/commit/" + FFMPEG_COMMIT + "\n") ||
    !notice.includes("\n" + FFMPEG_SHA256 + "\n")) {
  throw new Error("FFmpeg source pin differs between versions.env and NOTICE.txt");
}
