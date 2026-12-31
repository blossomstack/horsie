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
    // `npm run dev` proxies the API to a running horsie-server (default bind 127.0.0.1:7420).
    proxy: {
      "/api": {
        target: process.env.HORSIE_SERVER_URL ?? "http://127.0.0.1:7420",
        changeOrigin: true,
      },
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    sourcemap: false,
    rollupOptions: {
      output: {
        // Route views are split with `React.lazy` (features/registry.tsx). React and the icon
        // set get stable chunks of their own; other deps (e.g. markdown) follow the lazy views.
        manualChunks(id) {
          if (/node_modules\/(react|react-dom|scheduler)\//.test(id)) return "react";
          if (id.includes("node_modules/lucide-react/")) return "icons";
          return undefined;
        },
      },
    },
  },
});
