// Run from the project root after the client build.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFileSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";

const linux = process.argv[2] === "--linux";
if (process.argv.length !== (linux ? 4 : 2)) {
  throw new Error("Usage: node scripts/notices.mjs [--linux EMPTY_OUTPUT_DIRECTORY]");
}
if (!linux) await import("../tools/ffmpeg/verify.mjs");

const output = linux ? process.argv[3] : "src-tauri/licenses/application";
const extras = "src-tauri/licenses/supplements";
const target = linux ? "x86_64-unknown-linux-gnu" : "x86_64-pc-windows-msvc";
const read = (path) => readFileSync(path, "utf8");
const json = (path) => JSON.parse(read(path));
const run = (command, ...args) =>
  execFileSync(command, args, {
    cwd: "src-tauri",
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
  }).trim();

function check(condition, message) {
  if (!condition) throw new Error("License review required: " + message);
}

if (linux) {
  check(readdirSync(output).length === 0, "Linux notice output directory must be empty");
} else {
  // Tauri includes this directory recursively. Never ship stray files.
  const files = ["SOURCES.txt", "WebView2-LICENSE.txt", "WebView2-NOTICE.txt", "NSIS.txt", "WiX.txt"];
  for (const file of readdirSync(output, { withFileTypes: true })) {
    check(file.isFile() && [...files, "Rust.html", "Dependencies.txt"].includes(file.name), file.name);
  }
  for (const file of files) check(read(join(output, file)).trim(), file);
}

const texts = new Map();
const index = [];
function section(label, documents) {
  const refs = [];
  for (const text of documents) {
    check(text.trim() && !text.includes("\0"), label);
    if (!texts.has(text)) texts.set(text, texts.size + 1);
    refs.push("[" + texts.get(text) + "]");
  }
  check(refs.length, label);
  index.push(label + "  " + refs.join(" "));
}

function licenseFiles(dir) {
  return readdirSync(dir, { withFileTypes: true })
    .filter((file) => file.isFile() && /^(licen[cs]e|notice|copyright|copying|unlicense)\b/i.test(file.name.replaceAll("_", "-")))
    .map((file) => file.name).sort();
}

// An OR expression permits choosing one alternative. Keep the upstream
// notices and additional licenses even for packages offering that choice.
const selections = {
  "MIT": "MIT",
  "MIT OR Apache-2.0": "MIT",
  "Apache-2.0 OR MIT": "MIT",
  "Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT": "MIT",
  "(MIT OR Apache-2.0) AND Unicode-3.0": "MIT AND Unicode-3.0",
  "MIT OR Apache-2.0 OR Zlib": "MIT",
  "MIT OR Zlib OR Apache-2.0": "MIT",
  "0BSD OR MIT OR Apache-2.0": "MIT",
  "Apache-2.0 OR ISC OR MIT": "MIT",
  "Unlicense OR MIT": "MIT",
  "BSD-3-Clause OR MIT": "BSD-3-Clause",
  "BSD-3-Clause": "BSD-3-Clause",
  "BSD-3-Clause AND MIT": "BSD-3-Clause AND MIT",
  "Apache-2.0 AND MIT": "Apache-2.0 AND MIT",
  "Apache-2.0": "Apache-2.0",
  "Apache-2.0 AND ISC": "Apache-2.0 AND ISC",
  "ISC": "ISC",
  "CC0-1.0 OR MIT-0 OR Apache-2.0": "CC0-1.0",
  "Unicode-3.0": "Unicode-3.0",
  "MPL-2.0": "MPL-2.0",
};
function addPackage(label, dir, license, extra = []) {
  const selected = selections[license?.replace(/\s*\/\s*/g, " OR ")];
  check(selected, label + " " + license);
  const documents = licenseFiles(dir).map((file) => read(join(dir, file))).concat(extra);
  const indicators = {
    "MIT": /permission\s+is\s+hereby\s+granted/i,
    "BSD-3-Clause": /redistribution and use in source and binary/i,
    "Apache-2.0": /apache license\s+version 2/i,
    "ISC": /permission to use, copy, modify, and\/or distribute this software/i,
    "MPL-2.0": /mozilla public license version 2/i,
    "CC0-1.0": /CC0 1\.0/,
    "Unicode-3.0": /Unicode License V3/i,
  };
  for (const term of selected.split(" AND ")) {
    check(documents.some((text) => indicators[term].test(text)), label + " missing " + term);
  }
  section(label + " (" + selected + ")", documents);
}

const metadata = JSON.parse(run("cargo", "metadata", "--locked", "--format-version", "1",
  "--filter-platform", target, "--features", "tauri/custom-protocol"));
