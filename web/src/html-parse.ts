// Parsing and filtering of previewed HTML. It runs in a worker: parse5 builds
// its whole tree synchronously, and crafted markup can make that very slow or
// very large.

import { defaultTreeAdapter as tree, parse, type DefaultTreeAdapterMap, type DefaultTreeAdapterTypes as Nodes, type TreeAdapter } from "parse5";

/** A node the preview may show: text, or an allowlisted element. */
export type Passive = string | { tag: string; style?: string; src?: string; alt?: string; children: Passive[] };

export const maxNodes = 10_000;
const maxDepth = 64;
// The parser copies formatting elements, so the output can be far larger than
// the input; this bounds what is handed to the app.
const maxChars = 4 * 1024 * 1024;

export const tooComplex = "This HTML is too complex to preview. Download it to open it.";

const elements = new Set(
  "article aside blockquote br caption code col colgroup dd div dl dt em figcaption figure footer h1 h2 h3 h4 h5 h6 header hr i kbd li main mark ol p pre s samp section small span strong sub sup table tbody td tfoot th thead tr u ul var".split(" "),
);
const omitted = new Set(["script", "style", "template", "iframe", "object", "embed", "form", "textarea"]);
const htmlNamespace = "http://www.w3.org/1999/xhtml";

/** parse5's own tree, giving up as soon as it grows past `maxNodes`. */
function boundedAdapter(): TreeAdapter<DefaultTreeAdapterMap> {
  let nodes = 0;
  const charge = () => {
    if (++nodes > maxNodes) throw new Error(tooComplex);
  };
  const isText = (node: Nodes.ChildNode | undefined) => !!node && tree.isTextNode(node);
  return {
    ...tree,
    createElement(...args) {
      charge();
      return tree.createElement(...args);
    },
    createCommentNode(data) {
      charge();
      return tree.createCommentNode(data);
    },
    insertText(parent, text) {
      if (!isText(parent.childNodes.at(-1))) charge();
      tree.insertText(parent, text);
    },
    insertTextBefore(parent, text, reference) {
      if (!isText(parent.childNodes[parent.childNodes.indexOf(reference) - 1])) charge();
      tree.insertTextBefore(parent, text, reference);
    },
  };
}

/** The passive part of the document's body. Throws on markup over the limits. */
export function passiveHtml(source: string): Passive[] {
  const parsed = parse(source, { treeAdapter: boundedAdapter() });
  const html = parsed.childNodes.find(tree.isElementNode);
  const body = html?.childNodes.find((node): node is Nodes.Element => tree.isElementNode(node) && node.tagName === "body");
  const out: Passive[] = [];
  if (!body) return out;
  let chars = 0;
  const charge = (text: string) => {
    chars += text.length;
    if (chars > maxChars) throw new Error(tooComplex);
    return text;
  };

  function append(src: Nodes.ChildNode, into: Passive[], depth: number) {
    if (depth > maxDepth) throw new Error(tooComplex);
    if (tree.isTextNode(src)) {
      into.push(charge(src.value));
      return;
    }
    if (!tree.isElementNode(src) || src.namespaceURI !== htmlNamespace || omitted.has(src.tagName)) return;
    const attr = (name: string) => src.attrs.find((a) => !a.namespace && a.name === name)?.value;
    let tag: string | undefined;
    let image: string | undefined;
    if (src.tagName === "img") {
      const url = attr("src");
      // Permit self-contained raster images only. Agent paths and remote
      // URLs never enter the browser's resource loader from the document.
      if (!url || !/^data:image\/(?:png|jpeg|gif|webp|avif);base64,[a-z0-9+/=]+$/i.test(url)) {
        into.push(charge(attr("alt") ?? ""));
        return;
      }
      tag = "img";
      image = url;
    } else if (elements.has(src.tagName)) {
      tag = src.tagName;
    } else if (src.tagName === "a" || src.tagName === "body") {
      tag = src.tagName === "a" ? "span" : "div";
    }

    let children = into;
    if (tag) {
      const node: Exclude<Passive, string> = { tag, children: [] };
      const style = attr("style");
      if (style) node.style = charge(style);
      if (image) {
        node.src = charge(image);
        node.alt = charge(attr("alt") ?? "");
      }
      into.push(node);
      children = node.children;
    }
    for (const child of src.childNodes) append(child, children, depth + 1);
  }

  append(body, out, 0);
  return out;
}
