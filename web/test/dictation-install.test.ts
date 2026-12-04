// node --test test/
import { test } from "node:test";
import assert from "node:assert/strict";
import { type DictationSetup, engineText, missing, percent, progressText, size, working } from "../src/dictation-install.ts";

const setup = (source: DictationSetup["engine"]["source"], have: boolean, installable = true): DictationSetup => ({
  ok: true,
  enabled: true,
  engine: { source, path: null, version: source === "perch" ? "1.9.6" : null, installable },
  needs_model: true,
  models_dir: "/m",
  models: [{ id: "small", bytes: 487601967, installed: have, removable: have }],
  job: null,
  changes: 0,
});

test("sizes are said in the unit people expect", () => {
  assert.equal(size(487601967), "488 MB");
  assert.equal(size(3095033483), "3.1 GB");
  assert.equal(size(4096), "4 KB");
  assert.equal(size(0), "1 KB");
});

test("install is offered only when it would get something", () => {
  assert.equal(missing(setup("none", false), "small"), true);
  assert.equal(missing(setup("none", true), "small"), true);
  assert.equal(missing(setup("path", false), "small"), true);
  assert.equal(missing(setup("path", true), "small"), false);
  assert.equal(missing(setup("none", false, false), "small"), false);
  assert.equal(missing({ ...setup("config", false), needs_model: false }, "small"), false);
});

test("progress is bounded and named", () => {
  const job = { model: "small", what: "model", state: "downloading", received: 244e6, total: 488e6, error: null } as const;
  assert.equal(percent(job), 50);
  assert.equal(percent({ ...job, received: 999e6 }), 100);
  assert.equal(percent({ ...job, total: 0 }), 0);
  assert.equal(progressText(job), "Downloading the small model: 244 MB of 488 MB (50%)");
  assert.equal(progressText({ ...job, what: "engine", state: "checking" }), "Checking the engine...");
  assert.equal(working(job), true);
  assert.equal(working({ ...job, state: "done" }), false);
  assert.equal(working(null), false);
});

test("the engine's origin is said plainly", () => {
  assert.equal(engineText(setup("perch", true)), "whisper.cpp 1.9.6, installed by perch");
  assert.match(engineText(setup("none", false, false)), /no build for this machine/);
});
