// A time of day that works without a native picker (#70): WebKitGTK opens
// nothing for <input type=time>. Type it ("9:30", "0930") or pick it from a
// small hour/minute list; anything that is not a time is refused.

import { useEffect, useId, useRef, useState } from "react";
import { Icon } from "./icons";
import { parseTime, TIME_ERROR } from "./time";

const HOURS = Array.from({ length: 24 }, (_, h) => String(h).padStart(2, "0"));
const MINUTES = Array.from({ length: 12 }, (_, i) => String(i * 5).padStart(2, "0"));

export function TimeField({ value, onChange, label }: {
  /** HH:MM, or "" while what is typed is not a time. */
  value: string;
  onChange(value: string): void;
  label: string;
}) {
  const [raw, setRaw] = useState(value);
  const [open, setOpen] = useState(false);
  const [touched, setTouched] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const box = useRef<HTMLSpanElement>(null);
  const errorId = useId();
  const parsed = parseTime(raw);

  // A new value from outside (the picker, an edited schedule) replaces the text.
  useEffect(() => {
    if (value !== "" && value !== parseTime(raw)) setRaw(value);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [value]);
  useEffect(() => {
    input.current?.setCustomValidity(parsed ? "" : TIME_ERROR);
  }, [parsed]);
  useEffect(() => {
    if (!open) return;
    box.current?.querySelectorAll(".time-col .is-on").forEach((el) => el.scrollIntoView({ block: "center" }));
    const away = (e: PointerEvent) => {
      if (!box.current?.contains(e.target as Node)) setOpen(false);
    };
    document.addEventListener("pointerdown", away);
    return () => document.removeEventListener("pointerdown", away);
  }, [open]);

  function type(text: string) {
    setRaw(text);
    onChange(parseTime(text) ?? "");
  }
  function pick(h: string, m: string) {
    const t = `${h}:${m}`;
    setRaw(t);
    setTouched(true);
    onChange(t);
  }
  const [h, m] = (parsed ?? "09:00").split(":");
  const bad = touched && !parsed;
  return (
    <span className="time-field" ref={box}>
      <span className={bad ? "time-in is-bad" : "time-in"}>
        <input
          ref={input}
          value={raw}
          inputMode="numeric"
          autoComplete="off"
          placeholder="HH:MM"
          maxLength={5}
          aria-label={label}
          aria-invalid={bad}
          aria-describedby={bad ? errorId : undefined}
          onChange={(e) => type(e.target.value)}
          onBlur={() => {
            setTouched(true);
            if (parsed) setRaw(parsed);
          }}
          onKeyDown={(e) => {
            if (e.key === "ArrowDown" && e.altKey) {
              e.preventDefault();
              setOpen(true);
            }
          }}
          required
        />
        <button
          type="button"
          className="icon-btn"
          aria-label="Pick a time"
          aria-expanded={open}
          onClick={() => setOpen((o) => !o)}
        >
          <Icon name="clock" />
        </button>
      </span>
      {bad && (
        <span className="time-err" id={errorId} role="alert">
          {TIME_ERROR}
        </span>
      )}
      {open && (
        <span
          className="time-pop"
          role="dialog"
          aria-label="Pick a time"
          onKeyDown={(e) => {
            if (e.key === "Escape") {
              e.stopPropagation();
              setOpen(false);
              input.current?.focus();
            }
          }}
        >
          <span className="time-col" role="listbox" aria-label="Hour">
            {HOURS.map((x) => (
              <button key={x} type="button" role="option" aria-selected={x === h}
                className={x === h ? "is-on" : undefined} onClick={() => pick(x, m)}>
                {x}
              </button>
            ))}
          </span>
          <span className="time-col" role="listbox" aria-label="Minute">
            {MINUTES.map((x) => (
              <button key={x} type="button" role="option" aria-selected={x === m}
                className={x === m ? "is-on" : undefined}
                onClick={() => {
                  pick(h, x);
                  setOpen(false);
                  input.current?.focus();
                }}>
                {x}
              </button>
            ))}
          </span>
        </span>
      )}
    </span>
  );
}
