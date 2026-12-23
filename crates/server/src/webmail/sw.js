// Ondura service worker: shows Web Push notifications and opens the app when
// one is clicked, and makes the apps installable (PWA). It doesn't cache
// anything: without a connection a page says so instead of the browser's
// error page, and tries again once the connection is back.
self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));

const OFFLINE = `<!DOCTYPE html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>Offline</title>
<style>body{margin:0;min-height:100vh;display:grid;place-items:center;font:15px/1.5 -apple-system,"Segoe UI",Roboto,sans-serif;background:#f2f6fc;color:#10162e;text-align:center;padding:24px;box-sizing:border-box}
@media (prefers-color-scheme: dark){body{background:#141724;color:#eceffa}}h1{font-size:20px;margin:0 0 6px}p{margin:0;opacity:.7}button{font:inherit;margin-top:16px;padding:9px 20px;border-radius:8px;border:0;background:linear-gradient(135deg,#3167ed,#2849d0);color:#fff;font-weight:600}</style></head>
<body><div><h1 id="h">No connection</h1><p id="p">The page loads as soon as you are back online.</p><button id="b" onclick="location.reload()">Try again</button></div>
<script>if(/^de/i.test(navigator.language)){h.textContent="Keine Verbindung";p.textContent="Die Seite wird geladen, sobald die Verbindung wieder da ist.";b.textContent="Erneut versuchen";}
addEventListener("online",()=>location.reload())</script></body></html>`;

self.addEventListener("fetch", (e) => {
  // Only page loads; everything else goes to the network as usual.
  if (e.request.mode !== "navigate") return;
  e.respondWith(fetch(e.request).catch(() => new Response(OFFLINE, { headers: { "Content-Type": "text/html; charset=utf-8" } })));
});

self.addEventListener("push", (e) => {
  let d = {};
  try { d = e.data ? e.data.json() : {}; } catch (x) { d = { title: e.data ? e.data.text() : "" }; }
  e.waitUntil(self.registration.showNotification(d.title || "Ondura", {
    body: d.body || "",
    tag: d.tag || undefined,
    icon: "/mail/pwa/hub-192.png",
    badge: "/mail/pwa/hub-192.png",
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
