// A build step for the PDF decoder. A small compressed stream can expand to
// gigabytes, and PDF.js buffers decoded bytes with no limit of its own, so the
// limits are written into its worker where those buffers are allocated.
//
// Every anchor below must match exactly once: an update of pdfjs-dist that
// moves one fails the build instead of shipping an unbounded decoder.

export const maxStreamBytes = 64 * 1024 * 1024;
export const maxPageBytes = 384 * 1024 * 1024;
export const maxPageOperations = 1_000_000;

const budget = `
let perchDecodedBytes = 0;
let perchOperations = 0;
function perchRefuse() {
  // PDF.js recovers from errors inside a page, so the app is told directly.
  globalThis.postMessage?.({ perchPdfBudget: true });
  throw new Error("PDF decoding limit");
}
function perchCharge(bytes) {
  perchDecodedBytes += bytes;
  if (!(bytes <= ${maxStreamBytes}) || perchDecodedBytes > ${maxPageBytes}) perchRefuse();
}
// Forms can draw forms, so a tiny file can ask for any number of operations.
// Glyphs and path coordinates travel inside one operation and count too.
function perchOperation(args) {
  perchOperations += 1 + (Array.isArray(args?.[0]) ? args[0].length : 0) + ((args?.[1]?.[0]?.length ?? 0) >> 3);
  if (perchOperations > ${maxPageOperations}) perchRefuse();
}
function perchNewPage() {
  perchDecodedBytes = 0;
  perchOperations = 0;
}
// The app opens no document with a worker that doesn't say this.
globalThis.postMessage?.({ perchPdfReady: true });
`;

const patches = [
  // Every JavaScript decoder grows its output here.
  [
    "    const buffer2 = new Uint8Array(size);\n    buffer2.set(buffer);\n",
    "    perchCharge(size);\n    const buffer2 = new Uint8Array(size);\n    buffer2.set(buffer);\n",
  ],
  // The browser's DecompressionStream inflates a whole input before the reader
  // can stop it. Take PDF.js's own fallback to the decoders above instead.
  [
    "    try {\n      const {\n        readable,\n        writable\n      } = new DecompressionStream(name);\n",
    "    if (name) return { decompressed: null, compressed: bytes };\n    try {\n      const {\n        readable,\n        writable\n      } = new DecompressionStream(name);\n",
  ],
  // This Brotli decoder allocates its whole output at once.
  [
    "    const decodedData = BrotliDecode(",
    "    perchCharge(Infinity);\n    const decodedData = BrotliDecode(",
  ],
  // JPEG sizes its buffers from its own header, not from the PDF's.
  [
    "    component.blockData = new Int16Array(blocksBufferSize);\n",
    "    perchCharge(2 * blocksBufferSize);\n    component.blockData = new Int16Array(blocksBufferSize);\n",
  ],
  // Image output is sized from the PDF's own dimensions, or its mask's, and
  // JPEG and image decoders fill it without passing the buffers above.
  [
    "  async createImageData(forceRGBA = false, isOffscreenCanvasSupported = false) {\n    const drawWidth = this.drawWidth;\n    const drawHeight = this.drawHeight;\n",
    "  async createImageData(forceRGBA = false, isOffscreenCanvasSupported = false) {\n    const drawWidth = this.drawWidth;\n    const drawHeight = this.drawHeight;\n    perchCharge(4 * drawWidth * drawHeight);\n",
  ],
  [
    "    const computedLength = (width + 7 >> 3) * height;\n    const imgArray = await image.getImageData(computedLength);\n",
    "    const computedLength = (width + 7 >> 3) * height;\n    perchCharge(4 * width * height);\n    const imgArray = await image.getImageData(computedLength);\n",
  ],
  // Every operator of a page is kept by the app until the page is dropped.
  [
    "  addOp(fn, args) {\n    this.optimizer.push(fn, args);\n",
    "  addOp(fn, args) {\n    perchOperation(args);\n    this.optimizer.push(fn, args);\n",
  ],
  // The totals are per page shown.
  [
    "        const task = new WorkerTask(`GetOperatorList: page ${pageIndex}`);\n",
    "        perchNewPage();\n        const task = new WorkerTask(`GetOperatorList: page ${pageIndex}`);\n",
  ],
];

export function limitPdfWorker(source) {
  for (const [anchor, replacement] of patches) {
    const parts = source.split(anchor);
    if (parts.length !== 2) {
      throw new Error(`pdf-budget: expected one match, found ${parts.length - 1}: ${anchor.trim().split("\n")[0]}`);
    }
    source = parts.join(replacement);
  }
  return budget + source;
}

/** Vite plugin. */
export function pdfBudget() {
  return {
    name: "perch-pdf-budget",
    enforce: "pre",
    transform(code, id) {
      const [path, query = ""] = id.split("?");
      // `?worker&url` is the app's import of the worker, not the worker itself.
      if (!path.endsWith("/pdfjs-dist/legacy/build/pdf.worker.mjs") || query.split("&").includes("worker")) return;
      return { code: limitPdfWorker(code), map: null };
    },
  };
}
