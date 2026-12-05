import { test } from "node:test";
import assert from "node:assert/strict";
import {
  KEYMAP,
  type KeyContext,
  type KeyEventLike,
  chordFromEvent,
  chordsFor,
  keymapFor,
  matchKey,
  readOverrides,
  rebind,
  shortcutLabel,
  stepThread,
} from "../src/keymap.ts";

function ev(key: string, mods: Partial<KeyEventLike> = {}): KeyEventLike {
  const code = /^[a-z]$/i.test(key) ? `Key${key.toUpperCase()}` : /^[0-9]$/.test(key) ? `Digit${key}` : "";
  return {
    key,
    code,
    ctrlKey: false,
    metaKey: false,
    altKey: false,
    shiftKey: false,
    isComposing: false,
    getModifierState: () => false,
    ...mods,
  };
}

const desktop: KeyContext = { host: "desktop", mac: false, terminal: false, modal: false };
const browser: KeyContext = { ...desktop, host: "browser" };
const pwa: KeyContext = { ...desktop, host: "pwa" };

test("every action of the issue's table has exactly one binding", () => {
  const actions = KEYMAP.map((b) => b.action);
  assert.equal(new Set(actions).size, actions.length);
  for (const want of [
    "new-task", "new-chat", "palette", "settings", "toggle-sidebar", "overview", "inbox", "next-needs-you",
    "prev-thread", "next-thread", "workspace", "focus-composer", "model-picker", "diff", "find", "search",
    "split", "close", "reopen", "shortcuts",
  ]) {
    assert.ok(actions.includes(want as never), want);
  }
});

test("no two bindings share a chord on any host", () => {
  for (const host of ["desktop", "pwa", "browser"] as const) {
    const seen = new Map<string, string>();
    for (const b of KEYMAP) {
      for (const c of chordsFor(b, host)) {
        const id = `${c.mod}-${c.alt}-${c.shift}-${c.key}`;
        assert.equal(seen.get(id), undefined, `${host}: ${b.action} clashes with ${seen.get(id)}`);
        seen.set(id, b.action);
      }
    }
  }
});

test("desktop keys match the table", () => {
  const cases: [KeyEventLike, string][] = [
    [ev("n", { ctrlKey: true }), "new-task"],
    [ev("N", { ctrlKey: true, shiftKey: true }), "new-chat"],
    [ev("k", { ctrlKey: true }), "palette"],
    [ev(",", { ctrlKey: true, code: "Comma" }), "settings"],
    [ev("b", { ctrlKey: true }), "toggle-sidebar"],
    [ev("O", { ctrlKey: true, shiftKey: true }), "overview"],
    [ev("i", { ctrlKey: true }), "inbox"],
    [ev("j", { ctrlKey: true }), "next-needs-you"],
    [ev("ArrowUp", { altKey: true, code: "ArrowUp" }), "prev-thread"],
    [ev("ArrowDown", { altKey: true, code: "ArrowDown" }), "next-thread"],
    [ev("l", { ctrlKey: true }), "focus-composer"],
    [ev("M", { ctrlKey: true, shiftKey: true }), "model-picker"],
    [ev("E", { ctrlKey: true, shiftKey: true }), "diff"],
    [ev("f", { ctrlKey: true }), "find"],
    [ev("F", { ctrlKey: true, shiftKey: true }), "search"],
    [ev("\\", { ctrlKey: true, code: "Backslash" }), "split"],
    [ev("w", { ctrlKey: true }), "close"],
    [ev("T", { ctrlKey: true, shiftKey: true }), "reopen"],
    [ev("/", { ctrlKey: true, code: "Slash" }), "shortcuts"],
  ];
  for (const [event, action] of cases) assert.equal(matchKey(event, desktop)?.action, action, action);
  const ws = matchKey(ev("7", { ctrlKey: true }), desktop);
  assert.deepEqual([ws?.action, ws?.index], ["workspace", 7]);
  assert.equal(matchKey(ev("0", { ctrlKey: true }), desktop), null);
});

test("Cmd replaces Ctrl on macOS, and Ctrl does nothing there", () => {
  const mac = { ...desktop, mac: true };
  assert.equal(matchKey(ev("n", { metaKey: true }), mac)?.action, "new-task");
  assert.equal(matchKey(ev("n", { ctrlKey: true }), mac), null);
  assert.equal(matchKey(ev("n", { metaKey: true }), desktop), null);
  // Option changes the typed character; the physical key still counts.
  assert.equal(matchKey(ev("˜", { altKey: true, code: "KeyN" }), { ...browser, mac: true })?.action, "new-task");
});

