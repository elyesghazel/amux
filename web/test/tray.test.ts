import assert from "node:assert/strict";
import { test } from "node:test";
import { desktopNotify, desktopTray } from "../src/tray.ts";

function inWindow(window: unknown, run: () => void) {
  const global = globalThis as { window?: unknown };
  global.window = window;
  try {
    run();
  } finally {
    delete global.window;
  }
}

test("a browser has no desktop notifications", () => {
  assert.equal(desktopNotify(), null);
  inWindow({}, () => assert.equal(desktopNotify(), null));
  // A shell from before notifications: the browser's own way.
  inWindow({ __PERCH_DESKTOP__: { tray: true }, __TAURI_INTERNALS__: {} }, () => assert.equal(desktopNotify(), null));
});

test("the desktop app is handed the pane and the two lines", () => {
  const calls: unknown[] = [];
  const shell = {
    invoke: (command: string, args: unknown) => {
      calls.push([command, args]);
      return Promise.resolve();
    },
  };
  inWindow({ __PERCH_DESKTOP__: { tray: false, notify: true }, __TAURI_INTERNALS__: shell }, () => {
    void desktopNotify()!({ pane: 4, title: "claude", body: "wants Bash" });
    assert.equal(desktopTray(), null);
  });
  assert.deepEqual(calls, [["desktop_notify", { notice: { pane: 4, title: "claude", body: "wants Bash" } }]]);
});
