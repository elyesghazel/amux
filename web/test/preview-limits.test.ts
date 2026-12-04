import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { pathToFileURL } from "node:url";
import { deflateSync } from "node:zlib";
import { limitPdfWorker, maxStreamBytes } from "../pdf-budget.js";
import { maxNodes, passiveHtml, tooComplex } from "../src/html-parse.ts";

test("html keeps passive markup and drops the rest", () => {
  const nodes = passiveHtml('<h1 style="color:red">Title</h1><script>x()</script><a href="/x">link</a><img src="/y.png" alt="chart">');
  assert.deepEqual(nodes, [{ tag: "div", children: [
    { tag: "h1", style: "color:red", children: ["Title"] },
    { tag: "span", children: ["link"] },
    "chart",
  ] }]);
});

test("html stops parsing at the node budget, also when the parser multiplies elements", () => {
  assert.throws(() => passiveHtml("<br>".repeat(maxNodes + 1)), { message: tooComplex });
  const formatting = Array.from({ length: 500 }, (_, i) => `<b id=${i}>`).join("");
  const started = performance.now();
  assert.throws(() => passiveHtml(`<p>${formatting}${"<p>x".repeat(100_000)}`), { message: tooComplex });
  assert.ok(performance.now() - started < 2_000);
});

test("html bounds the text copied along with repeated elements", () => {
  const style = "x".repeat(100_000);
  assert.throws(() => passiveHtml(`<p><i style="${style}">${"<p>y".repeat(100)}`), { message: tooComplex });
});

/** A one-page PDF whose compressed content stream expands to `size` bytes. */
function pdf(size: number): Uint8Array {
  const content = deflateSync(Buffer.alloc(size, " "));
  const objects = [
    Buffer.from("<< /Type /Catalog /Pages 2 0 R >>"),
    Buffer.from("<< /Type /Pages /Count 1 /Kids [3 0 R] >>"),
    Buffer.from("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>"),
    Buffer.concat([Buffer.from(`<< /Filter /FlateDecode /Length ${content.length} >>\nstream\n`), content, Buffer.from("\nendstream")]),
  ];
  let doc = Buffer.from("%PDF-1.6\n");
  const offsets: number[] = [];
  objects.forEach((object, i) => {
    offsets.push(doc.length);
    doc = Buffer.concat([doc, Buffer.from(`${i + 1} 0 obj\n`), object, Buffer.from("\nendobj\n")]);
  });
  const table = offsets.map((offset) => `${String(offset).padStart(10, "0")} 00000 n \n`).join("");
  return new Uint8Array(Buffer.concat([doc, Buffer.from(
    `xref\n0 ${objects.length + 1}\n0000000000 65535 f \n${table}trailer << /Size ${objects.length + 1} /Root 1 0 R >>\nstartxref\n${doc.length}\n%%EOF\n`,
  )]));
}

test("the patched pdf decoder reads a normal page and refuses one that expands past the limit", async (t) => {
  const require = createRequire(import.meta.url);
  const directory = mkdtempSync(join(tmpdir(), "perch-pdf-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const patched = join(directory, "pdf.worker.mjs");
  writeFileSync(patched, limitPdfWorker(readFileSync(require.resolve("pdfjs-dist/legacy/build/pdf.worker.mjs"), "utf8")));
  const told: unknown[] = [];
  const host = globalThis as { postMessage?: (message: unknown) => void };
  host.postMessage = (message) => told.push(message);
  t.after(() => delete host.postMessage);

  const { getDocument, GlobalWorkerOptions } = await import("pdfjs-dist/legacy/build/pdf.mjs");
  GlobalWorkerOptions.workerSrc = pathToFileURL(patched).href;
  for (const [size, refused] of [[64 * 1024, false], [maxStreamBytes + 1024, true]] as const) {
    const task = getDocument({ data: pdf(size), useWasm: false, verbosity: 0 });
    const page = await (await task.promise).getPage(1);
    await page.getOperatorList().catch(() => undefined);
    assert.deepEqual(told.length > 0, refused, `${size} bytes`);
    await task.destroy();
  }
});

test("a pdfjs update that moves a limited allocation fails the build", () => {
  assert.throws(() => limitPdfWorker("nothing to patch"), /expected one match, found 0/);
});
