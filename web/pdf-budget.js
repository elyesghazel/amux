// A build step for the PDF decoder. A small compressed stream can expand to
// gigabytes, and PDF.js buffers decoded bytes with no limit of its own, so the
// limits are written into its worker where those buffers are allocated.
//
// Every anchor below must match exactly once: an update of pdfjs-dist that
// moves one fails the build instead of shipping an unbounded decoder.

export const maxStreamBytes = 64 * 1024 * 1024;
export const maxDocumentBytes = 384 * 1024 * 1024;

const budget = `
let perchDecodedBytes = 0;
function perchCharge(bytes) {
  perchDecodedBytes += bytes;
  if (bytes > ${maxStreamBytes} || perchDecodedBytes > ${maxDocumentBytes}) {
    // PDF.js recovers from errors inside a page, so the app is told directly.
    globalThis.postMessage?.({ perchPdfBudget: true });
    throw new Error("PDF decoding limit");
  }
}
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
