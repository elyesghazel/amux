type SettingsKeyEvent = Pick<KeyboardEvent,
  "key" | "code" | "ctrlKey" | "metaKey" | "altKey" | "shiftKey" | "isComposing" | "getModifierState"
>;

/** Layouts whose comma key gives a letter (Russian: б) fall back to the physical key. */
function commaKey(event: SettingsKeyEvent): boolean {
  if (event.key === ",") return true;
  return event.code === "Comma" && event.key.length === 1 && event.key.charCodeAt(0) > 0x7f;
}

export function settingsKey(event: SettingsKeyEvent): boolean {
  return commaKey(event) && event.ctrlKey !== event.metaKey &&
    !event.altKey && !event.shiftKey && !event.isComposing && !event.getModifierState("AltGraph");
}

/** The shortcut never opens Settings over a confirmation or another modal; it replaces the palette. */
export function canOpenSettings(state: {
  dialog: string | null;
  usageConfirm: boolean;
  otherModal: boolean;
}): boolean {
  if (state.usageConfirm || state.otherModal) return false;
  return state.dialog === null || state.dialog === "palette";
}

/** A capture-phase listener must leave the recorder's keystrokes to it. */
export function isRecordingShortcut(target: EventTarget | null): boolean {
  return target instanceof Element && target.hasAttribute("data-record-shortcut");
}
