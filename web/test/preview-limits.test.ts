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

/** A one-page PDF from the page's resources, its content and further objects (numbered from 5). */
function pdf(resources: string, content: Buffer, filter: string, more: Buffer[] = []): Uint8Array {
  const objects = [
    Buffer.from("<< /Type /Catalog /Pages 2 0 R >>"),
    Buffer.from("<< /Type /Pages /Count 1 /Kids [3 0 R] >>"),
    Buffer.from(`<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << ${resources} >> >>`),
    stream(filter, content),
    ...more,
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

function stream(dictionary: string, body: Buffer): Buffer {
  return Buffer.concat([Buffer.from(`<< ${dictionary} /Length ${body.length} >>\nstream\n`), body, Buffer.from("\nendstream")]);
}

/** A compressed content stream that expands to `size` bytes. */
const expanding = (size: number) => pdf("", deflateSync(Buffer.alloc(size, " ")), "/Filter /FlateDecode");

/** Images that claim to be far larger than their data. */
function largeImages(count: number): Uint8Array {
  const names = Array.from({ length: count }, (_, i) => `/I${i} ${5 + i} 0 R`).join(" ");
  const image = stream("/Type /XObject /Subtype /Image /Width 4000 /Height 4000 /ColorSpace /DeviceGray /BitsPerComponent 8", Buffer.alloc(8));
  const draw = Array.from({ length: count }, (_, i) => `/I${i} Do`).join(" ");
  return pdf(`/XObject << ${names} >>`, Buffer.from(draw), "", Array.from({ length: count }, () => image));
}

/** Forms that draw forms: `fan` to the power of `depth` rectangles. */
function nestedForms(fan: number, depth: number): Uint8Array {
  const draw = Buffer.from("/F Do ".repeat(fan));
  const form = (resources: string, body: Buffer) => stream(`/Type /XObject /Subtype /Form /BBox [0 0 1 1] ${resources}`, body);
  const forms = [form("", Buffer.from("0 0 1 1 re f"))];
  for (let level = 1; level < depth; level++) {
    forms.push(form(`/Resources << /XObject << /F ${4 + level} 0 R >> >>`, draw));
  }
  return pdf(`/XObject << /F ${4 + depth} 0 R >>`, draw, "", forms);
}

test("the patched pdf decoder reads a normal page and refuses ones over its limits", { timeout: 60_000 }, async (t) => {
  const require = createRequire(import.meta.url);
  const directory = mkdtempSync(join(tmpdir(), "perch-pdf-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const patched = join(directory, "pdf.worker.mjs");
  writeFileSync(patched, limitPdfWorker(readFileSync(require.resolve("pdfjs-dist/legacy/build/pdf.worker.mjs"), "utf8")));
  const told: { perchPdfBudget?: boolean; perchPdfReady?: boolean }[] = [];
  const host = globalThis as { postMessage?: (message: (typeof told)[number]) => void };
  host.postMessage = (message) => told.push(message);
  t.after(() => void delete host.postMessage);

  const { getDocument, GlobalWorkerOptions } = await import("pdfjs-dist/legacy/build/pdf.mjs");
  GlobalWorkerOptions.workerSrc = pathToFileURL(patched).href;
  const cases = [
    ["a normal page", expanding(64 * 1024), false],
    ["a few large images", largeImages(2), false],
    ["a stream past the limit", expanding(maxStreamBytes + 1024), true],
    ["many large images", largeImages(12), true],
    ["nested forms", nestedForms(10, 6), true],
  ] as const;
  for (const [name, data, refused] of cases) {
    told.length = 0;
    const task = getDocument({ data, useWasm: false, verbosity: 0, maxImageSize: 16_000_000 });
    const page = await (await task.promise).getPage(1);
    await page.getOperatorList().catch(() => undefined);
    assert.equal(told.some((message) => message.perchPdfBudget), refused, name);
    await task.destroy();
  }
});

test("a pdfjs update that moves a limited allocation fails the build", () => {
  assert.throws(() => limitPdfWorker("nothing to patch"), /expected one match, found 0/);
});
