/** Phone layout sizing (102): the app box follows the visual viewport, the
 * part of the page the user sees. With the iOS keyboard open that is the
 * area above the keyboard, and iOS may pan it down the page (`offsetTop`).
 * Under a pinch zoom the visual viewport is a magnified piece of the page:
 * the app keeps its page height (minus the keyboard) and does not move, so
 * zooming still works as the user expects. */
export interface ViewportLike {
  height: number;
  offsetTop: number;
  scale: number;
}

export interface ViewportVars {
  "--vvh": string;
  "--vvt": string;
}

export function viewportVars(vv: ViewportLike): ViewportVars {
  const zoomed = vv.scale > 1.01;
  const height = Math.max(0, Math.round(vv.height * (zoomed ? vv.scale : 1)));
  const top = zoomed ? 0 : Math.max(0, Math.round(vv.offsetTop));
  return { "--vvh": `${height}px`, "--vvt": `${top}px` };
}

/** The fields iOS zooms in on below 16px. */
export const FIELD_SELECTOR = 'input, textarea, select, [contenteditable]:not([contenteditable="false"])';

/** The smallest font size a field may have on a touch screen. */
export const MIN_FIELD_PX = 16;

/** The phone layout: narrow windows, and touch screens held sideways (a
 * phone in landscape is wider than 720px but has no room for the desktop
 * layout, least of all with the keyboard up). styles.css uses the same
 * query. */
export const PHONE_QUERY = "(max-width: 720px), (pointer: coarse) and (max-height: 500px)";
