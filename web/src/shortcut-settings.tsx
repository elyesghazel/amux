import { type KeyboardEvent, useState } from "react";
import {
  type Action, type Binding, type Host, type KeyOverrides, chordFromEvent, fixedKeysFor, rebind, shortcutLabel,
} from "./keymap";

export function ShortcutSettings({ bindings, host, mac, overrides, onChange }: {
  bindings: readonly Binding[];
  host: Host;
  mac: boolean;
  overrides: KeyOverrides;
  onChange(next: KeyOverrides): void;
}) {
  const [recording, setRecording] = useState<Action | null>(null);
  const [error, setError] = useState<{ action: Action; message: string } | null>(null);

  function apply(action: Action, chord: ReturnType<typeof chordFromEvent>) {
    const result = rebind(overrides, action, chord);
    if ("error" in result) {
      setError({ action, message: result.error });
      return;
    }
    onChange(result.overrides);
    setError(null);
    setRecording(null);
  }

  function record(event: KeyboardEvent<HTMLButtonElement>, action: Action) {
    if (recording !== action || event.key === "Tab") return;
    event.preventDefault();
    event.stopPropagation();
    if (event.repeat || event.nativeEvent.isComposing || event.nativeEvent.keyCode === 229) return;
    if (event.key === "Escape") {
      setRecording(null);
      setError(null);
      return;
    }
    if (["Control", "Meta", "Alt", "Shift", "AltGraph"].includes(event.key)) return;
    const chord = chordFromEvent(event.nativeEvent, mac);
    if (chord) apply(action, chord);
    else setError({ action, message: "Press a letter, number, arrow, comma, slash, or backslash with Ctrl, Cmd, or Alt." });
  }

  return (
    <section className="shortcut-settings" aria-labelledby="set-shortcuts">
      <div className="shortcut-heading">
        <h3 id="set-shortcuts">Keyboard shortcuts</h3>
        <button
          type="button"
          className="button"
          disabled={!Object.keys(overrides).length}
          onClick={() => {
            onChange({});
            setError(null);
          }}
        >
          Reset all
        </button>
      </div>
      <p className="muted small">Changes are saved on this client.</p>
      <ul className="shortcut-list">
        {bindings.map(({ action, label }) => {
          const listening = recording === action;
          const message = error?.action === action ? error.message : null;
          const description = message ? `shortcut-${action}-error` : undefined;
          const keys = shortcutLabel(action, host, mac, bindings);
          return (
            <li key={action} data-action={action}>
              <div className="shortcut-row">
                <span>{label}</span>
                <div className="shortcut-actions">
                  <button
                    type="button"
                    className="button"
                    aria-label={listening ? `Recording shortcut for ${label}. Escape cancels.` : `Rebind ${label}: ${keys}`}
                    aria-describedby={description}
                    aria-pressed={listening}
                    data-record-shortcut={listening ? "" : undefined}
                    onKeyDown={(event) => record(event, action)}
                    onBlur={() => {
                      if (listening) setRecording(null);
                    }}
                    onClick={(event) => {
                      event.currentTarget.focus();
                      setError(null);
                      setRecording(listening ? null : action);
                    }}
                  >
                    {listening ? "Press keys…" : <kbd>{keys}</kbd>}
                  </button>
                  {overrides[action] && (
                    <button
                      type="button"
                      className="button quiet"
                      aria-label={`Reset ${label}`}
                      aria-describedby={description}
                      onClick={() => apply(action, null)}
                    >
                      Reset
                    </button>
                  )}
                </div>
              </div>
              {message && <p className="shortcut-error" id={description} role="alert">{message}</p>}
            </li>
          );
        })}
      </ul>
      <h3>Fixed shortcuts</h3>
      <ul className="shortcut-list">
        {fixedKeysFor(host, mac).map(({ label, keys }) => (
          <li key={label} className="shortcut-row"><span>{label}</span><kbd>{keys}</kbd></li>
        ))}
      </ul>
    </section>
  );
}
