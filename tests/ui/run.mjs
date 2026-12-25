import { createServer } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { spawn } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { runPickerTests } from "./pickers.mjs";

if (process.platform !== "win32") throw new Error("Run this test with Windows Node in the build mirror (docs/development.md).");
const edge = process.env.EDGE_PATH || "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe";
let server;
let receive;
// Launch headless Edge once against the fixture and collect its single report: { forcedColors, tests }.
async function runPass(url, extraArgs = []) {
  const profile = await mkdtemp(join(tmpdir(), "pxlspool-ui-"));
  let browser, deadline;
  try {
    const result = new Promise((ok) => { receive = ok; });
    browser = spawn(edge, [
      "--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check",
      "--disable-background-networking", ...extraArgs, `--user-data-dir=${profile}`, url,
    ], { stdio: "ignore" });
    const failure = new Promise((_, reject) => {
      browser.once("error", reject);
      browser.once("exit", (code) => reject(new Error(`Edge exited before results (${code})`)));
      deadline = setTimeout(() => reject(new Error("UI fixture timed out after 45 seconds")), 45_000);
    });
    return await Promise.race([result, failure]);
  } finally {
    clearTimeout(deadline);
    if (browser && browser.exitCode === null) {
      const exited = new Promise((ok) => browser.once("exit", ok));
      browser.kill();
      await exited;
    }
    await rm(profile, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
  }
}
try {
  server = await createServer({
    configFile: false,
    plugins: [svelte({ configFile: false }), {
      name: "ui-results",
      configureServer(vite) {
        vite.middlewares.use("/ui-result", (request, response) => {
          let body = "";
          request.on("data", (chunk) => { body += chunk; });
          request.on("end", () => {
            try { receive(JSON.parse(body)); response.end("ok"); }
            catch { response.statusCode = 400; response.end("Invalid result"); }
          });
        });
      },
    }],
    resolve: { alias: {
      $lib: resolve("src/lib"),
      "@tauri-apps/api/core": resolve("tests/ui/tauri.mjs"),
      "@tauri-apps/api/window": resolve("tests/ui/tauri.mjs"),
    } },
    // Vite's WebSocket ping can start after the fixture begins tracking page intervals.
    server: { host: "127.0.0.1", port: 0, ws: false, watch: { ignored: ["**/src-tauri/**"] } },
  });
  await server.listen();
  const base = `${server.resolvedUrls.local[0]}tests/ui/`;
  const url = `${base}fixture.html`;
  // The second pass forces Windows contrast themes; the fixture runs only its forced-colors tests there.
  const normal = await runPass(url);
  const forced = await runPass(url, ["--force-high-contrast"]);
  const pickers = await runPickerTests(`${base}pickers.html`, edge);
  const tests = [
    ...normal.tests,
    ...forced.tests.map((test) => ({ ...test, name: `[forced-colors] ${test.name}` })),
    ...pickers,
  ];
  console.log(JSON.stringify({ tests }, null, 2));
  if (!pickers.length || pickers.some((test) => !test.ok)) process.exitCode = 1;
  for (const [label, report, expected] of [["normal", normal, false], ["forced-colors", forced, true]]) {
    if (report.forcedColors !== expected) {
      console.error(`The ${label} pass ran with forced colors ${report.forcedColors ? "active" : "inactive"}, expected ${expected ? "active" : "inactive"}.`);
      process.exitCode = 1;
    }
    if (!report.tests.length || report.tests.some((test) => !test.ok)) process.exitCode = 1;
  }
} catch (error) {
  console.error(error);
  process.exitCode = 1;
} finally {
  await server?.close();
}
