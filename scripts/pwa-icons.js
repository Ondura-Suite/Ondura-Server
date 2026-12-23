// Renders the home-screen icons of the installable web apps (PWA) from the
// app logos: crates/server/src/pwa/icons/<app>-<size>.png.
//
//   node scripts/pwa-icons.js
//
// The logos are the web app's APP_LOGO set (webmail/index.html, written by
// Ondura-Core's scripts/logos.py --server) and the Ondura logo
// (admin/logo.svg) for the hub. Per app:
//   <app>-192.png, <app>-512.png  the logo as it is
//   <app>-180.png                 Apple touch icon: on a pale ground to the
//                                 edges, iOS rounds the corners itself and
//                                 would fill transparent ones with black
//   <app>-maskable.png            512 px, the same for Android's masks, with
//                                 the logo inside the circle they all show
// Run again after the logos change.
const { readFileSync, writeFileSync, mkdirSync } = require("node:fs");
const { join } = require("node:path");
const { chromium } = require("playwright");

(async () => {
const root = join(__dirname, "..", "crates", "server", "src");
const out = join(root, "pwa", "icons");
mkdirSync(out, { recursive: true });

const page = readFileSync(join(root, "webmail", "index.html"), "utf8");
const block = page.slice(page.indexOf("const APP_LOGO = {"), page.indexOf("const APP_LOGO_DARK"));
const logos = {};
for (const m of block.matchAll(/^\s+(\w+): "data:image\/svg\+xml,([^"]+)"/gm)) logos[m[1]] = decodeURIComponent(m[2]);
logos.hub = readFileSync(join(root, "admin", "logo.svg"), "utf8");
// The web app's view keys under the names the server uses for the apps.
const NAMES = { hub: "hub", mail: "mail", files: "files", sharepoint: "sites", tasks: "tasks", notes: "notes", chat: "meet", forms: "forms", bookings: "bookings", dms: "dms", admin: "admin" };

const browser = await chromium.launch();
const tab = await browser.newPage();
/** `share`: the logo's part of the width on a pale ground; without it, the bare logo. */
async function render(svg, size, file, share) {
  const side = Math.round(size * (share || 1) / 2) * 2;
  const ground = share ? "background:linear-gradient(#fff,#eef2fa);" : "";
  await tab.setViewportSize({ width: size, height: size });
  await tab.setContent(`<html><body style="margin:0;background:transparent"><div style="width:${size}px;height:${size}px;${ground}display:grid;place-items:center"><img style="width:${side}px;height:${side}px" src="data:image/svg+xml,${encodeURIComponent(svg)}"></div></body></html>`);
  await tab.waitForFunction(() => document.images[0].complete);
  writeFileSync(join(out, file), await tab.screenshot({ omitBackground: true }));
}
for (const [key, name] of Object.entries(NAMES)) {
  const svg = logos[key];
  if (!svg) throw new Error("no logo for " + key);
  await render(svg, 192, `${name}-192.png`);
  await render(svg, 512, `${name}-512.png`);
  await render(svg, 180, `${name}-180.png`, 0.72);
  await render(svg, 512, `${name}-maskable.png`, 0.62);
}
await browser.close();
// Smaller files, same pixels, where Python has oxipng (pip install pyoxipng).
try {
  require("node:child_process").execFileSync("python3", ["-I", "-c", "import sys,glob,oxipng\nfor f in glob.glob(sys.argv[1] + '/*.png'): oxipng.optimize(f, level=4)", out], { stdio: "pipe" });
} catch (e) { console.warn("PNG files not optimized:", e.message); }
console.log("written to", out);
})();
