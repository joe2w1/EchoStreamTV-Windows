import { readFileSync } from "node:fs";
import { defineConfig } from "vite";

// The app version shown in Settings › About comes from VERSION, the one source of the version
// (scripts/version.mjs keeps package.json, Cargo.toml and tauri.conf.json equal to it).
const APP_VERSION = readFileSync(new URL("./VERSION", import.meta.url), "utf8").trim();

export default defineConfig({
  clearScreen: false,
  define: {
    __APP_VERSION__: JSON.stringify(APP_VERSION),
  },
  server: {
    port: 1420,
    strictPort: true,
    watch: {
      ignored: ["**/src-tauri/**"],
    },
  },
  build: {
    target: ["es2022", "chrome105", "safari13"],
    minify: "esbuild",
    sourcemap: false,
  },
});
