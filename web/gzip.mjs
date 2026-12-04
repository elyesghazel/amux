// Write a .gz next to every text asset in dist/. The daemon sends it to
// browsers that accept gzip, so a phone loads ~150 kB instead of ~560 kB.
import { copyFileSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { gzipSync, constants } from "node:zlib";

function walk(dir) {
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) walk(path);
    else if (/\.(m?js|css|html|svg|json|webmanifest)$/.test(name)) {
      const gz = gzipSync(readFileSync(path), { level: constants.Z_BEST_COMPRESSION });
      writeFileSync(`${path}.gz`, gz);
    }
  }
}

// Keep the notices for the preview code distributed in the embedded assets.
mkdirSync("dist/licenses", { recursive: true });
for (const name of ["entities", "parse5", "pdfjs-dist"]) {
  copyFileSync(`node_modules/${name}/LICENSE`, `dist/licenses/${name}.txt`);
}

// The PDF decoder must be the one `pdf-budget.js` limited.
const decoders = readdirSync("dist/assets").filter((name) => /^pdf\.worker.*\.m?js$/.test(name));
if (!decoders.length || !decoders.every((name) => readFileSync(join("dist/assets", name), "utf8").includes("perchPdfBudget"))) {
  throw new Error("the built PDF worker has no decoding limits");
}

walk("dist");
