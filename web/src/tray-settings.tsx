// Settings, Tray (screen 42, #65). Only in the desktop app: kept in its
// window's storage, so every machine chooses its own.

import { useEffect, useState } from "react";
import { Logo } from "./icons";
import { TRAY_CHANGED } from "./use-tray";
import { type TraySettings, loadTray, saveTray } from "./tray";

const options: { key: keyof TraySettings; name: string; note: (env: string) => string }[] = [
  { key: "needs", name: "Needs-you list", note: () => "every waiting approval and question, default" },
  { key: "working", name: "Working count", note: () => "how many agents are running" },
  { key: "usage", name: "Usage rings", note: () => "one ring per provider with its reset time" },
  { key: "latency", name: "Machine latency", note: (env) => `the round trip to ${env}` },
  { key: "schedule", name: "Next scheduled run", note: () => "its name and time" },
  { key: "actions", name: "Quick actions", note: () => "New task, Open inbox, Pause all" },
];

export function TraySection({ env }: { env: string }) {
  const [settings, setSettings] = useState(loadTray);
  useEffect(() => {
    saveTray(settings);
    window.dispatchEvent(new CustomEvent(TRAY_CHANGED, { detail: settings }));
  }, [settings]);
  const set = (key: keyof TraySettings, on: boolean) => setSettings((s) => ({ ...s, [key]: on }));
  return (
    <div className="tray-set">
      <div className="set-g">
        <div className="set-r">
          <span>
            The open ring
            <span className="faint">the amber dot appears only when an agent needs you</span>
          </span>
          <span className="tray-icons faint">
            <span className="is-on">
              <Logo />
              something needs you
            </span>
            <span>
              <Logo />
              all quiet
            </span>
          </span>
        </div>
        <label className="set-r set-sw">
          <span>Show the needs-you count on the icon</span>
          <input type="checkbox" className="a-switch" checked={settings.count} onChange={(e) => set("count", e.target.checked)} />
        </label>
      </div>
      <fieldset className="set-g tray-menu">
        <legend className="set-t">Show in the tray menu</legend>
        {options.map((o) => (
          <label key={o.key} className={`set-opt${settings[o.key] ? " is-on" : ""}`}>
            <input type="checkbox" checked={settings[o.key] as boolean} onChange={(e) => set(o.key, e.target.checked)} />
            <span>
              <b>{o.name}</b>
              <span>{o.note(env)}</span>
            </span>
          </label>
        ))}
      </fieldset>
    </div>
  );
}
