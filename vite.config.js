import { defineConfig } from "vite";
import { sveltekit } from "@sveltejs/kit/vite";
// @ts-expect-error Node type definitions are not installed in the frontend.
import { rmSync, writeFileSync } from "node:fs";

// @ts-expect-error process is a nodejs global
const host = process.env.TAURI_DEV_HOST;

/** @type {import('vite').Plugin} */
const clientLicenses = {
  name: "pxlspool-client-licenses",
  apply: "build",
  buildStart() {
    if (this.environment.config.consumer === "server") {
      rmSync(".svelte-kit/client-modules.json", { force: true });
    }
  },
  generateBundle(_, bundle) {
    if (this.environment.config.consumer !== "client") return;
    // Only the browser chunks ship. Keep module paths out of the app.
    const modules = Object.values(bundle).flatMap((file) =>
      file.type === "chunk" ? Object.keys(file.modules) : [],
    );
    writeFileSync(".svelte-kit/client-modules.json", JSON.stringify(modules));
  },
};

export default defineConfig(async () => ({
  plugins: [sveltekit(), clientLicenses],

  // Vite options tailored for Tauri development and only applied in `tauri dev` or `tauri build`
  //
  // 1. prevent Vite from obscuring rust errors
  clearScreen: false,
  // 2. tauri expects a fixed port, fail if that port is not available
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    watch: {
      // 3. tell Vite to ignore watching `src-tauri`
      // (.claude/.agents contain WSL symlinks that break lstat over the
      // \\wsl.localhost share; docs/ is not part of the app)
      ignored: ["**/src-tauri/**", "**/.claude/**", "**/.agents/**", "**/docs/**"],
      // fs.watch fails with EISDIR on the \\wsl.localhost 9P share
      // (repo lives in WSL, dev server runs on Windows), so poll instead
      usePolling: true,
      interval: 1000,
    },
  },
}));
