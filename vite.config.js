import { defineConfig } from "vite";
import { sveltekit } from "@sveltejs/kit/vite";

// @ts-expect-error process is a nodejs global
const host = process.env.TAURI_DEV_HOST;

// https://vite.dev/config/
export default defineConfig(async () => ({
  plugins: [sveltekit()],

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
