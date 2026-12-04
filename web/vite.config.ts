import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import { pdfBudget } from "./pdf-budget.js";

// The daemon serves dist/ with a CSP that forbids inline scripts, so the
// build must not inline any (the module preload polyfill would).
export default defineConfig({
  plugins: [react(), pdfBudget()],
  worker: { format: "es", plugins: () => [pdfBudget()] },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    modulePreload: { polyfill: false },
    assetsInlineLimit: 0,
    // xterm.js alone is ~400 kB; one chunk is fine for a daemon-served app.
    chunkSizeWarningLimit: 800,
  },
});
