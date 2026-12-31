import { writeFileSync } from "node:fs";
import { resolve } from "node:path";
import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig, type Plugin } from "vite";

/**
 * Ensures `dist/.gitkeep` is preserved after Vite clears `dist/` so
 * `git status` stays clean and fresh Rust checkouts can embed `web/dist`.
 */
function preserveGitkeep(): Plugin {
  return {
    name: "preserve-dist-gitkeep",
    closeBundle() {
      writeFileSync(resolve(__dirname, "dist/.gitkeep"), "");
    },
  };
}

export default defineConfig({
  plugins: [react(), tailwindcss(), preserveGitkeep()],
  server: {
    port: 5173,
    proxy: {
      "/api": {
        target: "http://127.0.0.1:8787",
        changeOrigin: true,
      },
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    sourcemap: false,
  },
});
