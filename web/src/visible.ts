// Bidi embeddings, overrides and isolates, zero-width spaces and joiners,
// direction marks and the byte order mark: they change how the text around
// them reads (`rm -rf ~ #<U+202E>txt.exe`) without showing themselves.
const INVISIBLE = /[­؜​-‏‪-‮⁠-⁯﻿\u{E0000}-\u{E007F}]/gu;

/** Whether `text` holds an invisible formatting character. */
export function hasInvisible(text: string): boolean {
  return text.search(INVISIBLE) !== -1;
}

/** `text` with invisible formatting characters shown as `<U+XXXX>`. Use it
 * for every string an agent sent before it is rendered. */
export function visible(text: string): string {
  return text.replace(INVISIBLE, (c) => `<U+${c.codePointAt(0)!.toString(16).toUpperCase().padStart(4, "0")}>`);
}