test("a browser tab uses the Alt variants for keys it keeps", () => {
  assert.equal(matchKey(ev("n", { ctrlKey: true }), browser), null);
  assert.equal(matchKey(ev("n", { altKey: true }), browser)?.action, "new-task");
  assert.equal(matchKey(ev("N", { altKey: true, shiftKey: true }), browser)?.action, "new-chat");
  assert.equal(matchKey(ev("w", { altKey: true }), browser)?.action, "close");
  assert.equal(matchKey(ev("T", { altKey: true, shiftKey: true }), browser)?.action, "reopen");
  assert.equal(matchKey(ev("3", { altKey: true }), browser)?.index, 3);
  // Keys the browser lets through keep their desktop chord.
  assert.equal(matchKey(ev("k", { ctrlKey: true }), browser)?.action, "palette");
  assert.equal(matchKey(ev("j", { ctrlKey: true }), browser)?.action, "next-needs-you");
});

test("the installed app uses desktop keys except Ctrl+W", () => {
  assert.equal(matchKey(ev("n", { ctrlKey: true }), pwa)?.action, "new-task");
  assert.equal(matchKey(ev("n", { altKey: true }), pwa)?.action, "new-task");
  assert.equal(matchKey(ev("w", { ctrlKey: true }), pwa), null);
  assert.equal(matchKey(ev("w", { altKey: true }), pwa)?.action, "close");
});

test("the overlay shows the chord that works where it runs", () => {
  assert.equal(shortcutLabel("new-task", "desktop", false), "Ctrl+N");
  assert.equal(shortcutLabel("new-task", "browser", false), "Alt+N");
  assert.equal(shortcutLabel("new-task", "pwa", false), "Ctrl+N");
  assert.equal(shortcutLabel("close", "pwa", false), "Alt+W");
  assert.equal(shortcutLabel("new-chat", "desktop", true), "Cmd+Shift+N");
  assert.equal(shortcutLabel("workspace", "browser", false), "Alt+1..9");
  assert.equal(shortcutLabel("prev-thread", "desktop", false), "Alt+Up");
});

test("nothing fires while an IME is composing or with AltGr", () => {
  assert.equal(matchKey(ev("n", { ctrlKey: true, isComposing: true }), desktop), null);
  assert.equal(matchKey({ ...ev("n", { ctrlKey: true }), keyCode: 229 }, desktop), null);
  const altGr = ev("\\", { ctrlKey: true, altKey: true, getModifierState: (m) => m === "AltGraph" });
  assert.equal(matchKey(altGr, desktop), null);
  assert.equal(matchKey(ev("n"), desktop), null);
});

test("the terminal keeps its keys except the palette, settings and the overlay", () => {
  const term = { ...desktop, terminal: true };
  for (const k of ["n", "w", "l", "f", "b", "j", "i"]) {
    assert.equal(matchKey(ev(k, { ctrlKey: true }), term), null, k);
  }
  assert.equal(matchKey(ev("ArrowUp", { altKey: true, code: "ArrowUp" }), term), null);
  assert.equal(matchKey(ev("k", { ctrlKey: true }), term)?.action, "palette");
  assert.equal(matchKey(ev("/", { ctrlKey: true, code: "Slash" }), term)?.action, "shortcuts");
});

test("a German layout reaches the overlay with Ctrl+Shift+7", () => {
  assert.equal(matchKey(ev("/", { ctrlKey: true, shiftKey: true, code: "Digit7" }), desktop)?.action, "shortcuts");
});

test("dialogs only take the palette, settings and overlay keys", () => {
  const modal = { ...desktop, modal: true };
  assert.equal(matchKey(ev("n", { ctrlKey: true }), modal), null);
  assert.equal(matchKey(ev("k", { ctrlKey: true }), modal)?.action, "palette");
});

test("thread steps wrap around and start at an end", () => {
  assert.equal(stepThread([1, 2, 3], 3, 1), 1);
  assert.equal(stepThread([1, 2, 3], 1, -1), 3);
  assert.equal(stepThread([1, 2, 3], null, 1), 1);
  assert.equal(stepThread([1, 2, 3], null, -1), 3);
  assert.equal(stepThread([], null, 1), null);
});

test("find matches every case-insensitive occurrence without overlap", async () => {
  const { matchOffsets } = await import("../src/keymap.ts");
  assert.deepEqual(matchOffsets("Foo foo FOO", "foo"), [0, 4, 8]);
  assert.deepEqual(matchOffsets("aaaa", "aa"), [0, 2]);
  assert.deepEqual(matchOffsets("abc", ""), []);
});

test("on macOS Option-only chords stay with a text field", () => {
  const macField = { ...browser, mac: true, field: true };
  assert.equal(matchKey(ev("˜", { altKey: true, code: "KeyN" }), macField), null);
  assert.equal(matchKey(ev("ArrowUp", { altKey: true, code: "ArrowUp" }), { ...desktop, mac: true, field: true }), null);
  // Cmd chords and other platforms still work there.
  assert.equal(matchKey(ev("k", { metaKey: true }), macField)?.action, "palette");
  assert.equal(matchKey(ev("n", { altKey: true }), { ...browser, field: true })?.action, "new-task");
});

