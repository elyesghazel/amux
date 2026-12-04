// Inline widgets in agent replies (#37). An agent writes a fenced block
// tagged `perch-widget` holding JSON; the chat shows it as a small control
// built from fixed React parts. Nothing in it is HTML or script: the JSON is
// data, checked here against an allowlist of kinds and bounded sizes, and
// anything else stays a plain code block. A widget only ever sends text the
// person can see, to the same agent, after a click.

import { hasInvisible } from "./visible.ts";

export const WIDGET_LANG = "perch-widget";

const MAX_SOURCE = 8_000;
const MAX_LABEL = 200;
const MAX_PROMPT = 500;
const MAX_NUMBER = 1e12;
export const MAX_ANSWER = 8_000;
/** Longest value a text field takes. */
export const MAX_TEXT = 500;

export type Field =
  | { kind: "text"; name: string; placeholder: string }
  | { kind: "number"; name: string; min?: number; max?: number; step?: number }
  | { kind: "range"; name: string; min: number; max: number; step: number }
  | { kind: "select"; name: string; options: string[] }
  | { kind: "toggle"; name: string };

export type Widget =
  | { type: "choice"; prompt: string; options: string[] }
  | { type: "checklist"; prompt: string; items: string[] }
  | { type: "form"; prompt: string; fields: Field[]; submit: string }
  | { type: "chart"; title: string; unit: string; bars: { label: string; value: number }[] }
  | { type: "progress"; label: string; value: number; max: number };

class Invalid extends Error {}

function fail(why: string): never {
  throw new Invalid(why);
}

function record(v: unknown, what: string): Record<string, unknown> {
  if (typeof v !== "object" || v === null || Array.isArray(v)) fail(`${what} is not an object`);
  return v as Record<string, unknown>;
}

/** One line of text: control characters become spaces, the length is capped. */
function label(v: unknown, what: string, max = MAX_LABEL, optional = false): string {
  if (v === undefined && optional) return "";
  if (typeof v !== "string") fail(`${what} is not text`);
  // `visible()` marked the reply's own invisible characters before parsing,
  // but a JSON escape (`\u202e`) only becomes one here: refuse it.
  if (hasInvisible(v)) fail(`${what} holds an invisible character`);
  const text = v.replace(/[\u0000-\u001f\u007f-\u009f]+/g, " ").trim();
  if (!text && !optional) fail(`${what} is empty`);
  if (text.length > max) fail(`${what} is longer than ${max} characters`);
  return text;
}

function number(v: unknown, what: string, optional: true): number | undefined;
function number(v: unknown, what: string, optional?: false): number;
function number(v: unknown, what: string, optional = false): number | undefined {
  if (v === undefined && optional) return undefined;
  if (typeof v !== "number" || !Number.isFinite(v) || Math.abs(v) > MAX_NUMBER) fail(`${what} is not a number`);
  return v;
}

function list<T>(v: unknown, what: string, max: number, each: (item: unknown, at: string) => T): T[] {
  if (!Array.isArray(v) || v.length === 0) fail(`${what} is not a list`);
  if (v.length > max) fail(`${what} has more than ${max} entries`);
  return v.map((item, i) => each(item, `${what} ${i + 1}`));
}

function distinct(values: string[], what: string): string[] {
  if (new Set(values).size !== values.length) fail(`${what} repeat`);
  return values;
}

function field(v: unknown, at: string): Field {
  const f = record(v, at);
  const name = label(f.name, `${at} name`);
  switch (f.kind) {
    case "text":
      return { kind: "text", name, placeholder: label(f.placeholder, `${at} placeholder`, MAX_LABEL, true) };
    case "number": {
      const min = number(f.min, `${at} min`, true);
      const max = number(f.max, `${at} max`, true);
      if (min !== undefined && max !== undefined && min > max) fail(`${at} min is above max`);
      const step = number(f.step, `${at} step`, true);
      if (step !== undefined && step <= 0) fail(`${at} step is not positive`);
      return { kind: "number", name, min, max, step };
    }
    case "range": {
      const min = number(f.min ?? 0, `${at} min`);
      const max = number(f.max ?? 100, `${at} max`);
      const step = number(f.step ?? 1, `${at} step`);
      if (min >= max) fail(`${at} min is not below max`);
      if (step <= 0) fail(`${at} step is not positive`);
      return { kind: "range", name, min, max, step };
    }
    case "select":
      return { kind: "select", name, options: distinct(list(f.options, `${at} options`, 20, (o, w) => label(o, w)), `${at} options`) };
    case "toggle":
      return { kind: "toggle", name };
    default:
      fail(`${at} has an unknown kind`);
  }
}

