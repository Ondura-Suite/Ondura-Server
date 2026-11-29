// Ondura service worker: shows Web Push notifications and opens the app when
// one is clicked. It doesn't cache anything.
self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));

self.addEventListener("push", (e) => {
  let d = {};
  try { d = e.data ? e.data.json() : {}; } catch (x) { d = { title: e.data ? e.data.text() : "" }; }
  e.waitUntil(self.registration.showNotification(d.title || "Ondura", {
    body: d.body || "",
    tag: d.tag || undefined,
    icon: "/mail/logo.svg",
    data: { url: typeof d.url === "string" && d.url.startsWith("/") ? d.url : "/mail" },
  }));
});

self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  const url = new URL((e.notification.data && e.notification.data.url) || "/mail", self.location.origin).href;
  e.waitUntil(self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((wins) => {
    for (const w of wins) {
      if (new URL(w.url).origin === self.location.origin && "focus" in w) {
        w.postMessage({ type: "open", url });
        return w.focus();
      }
    }
    return self.clients.openWindow(url);
  }));
});
