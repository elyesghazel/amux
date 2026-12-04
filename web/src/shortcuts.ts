export const SETTINGS_SHORTCUT = "Ctrl+, / Cmd+,";

type SettingsKeyEvent = Pick<KeyboardEvent,
  "key" | "ctrlKey" | "metaKey" | "altKey" | "shiftKey" | "isComposing" | "getModifierState"
>;

export function settingsKey(event: SettingsKeyEvent): boolean {
  return event.key === "," && event.ctrlKey !== event.metaKey &&
    !event.altKey && !event.shiftKey && !event.isComposing && !event.getModifierState("AltGraph");
}
