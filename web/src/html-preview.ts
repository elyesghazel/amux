import { tooComplex, type Passive } from "./html-parse";
import ParserWorker from "./html-worker?worker";

const parseTimeout = 5_000;

// Only properties that cannot refer to an image, font file or other resource.
const inlineProperties = [
  "background-color", "border-color", "border-radius", "border-style", "border-width",
  "color", "font-family", "font-size", "font-style", "font-weight", "line-height",
  "margin-top", "margin-bottom", "padding", "text-align", "text-decoration-line", "white-space",
];

/** Parse in a worker that is killed when it takes too long or `signal` fires. */
function parseAway(source: string, signal: AbortSignal): Promise<Passive[]> {
  return new Promise((resolve, reject) => {
    signal.throwIfAborted();
    const worker = new ParserWorker();
    const done = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", abort);
      worker.terminate();
    };
    const fail = (reason: unknown) => {
      done();
      reject(reason);
    };
    const abort = () => fail(signal.reason);
    const timer = setTimeout(() => fail(new Error(tooComplex)), parseTimeout);
    signal.addEventListener("abort", abort);
    worker.onerror = () => fail(new Error(tooComplex));
    worker.onmessage = (event: MessageEvent<{ nodes?: Passive[]; error?: string }>) => {
      done();
      if (event.data.nodes) resolve(event.data.nodes);
      else reject(new Error(event.data.error ?? tooComplex));
    };
    worker.postMessage(source);
  });
}

/** Rebuild passive markup inside the preview's shadow root. parse5 has no
 * browser document, so input can't fetch resources even during parsing. */
export async function staticHtml(source: string, signal: AbortSignal): Promise<DocumentFragment> {
  const nodes = await parseAway(source, signal);
  const fragment = document.createDocumentFragment();
  const style = document.createElement("style");
  style.textContent = `
    :host { display: block; min-height: 100%; padding: 1rem; box-sizing: border-box;
            color: #18181a; background: #fff; font: 1rem/1.5 system-ui; overflow-wrap: anywhere; }
    img { max-width: 100%; height: auto; }
    pre { white-space: pre-wrap; }
    table { border-collapse: collapse; }
    th, td { padding: .3rem .6rem; border: 1px solid #ccc; }
  `;
  fragment.append(style);
  const scratch = document.createElement("span").style;

  function append(node: Passive, parent: ParentNode) {
    if (typeof node === "string") {
      parent.append(node);
      return;
    }
    const element = document.createElement(node.tag);
    if (node.src !== undefined) {
      const image = element as HTMLImageElement;
      image.alt = node.alt ?? "";
      image.src = node.src;
    }
    scratch.cssText = node.style ?? "";
    for (const property of inlineProperties) {
      const value = scratch.getPropertyValue(property);
      if (value) element.style.setProperty(property, value);
    }
    parent.append(element);
    for (const child of node.children) append(child, element);
  }

  for (const node of nodes) append(node, fragment);
  return fragment;
}