test("a custom chord replaces both default chords and updates the label on all hosts", () => {
  const result = rebind({}, "new-task", { alt: true, shift: true, key: "g" });
  assert.ok("overrides" in result);
  const bindings = keymapFor(result.overrides);

  for (const ctx of [desktop, browser, pwa]) {
    const rebound = ev("G", { altKey: true, shiftKey: true });
    assert.equal(matchKey(rebound, ctx, bindings)?.action, "new-task");
    assert.equal(matchKey(rebound, { ...ctx, terminal: true }, bindings), null);
    assert.equal(matchKey(rebound, { ...ctx, modal: true }, bindings), null);
    assert.equal(matchKey(ev("n", { ctrlKey: true }), ctx, bindings), null);
    assert.equal(matchKey(ev("n", { altKey: true }), ctx, bindings), null);
    assert.equal(shortcutLabel("new-task", ctx.host, ctx.mac, bindings), "Alt+Shift+G");
  }

  const reset = rebind(result.overrides, "new-task", null);
  assert.deepEqual(reset, { overrides: {} });
});

test("rebinding flags workspace ranges, slash shift variants and browser fallback collisions", () => {
  assert.deepEqual(rebind({}, "find", { alt: true, key: "7" }), { error: "Already used by Workspace 1-9." });
  assert.deepEqual(rebind({}, "find", { mod: true, shift: true, key: "/" }), {
    error: "Already used by Keyboard shortcuts.",
  });
  assert.deepEqual(rebind({}, "find", { alt: true, key: "n" }), { error: "Already used by New task." });
  assert.ok("error" in rebind({}, "find", { mod: true, key: "0" }), "zoom reset must stay available");
  assert.ok("error" in rebind({}, "find", { mod: true, key: "t" }), "desktop and browser tab keys must stay available");
});

test("a workspace rebind switches the entire range and a custom 1 on its own stays a single key", () => {
  const map = keymapFor({ workspace: { alt: true, shift: true, key: "1" }, find: { alt: true, key: "1" } });
  assert.equal(matchKey(ev("1", { altKey: true }), browser, map)?.action, "find");
  assert.equal(matchKey(ev("2", { altKey: true }), browser, map), null);
  assert.equal(matchKey(ev("2", { altKey: true, shiftKey: true }), browser, map)?.index, 2);
  assert.ok("error" in rebind({}, "workspace", { alt: true, key: "5" }));
});

test("resetting a single command reports a conflict when its default has been reused", () => {
  const overrides = readOverrides({ find: { alt: true, key: "g" }, inbox: { mod: true, key: "f" } });
  assert.equal(Object.keys(overrides).length, 2);
  assert.deepEqual(rebind(overrides, "find", null), { error: "Already used by Inbox." });
});

test("stored overrides are revalidated and corrupt or conflicting shortcuts leave usable defaults", () => {
  assert.deepEqual(readOverrides(null), {});
  assert.deepEqual(readOverrides({ find: { alt: "true", key: "g" }, unknown: { mod: true, key: "g" } }), {});
  assert.deepEqual(readOverrides({ new: { alt: true, key: "g" }, find: { alt: true, key: "7" } }), {});
  assert.deepEqual(readOverrides({ find: { alt: true, key: "g" } }), {
    find: { alt: true, key: "g", mod: false, shift: false },
  });
});

test("the recorder normalizes physical keys and rejects IME, AltGr and extra Ctrl/Cmd", () => {
  assert.deepEqual(chordFromEvent(ev("˜", { altKey: true, metaKey: true, code: "KeyN" }), true), {
    key: "n", mod: true, alt: true, shift: false,
  });
  assert.deepEqual(chordFromEvent(ev("/", { ctrlKey: true, shiftKey: true, code: "Digit7" }), false), {
    key: "/", mod: true, alt: false, shift: false,
  });
  assert.equal(chordFromEvent(ev("g", { ctrlKey: true, isComposing: true }), false), null);
  assert.equal(chordFromEvent(ev("g", { ctrlKey: true, altKey: true, getModifierState: () => true }), false), null);
  assert.equal(chordFromEvent(ev("g", { altKey: true, ctrlKey: true, metaKey: true }), true), null);
  assert.equal(chordFromEvent(ev("g", { shiftKey: true }), false), null);
});

test("the recorder and stored preferences keep the desktop environment switch keys free", () => {
  const keys = { mod: true, alt: true, key: "2" };
  assert.deepEqual(rebind({}, "split", keys), { error: "That shortcut switches desktop environments." });
  assert.deepEqual(readOverrides({ split: keys }), {});
});

test("plain-text paste stays available in text fields", () => {
  for (const mac of [false, true]) {
    const altKey = mac;
    const event = ev("V", { ctrlKey: !mac, metaKey: mac, altKey, shiftKey: true });
    const chord = { mod: true, alt: altKey, shift: true, key: "v" };
    assert.deepEqual(rebind({}, "split", chord), { error: "That shortcut is used for editing." });
    assert.deepEqual(readOverrides({ split: chord }), {});
    assert.equal(matchKey(event, { ...desktop, mac, field: true }, keymapFor({ split: chord })), null);
  }
});