/** Parse a `perch-widget` block. Returns the widget, or why it was refused. */
export function parseWidget(source: string): { widget: Widget } | { error: string } {
  try {
    if (source.length > MAX_SOURCE) fail(`the widget is longer than ${MAX_SOURCE} characters`);
    let json: unknown;
    try {
      json = JSON.parse(source);
    } catch {
      fail("the widget is not valid JSON");
    }
    const w = record(json, "the widget");
    switch (w.type) {
      case "choice":
        return {
          widget: {
            type: "choice",
            prompt: label(w.prompt, "prompt", MAX_PROMPT, true),
            options: distinct(list(w.options, "option", 12, (o, at) => label(o, at)), "options"),
          },
        };
      case "checklist":
        return {
          widget: {
            type: "checklist",
            prompt: label(w.prompt, "prompt", MAX_PROMPT, true),
            items: distinct(list(w.items, "item", 20, (o, at) => label(o, at)), "items"),
          },
        };
      case "form": {
        const fields = list(w.fields, "field", 10, field);
        distinct(fields.map((f) => f.name), "field names");
        return {
          widget: {
            type: "form",
            prompt: label(w.prompt, "prompt", MAX_PROMPT, true),
            fields,
            submit: label(w.submit, "submit", 40, true) || "Send",
          },
        };
      }
      case "chart":
        return {
          widget: {
            type: "chart",
            title: label(w.title, "title", MAX_LABEL, true),
            unit: label(w.unit, "unit", 16, true),
            bars: list(w.bars, "bar", 24, (b, at) => {
              const bar = record(b, at);
              return { label: label(bar.label, `${at} label`, 60), value: number(bar.value, `${at} value`) };
            }),
          },
        };
      case "progress": {
        const max = number(w.max ?? 100, "max");
        if (max <= 0) fail("max is not positive");
        return {
          widget: {
            type: "progress",
            label: label(w.label, "label", MAX_LABEL, true),
            value: Math.min(max, Math.max(0, number(w.value, "value"))),
            max,
          },
        };
      }
      default:
        fail("the widget has an unknown type");
    }
  } catch (error) {
    if (error instanceof Invalid) return { error: error.message };
    throw error;
  }
}

export type FieldValue = string | boolean;

/** The value a field starts with. */
export function initialValue(f: Field): FieldValue {
  switch (f.kind) {
    case "toggle":
      return false;
    case "range":
      return String(f.min);
    case "select":
      return f.options[0]!;
    default:
      return "";
  }
}

/** Keep a field's value inside what the widget allows (the browser's own
 * checks can be bypassed by editing the page; the agent only sees this). */
function clean(f: Field, value: FieldValue): string {
  switch (f.kind) {
    case "toggle":
      return value === true ? "yes" : "no";
    case "select":
      return typeof value === "string" && f.options.includes(value) ? value : f.options[0]!;
    case "number":
    case "range": {
      const n = typeof value === "string" && value.trim() !== "" ? Number(value) : Number.NaN;
      if (!Number.isFinite(n)) return "";
      const min = f.min ?? -MAX_NUMBER;
      const max = f.max ?? MAX_NUMBER;
      return String(Math.min(max, Math.max(min, n)));
    }
    case "text":
      // A typed value is the person's own; only its line breaks go.
      return typeof value === "string" ? value.replace(/\s+/g, " ").trim().slice(0, MAX_TEXT) : "";
  }
}

/** The text a form sends: one `Name: value` line per field, or null when it
 * would be too long (never cut: a cut answer could drop a field). */
export function formAnswer(fields: Field[], values: FieldValue[]): string | null {
  const text = fields
    .map((f, i) => `${f.name}: ${clean(f, values[i] ?? initialValue(f)) || "(empty)"}`)
    .join("\n");
  return text.length > MAX_ANSWER ? null : text;
}

/** The text a checklist sends: the items ticked, as a list. */
export function checklistAnswer(items: string[], ticked: boolean[]): string {
  const picked = items.filter((_, i) => ticked[i]);
  return picked.length ? picked.map((item) => `- ${item}`).join("\n") : "None of these.";
}
