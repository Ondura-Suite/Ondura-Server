// Movement, shared by the web app and the Admin Center; the server puts this
// file and motion.css into both pages.
//
// The pages draw as if nothing moved: they put a menu, a dialog or a panel
// into the page and take it out again, and write their lists anew. This
// script watches the page and adds the movement, so code that opens, closes
// or draws something needs nothing for it. What moves is listed in one place
// per page (`motion.watch`, at the end of the page's script).
//
// - What opens comes from where it was asked for: menus take a fifth of a
//   second, dialogs and panels a third. What closes leaves in half of that;
//   it is a copy, the page itself has already let go of it.
// - Drawn again is not opened: the same surface or list in the same place
//   stays still. A list shows what came, what went and what changed places.
// - Only `transform` and `opacity` move, and nothing moves by itself while
//   nobody does anything.
// - Who told the system to show less movement gets none at all.
const motion = (() => {
  const calm = window.matchMedia ? matchMedia("(prefers-reduced-motion: reduce)") : { matches: false };
  const able = () => !calm.matches && !document.hidden && !!Element.prototype.animate;
  // The curves (the same as in motion.css): arriving, leaving, changing
  // places, and a small mark that pops up.
  const ARRIVE = "cubic-bezier(.25, 1, .5, 1)", LEAVE = "cubic-bezier(.4, 0, 1, .7)", MOVE = "cubic-bezier(.3, 0, .1, 1)", POP = "cubic-bezier(.34, 1.45, .64, 1)";

  // Where the last click was, or what has the focus when a key was pressed:
  // that is where things open from.
  let click = null;
  for (const type of ["pointerdown", "contextmenu"]) addEventListener(type, (e) => { if (e.clientX || e.clientY) click = { x: e.clientX, y: e.clientY, at: Date.now() }; }, true);
  addEventListener("keydown", (e) => { if (!["Control", "Shift", "Alt", "Meta"].includes(e.key)) click = null; }, true);
  function source() {
    if (click) return Date.now() - click.at < 5000 ? click : null;
    const a = document.activeElement, r = a && a !== document.body && a.getBoundingClientRect();
    return r && r.width && r.width < 600 ? { x: r.left + r.width / 2, y: r.top + r.height / 2 } : null;
  }
  // The point of a surface nearest to where it was asked for.
  function corner(r) {
    const p = source(), within = (v, most) => Math.round(Math.max(0, Math.min(most, v))) + "px";
    return p ? within(p.x - r.left, r.width) + " " + within(p.y - r.top, r.height) : "50% 0";
  }

  // The kinds of surfaces: how long they take to arrive (`ms`) and to leave
  // (`away`), and where they come from. `k` is 1 for arriving and less for
  // leaving, which goes a shorter way. What `grows` does so out of the point
  // it was asked for at.
  const KINDS = {
    menu: { ms: 220, away: 120, grows: true, from: (r, k) => ({ transform: `scale(${1 - .1 * k})` }) },
    card: { ms: 220, away: 110, from: (r, k) => ({ transform: `translateY(${8 * k}px) scale(${1 - .03 * k})` }) },
    dialog: { ms: 300, away: 140, from: (r, k) => ({ transform: `translateY(${18 * k}px) scale(${1 - .06 * k})` }) },
    side: { ms: 380, away: 200, from: (r, k) => {
      // As wide as the screen (phones): it comes in whole, like a page.
      if (r.width > innerWidth * .9) return { transform: `translateX(${innerWidth}px)`, solid: true };
      return { transform: `translateX(${(r.left + r.width / 2 > innerWidth / 2 ? 1 : -1) * 90 * k}px)` };
    } },
    veil: { ms: 260, away: 180 },
    full: { ms: 320, away: 170, grows: true, from: (r, k) => ({ transform: `scale(${1 - .08 * k})` }) },
    // A sheet that fills the pane it is written into.
    sheet: { ms: 320, away: 170, fills: true, from: (r, k) => ({ transform: `translateY(${-10 * k}px) scale(${1 - .035 * k})` }) },
    note: { ms: 380, away: 180, ease: POP, from: (r, k) => ({ transform: `translateY(${(r.top + r.height / 2 > innerHeight / 2 ? 24 : -24) * k}px) scale(${1 - .05 * k})` }) },
  };
  const kinds = new Map(), inside = new Map(), born = new WeakMap(), rolled = new WeakMap();
  const kindOf = (n) => {
    if (n.nodeType !== 1 || n.hasAttribute("data-ghost")) return "";
    if (n.id && kinds.has("#" + n.id)) return kinds.get("#" + n.id);
    for (const c of n.classList) if (kinds.has("." + c)) return kinds.get("." + c);
    return "";
  };
  // A surface that is placed with a transform of its own keeps it.
  const own = (el) => { const t = getComputedStyle(el).transform; return t === "none" ? "" : t + " "; };
  const run = (el, steps, o) => el.animate(steps, Object.assign({ easing: ARRIVE, fill: "backwards" }, o));
  // A dialog that brings its own shade is one element in the other: the shade
  // fades, the dialog in it moves.
  const inner = (el) => { for (const [name, sel] of inside) if (el.matches(name)) return el.querySelector(sel); return null; };

  function arrive(el, kind) {
    const k = KINDS[kind], r = el.getBoundingClientRect();
    if (!r.width || !r.height) return;
    const at = k.from ? k.from(r, 1) : {}, hold = k.grows ? { transformOrigin: corner(r) } : {};
    born.set(el, { at: performance.now(), hold, r });
    if (!at.solid) run(el, [{ opacity: 0, offset: 0 }], { duration: k.ms * .7, easing: "ease-out" });
    if (at.transform) run(el, [{ transform: own(el) + at.transform, offset: 0, ...hold }, { offset: 1, ...hold }], { duration: k.ms, easing: k.ease || ARRIVE });
    const card = inner(el);
    if (card) arrive(card, "dialog");
  }
  function depart(el, kind, hold) {
    const k = KINDS[kind], to = k.from ? k.from(el.getBoundingClientRect(), .5) : {};
    if (!to.solid) run(el, [{ opacity: 0, offset: 1 }], { duration: k.away, easing: "ease-in", fill: "forwards" });
    if (to.transform) run(el, [{ offset: 0, ...hold }, { transform: own(el) + to.transform, offset: 1, ...hold }], { duration: k.away, easing: LEAVE, fill: "forwards" });
  }

  // What is left of a surface for the moment it takes to leave: a copy that
  // can't be clicked, found by its id, heard or read out. (Surfaces are
  // therefore styled by class, not by id.)
  addEventListener("scroll", (e) => { if (e.target.nodeType === 1) rolled.set(e.target, [e.target.scrollLeft, e.target.scrollTop]); }, { capture: true, passive: true });
  function copy(node) {
    const ghost = node.cloneNode(true), was = [node, ...node.getElementsByTagName("*")], back = [];
    [ghost, ...ghost.getElementsByTagName("*")].forEach((e, i) => {
      const o = was[i], at = rolled.get(o);
      if (at) back.push([e, at]);
      if (e.id && !e.closest("svg")) e.removeAttribute("id");
      if (e.hasAttribute("name")) e.removeAttribute("name");
      if (e.hasAttribute("autofocus")) e.removeAttribute("autofocus");
      if (e.type === "password") e.value = "";
      if (e.localName === "canvas") { try { e.getContext("2d").drawImage(o, 0, 0); } catch (x) { /* it stays empty */ } }
      else if (/^(iframe|object|embed|audio|video)$/.test(e.localName)) {
        const blank = document.createElement("div");
        blank.className = e.className; blank.style.cssText = e.style.cssText;
        if (e.localName === "audio") blank.style.display = "none";
        e.replaceWith(blank);
      }
    });
    ghost.setAttribute("data-ghost", ""); ghost.setAttribute("aria-hidden", "true"); ghost.inert = true;
    return { ghost, back };
  }
  const layers = new Map();
  function leave(node, parent, next, kind) {
    const b = born.get(node) || { at: -1e9, hold: {} };
    // Gone before anybody could see it, or too much to copy.
    if (performance.now() - b.at < 60 || node.getElementsByTagName("*").length > 2500) return;
    // The page asks some containers whether they are empty (is a dialog
    // open?): what leaves those goes on in a layer of its own beneath.
    let layer = layers.get(parent);
    if (layer === null) {
      layer = document.createElement("div");
      layer.className = "ghosts"; layer.setAttribute("aria-hidden", "true");
      parent.before(layer); layers.set(parent, layer);
    }
    const fills = KINDS[kind].fills, home = fills ? document.body : layer || parent;
    if (!home.isConnected || fills && !parent.isConnected) return;
    const { ghost, back } = copy(node);
    ghost.classList.remove("hidden");
    if (fills) {
      const r = parent.getBoundingClientRect();
      ghost.style.cssText += `;position:fixed;margin:0;box-sizing:border-box;left:${r.left}px;top:${r.top}px;width:${r.width}px;height:${r.height}px;overflow:hidden`;
    }
    // Behind the original, if that is still there: who looks for it finds it first.
    home.insertBefore(ghost, layer ? null : node.parentNode === home ? node.nextSibling : next && next.parentNode === home ? next : null);
    // It took room in the page, which has closed up by now: it leaves on top.
    if (!/fixed|absolute/.test(getComputedStyle(ghost).position)) {
      if (!b.r) return ghost.remove();
      document.body.append(ghost);
      ghost.style.cssText += `;position:fixed;margin:0;box-sizing:border-box;left:${b.r.left}px;top:${b.r.top}px;width:${b.r.width}px;height:${b.r.height}px`;
    }
    for (const [e, [x, y]] of back) { e.scrollLeft = x; e.scrollTop = y; }
    depart(ghost, kind, b.hold);
    const card = inner(ghost);
    if (card) depart(card, "dialog", {});
    setTimeout(() => ghost.remove(), KINDS[kind].away);
  }

  // ---- lists
  // { box, row, key, show }: the container, its rows, the data attribute (or
  // function) that names a row, and what the list shows (a folder, a search):
  // other content comes in row by row, the same content moves. More: `grid`
  // (tiles), `from` (where a new row comes from), `quiet` (other content just
  // stands there), `rolls` (it scrolls by itself: what that moves glides too),
  // `whole` (its rows are in a scroller of their own: all count as seen),
  // `sizes` (rows grow and shrink, like the pictures of a call).
  const lists = [], marks = [], frames = [], counts = [];
  const LONGEST = 1200;
  // What was dragged and where it was let go: it goes on from there.
  let held = null;
  addEventListener("dragstart", (e) => { const r = e.target.nodeType === 1 && e.target.getBoundingClientRect(); held = r ? { el: e.target, x: e.clientX - r.left, y: e.clientY - r.top } : null; }, true);
  addEventListener("drop", (e) => { if (held) held.to = { x: e.clientX - held.x, y: e.clientY - held.y, at: Date.now() }; }, true);
  // From another place and size to where something is now.
  const stretch = (dx, dy, sx, sy) => [{ transform: `translate(${dx}px, ${dy}px) scale(${sx}, ${sy})`, transformOrigin: "0 0", offset: 0 }, { transformOrigin: "0 0", offset: 1 }];
  // Settings that may depend on what is shown.
  const said = (v, ...a) => typeof v === "function" ? v(...a) : v;
  // Places in the page as laid out, not as shown: movement that is still
  // going on and scrolling don't count.
  function ruler(box) {
    const seen = new Map([[box, [0, 0, true]]]);
    const at = (el) => {
      let p = el ? seen.get(el) : [0, 0, false];
      if (!p) { const q = at(el.offsetParent); seen.set(el, p = [q[0] + el.offsetLeft, q[1] + el.offsetTop, q[2]]); }
      return p;
    };
    let base = null;
    return (el) => {
      const p = at(el.offsetParent), x = p[0] + el.offsetLeft, y = p[1] + el.offsetTop;
      if (p[2]) return [x, y];
      // The box isn't positioned: both are measured from the same ancestor.
      if (!base) { base = [0, 0]; for (let n = box; n; n = n.offsetParent) { base[0] += n.offsetLeft; base[1] += n.offsetTop; } }
      return [x - base[0], y - base[1]];
    };
  }
  function measure(L, box) {
    const rows = box.querySelectorAll(L.row), at = new Map();
    if (rows.length > LONGEST) return null;
    const place = ruler(box);
    for (const el of rows) {
      if (el.hasAttribute("data-ghost")) continue;
      const key = typeof L.key === "function" ? L.key(el) : el.dataset[L.key];
      if (key == null || at.has(key) || !el.offsetParent) continue;
      const [x, y] = place(el);
      at.set(key, { el, x, y, w: el.offsetWidth, h: el.offsetHeight });
    }
    return at;
  }
  // What of the box can be seen on the screen.
  function sight(box) {
    let t = 0, b = innerHeight;
    for (let n = box; n && n !== document.body; n = n.parentElement) {
      if (n === box || /auto|scroll|hidden|clip/.test(getComputedStyle(n).overflowY)) { const r = n.getBoundingClientRect(); t = Math.max(t, r.top); b = Math.min(b, r.bottom); }
    }
    return { t, b };
  }
  function settleList(L, box, moves) {
    if (box.hasAttribute("data-stale")) return;
    const was = L.at, now = measure(L, box), show = L.show ? L.show(box) : "", same = L.shown === show, fresh = L.el !== box, grid = said(L.grid);
    const slid = L.rolls && was ? (rolled.get(L.el) || [0, L.top])[1] - box.scrollTop : 0;
    if (fresh) {
      L.el = box;
      if (L.size) L.size.disconnect();
      let first = true;
      L.size = window.ResizeObserver ? new ResizeObserver(() => { if (first) first = false; else if (box.isConnected && L.el === box) L.at = measure(L, box); }) : null;
      if (L.size) L.size.observe(box);
    }
    // Drawn anew, its rows are still on their way.
    if (fresh && same && was && now && !now.size) return;
    L.at = now; L.shown = show; L.top = box.scrollTop;
    if (!now || same && !was || !now.size && !(same && was.size)) return;
    const free = L.sizes || L.whole, eye = sight(box), top = box.getBoundingClientRect().top - (/auto|scroll/.test(getComputedStyle(box).overflowY) ? box.scrollTop : 0);
    const seen = (p) => { const y = top + p.y; return free || y + p.h > eye.t && y < eye.b; };
    const from = (p, usual) => L.from ? L.from(p.el) : { transform: usual };
    // Row after row, as far as can be seen.
    let i = 0;
    const enter = (p, usual, wait) => { if (seen(p) && i < 60) moves.push([p.el, [{ opacity: 0, ...from(p, usual), offset: 0 }], { duration: 260, delay: wait + Math.min(i++, 16) * (grid ? 14 : 18) }]); };
    if (!same || !was.size) {
      if (!L.quiet) for (const p of now.values()) enter(p, grid ? "scale(.96)" : "translateY(-8px)", 0);
      return;
    }
    const came = [], stay = [];
    for (const [key, p] of now) (was.has(key) ? stay : came).push([key, p]);
    let moved = false;
    const far = (d, most) => Math.sign(d) * Math.min(Math.abs(d), most);
    for (const [key, p] of stay) {
      const o = was.get(key), drag = held && held.to && Date.now() - held.to.at < 3000 && o.el.contains(held.el);
      if (L.sizes) {
        if (Math.abs(o.x - p.x) + Math.abs(o.y - p.y) + Math.abs(o.w - p.w) + Math.abs(o.h - p.h) < 2 || !p.w || !p.h) continue;
        moves.push([p.el, stretch(o.x - p.x, o.y - p.y, o.w / p.w, o.h / p.h), { duration: 340, easing: MOVE }]);
        continue;
      }
      let dx = far(o.x - p.x, 480), dy = far(o.y - p.y - slid, 240);
      if (drag) { const r = p.el.getBoundingClientRect(); dx = held.to.x - r.left; dy = held.to.y - r.top; held = null; }
      // Still in the hand: it is where the pointer put it.
      else if (o.el.classList.contains("dragging") || p.el.classList.contains("dragging")) continue;
      if (Math.abs(dx) < 1 && Math.abs(dy) < 1 || !seen(p) && !seen(o)) continue;
      moves.push([p.el, [{ transform: `translate(${dx}px, ${dy}px)`, offset: 0 }], { duration: 280, easing: MOVE }]);
      moved = true;
    }
    for (const [, p] of came) enter(p, grid ? "scale(.9)" : "translateY(-6px) scale(.985)", moved && !L.from ? 60 : 0);
    // What went fades where it was, while the others close the gap.
    const went = [];
    for (const [key, o] of was) if (!now.has(key) && !o.el.isConnected && o.el.localName !== "tr" && seen(o)) went.push(o);
    if (!went.length || went.length > 12 || getComputedStyle(box).position === "static") return;
    for (const o of went) {
      const { ghost } = copy(o.el);
      for (const a of [...ghost.attributes]) if (a.name.startsWith("data-") && a.name !== "data-ghost") ghost.removeAttribute(a.name);
      ghost.style.cssText += `;position:absolute;margin:0;left:0;top:0;width:${o.w}px;height:${o.h}px;box-sizing:border-box`;
      box.append(ghost);
      const p = ruler(box)(ghost);
      ghost.style.left = o.x - p[0] + "px"; ghost.style.top = o.y - p[1] + "px";
      moves.push([ghost, [{ opacity: 0, transform: grid ? "scale(.9)" : "translateX(-14px)", offset: 1 }], { duration: 160, easing: "ease-out", fill: "forwards" }]);
      setTimeout(() => ghost.remove(), 160);
    }
  }

  // ---- marks
  // { box, on, parts, show }: the sign beside or below the chosen entry of a
  // navigation or a row of tabs, or the pane behind it, glides from the old
  // entry to the new one (`parts` are the pseudo-elements that draw them).
  // Entries drawn anew with the same `show` count as the same row of tabs.
  function settleMark(M, box, moves) {
    const el = box.querySelector(M.on), show = M.show ? M.show(box) : "", was = M.shown === show || M.el === box ? M.at : null;
    M.el = box; M.shown = show; M.at = null;
    if (!el || !el.offsetParent) return;
    const [x, y] = ruler(box)(el), now = M.at = { x, y, w: el.offsetWidth, h: el.offsetHeight };
    if (!was || Math.abs(was.x - x) < 1 && Math.abs(was.y - y) < 1) return;
    const down = Math.abs(was.y - y) >= Math.abs(was.x - x), way = down ? was.y - y : was.x - x;
    const move = (steps, ms) => { for (const part of M.parts) moves.push([el, steps, { duration: ms, easing: MOVE, pseudoElement: part }]); };
    if (Math.abs(way) > 520) return move([{ transform: down ? "scaleY(0)" : "scaleX(0)", offset: 0 }], 240);
    // On its way it stretches a little.
    const long = 1 + Math.min(1, Math.abs(way) / (down ? now.h : now.w) * .3), sx = was.w / now.w, sy = was.h / now.h;
    const dx = was.x - x + (was.w - now.w) / 2, dy = was.y - y + (was.h - now.h) / 2;
    move([
      { transform: `translate(${dx}px, ${dy}px) scale(${sx}, ${sy})`, offset: 0 },
      { transform: `translate(${dx * .4}px, ${dy * .4}px) scale(${down ? 1 : (1 + sx) / 2 * long}, ${down ? (1 + sy) / 2 * long : 1})`, offset: .4 },
      { transform: "none", offset: 1 }], 300);
  }

  // ---- frames
  // { box, show, parts, way, dist, from, step }: a part of the page whose content is
  // replaced when something else is shown (`show` names it; nothing with
  // null). `way` says where the new content comes from: -1 and 1 for the one
  // before and the one after, else it comes closer. `parts` are what moves
  // (else the box's children, or the box itself with `whole`). `quiet`: not
  // the first time. `steps`: movement of its own. A box with `data-stale`
  // still holds what it showed before.
  function settleFrame(F, box, moves) {
    if (!box.firstElementChild || box.hasAttribute("data-stale") || box.firstElementChild.hasAttribute("data-away")) return;
    const show = F.show(box), was = F.shown;
    F.shown = show; F.el = box;
    if (was === show || show === null || was === undefined && F.quiet) return;
    const way = F.way && was != null ? F.way(show, was) : 0, parts = said(F.parts, show), step = said(F.step) || 0;
    let i = 0;
    for (const el of F.whole ? [box] : parts ? box.querySelectorAll(parts) : box.children) {
      if (el.hasAttribute("data-ghost")) continue;
      moves.push([el, F.steps || [{ opacity: 0, transform: way ? `translateX(${way * (F.dist || 28)}px)` : said(F.from, show) || "scale(.985)", offset: 0 }], { duration: F.ms || 260, delay: Math.min(i++, F.most || 6) * step }]);
    }
  }

  // ---- counts
  // { box, item, key, num, val, steps, shake }: a number beside something
  // (unread mail) or a small sign (`val` reads it: a tick) pops up when it
  // changes, or moves as `steps` say. With `shake` (a part of the box) that
  // one shakes its head instead: the sign-in was refused.
  const NO = [0, -9, 7, -5, 3, 0].map((x) => ({ transform: `translateX(${x}px)` }));
  function settleCount(C, box, moves) {
    const now = new Map(), was = C.at;
    for (const it of C.item ? box.querySelectorAll(C.item) : [box]) {
      const n = it.querySelector(C.num), text = n && n.offsetParent ? String(C.val ? C.val(n) : n.textContent.trim()) : "", key = C.key ? it.dataset[C.key] : "";
      now.set(key, text);
      if (!was || !was.has(key) || !text || was.get(key) === text) continue;
      moves.push(C.shake ? [box.querySelector(C.shake), NO, { duration: 420, easing: "ease-in-out" }] : [n, C.steps || [{ transform: "scale(.4)", offset: 0 }], { duration: 320, easing: C.steps ? ARRIVE : POP }]);
    }
    C.at = now; C.el = box;
  }

  // ---- the watcher
  // Everything the page did since the last picture on the screen is looked at
  // once, right before the next one.
  let queue = [], due = 0, dozed = false;
  const watched = [[lists, settleList], [marks, settleMark], [frames, settleFrame], [counts, settleCount]];
  function settle() {
    due = 0;
    const recs = queue; queue = [];
    const move = able(), gone = [], come = new Set(), hid = [], touched = new Set(), first = new Set();
    for (const r of recs) {
      touched.add(r.target);
      if (!move || r.target.nodeType === 1 && r.target.closest("[data-ghost]")) continue;
      if (r.type === "attributes") {
        // Surfaces that stay in the page are shown and hidden by a class.
        const el = r.target, kind = kindOf(el);
        if (!kind || first.has(el)) continue;
        first.add(el);
        const is = el.classList.contains("hidden"), was = (r.oldValue || "").split(/\s+/).includes("hidden");
        if (is && !was) hid.push(el); else if (was && !is) come.add(el);
        continue;
      }
      for (const n of r.removedNodes) if (!n.isConnected && kindOf(n)) gone.push([n, r.target, r.nextSibling, kindOf(n)]);
      for (const n of r.addedNodes) if (n.isConnected && kindOf(n)) come.add(n);
    }
    // The same kind of surface went and came in the same place: drawn again.
    const spot = (n, kind) => kind === "menu" || kind === "card" ? [kind, n.id, n.className, n.style.top, n.style.left].join() : kind === "note" ? "" : kind;
    for (const [n, parent, next, kind] of gone) {
      const s = spot(n, kind), again = s && [...come].find((c) => kindOf(c) === kind && spot(c, kind) === s);
      if (again) { come.delete(again); born.set(again, born.get(n) || { at: -1e9, hold: {} }); } else leave(n, parent, next, kind);
    }
    for (const el of hid) if (el.isConnected) leave(el, el.parentNode, null, kindOf(el));
    for (const n of come) if (n.isConnected && !n.classList.contains("hidden")) arrive(n, kindOf(n));
    // Lists, marks and the like that something happened in. What happened
    // while nobody looked is only taken note of.
    const near = new Set(), moves = [];
    for (let n of touched) for (; n && !near.has(n); n = n.parentNode) near.add(n);
    for (const [all, how] of watched) for (const w of all) {
      const box = document.querySelector(w.box);
      if (box && (box !== w.el || dozed || near.has(box) || w.sizes && [...touched].some((n) => n !== document.body && n.contains(box)))) how(w, box, moves);
    }
    // Everything is measured; now it may move. What comes in two ways (a list
    // in a page that opens) comes in once.
    const coming = new Set();
    if (move && !dozed) for (const [el, steps, o] of moves) {
      if (steps[0].opacity === 0 && steps[0].offset === 0) { if (coming.has(el)) continue; coming.add(el); }
      run(el, steps, o);
    } else for (const [el] of moves) if (el.hasAttribute("data-ghost")) el.remove();
    dozed = false;
  }
  function watch(o) {
    for (const [kind, names] of Object.entries(o.surfaces || {})) for (const n of names) kinds.set(n, kind);
    for (const [name, sel] of Object.entries(o.inside || {})) inside.set(name, sel);
    for (const sel of o.layers || []) { const el = document.querySelector(sel); if (el) layers.set(el, null); }
    lists.push(...o.lists || []); marks.push(...o.marks || []); frames.push(...o.frames || []); counts.push(...o.counts || []);
    new MutationObserver((recs) => {
      if (document.hidden) { queue = []; dozed = true; return; }
      queue.push(...recs);
      // Movement is never worth an error in the page.
      if (!due) due = requestAnimationFrame(() => { try { settle(); } catch (e) { console.warn("motion:", e); } });
    }).observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ["class"], attributeOldValue: true });
  }
  // Something that got another place and size at once goes there from where it
  // was (`r`, its rectangle before).
  function resize(el, r) {
    const now = el.getBoundingClientRect();
    if (able() && r.width && now.width) run(el, stretch(r.left - now.left, r.top - now.top, r.width / now.width, r.height / now.height), { duration: 340, easing: MOVE });
  }
  // The page around a box changes at once (a side bar comes or goes), while
  // what the box is to show is still on its way from the server. What it holds
  // doesn't jump aside with the rest: it stays where it stood and fades. The
  // next content replaces it; if none comes, it is shown again. `bar`: a side
  // bar that goes with it (a copy of it fades, itself it is hidden at once).
  function recede(box, bar) {
    const kids = [...box.children], b = bar && able() && bar.getBoundingClientRect();
    if (b && b.width && getComputedStyle(bar).position !== "fixed") {
      const { ghost, back } = copy(bar), look = getComputedStyle(bar);
      ghost.style.cssText = `position:fixed;box-sizing:border-box;overflow:hidden;isolation:isolate;display:${look.display};flex-direction:${look.flexDirection};gap:${look.gap};padding:${look.padding};left:${b.left}px;top:${b.top}px;width:${b.width}px;height:${b.height}px`;
      document.body.append(ghost);
      for (const [e, [x, y]] of back) { e.scrollLeft = x; e.scrollTop = y; }
      run(ghost, [{ opacity: 0, offset: 1 }], { duration: 140, easing: "ease-out", fill: "forwards" });
      setTimeout(() => ghost.remove(), 140);
    }
    if (!able() || !kids.length || kids[0].hasAttribute("data-away")) return;
    const look = getComputedStyle(box), pane = document.createElement("div"), v = box.getBoundingClientRect();
    const at = [v, ...kids.map((e) => e.getBoundingClientRect())], was = kids.map((e) => [e.style.cssText, e.inert]);
    pane.style.cssText = `background:${look.backgroundImage} ${look.backgroundColor};box-shadow:${look.boxShadow};border-radius:${look.borderRadius}`;
    box.prepend(pane);
    const fades = [pane, ...kids].map((e, i) => {
      const r = at[i], over = [v.top - r.top, r.right - v.right, r.bottom - v.bottom, v.left - r.left].map((d) => Math.max(0, d));
      e.setAttribute("data-away", ""); e.inert = true;
      e.style.cssText += `;position:fixed;margin:0;box-sizing:border-box;left:${r.left}px;top:${r.top}px;width:${r.width}px;height:${r.height}px;max-width:none` + (over.some((d) => d > 1) ? `;clip-path:inset(${over.map((d) => d + "px").join(" ")})` : "");
      return run(e, [{ opacity: 0, offset: 1 }], { duration: 140, easing: "ease-out", fill: "forwards" });
    });
    setTimeout(() => {
      if (!pane.isConnected) return;
      pane.remove(); for (const f of fades) f.cancel();
      kids.forEach((e, i) => { e.removeAttribute("data-away"); [e.style.cssText, e.inert] = was[i]; });
    }, 5000);
  }
  // The whole page fades from one look to another (theme, accent colour).
  // One that comes before the last has ended ends that one at once; its change is made all the same.
  function fade(change) { if (able() && document.startViewTransition) document.startViewTransition(change).ready.catch(() => {}); else change(); }
  return { watch, able, run, resize, recede, fade, ARRIVE, LEAVE, MOVE, POP };
})();
