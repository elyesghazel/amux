import { passiveHtml, tooComplex } from "./html-parse";

self.onmessage = (event: MessageEvent<string>) => {
  try {
    self.postMessage({ nodes: passiveHtml(event.data) });
  } catch {
    // Over a limit, or the parser itself gave up (e.g. its stack).
    self.postMessage({ error: tooComplex });
  }
};
