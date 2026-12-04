import assert from "node:assert/strict";
import { test } from "node:test";
import { deviceLabel } from "../src/device-label.ts";

const linuxWebKit = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";
const windowsEdge = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";
const macWebKit = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)";
const macSafari = `${macWebKit} Version/18.0 Safari/605.1.15`;
const iphoneSafari = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
const ipadSafari = iphoneSafari.replace("iPhone; CPU iPhone OS", "iPad; CPU OS");

test("Perch desktop uses the OS instead of the webview engine", () => {
  assert.equal(deviceLabel(linuxWebKit, true), "Linux desktop");
  assert.equal(deviceLabel(windowsEdge, true), "Windows desktop");
  assert.equal(deviceLabel(macWebKit, true), "macOS desktop");
  assert.equal(deviceLabel(macSafari, true), "macOS desktop");
  assert.equal(deviceLabel("", true), "Desktop");
});

test("browser labels keep the browser name for Safari and Edge", () => {
  assert.equal(deviceLabel(macSafari, false), "Mac Safari");
  assert.equal(deviceLabel(iphoneSafari, false), "iPhone Safari");
  assert.equal(deviceLabel(ipadSafari, false), "iPad Safari");
  assert.equal(deviceLabel(windowsEdge, false), "Windows Edge");
});
