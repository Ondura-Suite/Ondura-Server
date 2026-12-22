// Fitting a picture into its frame before it is uploaded: profile pictures,
// contact photos, group pictures and the picture behind oneself in a call.
// Shared by the web app and the Admin Center; the server puts this file into
// both pages, which bring $, t, esc and icon.

// How far a picture can be enlarged beyond just filling the frame.
const CROP_ZOOM = 5;

function cropLoad(file) {
  return new Promise((ok, no) => {
    const bad = () => no(new Error(t("notAPicture")));
    // A data: URL (the pages' policy doesn't allow blob: pictures).
    const r = new FileReader();
    r.onerror = bad;
    r.onload = () => {
      const img = new Image();
      img.onload = () => (img.naturalWidth && img.naturalHeight ? ok(img) : bad());
      img.onerror = bad;
      img.src = r.result;
    };
    r.readAsDataURL(file);
  });
}

// Lets the person move, enlarge and turn a picture in a frame of w × h, and
// resolves to a data URL of at most w × h pixels, or null when dismissed.
// o: { w, h, round, png } - `round` shows the frame as a circle, `png` keeps
// transparency for files that can have it (otherwise a JPEG on white).
async function cropPicture(file, o) {
  const img = await cropLoad(file), nw = img.naturalWidth, nh = img.naturalHeight;
  const room = Math.max(120, Math.min(innerWidth - 96, (innerHeight - 330) * o.w / o.h, o.w === o.h ? 280 : 420));
  const fw = Math.round(room), fh = Math.round(room * o.h / o.w), pad = 28;
  // x, y: the picture's centre seen from the frame's; k: its scale; turn: quarter turns.
  let x = 0, y = 0, k = 1, turn = 0;
  const size = () => (turn % 2 ? [nh, nw] : [nw, nh]);
  const least = () => { const [a, b] = size(); return Math.max(fw / a, fh / b); };
  k = least();

  const before = document.activeElement, box = document.createElement("div");
  box.className = "cropdlg";
  box.innerHTML = `<style>
.cropdlg { position: fixed; inset: 0; z-index: 190; display: grid; place-items: center; background: rgba(15,23,42,.4); }
.cropdlg .cropbox { box-sizing: content-box; background: var(--surface-solid); color: var(--text); border: 1px solid var(--border); border-radius: 14px; box-shadow: 0 16px 48px rgba(0,0,0,.28); max-width: calc(100vw - 24px); max-height: calc(100dvh - 24px); overflow: auto; }
.cropdlg h2 { font-size: 17px; margin: 0; padding: 14px 18px; }
.cropdlg .cropstage { position: relative; overflow: hidden; margin: 0 auto; background: var(--surface-sunk, var(--bg)); cursor: grab; touch-action: none; user-select: none; -webkit-user-select: none; outline: none; }
.cropdlg .cropstage.drag { cursor: grabbing; }
.cropdlg .cropstage img { position: absolute; left: 50%; top: 50%; max-width: none; pointer-events: none; }
.cropdlg .cropframe { position: absolute; left: ${pad}px; top: ${pad}px; box-shadow: 0 0 0 999px rgba(15,18,25,.58); outline: 2px solid #fff; pointer-events: none; }
.cropdlg .cropstage:focus-visible .cropframe { outline: 3px solid var(--tint); }
.cropdlg .cropbar { display: flex; align-items: center; gap: 6px; padding: 12px 18px 0; }
.cropdlg .cropbar input { flex: 1; min-width: 0; accent-color: var(--tint); }
.cropdlg .cropbar button { width: 34px; height: 34px; flex: none; border: 0; border-radius: 6px; background: none; color: inherit; cursor: pointer; display: grid; place-items: center; }
.cropdlg .cropbar button:hover { background: var(--surface-hover); }
.cropdlg .cropbar svg { width: 18px; height: 18px; }
.cropdlg p { margin: 0; padding: 6px 18px 0; font-size: 12.5px; color: var(--muted); }
.cropdlg .cropfoot { display: flex; justify-content: flex-end; gap: 8px; padding: 14px 18px 16px; }
</style><div class="cropbox" role="dialog" aria-modal="true" aria-label="${esc(t("cropTitle"))}" style="width:${fw + 2 * pad}px">
    <h2>${esc(t("cropTitle"))}</h2>
    <div class="cropstage" tabindex="0" aria-label="${esc(t("cropHint"))}" style="height:${fh + 2 * pad}px"><div class="cropframe" style="width:${fw}px;height:${fh}px;border-radius:${o.round ? "50%" : "10px"}"></div></div>
    <div class="cropbar"><button type="button" data-out title="${esc(t("cropSmaller"))}" aria-label="${esc(t("cropSmaller"))}">${icon("minus")}</button><input type="range" min="0" max="100" step="any" value="0" aria-label="${esc(t("cropSize"))}"><button type="button" data-in title="${esc(t("cropLarger"))}" aria-label="${esc(t("cropLarger"))}">${icon("plus")}</button><button type="button" data-turn title="${esc(t("cropTurn"))}" aria-label="${esc(t("cropTurn"))}">${icon("rotr")}</button></div>
    <p>${esc(t("cropHint"))}</p>
    <div class="cropfoot"><button type="button" class="btn" data-no>${esc(t("cancel"))}</button><button type="button" class="btn primary" data-yes>${esc(t("cropUse"))}</button></div></div>`;
  const q = (s) => box.querySelector(s), stage = q(".cropstage"), bar = q(".cropbar input");
  img.alt = ""; img.draggable = false;
  stage.prepend(img);
  document.body.appendChild(box);

  // The picture always covers the whole frame.
  const draw = () => {
    const [a, b] = size(), mx = Math.max(0, (a * k - fw) / 2), my = Math.max(0, (b * k - fh) / 2);
    x = Math.min(mx, Math.max(-mx, x)); y = Math.min(my, Math.max(-my, y));
    img.style.width = nw * k + "px"; img.style.height = nh * k + "px";
    img.style.transform = `translate(-50%, -50%) translate(${x}px, ${y}px) rotate(${turn * 90}deg)`;
    bar.value = 100 * Math.log(k / least()) / Math.log(CROP_ZOOM);
  };
  // To scale `to`, with the point px, py (from the frame's centre) staying where it is.
  const zoom = (to, px = 0, py = 0) => {
    const n = Math.min(least() * CROP_ZOOM, Math.max(least(), to));
    x = px - (px - x) * n / k; y = py - (py - y) * n / k; k = n; draw();
  };
  draw();

  // One finger or the mouse moves, two fingers also enlarge.
  const held = new Map();
  const middle = () => {
    const r = stage.getBoundingClientRect(), p = [...held.values()], n = p.length;
    return { x: p.reduce((s, e) => s + e.x, 0) / n - r.left - r.width / 2, y: p.reduce((s, e) => s + e.y, 0) / n - r.top - r.height / 2, d: n > 1 ? Math.hypot(p[0].x - p[1].x, p[0].y - p[1].y) : 0 };
  };
  stage.onpointerdown = (e) => { if (e.button) return; stage.setPointerCapture(e.pointerId); held.set(e.pointerId, { x: e.clientX, y: e.clientY }); stage.classList.add("drag"); };
  stage.onpointermove = (e) => {
    if (!held.has(e.pointerId)) return;
    const a = middle(); held.set(e.pointerId, { x: e.clientX, y: e.clientY }); const b = middle();
    x += b.x - a.x; y += b.y - a.y;
    if (a.d && b.d) zoom(k * b.d / a.d, b.x, b.y); else draw();
  };
  stage.onpointerup = stage.onpointercancel = (e) => { held.delete(e.pointerId); if (!held.size) stage.classList.remove("drag"); };
  stage.addEventListener("wheel", (e) => {
    e.preventDefault();
    const r = stage.getBoundingClientRect(), d = e.deltaY * (e.deltaMode === 1 ? 33 : 1);
    zoom(k * Math.exp(-Math.max(-200, Math.min(200, d)) * 0.0015), e.clientX - r.left - r.width / 2, e.clientY - r.top - r.height / 2);
  }, { passive: false });
  bar.oninput = () => zoom(least() * Math.pow(CROP_ZOOM, bar.value / 100));
  q("[data-out]").onclick = () => zoom(k / 1.15);
  q("[data-in]").onclick = () => zoom(k * 1.15);
  q("[data-turn]").onclick = () => { const rel = k / least(); turn = (turn + 1) % 4; [x, y] = [-y, x]; k = least() * rel; draw(); };

  const result = () => {
    // Not larger than the part of the picture that is shown.
    const s = Math.min(1, fw / k / o.w), c = document.createElement("canvas");
    c.width = Math.max(1, Math.round(o.w * s)); c.height = Math.max(1, Math.round(o.h * s));
    const g = c.getContext("2d"), png = o.png && /^image\/(png|gif|webp)$/.test(file.type);
    if (!png) { g.fillStyle = "#fff"; g.fillRect(0, 0, c.width, c.height); }
    g.imageSmoothingQuality = "high";
    g.scale(c.width / fw, c.height / fh);
    g.translate(fw / 2 + x, fh / 2 + y);
    g.rotate(turn * Math.PI / 2);
    g.drawImage(img, -nw * k / 2, -nh * k / 2, nw * k, nh * k);
    return c.toDataURL(png ? "image/png" : "image/jpeg", 0.88);
  };
  return new Promise((done) => {
    const end = (v) => { document.removeEventListener("keydown", key, true); box.remove(); if (before && before.isConnected) before.focus(); done(v); };
    // Keys stay in the dialog: what is open below must not react to them.
    const key = (e) => {
      e.stopPropagation();
      const step = e.shiftKey ? 20 : 4, on = document.activeElement;
      if (e.key === "Escape") { e.preventDefault(); end(null); }
      else if (e.key === "Enter" && on.tagName !== "BUTTON") { e.preventDefault(); end(result()); }
      else if (e.key === "Tab") {
        const all = [...box.querySelectorAll("[tabindex], button, input")], i = all.indexOf(on);
        e.preventDefault(); all[(i + (e.shiftKey ? all.length - 1 : 1) + (i < 0 && e.shiftKey ? 1 : 0)) % all.length].focus();
      } else if (on === stage) {
        const move = { ArrowLeft: [-step, 0], ArrowRight: [step, 0], ArrowUp: [0, -step], ArrowDown: [0, step] }[e.key];
        if (move) { e.preventDefault(); x += move[0]; y += move[1]; draw(); }
        else if (e.key === "+" || e.key === "-") { e.preventDefault(); zoom(e.key === "+" ? k * 1.15 : k / 1.15); }
      }
    };
    document.addEventListener("keydown", key, true);
    // A click here is not a click beside the menu or panel below.
    box.addEventListener("click", (e) => e.stopPropagation());
    q("[data-no]").onclick = () => end(null);
    q("[data-yes]").onclick = () => end(result());
    stage.focus({ preventScroll: true });
  });
}

// A data URL as a file to send.
function dataUrlBlob(url) {
  const [head, data] = url.split(","), raw = atob(data), out = new Uint8Array(raw.length);
  for (let i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
  return new Blob([out], { type: head.slice(5, head.indexOf(";")) });
}
