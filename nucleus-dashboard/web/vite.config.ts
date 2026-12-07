import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

// ADR-015. Dev: Vite at :5173 proxies the /api, /chat/api and other API
// routes to the axum server at :8092. Prod: axum serves `dist/` (no Vite).
export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
  },
  server: {
    port: 5173,
    proxy: {
      "/api": "http://localhost:8092",
      "/chat/api": "http://localhost:8092",
      "/tasks/api": "http://localhost:8092",
      "/work/api": "http://localhost:8092",
      "/skills/api": "http://localhost:8092",
      "/local-pages": "http://localhost:8092",
    },
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
  },
});