const crates = new Map(metadata.packages.map((pkg) => [pkg.name + " v" + pkg.version, pkg]));
const tree = run("cargo", "tree", "--locked", "--target", target, "--features", "tauri/custom-protocol",
  "--edges", "normal,no-proc-macro", "--prefix", "none", "--charset", "ascii");
const ids = new Set(tree.split(/\r?\n/).map((line) => line.split(" ").slice(0, 2).join(" ")));
const app = json("package.json");
check(ids.delete(app.name + " v" + app.version) && ids.size, "application version or dependency graph");
const sdk = "webview2-com-sys v0.38.2";
if (!linux) check(ids.has(sdk), "review the WebView2 SDK version");
for (const id of [...ids].sort()) {
  const pkg = crates.get(id);
  check(pkg, id);
  const dir = dirname(pkg.manifest_path);
  const extra = [];
  if (id === "dlopen2 v0.8.2") extra.push(read(join(extras, "dlopen2.txt")));
  if (id === "alloc-stdlib v0.3.0") extra.push(read(join(extras, "alloc-stdlib.txt")));
  if (id === "webview2-com v0.38.2" || id === sdk) extra.push(read(join(extras, "webview2-rs.txt")));
  if (id === sdk) {
    const loader = readFileSync(join(dir, "x64/WebView2LoaderStatic.lib"));
    check(createHash("sha256").update(loader).digest("hex") ===
      "0659b741bde6348d4c4a6ec4ceb9af50e3d0048ed9cd3c8659bccbb61fde55ee", "WebView2 loader");
  }
  // COPYING in this crate contains the copyright and a link to the MIT text.
  if (id === "siphasher v1.0.3") extra.push(read(join(extras, "MIT.txt")));
  if (pkg.name === "ring") {
    check(id === "ring v0.17.14", "copyright notices in the source files of " + id);
    extra.push(read(join(extras, "ring.txt")));
    for (const file of ["third_party/fiat/LICENSE", "src/polyfill/once_cell/LICENSE-MIT"]) extra.push(read(join(dir, file)));
  }
  const notices = read(pkg.targets.find((t) => t.kind.includes("lib")).src_path).split(/\r?\n/).filter((line) => /^\/\/[!/]?\s*copyright/i.test(line));
  if (notices.length) extra.push(notices.join("\n"));
  addPackage("Rust " + id, dir, pkg.license, extra);
  if (pkg.license === "MPL-2.0") {
    check(id === "option-ext v0.2.0", id + " needs a source notice");
    index.push("  Unmodified MPL-2.0 source: https://crates.io/api/v1/crates/option-ext/0.2.0/download");
  }
}

const modules = json(".svelte-kit/client-modules.json");
const dirs = new Set();
for (const module of modules) {
  const match = module.replaceAll("\\", "/").match(/^(.*\/node_modules\/(?:@[^/]+\/)?[^/]+)\//);
  if (match) dirs.add(resolve(match[1]));
}
check(dirs.size, "client module list");
if (modules.some((id) => id.startsWith("\0vite/"))) dirs.add(resolve("node_modules/vite"));
for (const dir of [...dirs].sort()) {
  const { name, version, license } = json(join(dir, "package.json"));
  addPackage("Client " + name + " " + version, dir, license);
}
if (!linux) {
  const cli = resolve("node_modules/@tauri-apps/cli");
  check(json(join(cli, "package.json")).version === "2.11.4", "check the installer tools for this CLI");
  section("Installer templates, Tauri CLI 2.11.4 (MIT)", [read(join(cli, "LICENSE_MIT"))]);
  section("NSIS plug-in nsis-tauri-utils 0.5.3 (MIT)", [read(join(extras, "nsis-tauri-utils.txt"))]);
}

const rust = run("rustc", "--version");
const library = read(join(run("rustc", "--print", "sysroot"), "share/doc/rust/COPYRIGHT-library.html"));
check(library.includes("Rust Standard Library"), "Rust standard library notice (share/doc/rust/COPYRIGHT-library.html)");
const notices = [
  "pxlspool application dependencies for " + target,
  "See SOURCES.txt for scope and separate notices. Rust.html accompanies " + rust + ".",
  ...index,
  ...Array.from(texts, ([text, id]) => "\n[" + id + "]\n" + text),
].join("\n");
for (const text of [notices, library]) {
  check(!/(?:[A-Z]:[\\/]+Users[\\/]|\/home\/|\\\\wsl\.localhost\\)/i.test(text), "local path in generated notices");
}
writeFileSync(join(output, "Rust.html"), library);
writeFileSync(join(output, "Dependencies.txt"), notices + "\n");
console.log("Collected notices for %d Rust and %d client packages.", ids.size, dirs.size);
