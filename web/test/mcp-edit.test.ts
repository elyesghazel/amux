import assert from "node:assert/strict";
import { test } from "node:test";

import {
  isUrl,
  newServerChange,
  splitCommand,
  splitFolders,
} from "../src/mcp-edit.ts";

test("commands split on spaces and keep quoted parts", () => {
  assert.deepEqual(splitCommand("npx -y @acme/server"), [
    "npx",
    "-y",
    "@acme/server",
  ]);
  assert.deepEqual(splitCommand(`run --name "two words" ''`), [
    "run",
    "--name",
    "two words",
    "",
  ]);
  assert.deepEqual(splitCommand("  "), []);
});

test("a URL target becomes a url server, anything else a command", () => {
  assert.equal(isUrl("https://mcp.example.test/mcp"), true);
  assert.equal(isUrl("mcp-server"), false);
  assert.deepEqual(newServerChange(" https://h/mcp ", ""), {
    url: "https://h/mcp",
  });
  assert.deepEqual(newServerChange("srv --stdio", "/a, /b\n/c"), {
    command: ["srv", "--stdio"],
    projects: ["/a", "/b", "/c"],
  });
  assert.deepEqual(splitFolders(""), []);
});
