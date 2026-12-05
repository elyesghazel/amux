// The environment switcher of the desktop app (#23, screen 44): the machines
// side by side on top of the sidebar, and the list in the status bar.

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "./icons";
import {
  type Environment,
  desktopEnvironments,
  environmentKey,
  environmentLabel,
  environmentNote,
} from "./environments";
import { resetTime } from "./usage-view";
import { isRecordingShortcut } from "./shortcuts";

const EVERY_MS = 15_000;
const AGAIN_MS = 1_200;

export interface EnvState {
  /** Empty in a browser, and until the shell answered. */
  list: Environment[];
  /** The one a switch was asked for. */
  going: string | null;
  go(name: string): void;
}

export function useEnvironments(): EnvState {
  const shell = useRef(desktopEnvironments());
  const [list, setList] = useState<Environment[]>([]);
  const [going, setGoing] = useState<string | null>(null);
  const shown = useRef(list);
  shown.current = list;

  useEffect(() => {
    const envs = shell.current;
    if (!envs) return;
    let stop = false;
    let timer = 0;
    const ask = async () => {
      let next: Environment[] = [];
      try {
        next = await envs.list();
      } catch {
        // An older app, or this window is being replaced.
      }
      if (stop) return;
      if (next.length) setList(next);
      timer = window.setTimeout(() => void ask(), next.some((e) => e.checking) ? AGAIN_MS : EVERY_MS);
    };
    void ask();
    return () => {
      stop = true;
      window.clearTimeout(timer);
    };
  }, []);

  const go = useCallback((name: string) => {
    const env = shown.current.find((e) => e.name === name);
    if (!env || env.current || !env.switchable) return;
    setGoing(name);
    // The window is replaced once the other daemon answered; if it doesn't,
    // by the app's page saying so.
    shell.current?.switch(name).then(
      () => window.setTimeout(() => setGoing(null), 8_000),
      () => setGoing(null),
    );
  }, []);

  useEffect(() => {
    if (!shell.current) return;
    const onKey = (event: KeyboardEvent) => {
      if (isRecordingShortcut(event.target)) return;
      const at = environmentKey(event);
      const env = at === null ? undefined : shown.current[at];
      if (!env) return;
      event.preventDefault();
      event.stopPropagation();
      go(env.name);
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [go]);

  return { list, going, go };
}

const dot = (env: Environment, live: boolean) => {
  if (env.current) return live ? "done" : "needs";
  return env.state === "online" ? "done" : env.state === "unknown" ? "working" : "idle";
};

/** The machines side by side. */
export function Machines({ envs, live }: { envs: EnvState; live: boolean }) {
  return (
    <div className="mx mx-envs" aria-label="Environments">
      {envs.list.map((env) => {
        const note = envs.going === env.name ? "connecting…" : environmentNote(env, resetTime);
        const name = environmentLabel(env.name);
        return (
          <button
            key={env.name}
            type="button"
            className={`mx-m${env.current ? " is-on" : ""}${env.state === "offline" ? " is-off" : ""}`}
            aria-current={env.current ? "true" : undefined}
            disabled={!env.switchable}
            title={`${name}: ${env.current && !live ? "not connected" : note}${env.default ? " (default)" : ""}`}
            onClick={() => envs.go(env.name)}
          >
            <span className={`sd ${dot(env, live)}`} aria-hidden="true" />
            <b>{name}</b>
            <span className="mx-ms">{env.state === "online" || envs.going === env.name ? note : ""}</span>
          </button>
        );
      })}
    </div>
  );
}

/** The environment in the status bar, opening the list. */
export function EnvStatus({ envs, live }: { envs: EnvState; live: boolean }) {
  const [open, setOpen] = useState(false);
  const box = useRef<HTMLSpanElement>(null);
  useEffect(() => {
    if (!open) return;
    const outside = (event: PointerEvent) => {
      if (!box.current?.contains(event.target as Node)) setOpen(false);
    };
    const escape = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.stopPropagation();
      setOpen(false);
    };
    document.addEventListener("pointerdown", outside);
    document.addEventListener("keydown", escape, true);
    return () => {
      document.removeEventListener("pointerdown", outside);
      document.removeEventListener("keydown", escape, true);
    };
  }, [open]);

  const current = envs.list.find((e) => e.current);
  if (!current) return null;
  return (
    <span className="st-env env-switch" ref={box}>
      <button
        type="button"
        aria-haspopup="dialog"
        aria-expanded={open}
        title="Switch environment"
        onClick={() => setOpen(!open)}
      >
        <span className={`sd ${dot(current, live)}`} aria-hidden="true" />
        {environmentLabel(current.name)}
        {current.ms !== null && <span className="faint">{current.ms} ms</span>}
      </button>
      {open && (
        <div className="pop env-pop" role="dialog" aria-label="Environments">
          <div className="pop-h">Environments</div>
          {envs.list.map((env, at) => (
            <button
              key={env.name}
              type="button"
              className="pop-o tall"
              disabled={!env.switchable}
              aria-current={env.current ? "true" : undefined}
              onClick={() => {
                setOpen(false);
                envs.go(env.name);
              }}
            >
              <Icon name="monitor" />
              <span className="pop-t">
                {environmentLabel(env.name)}
                <span className="faint">
                  {env.current && !live ? "not connected" : environmentNote(env, resetTime)}
                  {env.default ? ", default" : ""}
                </span>
              </span>
              <span className="r">
                {env.current && <Icon name="check" className="ok" />}
                {at < 9 && <kbd>Ctrl Alt {at + 1}</kbd>}
              </span>
            </button>
          ))}
          <div className="pop-sep" />
          <div className="pop-f faint">Each keeps its own sidebar. Add more in environments.toml.</div>
        </div>
      )}
    </span>
  );
}
