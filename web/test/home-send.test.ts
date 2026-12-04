import assert from "node:assert/strict";
import { test } from "node:test";
import { choiceAfterFolder, homeSendAction, homeStartError, modeForHome } from "../src/home-send.ts";

test("the home composer asks for a folder before sending a draft", () => {
  const draft = " Check the readme. ";
  assert.deepEqual(homeSendAction(draft, null, false), { kind: "pick-folder" });
  assert.deepEqual(homeSendAction(draft, "/srv/project", false), {
    kind: "send",
    cwd: "/srv/project",
    prompt: "Check the readme.",
  });
  assert.deepEqual(homeSendAction("  ", "/srv/project", false), { kind: "disabled" });
  assert.deepEqual(homeSendAction(draft, null, true), { kind: "disabled" });
});

test("folder refusals tell the user how to retry and preserve other errors", () => {
  assert.equal(
    homeStartError("an agent pane needs a folder to run in: give it one, or start it from a pane that has one"),
    "Choose a folder for the agent, then send again.",
  );
  assert.equal(
    homeStartError("/srv/missing is not a folder; the agent was not started"),
    "The selected folder is unavailable. Choose an existing folder on the connected machine and send again.",
  );
  assert.equal(homeStartError("This device is read-only."), "This device is read-only.");
});

test("a Bypass choice belongs to the provider and folder shown for confirmation", () => {
  const choice = { mode: "bypassPermissions", provider: "claude", cwd: "/srv/staging" };
  assert.equal(modeForHome(choice, "claude", "/srv/staging"), "bypassPermissions");
  assert.equal(modeForHome(choice, "claude", "/srv/production"), null);
  assert.equal(modeForHome(choice, "claude", null), null);
  assert.equal(modeForHome(choice, "codex", "/srv/staging"), null);
});

test("a safe mode picked before the folder is kept when a folder is picked (#105)", () => {
  const plan = { mode: "plan", provider: "claude", cwd: null };
  assert.equal(modeForHome(plan, "claude", null), "plan");
  assert.equal(modeForHome(plan, "claude", "/srv/project"), "plan");
  assert.equal(modeForHome(plan, "codex", "/srv/project"), null);
  // Bypass never holds without the folder its confirm named.
  assert.equal(modeForHome({ mode: "bypassPermissions", provider: "claude", cwd: null }, "claude", null), null);
  assert.equal(modeForHome({ mode: "bypassPermissions", provider: "claude", cwd: null }, "claude", "/srv/x"), null);
});

test("only a pick made before any folder survives picking one (#105 review)", () => {
  const plan = { mode: "plan", provider: "claude", cwd: null };
  assert.equal(choiceAfterFolder(plan, null, "/srv/a"), plan);
  const auto = { mode: "auto", provider: "claude", cwd: "/srv/a" };
  assert.equal(choiceAfterFolder(auto, "/srv/a", "/srv/b"), null);
  assert.equal(choiceAfterFolder(auto, "/srv/a", "/srv/a"), auto);
  // staging -> production -> staging: the Bypass confirm is gone for good.
  const bypass = { mode: "bypassPermissions", provider: "claude", cwd: "/srv/staging" };
  const away = choiceAfterFolder(bypass, "/srv/staging", "/srv/production");
  assert.equal(away, null);
  assert.equal(modeForHome(choiceAfterFolder(away, "/srv/production", "/srv/staging"), "claude", "/srv/staging"), null);
});

test("No folder sends without a folder and lets the daemon make one (#111)", () => {
  assert.deepEqual(homeSendAction("fix it", null, false, true), { kind: "send", cwd: null, prompt: "fix it" });
  assert.deepEqual(homeSendAction("  ", null, false, true), { kind: "disabled" });
  // Without the explicit pick it still asks for a folder: never a silent default.
  assert.deepEqual(homeSendAction("fix it", null, false), { kind: "pick-folder" });
});

test("the folder list starts with No folder and filters as you type (#111)", async () => {
  const { folderChoices } = await import("../src/home-send.ts");
  const recent = [
    { path: "/srv/app", branch: "main" },
    { path: "/home/u/notes", branch: null },
  ];
  assert.deepEqual(folderChoices(recent, "").map((c) => c.kind), ["chat", "recent", "recent"]);
  assert.deepEqual(folderChoices(recent, "app"), [{ kind: "recent", path: "/srv/app", branch: "main" }]);
  assert.deepEqual(folderChoices(recent, "no f"), [{ kind: "chat" }]);
  assert.deepEqual(folderChoices(recent, "/srv/new"), [{ kind: "path", path: "/srv/new" }]);
  assert.deepEqual(folderChoices(recent, "/srv/app").map((c) => c.kind), ["recent"]);
  assert.deepEqual(folderChoices(recent, "/srv").map((c) => c.kind), ["path", "recent"]);
});

test("an older daemon without chats gets no No folder entry", async () => {
  const { folderChoices } = await import("../src/home-send.ts");
  assert.deepEqual(folderChoices([{ path: "/srv/app", branch: null }], "", false).map((c) => c.kind), ["recent"]);
});
