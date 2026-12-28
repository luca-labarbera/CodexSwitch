import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";

export default defineConfig({
  plugins: [react(), {
    name: "local-webkit",
    transformIndexHtml: {
      order: "post",
      handler: html => html.replace('type="module"', "defer").replaceAll(" crossorigin", ""),
    },
  }],
  base: "./",
  build: {
    target: "safari16",
    rolldownOptions: { output: { format: "iife", codeSplitting: false } },
  },
});
