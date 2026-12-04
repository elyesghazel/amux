import assert from "node:assert/strict";
import { test } from "node:test";
import { isLoopbackUrl, leaveRemoteWarning, pairOffer, shareablePairUrl } from "../src/remote-pair.ts";

test("listen set with remote access off offers no pairing code", () => {
  // `[server] listen` set: the daemon listens and has a loopback URL, but remote access is off.
  const offer = pairOffer({ enabled: false, url: "http://127.0.0.1:7878" });
  assert.equal(offer.kind, "off");
  assert.equal(pairOffer({ enabled: false, url: null }).kind, "off");
});

test("remote access on with an https URL offers a code with that URL", () => {
  assert.deepEqual(pairOffer({ enabled: true, url: "https://box.tail1234.ts.net" }), {
    kind: "ready",
    url: "https://box.tail1234.ts.net",
  });
  assert.equal(shareablePairUrl("https://box.tail1234.ts.net/#pair=ABCD-EFGH"), true);
});

test("remote access on with only a loopback URL still offers no code", () => {
  for (const url of [
    "http://127.0.0.1:7878",
    "http://127.9.0.1:7878",
    "http://localhost:7878",
    "http://perch.localhost",
    "http://[::1]:7878",
    "http://0.0.0.0:7878",
    "http://[::ffff:127.0.0.1]:7878",
    "http://[::ffff:0.0.0.0]:7878",
    "http://localhost..:7878",
    "http://a@127.0.0.1:7878",
    "http://2130706433",
    "http://0x7f.1",
  ]) {
    assert.equal(pairOffer({ enabled: true, url }).kind, "off", url);
  }
});

test("a pairing link to this machine is never shown as a QR", () => {
  assert.equal(shareablePairUrl("http://127.0.0.1:7878/#pair=ABCD-EFGH"), false);
  assert.equal(shareablePairUrl("not a url"), false);
  assert.equal(isLoopbackUrl("https://perch.example.com"), false);
  assert.equal(isLoopbackUrl("http://192.168.1.20:7878"), false);
});

test("leaving the remote step with Tailscale picked but off warns", () => {
  assert.match(leaveRemoteWarning("tailscale", { enabled: false, url: null }) ?? "", /Tailscale is picked but not set up/);
  assert.equal(leaveRemoteWarning("tailscale", { enabled: true, url: "https://box.ts.net" }), null);
  assert.equal(leaveRemoteWarning("off", { enabled: false, url: null }), null);
  assert.equal(leaveRemoteWarning("tailscale", null), null);
});
