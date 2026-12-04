import assert from "node:assert/strict";
import { test } from "node:test";
import { fetchPreview, previewFormat, previewTag } from "../src/files.ts";

test("preview types are selected only from the file extension allowlist", () => {
  for (const [path, kind, mime] of [
    ["out/page.HTML", "html", "text/html"],
    ["out/report.v2.pdf", "pdf", "application/pdf"],
    ["photo.JPEG", "image", "image/jpeg"],
    ["drawing.svg", "image", "image/svg+xml"],
    ["recording.webm", "video", "video/webm"],
  ]) {
    assert.deepEqual(previewFormat(path), { kind, mime });
  }
  for (const path of ["image/png", "pdf", "page.html.js", "script.js", "dir.pdf/file", "file.pdf?else"]) {
    assert.equal(previewFormat(path), undefined);
  }
});

test("preview uses the download route and assigns its own display MIME", async (t) => {
  const signal = new AbortController().signal;
  const fetch = t.mock.method(globalThis, "fetch", async () =>
    new Response("bytes", { headers: { "content-type": "application/octet-stream", etag: '"1-2.3-5"' } }),
  );
  const { blob, tag } = await fetchPreview(7, "report & chart.png", previewFormat("chart.png")!, signal);
  assert.equal(blob.type, "image/png");
  assert.equal(tag, '"1-2.3-5"');
  assert.equal(await blob.text(), "bytes");
  assert.deepEqual(fetch.mock.calls[0].arguments, [
    "/files/7?path=report%20%26%20chart.png",
    { signal, cache: "no-store", mode: "same-origin", redirect: "error" },
  ]);
});

test("a live preview asks for the version tag with HEAD on the download route", async (t) => {
  const signal = new AbortController().signal;
  const fetch = t.mock.method(globalThis, "fetch", async () => new Response(null, { headers: { etag: '"a"' } }));
  assert.equal(await previewTag(3, "out/page.html", signal), '"a"');
  assert.deepEqual(fetch.mock.calls[0].arguments, [
    "/files/3?path=out%2Fpage.html",
    { method: "HEAD", signal, cache: "no-store", mode: "same-origin", redirect: "error" },
  ]);
  t.mock.method(globalThis, "fetch", async () => new Response(null, { status: 404 }));
  await assert.rejects(previewTag(3, "gone.html", signal), /no such file/);
});

test("preview reports a refused file without displaying the response body", async (t) => {
  t.mock.method(globalThis, "fetch", async () => new Response("<h1>Denied</h1>", { status: 403 }));
  await assert.rejects(fetchPreview(1, "file.html", previewFormat("file.html")!, new AbortController().signal), /not allowed/);
});

test("preview cancels a download over its limit even without a content length", async (t) => {
  for (const advertised of [true, false]) {
    let cancelled = false;
    const stream = new ReadableStream({
      start(controller) { controller.enqueue(new Uint8Array(1024 * 1024 + 1)); },
      cancel() { cancelled = true; },
    });
    const response = new Response(stream, { headers: advertised ? { "content-length": "1048577" } : {} });
    const fetch = t.mock.method(globalThis, "fetch", async () => response);
    await assert.rejects(fetchPreview(1, "file.html", previewFormat("file.html")!, new AbortController().signal), /1 MiB preview limit/);
    assert.equal(cancelled, true);
    fetch.mock.restore();
  }
});
