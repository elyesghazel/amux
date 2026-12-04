import { useEffect, useRef, useState } from "react";
import { AnnotationMode, getDocument, PDFWorker } from "pdfjs-dist/legacy/build/pdf.mjs";
import type { PDFDocumentLoadingTask, PDFDocumentProxy, PDFPageProxy, RenderTask } from "pdfjs-dist";
// Built through `pdf-budget.js`, which bounds what the decoder may allocate.
import workerUrl from "pdfjs-dist/legacy/build/pdf.worker.mjs?worker&url";

const decodeTimeout = 30_000;

export default function PdfPreview({ file, onError }: { file: Blob; onError(message: string): void }) {
  const [pdf, setPdf] = useState<PDFDocumentProxy | null>(null);
  const [page, setPage] = useState(1);
  const [painted, setPainted] = useState(0);
  const canvasRef = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    let active = true;
    let port: Worker | undefined;
    let worker: PDFWorker | undefined;
    let task: PDFDocumentLoadingTask | undefined;
    let timer: ReturnType<typeof setTimeout>;
    function fail() {
      if (active) onError("This PDF could not be opened. It may be damaged or password-protected.");
    }
    function overBudget(event: MessageEvent) {
      if (!event.data?.perchPdfBudget) return;
      port?.terminate();
      if (active) onError("This PDF expands past the preview limit. Download it to open it.");
    }

    void file.arrayBuffer().then(async (data) => {
      if (!active) return;
      // Supply a same-origin worker explicitly. The decoder must not fall
      // back to running the document parser on the app's main thread.
      port = new Worker(workerUrl, { type: "module" });
      port.addEventListener("error", fail);
      port.addEventListener("message", overBudget);
      timer = setTimeout(fail, decodeTimeout);
      // Never hand the document to a decoder built without `pdf-budget.js`.
      await new Promise<void>((resolve) => port!.addEventListener("message", (event) => {
        if (event.data?.perchPdfReady) resolve();
      }));
      if (!active) return;
      worker = PDFWorker.create({ port });
      task = getDocument({
        data, worker, useWasm: false, disableWorkerRendering: true,
        maxImageSize: 16_000_000, canvasMaxAreaInBytes: 64_000_000,
      });
      const loaded = await task.promise;
      clearTimeout(timer);
      if (active) setPdf(loaded);
    }).catch(fail);

    return () => {
      active = false;
      clearTimeout(timer);
      port?.removeEventListener("error", fail);
      port?.removeEventListener("message", overBudget);
      const release = () => {
        worker?.destroy();
        port?.terminate();
        worker = undefined;
        port = undefined;
      };
      if (!task) {
        release();
        return;
      }
      // Allow the decoder to release document resources before killing the
      // caller-owned port, including when a bad document wedged the worker.
      const force = setTimeout(release, 500);
      void task.destroy().catch(() => undefined).finally(() => {
        clearTimeout(force);
        release();
      });
    };
  }, [file, onError]);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || !pdf) return;
    let active = true;
    let render: RenderTask | undefined;
    const fail = () => {
      if (active) onError("This PDF page could not be rendered.");
    };
    const timer = setTimeout(fail, decodeTimeout);
    let shown: PDFPageProxy | undefined;
    void pdf.getPage(page).then(async (pdfPage) => {
      if (!active) return;
      shown = pdfPage;
      const size = pdfPage.getViewport({ scale: 1 });
      const viewport = pdfPage.getViewport({ scale: Math.min(2, 1440 / Math.max(size.width, size.height)) });
      canvas.width = Math.max(1, Math.ceil(viewport.width));
      canvas.height = Math.max(1, Math.ceil(viewport.height));
      render = pdfPage.render({ canvas, viewport, annotationMode: AnnotationMode.DISABLE });
      await render.promise;
      if (active) setPainted(page);
    }).catch(fail).finally(() => clearTimeout(timer));
    return () => {
      active = false;
      clearTimeout(timer);
      render?.cancel();
      // The limits are per page: drop this one's operators and images.
      void render?.promise.catch(() => undefined).then(() => shown?.cleanup());
    };
  }, [pdf, page, onError]);

  return (
    <div className="preview-pdf">
      {pdf && (
        <div className="preview-pages">
          <button type="button" className="button" disabled={page === 1} onClick={() => setPage(page - 1)}>Previous</button>
          <span aria-live="polite">{page} / {pdf.numPages}</span>
          <button type="button" className="button" disabled={page === pdf.numPages} onClick={() => setPage(page + 1)}>Next</button>
        </div>
      )}
      {painted !== page && <p className="preview-status muted" role="status">{pdf ? "Rendering page…" : "Opening PDF…"}</p>}
      <canvas key={page} ref={canvasRef} hidden={painted !== page} role="img" aria-label={`PDF page ${page}`} />
    </div>
  );
}
