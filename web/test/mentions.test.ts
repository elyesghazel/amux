import assert from "node:assert/strict";
import { test } from "node:test";
import { complete, mentionAt, mentionedHandles, profilesOf, suggestions } from "../src/mentions.ts";

const profiles = [
  { handle: "ada", name: "Ada" },
  { handle: "bob", name: "Robert" },
  { handle: "rev", name: "Reviewer" },
];

test("known names at the start of a line address those profiles", () => {
  assert.deepEqual(mentionedHandles("@ada look\n  @rev: go\n@ada again\n@bob", profiles), ["ada", "rev", "bob"]);
  assert.deepEqual(mentionedHandles("@bob, and you", profiles), ["bob"]);
});

test("a name further into a line leaves the message for the thread", () => {
  assert.deepEqual(mentionedHandles("don't ask @ada yet, (@bob) and @rev: go", profiles), []);
  assert.deepEqual(mentionedHandles("log:\nERROR @bob? failed", profiles), []);
});

test("addresses, packages and unknown names are text", () => {
  assert.deepEqual(mentionedHandles("mail x@ada.dev, add @ada/ui, ask @eve and @Bob and @bobby", profiles), []);
});

test("the name being typed is found at the caret and completed", () => {
  assert.deepEqual(mentionAt("hi @a", 5), { start: 3, query: "a" });
  assert.deepEqual(mentionAt("@", 1), { start: 0, query: "" });
  assert.equal(mentionAt("x@a", 3), null);
  assert.equal(mentionAt("@a done", 7), null);
  assert.deepEqual(complete("hi @a there", 3, 5, "ada"), { text: "hi @ada there", caret: 8 });
});

test("suggestions match handles first, then names", () => {
  assert.deepEqual(suggestions(profiles, "r").map((p) => p.handle), ["rev", "bob"]);
});

test("a reply that is not a profile list gives nothing", () => {
  assert.deepEqual(profilesOf({ profiles: [{ handle: 1 }, { handle: "a", name: "A" }] }), [
    { handle: "a", name: "A", avatar: null },
  ]);
  assert.deepEqual(profilesOf(null), []);
});
