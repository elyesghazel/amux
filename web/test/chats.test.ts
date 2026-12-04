import { test } from "node:test";
import assert from "node:assert/strict";
import { isChatFolder } from "../src/chats.ts";

test("only direct children of the chats dir count as chats (#111)", () => {
  const dir = "/srv/u/perch/chats";
  assert.equal(isChatFolder(`${dir}/2026-12-05-fix-login`, dir), true);
  assert.equal(isChatFolder(`${dir}/2026-12-05-fix-login/`, `${dir}/`), true);
  assert.equal(isChatFolder(`${dir}/a/b`, dir), false);
  assert.equal(isChatFolder(dir, dir), false);
  assert.equal(isChatFolder(`${dir}-other/x`, dir), false);
  assert.equal(isChatFolder("/srv/app", dir), false);
  assert.equal(isChatFolder(`${dir}/x`, null), false);
});
