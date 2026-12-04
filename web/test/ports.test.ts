import assert from "node:assert/strict";
import { test } from "node:test";
import { normalPath, parsePorts, portAddress, portUrl, samePorts } from "../src/ports.ts";

const origin = "https://box.example:7681";
const base = "/port/Ab3_-x/";

test("a pane_ports reply is checked, sorted and deduplicated", () => {
  assert.deepEqual(
    parsePorts({ ok: true, base, ports: [{ port: 8080, name: "python3" }, { port: 5174, name: "node" }, { port: 5174, name: "again" }] }),
    { base, ports: [{ port: 5174, name: "node" }, { port: 8080, name: "python3" }] },
  );
  assert.deepEqual(parsePorts({ ok: true, base, ports: [{ port: 0 }, { port: 70000 }, { port: 1.5 }, { port: "80" }, { port: 3000 }] }), {
    base,
    ports: [{ port: 3000, name: "" }],
  });
  assert.deepEqual(parsePorts({ ok: true, base: null, ports: [] }), { base: null, ports: [] });
  assert.deepEqual(parsePorts({ ok: true, base: null, ports: [{ port: 80, name: "x" }] }), { base: null, ports: [] });
  assert.equal(parsePorts({ ok: false, error: "no such pane" }), null);
  assert.equal(parsePorts(null), null);
  for (const bad of ["/files/1/", "//evil.example/", "https://evil.example/port/x/", "/port/x", "/port/a/b/", "/port/../"]) {
    assert.equal(parsePorts({ ok: true, base: bad, ports: [] }), null, bad);
  }
});

test("preview URLs stay under the port's own prefix", () => {
  assert.equal(portUrl(base, 5174, "/", origin), "/port/Ab3_-x/5174/");
  assert.equal(portUrl(base, 5174, "diagram?x=1#top", origin), "/port/Ab3_-x/5174/diagram?x=1#top");
  assert.equal(portUrl(base, 5174, "http://localhost:5174/a/b", origin), "/port/Ab3_-x/5174/a/b");
  assert.equal(portUrl(base, 5174, "//evil.example/x", origin), "/port/Ab3_-x/5174/evil.example/x");
  for (const escape of ["/../8080/", "/a/../../x", "/%2e%2e/9000/", "/\\evil.example/", "/..%2f..%2fapi"]) {
    const url = portUrl(base, 5174, escape, origin);
    assert.ok(url === null || url.startsWith("/port/Ab3_-x/5174/"), `${escape} -> ${url}`);
  }
  assert.equal(portUrl(base, 5174, "/../8080/", origin), null);
  assert.equal(portUrl("/files/", 5174, "/", origin), null);
  assert.equal(portUrl(base, 0, "/", origin), null);
});

test("address and path helpers", () => {
  assert.equal(normalPath(""), "/");
  assert.equal(normalPath("  diagram "), "/diagram");
  assert.equal(normalPath("localhost:5174/x"), "/x");
  assert.equal(portAddress(5174, "diagram"), "localhost:5174/diagram");
});

test("port lists compare by port and process", () => {
  const a = [{ port: 1, name: "node" }];
  assert.ok(samePorts(a, [{ port: 1, name: "node" }]));
  assert.ok(!samePorts(a, [{ port: 1, name: "vite" }]));
  assert.ok(!samePorts(a, []));
});
