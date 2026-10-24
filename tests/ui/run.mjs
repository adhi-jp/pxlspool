import { createServer } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { spawn } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

if (process.platform !== "win32") throw new Error("Run this test with Windows Node in the build mirror (AGENTS.md).");
const profile = await mkdtemp(join(tmpdir(), "pixelspool-ui-"));
let server, browser, deadline;
try {
  let receive;
  const result = new Promise((ok) => { receive = ok; });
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
    server: { host: "127.0.0.1", port: 0, watch: { ignored: ["**/src-tauri/**"] } },
  });
  await server.listen();
  const url = `${server.resolvedUrls.local[0]}tests/ui/fixture.html`;
  browser = spawn(process.env.EDGE_PATH || "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe", [
    "--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check",
    "--disable-background-networking", `--user-data-dir=${profile}`, url,
  ], { stdio: "ignore" });
  const failure = new Promise((_, reject) => {
    browser.once("error", reject);
    browser.once("exit", (code) => reject(new Error(`Edge exited before results (${code})`)));
    deadline = setTimeout(() => reject(new Error("UI fixture timed out after 45 seconds")), 45_000);
  });
  const results = await Promise.race([result, failure]);
  console.log(JSON.stringify({ tests: results }, null, 2));
  if (!results.length || results.some((test) => !test.ok)) process.exitCode = 1;
} catch (error) {
  console.error(error);
  process.exitCode = 1;
} finally {
  clearTimeout(deadline);
  if (browser && browser.exitCode === null) {
    const exited = new Promise((ok) => browser.once("exit", ok));
    browser.kill();
    await exited;
  }
  await server?.close();
  await rm(profile, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
}
