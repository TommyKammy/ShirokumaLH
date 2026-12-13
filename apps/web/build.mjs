import { build } from "esbuild";
import { copyFile, mkdir, rm } from "node:fs/promises";
await rm("dist", { recursive: true, force: true });
await mkdir("dist");
await build({
  entryPoints: { workbench: "src/main.ts" },
  outdir: "dist",
  bundle: true,
  minify: true,
  target: "es2022",
  format: "esm",
  splitting: true,
  chunkNames: "chunk-[hash]",
  logLevel: "info",
});
await copyFile("index.html", "dist/index.html");
await copyFile("_headers", "dist/_headers");
