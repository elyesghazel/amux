import assert from "node:assert/strict";
import { test } from "node:test";
import { choiceLabel, cleanChoice, effortOptions, lastChoice, rememberChoice } from "../src/model-choice.ts";

function memory() {
  const data = new Map<string, string>();
  return {
    getItem: (k: string) => data.get(k) ?? null,
    setItem: (k: string, v: string) => void data.set(k, v),
    data,
  };
}

test("the last model and effort are remembered per provider", () => {
  const store = memory();
  assert.deepEqual(lastChoice("claude", store), { model: null, effort: null });
  rememberChoice("claude", { model: "opus", effort: "high" }, store);
  rememberChoice("codex", { model: "gpt-x", effort: "minimal" }, store);
  assert.deepEqual(lastChoice("claude", store), { model: "opus", effort: "high" });
  assert.deepEqual(lastChoice("codex", store), { model: "gpt-x", effort: "minimal" });
  rememberChoice("claude", { model: null, effort: null }, store);
  assert.deepEqual(lastChoice("claude", store), { model: null, effort: null });
  assert.deepEqual(lastChoice("codex", store), { model: "gpt-x", effort: "minimal" });
});

test("efforts and models the provider doesn't take are dropped", () => {
  assert.deepEqual(cleanChoice("claude", { model: "opus", effort: "minimal" }), { model: "opus", effort: null });
  assert.deepEqual(cleanChoice("codex", { model: "a b", effort: "max" }), { model: null, effort: null });
  assert.deepEqual(cleanChoice("claude", { model: "--settings=x" }), { model: null, effort: null });
  assert.deepEqual(cleanChoice("claude", { model: "-x" }), { model: null, effort: null });
  assert.ok(effortOptions("claude").includes("max"));
  assert.ok(!effortOptions("codex").includes("max"));
  assert.deepEqual(effortOptions("__proto__"), []);
});

test("broken or hostile storage falls back to the defaults", () => {
  const store = memory();
  store.data.set("perch.models", "{not json");
  assert.deepEqual(lastChoice("claude", store), { model: null, effort: null });
  store.data.set("perch.models", JSON.stringify({ claude: { model: 5, effort: "rm -rf" } }));
  assert.deepEqual(lastChoice("claude", store), { model: null, effort: null });
  rememberChoice("__proto__", { model: "opus", effort: null }, store);
  assert.equal(({} as Record<string, unknown>).model, undefined);
  assert.deepEqual(lastChoice("toString", store), { model: null, effort: null });
  const throwing = { getItem: () => { throw new Error("blocked"); }, setItem: () => { throw new Error("blocked"); } };
  assert.deepEqual(lastChoice("claude", throwing), { model: null, effort: null });
  rememberChoice("claude", { model: "opus", effort: null }, throwing);
});

test("the chip names the model and effort", () => {
  assert.equal(choiceLabel({ model: null, effort: null }), "Default");
  assert.equal(choiceLabel({ model: "opus", effort: "high" }), "opus · high");
});
