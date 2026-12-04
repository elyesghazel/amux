// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { checklistAnswer, formAnswer, parseWidget, type Field } from "../src/widgets.ts";
import { parse } from "../src/markdown.ts";

const ok = (src: unknown) => {
  const r = parseWidget(typeof src === "string" ? src : JSON.stringify(src));
  assert.ok("widget" in r, JSON.stringify(r));
  return r.widget;
};
const refused = (src: unknown) => {
  const r = parseWidget(typeof src === "string" ? src : JSON.stringify(src));
  assert.ok("error" in r, JSON.stringify(r));
  return r.error;
};

test("a fenced perch-widget block reaches the widget parser as code", () => {
  const [block] = parse('```perch-widget\n{"type":"choice","options":["a"]}\n```');
  assert.deepEqual(block, { t: "code", lang: "perch-widget", v: '{"type":"choice","options":["a"]}' });
});

test("the five kinds parse", () => {
  assert.deepEqual(ok({ type: "choice", prompt: "Which?", options: ["A", "B"] }), { type: "choice", prompt: "Which?", options: ["A", "B"] });
  assert.equal(ok({ type: "checklist", items: ["x", "y"] }).type, "checklist");
  const form = ok({ type: "form", fields: [{ name: "Title", kind: "text" }, { name: "N", kind: "number", min: 1, max: 5 }, { name: "Size", kind: "range" }, { name: "Color", kind: "select", options: ["red"] }, { name: "Dark", kind: "toggle" }] });
  assert.equal(form.type === "form" && form.submit, "Send");
  assert.equal(ok({ type: "chart", bars: [{ label: "a", value: 2 }] }).type, "chart");
  const p = ok({ type: "progress", value: 150, max: 100 });
  assert.equal(p.type === "progress" && p.value, 100);
});

test("anything outside the allowlist is refused, not rendered", () => {
  assert.match(refused("<script>alert(1)</script>"), /JSON/);
  assert.match(refused({ type: "html", html: "<b>x</b>" }), /unknown type/);
  assert.match(refused({ type: "form", fields: [{ name: "x", kind: "file" }] }), /unknown kind/);
  assert.match(refused({ type: "choice", options: [] }), /not a list/);
  assert.match(refused({ type: "choice", options: Array.from({ length: 13 }, (_, i) => `o${i}`) }), /more than 12/);
  assert.match(refused({ type: "choice", options: ["a", "a"] }), /repeat/);
  assert.match(refused({ type: "choice", options: [{ toString: 1 }] }), /not text/);
  assert.match(refused({ type: "choice", options: ["x".repeat(201)] }), /longer/);
  assert.match(refused({ type: "chart", bars: [{ label: "a", value: "1" }] }), /not a number/);
  assert.match(refused({ type: "chart", bars: [{ label: "a", value: 1e300 }] }), /not a number/);
  assert.match(refused({ type: "form", fields: [{ name: "r", kind: "range", min: 5, max: 5 }] }), /not below/);
  assert.match(refused({ type: "progress", value: 1, max: 0 }), /not positive/);
  assert.match(refused(" ".repeat(8001)), /longer than/);
  assert.match(refused([1, 2]), /not an object/);
});

test("invisible characters hidden in JSON escapes are refused", () => {
  for (const c of ["\\u202e", "\\u200b", "\\u2066", "\\ufeff", "\\udb40\\udc41"]) {
    assert.match(refused(`{"type":"choice","options":["${c}on","no"]}`), /invisible/, c);
    assert.match(refused(`{"type":"form","fields":[{"name":"Confirm${c}","kind":"toggle"}]}`), /invisible/, c);
  }
});

test("labels lose control characters", () => {
  const w = ok({ type: "choice", options: ["a\nb\u0007c"] });
  assert.deepEqual(w.type === "choice" && w.options, ["a b c"]);
});

test("answers hold only values the widget allows", () => {
  const fields: Field[] = [
    { kind: "text", name: "Title", placeholder: "" },
    { kind: "number", name: "N", min: 1, max: 5 },
    { kind: "range", name: "Size", min: 0, max: 10, step: 1 },
    { kind: "select", name: "Color", options: ["red", "blue"] },
    { kind: "toggle", name: "Dark" },
  ];
  assert.equal(
    formAnswer(fields, ["  hi\nthere ", "99", "-3", "green", true]),
    "Title: hi there\nN: 5\nSize: 0\nColor: red\nDark: yes",
  );
  assert.equal(formAnswer(fields, ["", "x", "4", "blue", false]), "Title: (empty)\nN: (empty)\nSize: 4\nColor: blue\nDark: no");
  assert.equal(formAnswer([{ kind: "text", name: "T", placeholder: "" }], ["y".repeat(5000)]), "T: " + "y".repeat(500));
  const ten: Field[] = Array.from({ length: 10 }, (_, i) => ({ kind: "text", name: `${"n".repeat(199)}${i}`, placeholder: "" }));
  assert.ok(formAnswer(ten, ten.map(() => "v".repeat(500)))!.length <= 8000, "the largest form still fits");
  const select: Field = { kind: "select", name: "s", options: ["o"] };
  assert.equal(formAnswer(Array(10).fill(select), []), Array(10).fill("s: o").join("\n"));
  assert.equal(checklistAnswer(["a", "b", "c"], [true, false, true]), "- a\n- c");
  assert.equal(checklistAnswer(["a"], [false]), "None of these.");
});
