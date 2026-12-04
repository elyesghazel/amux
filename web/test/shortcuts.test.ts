import { test } from "node:test";
import assert from "node:assert/strict";
import { canOpenSettings, settingsKey } from "../src/shortcuts.ts";

type Key = Parameters<typeof settingsKey>[0];

function key(overrides: Partial<Key> = {}): Key {
  return {
    key: ",",
    code: "Comma",
    ctrlKey: true,
    metaKey: false,
    altKey: false,
    shiftKey: false,
    isComposing: false,
    getModifierState: () => false,
    ...overrides,
  };
}

test("Ctrl+comma and Cmd+comma open Settings", () => {
  assert.equal(settingsKey(key()), true);
  assert.equal(settingsKey(key({ ctrlKey: false, metaKey: true })), true);
});

test("Settings leaves plain commas, other chords and IME input alone", () => {
  assert.equal(settingsKey(key({ ctrlKey: false })), false);
  assert.equal(settingsKey(key({ key: "." })), false);
  assert.equal(settingsKey(key({ metaKey: true })), false);
  assert.equal(settingsKey(key({ shiftKey: true })), false);
  assert.equal(settingsKey(key({ altKey: true })), false);
  assert.equal(settingsKey(key({ isComposing: true })), false);
  assert.equal(settingsKey(key({ getModifierState: (modifier) => modifier === "AltGraph" })), false);
});

test("layouts whose comma key types a letter still match by physical key", () => {
  assert.equal(settingsKey(key({ key: "б" })), true);
  assert.equal(settingsKey(key({ key: "б", code: "Period" })), false);
  assert.equal(settingsKey(key({ key: "m", code: "Comma" })), false);
});

test("Settings opens from nothing or the palette, never over a confirmation", () => {
  const base = { dialog: null, usageConfirm: false, otherModal: false };
  assert.equal(canOpenSettings(base), true);
  assert.equal(canOpenSettings({ ...base, dialog: "palette" }), true);
  for (const dialog of ["settings", "setup", "worktree", "close-ws", "pause-all"]) {
    assert.equal(canOpenSettings({ ...base, dialog }), false, dialog);
  }
  assert.equal(canOpenSettings({ ...base, usageConfirm: true }), false);
  assert.equal(canOpenSettings({ ...base, otherModal: true }), false);
  assert.equal(canOpenSettings({ ...base, dialog: "palette", otherModal: true }), false);
});
