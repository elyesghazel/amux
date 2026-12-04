import assert from "node:assert/strict";
import { test } from "node:test";
import { parseHunk, tally } from "../src/diff-parse.ts";

test("hunk lines carry new-file numbers, removed lines old ones", () => {
  const { header, lines } = parseHunk("@@ -10,3 +10,3 @@ fn a()\n ctx\n-old\n+new\n\\ No newline at end of file\n");
  assert.equal(header, "@@ -10,3 +10,3 @@ fn a()");
  assert.deepEqual(
    lines.map((l) => [l.kind, l.n, l.text]),
    [
      ["cx", 10, "ctx"],
      ["dl", 11, "old"],
      ["ad", 11, "new"],
      ["nl", null, "\\ No newline at end of file"],
    ],
  );
});

test("a new file's hunk starts at line 1 and tally counts every side", () => {
  const files = [
    { path: "a", status: "untracked" as const, untracked: { hunks: ["@@ -0,0 +1,2 @@\n+x\n+y\n"] } },
    { path: "b", status: "modified" as const, staged: { hunks: ["@@ -1 +1 @@\n-a\n+b\n"] }, unstaged: { binary: true } },
  ];
  assert.equal(parseHunk(files[0].untracked.hunks[0]).lines[0].n, 1);
  assert.deepEqual(tally(files), { add: 3, del: 1 });
});
