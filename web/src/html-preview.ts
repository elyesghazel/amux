import { defaultTreeAdapter as tree, type DefaultTreeAdapterTypes as Nodes, parse } from "parse5";

const elements = new Set(
  "article aside blockquote br caption code col colgroup dd div dl dt em figcaption figure footer h1 h2 h3 h4 h5 h6 header hr i kbd li main mark ol p pre s samp section small span strong sub sup table tbody td tfoot th thead tr u ul var".split(" "),
);
const omitted = new Set(["script", "style", "template", "iframe", "object", "embed", "form", "textarea"]);
// Only properties that cannot refer to an image, font file or other resource.
const inlineProperties = [
  "background-color", "border-color", "border-radius", "border-style", "border-width",
  "color", "font-family", "font-size", "font-style", "font-weight", "line-height",
  "margin-top", "margin-bottom", "padding", "text-align", "text-decoration-line", "white-space",
];
const htmlNamespace = "http://www.w3.org/1999/xhtml";

/** Rebuild passive markup inside the preview's shadow root. parse5 has no
 * browser document, so input can't fetch resources even during parsing. */
export function staticHtml(source: string): DocumentFragment {
  const parsed = parse(source);
  const html = parsed.childNodes.find(tree.isElementNode);
  const body = html?.childNodes.find((node): node is Nodes.Element => tree.isElementNode(node) && node.tagName === "body");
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
  if (!body) return fragment;
  const scratch = document.createElement("span").style;
  let count = 0;

  function append(src: Nodes.ChildNode, parent: ParentNode, depth: number) {
    if (++count > 10_000 || depth > 64) throw new Error("This HTML is too complex to preview. Download it to open it.");
    if (tree.isTextNode(src)) {
      parent.append(src.value);
      return;
    }
    if (!tree.isElementNode(src) || src.namespaceURI !== htmlNamespace || omitted.has(src.tagName)) return;
    const attr = (name: string) => src.attrs.find((a) => !a.namespace && a.name === name)?.value;
    let dest: HTMLElement | null = null;
    if (src.tagName === "img") {
      const url = attr("src");
      const alt = attr("alt") ?? "";
      // Permit self-contained raster images only. Agent paths and remote
      // URLs never enter the browser's resource loader from the document.
      if (!url || !/^data:image\/(?:png|jpeg|gif|webp|avif);base64,[a-z0-9+/=]+$/i.test(url)) {
        parent.append(alt);
        return;
      }
      const image = document.createElement("img");
      image.alt = alt;
      image.src = url;
      dest = image;
    } else if (elements.has(src.tagName)) {
      dest = document.createElement(src.tagName);
    } else if (src.tagName === "a" || src.tagName === "body") {
      dest = document.createElement(src.tagName === "a" ? "span" : "div");
    }

    if (dest) {
      scratch.cssText = attr("style") ?? "";
      for (const property of inlineProperties) {
        const value = scratch.getPropertyValue(property);
        if (value) dest.style.setProperty(property, value);
      }
      parent.append(dest);
    }
    for (const child of src.childNodes) append(child, dest ?? parent, depth + 1);
  }

  append(body, fragment, 0);
  return fragment;
}
