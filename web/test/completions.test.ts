import assert from "node:assert/strict";
import { test } from "node:test";
import { commandSuggestions, commandsOf, filesOf, pathAt, replaceWord, slashAt } from "../src/completions.ts";

const commands = commandsOf({
  commands: [
    { name: "compact", description: "Clear history but keep a summary", hint: "<instructions>" },
    { name: "context" },
    { name: "review", description: "Review a pull request" },
    { name: "plugin:deploy", description: "Ship" },
    { name: "../x" },
    { name: "a b" },
    { name: 7 },
  ],
});

test("only plain command names are kept", () => {
  assert.deepEqual(
    commands.map((c) => c.name),
    ["compact", "context", "review", "plugin:deploy"],
  );
  assert.equal(commands[1]!.description, "");
});

test("a slash command is only the first word of the message", () => {
  assert.deepEqual(slashAt("/com", 4), { start: 0, query: "com" });
  assert.deepEqual(slashAt("/", 1), { start: 0, query: "" });
  assert.equal(slashAt("/compact now", 12), null);
  assert.equal(slashAt("see /com", 8), null);
  assert.equal(slashAt(" /com", 5), null);
});

test("commands are matched by start, then anywhere", () => {
  assert.deepEqual(
    commandSuggestions(commands, "co").map((c) => c.name),
    ["compact", "context"],
  );
  assert.deepEqual(
    commandSuggestions(commands, "deploy").map((c) => c.name),
    ["plugin:deploy"],
  );
  assert.equal(commandSuggestions(commands, "").length, 4);
});

test("an @path is found at the caret", () => {
  assert.deepEqual(pathAt("look at @src/x", 14), { start: 8, query: "src/x" });
  assert.deepEqual(pathAt("@", 1), { start: 0, query: "" });
  assert.equal(pathAt("mail a@b.ch", 11), null);
  assert.equal(pathAt("@src/x rest", 11), null);
});

test("picking replaces the word, folders keep the caret inside", () => {
  assert.deepEqual(replaceWord("read @sr please", 5, 8, "@src/x.rs"), {
    text: "read @src/x.rs please",
    caret: 15,
  });
  assert.deepEqual(replaceWord("@sr", 0, 3, "@src/"), { text: "@src/", caret: 5 });
  assert.deepEqual(replaceWord("/com", 0, 4, "/compact"), { text: "/compact ", caret: 9 });
});

test("file replies keep plain relative paths only", () => {
  assert.deepEqual(
    filesOf({ files: ["src/x.rs", "/etc/passwd", "../up", "a/../b", "with space", "ctl\u0007", 5, "src/"] }),
    ["src/x.rs", "src/"],
  );
  assert.deepEqual(filesOf(null), []);
});

test("an exact name comes first, invisible paths are dropped", () => {
  const list = commandsOf({ commands: [{ name: "compact-now" }, { name: "compact" }] });
  assert.deepEqual(commandSuggestions(list, "compact").map((c) => c.name), ["compact", "compact-now"]);
  assert.deepEqual(filesOf({ files: ["a‮b.rs", "ok.rs"] }), ["ok.rs"]);
});
