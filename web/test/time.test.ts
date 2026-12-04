// node --test test/  (Node 22.6+ strips the types)
import { test } from "node:test";
import assert from "node:assert/strict";
import { parseTime } from "../src/time.ts";

test("typed times become HH:MM", () => {
  assert.equal(parseTime("09:30"), "09:30");
  assert.equal(parseTime("9:30"), "09:30");
  assert.equal(parseTime(" 9.05 "), "09:05");
  assert.equal(parseTime("0930"), "09:30");
  assert.equal(parseTime("930"), "09:30");
  assert.equal(parseTime("21h05"), "21:05");
  assert.equal(parseTime("7"), "07:00");
  assert.equal(parseTime("0:00"), "00:00");
  assert.equal(parseTime("23:59"), "23:59");
});

test("anything that is not a time of day is refused", () => {
  for (const bad of ["", "24:00", "12:60", "9:5", "abc", "12:30pm", "-1:00", "12345", "1:2:3"]) {
    assert.equal(parseTime(bad), null, bad);
  }
});
