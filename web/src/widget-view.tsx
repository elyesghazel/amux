// Renders a checked `perch-widget` block (#37) from fixed parts. Every string
// is a text node. Answers go to the same agent as a normal prompt, only
// after a click, and only while this is the latest reply of the thread.

import { createContext, useContext, useState } from "react";
import { type FieldValue, MAX_TEXT, type Widget, checklistAnswer, formAnswer, initialValue } from "./widgets";

export interface WidgetAnswer {
  /** Sends text as the person's next prompt; resolves to an error, or null. */
  send(text: string): Promise<string | null>;
}

/** Set around the latest reply while the agent can take an answer; one
 * widget of that reply answers, then all of them stop. */
export const WidgetContext = createContext<WidgetAnswer | null>(null);

export function WidgetView({ widget }: { widget: Widget }) {
  const answer = useContext(WidgetContext);
  const [sent, setSent] = useState<string | null>(null);
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const off = !answer || sending || sent !== null;

  async function send(text: string | null) {
    if (off) return;
    if (text === null) {
      setError("This answer is too long to send.");
      return;
    }
    setSending(true);
    setError(null);
    const failed = await answer.send(text);
    setSending(false);
    if (failed) setError(failed);
    else setSent(text);
  }

  return (
    <div className={`widget widget-${widget.type}`} role="group" aria-label={prompt(widget) || "Agent widget"}>
      <p className="widget-from faint">From the agent</p>
      {prompt(widget) && <p className="widget-prompt">{prompt(widget)}</p>}
      <Body widget={widget} off={off} send={(text) => void send(text)} />
      {sent !== null ? (
        <p className="widget-note faint" role="status">Sent</p>
      ) : error ? (
        <p className="widget-note error" role="status">{error}</p>
      ) : (
        !answer && interactive(widget) && <p className="widget-note faint">Only the latest reply's widgets answer, while the agent waits.</p>
      )}
    </div>
  );
}

function prompt(widget: Widget): string {
  switch (widget.type) {
    case "chart":
      return widget.title;
    case "progress":
      return widget.label;
    default:
      return widget.prompt;
  }
}

function interactive(widget: Widget): boolean {
  return widget.type === "choice" || widget.type === "checklist" || widget.type === "form";
}

function Body({ widget, off, send }: { widget: Widget; off: boolean; send(text: string | null): void }) {
  switch (widget.type) {
    case "choice":
      return (
        <div className="widget-options">
          {widget.options.map((option) => (
            <button key={option} type="button" className="button" disabled={off} onClick={() => send(option)}>
              {option}
            </button>
          ))}
        </div>
      );
    case "checklist":
      return <Checklist items={widget.items} off={off} send={send} />;
    case "form":
      return <Form widget={widget} off={off} send={send} />;
    case "chart": {
      const top = Math.max(...widget.bars.map((b) => Math.abs(b.value)), Number.MIN_VALUE);
      return (
        <ul className="widget-bars">
          {widget.bars.map((bar, i) => (
            <li key={i}>
              <span className="widget-bar-label">{bar.label}</span>
              <span className="widget-bar-track" aria-hidden="true">
                <span className="widget-bar-fill" style={{ width: `${(Math.abs(bar.value) / top) * 100}%` }} />
              </span>
              <span className="widget-bar-value mono">
                {bar.value}
                {widget.unit && ` ${widget.unit}`}
              </span>
            </li>
          ))}
        </ul>
      );
    }
    case "progress":
      return (
        <div className="widget-progress">
          <progress value={widget.value} max={widget.max} />
          <span className="mono faint">
            {widget.value} / {widget.max}
          </span>
        </div>
      );
  }
}

function Checklist({ items, off, send }: { items: string[]; off: boolean; send(text: string): void }) {
  const [ticked, setTicked] = useState<boolean[]>(() => items.map(() => false));
  return (
    <form className="widget-fields" onSubmit={(event) => { event.preventDefault(); send(checklistAnswer(items, ticked)); }}>
      {items.map((item, i) => (
        <label key={item} className="widget-check">
          <input type="checkbox" checked={ticked[i]} disabled={off}
            onChange={(event) => setTicked((t) => t.map((v, j) => (j === i ? event.target.checked : v)))} />
          {item}
        </label>
      ))}
      <button type="submit" className="button primary" disabled={off}>Send</button>
    </form>
  );
}

function Form({ widget, off, send }: { widget: Extract<Widget, { type: "form" }>; off: boolean; send(text: string | null): void }) {
  const [values, setValues] = useState<FieldValue[]>(() => widget.fields.map(initialValue));
  const set = (i: number, value: FieldValue) => setValues((v) => v.map((old, j) => (j === i ? value : old)));
  return (
    <form className="widget-fields" onSubmit={(event) => { event.preventDefault(); send(formAnswer(widget.fields, values)); }}>
      {widget.fields.map((f, i) => (
        <label key={f.name} className={f.kind === "toggle" ? "widget-check" : "widget-field"}>
          {f.kind === "toggle" ? (
            <>
              <input type="checkbox" checked={values[i] === true} disabled={off} onChange={(e) => set(i, e.target.checked)} />
              {f.name}
            </>
          ) : (
            <>
              <span>{f.name}</span>
              {f.kind === "select" ? (
                <select value={String(values[i])} disabled={off} onChange={(e) => set(i, e.target.value)}>
                  {f.options.map((o) => <option key={o} value={o}>{o}</option>)}
                </select>
              ) : f.kind === "range" ? (
                <span className="widget-range">
                  <input type="range" min={f.min} max={f.max} step={f.step} value={String(values[i])} disabled={off}
                    onChange={(e) => set(i, e.target.value)} />
                  <span className="mono">{String(values[i])}</span>
                </span>
              ) : (
                <span className="dlg-in">
                  <input type={f.kind} value={String(values[i])} disabled={off} maxLength={MAX_TEXT}
                    placeholder={f.kind === "text" ? f.placeholder : undefined}
                    min={f.kind === "number" ? f.min : undefined} max={f.kind === "number" ? f.max : undefined}
                    step={f.kind === "number" ? (f.step ?? "any") : undefined}
                    onChange={(e) => set(i, e.target.value)} autoComplete="off" />
                </span>
              )}
            </>
          )}
        </label>
      ))}
      <button type="submit" className="button primary" disabled={off}>{widget.submit}</button>
    </form>
  );
}
