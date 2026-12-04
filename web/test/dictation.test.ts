// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { appended, clock, encodeWav, parseStatus, pickModel, readPrefs } from "../src/dictation.ts";

test("a recording is the one WAV shape the daemon takes", () => {
  const wav = new DataView(encodeWav(new Float32Array([0, 1, -1, 2, Number.NaN])));
  const text = (at: number) => String.fromCharCode(...[0, 1, 2, 3].map((i) => wav.getUint8(at + i)));
  assert.equal(wav.byteLength, 44 + 10);
  assert.deepEqual([text(0), text(8), text(12), text(36)], ["RIFF", "WAVE", "fmt ", "data"]);
  assert.equal(wav.getUint32(4, true), 46);
  assert.equal(wav.getUint32(16, true), 16);
  assert.deepEqual([wav.getUint16(20, true), wav.getUint16(22, true)], [1, 1]);
  assert.deepEqual([wav.getUint32(24, true), wav.getUint32(28, true)], [16000, 32000]);
  assert.deepEqual([wav.getUint16(32, true), wav.getUint16(34, true)], [2, 16]);
  assert.equal(wav.getUint32(40, true), 10);
  assert.deepEqual(
    [0, 1, 2, 3, 4].map((i) => wav.getInt16(44 + i * 2, true)),
    [0, 32767, -32768, 32767, 0],
  );
});

test("saved settings are checked, and sending is off unless chosen", () => {
  const fallback = { model: "small", language: "auto", send: false };
  assert.deepEqual(readPrefs(null), fallback);
  assert.deepEqual(readPrefs("not json"), fallback);
  assert.deepEqual(readPrefs('{"model":"../x","language":"fr","send":"yes"}'), fallback);
  assert.deepEqual(readPrefs('{"model":"base","language":"de","send":true}'), {
    model: "base",
    language: "de",
    send: true,
  });
});

test("the status picks a model the server has", () => {
  assert.equal(parseStatus({ ok: false }), null);
  assert.equal(parseStatus(null), null);
  const status = parseStatus({
    ok: true,
    available: true,
    engine: "Whisper",
    max_seconds: 60,
    models: [
      { id: "tiny", installed: true },
      { id: "base", installed: true },
      { id: "small", installed: false },
      { id: "nonsense", installed: true },
    ],
  })!;
  assert.equal(status.models.length, 3);
  assert.equal(pickModel(status, "tiny"), "tiny");
  assert.equal(pickModel(status, "small"), "base");
});

test("dictated text goes after what is in the box", () => {
  assert.equal(appended("", "Run it."), "Run it.");
  assert.equal(appended("Fix the bug. \n", "Run it."), "Fix the bug. Run it.");
  assert.equal(clock(7.9), "0:07");
  assert.equal(clock(83), "1:23");
});
