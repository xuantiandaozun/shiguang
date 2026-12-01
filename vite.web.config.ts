import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import { resolve } from "node:path";

export default defineConfig({
  root: resolve(__dirname, "server/web"),
  base: "/",
  plugins: [react()],
  build: {
    outDir: resolve(__dirname, "server/shiguang-server/web-dist"),
    emptyOutDir: true,
    sourcemap: false,
  },
  server: {
    port: 1421,
    proxy: {
      "/api": {
        target: "http://127.0.0.1:18790",
        changeOrigin: true,
        ws: true,
      },
    },
  },
});
