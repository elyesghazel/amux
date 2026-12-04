import assert from "node:assert/strict";
import { test } from "node:test";
import { cleanCode, shouldSubmitPairLink } from "../src/pair-code.ts";

test("a complete desktop startup link can submit its normalized pairing code", () => {
  for (const code of ["ABCD-EFGH", "abcdefgh"]) {
    assert.equal(shouldSubmitPairLink(code, true), true);
    assert.equal(cleanCode(code), "ABCDEFGH");
  }
  assert.equal(shouldSubmitPairLink("ABCD-EFGH", false), false);
});

test("incomplete and malformed links require manual confirmation", () => {
  for (const code of ["", "ABCD", "ABCD-EFGH2", "ABCD--EFGH", "ABC-DEFGH", "ABCD-OFGH"]) {
    assert.equal(shouldSubmitPairLink(code, true), false, code);
  }
  assert.equal(cleanCode("https://example.test/#pair=abcd-efgh"), "ABCDEFGH");
});
