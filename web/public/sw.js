// perch service worker (#35): shows Web Push notifications from the daemon
// and focuses perch when one is clicked. It caches nothing and never talks to
// the daemon itself; the payload is only text for the notification.

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("push", (event) => {
  let data = {};
  try {
    data = event.data ? event.data.json() : {};
  } catch {
    data = { body: event.data ? event.data.text() : "" };
  }
  const title = typeof data.title === "string" && data.title ? data.title.slice(0, 120) : "perch";
  const body = typeof data.body === "string" ? data.body.slice(0, 400) : "";
  const pane = Number.isSafeInteger(data.pane) ? data.pane : null;
  event.waitUntil(
    self.registration.showNotification(title, {
      body,
      icon: "/icon-192.png",
      tag: pane === null ? "perch" : `perch-pane-${pane}`,
      data: { pane },
    }),
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil(
    (async () => {
      const windows = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
      const open = windows.find((w) => new URL(w.url).origin === self.location.origin);
      if (open) return open.focus();
      return self.clients.openWindow("/");
    })(),
  );
});
