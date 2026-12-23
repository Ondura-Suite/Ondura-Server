#!/usr/bin/env node
// Tests parts of the web app's editors, which are all in its one page:
// `node scripts/web-editors-test.cjs`. No dependencies.
//
// Next to ordinary formulas it works out prepared tables, as someone could
// send them: they may show an error, but the browser tab must not hang. And
// lines of presentations, PDFs and boards with odd values, as another editor
// could write them, are drawn: what is wrong is left out, the rest is shown.
// The searches in text from elsewhere find what they should, in one pass.
const fs = require("fs"), path = require("path"), vm = require("vm"), { Worker, isMainThread } = require("worker_threads");

if (isMainThread) {
  setTimeout(() => { console.error("still not done after four minutes"); process.exit(1); }, 240000);
  // With as little stack as a browser gives a page.
  new Worker(__filename, { resourceLimits: { stackSizeMb: 1 } }).on("exit", (code) => process.exit(code)).on("error", (e) => { console.error(e); process.exit(1); });
  return;
}

const page = fs.readFileSync(path.join(__dirname, "../crates/server/src/webmail/index.html"), "utf8");
const cut = (from, to, after) => {
  const a = page.indexOf(from, after ? page.indexOf(after) : 0), b = page.indexOf(to, a);
  if (a < 0 || b < 0) throw new Error(`not found in the page: ${from}`);
  return page.slice(a, b);
};
const code = [
  cut("const DOC_TEXT = new Set(", "// Text from elsewhere is searched in one pass."),
  cut("const shEsc = ", "const SH_ROW_H = "),
  cut("function chartPicture(", "function isSheetItem("),
].join("\n");
const web = vm.runInNewContext(`(() => { const locale = () => "en-US", decComma = () => false, t = (k) => k;\n${code}\nreturn { shParse, shCalc, shFormat, shPattern, chartPicture }; })()`, { performance, console });

let failed = 0;
const check = (what, got, want) => { if (JSON.stringify(got) !== JSON.stringify(want)) { failed++; console.error(`${what}: ${JSON.stringify(got)} instead of ${JSON.stringify(want)}`); } };
const show = (v) => v && typeof v === "object" ? v.e : typeof v === "number" ? +v.toPrecision(12) : v;
// The value of a cell in a sheet of { A1: "text or =formula", ... } and further lines of the document.
const sheet = (cells, lines = []) => {
  const book = web.shParse(["S\t1\tData", ...lines, ...Object.entries(cells).map(([k, v]) => `C\t1\t${k}\t${v}`)].join("\n") + "\n"), calc = web.shCalc(book), s = book.sheets[0];
  return (ref) => { const m = /^([A-Z]+)(\d+)$/.exec(ref); return show(calc.value(s, +m[2] - 1, [...m[1]].reduce((n, ch) => n * 26 + ch.charCodeAt(0) - 64, 0) - 1)); };
};
const within = (what, seconds, run) => { const t = performance.now(); run(); const s = (performance.now() - t) / 1000; if (s > seconds) { failed++; console.error(`${what} took ${s.toFixed(1)} s`); } };

// ---- ordinary formulas
const data = {};
"Anna Bernd Clara Dirk Emma Finn".split(" ").forEach((n, i) => { data[`A${i + 1}`] = n; data[`B${i + 1}`] = String([4, 8, 15, 16, 23, 42][i]); });
Object.assign(data, { C1: "a*b", C2: "axxb", C3: "=1/0" });
const formulas = {
  "SUM(B1:B6)": 108, "SUM(B:B)": 108, "AVERAGE(B1:B6)": 18, "MIN(B1:B6)": 4, "MAX(B:B)": 42, "MEDIAN(B1:B6)": 15.5, "LARGE(B1:B6,2)": 23, "SMALL(B1:B6,2)": 8,
  "COUNT(A1:B6)": 6, "COUNTA(A1:B6)": 12, "COUNTBLANK(A1:B8)": 4, 'COUNTIF(A1:A6,"*a")': 3, 'COUNTIF(A1:A6,"?i*")': 2, 'COUNTIF(C1:C2,"a~*b")': 1, 'COUNTIF(B1:B6,">15")': 3,
  'SUMIF(A1:A6,"*n*",B1:B6)': 54, 'SUMIFS(B1:B6,B1:B6,">4",A1:A6,"?i*")': 58, 'MAXIFS(B1:B6,B1:B6,"<20")': 16, "SUMPRODUCT((B1:B6>10)*B1:B6)": 96,
  'VLOOKUP("clara",A1:B6,2,FALSE)': 15, "VLOOKUP(\"Cz\",A1:B6,2)": 15, 'MATCH("Emma",A1:A6,0)': 5, 'XLOOKUP("nobody",A1:A6,B1:B6,"-")': "-", "INDEX(A1:B6,4,1)": "Dirk", "RANK(B3,B1:B6)": 4,
  "ROWS(A:A)": 1048576, "COLUMNS(B:D)": 3, "IFERROR(C3,7)": 7, "ISERROR(C3)": true, 'TEXTJOIN("-",TRUE,A1:A3)': "Anna-Bernd-Clara", 'SUBSTITUTE("aXbX","X","")': "ab", 'SUBSTITUTE("ab","","x")': "ab",
  "NETWORKDAYS(45000,45010)": 8, "WORKDAY(45000,10)": 45014, "YEAR(45000)": 2023, "Twice*3": 12, "Data!B2": 8, '"a"&1': "a1", "XFD1048576": 0, "XFE1": "#NAME?", "A1048577": "#NAME?", "A0": "#NAME?",
};
Object.keys(formulas).forEach((f, i) => { data[`J${i + 1}`] = "=" + f; });
const value = sheet(data, ["D\ttwo\t2", "D\tTwice\ttwo*2"]);
Object.entries(formulas).forEach(([f, want], i) => check("=" + f, value(`J${i + 1}`), want));
check("number format", web.shFormat(1234.5, "#,##0.00"), "1,234.50");
check("date format", [web.shFormat(45000, "dd.mm.yyyy"), web.shFormat(1e99, "dd.mm.yyyy")], ["15.03.2023", "#####"]);

// ---- prepared tables: [cells, lines of the document, { cell: value }]
const rows = (n, make) => Object.assign({}, ...Array.from({ length: n }, (_, i) => make(i + 1)));
const prepared = {
  "a day no calendar has": [{ A1: "=NETWORKDAYS(1E17,1E17)", A2: "=WORKDAY(1E17,5)" }, [], { A1: "#NUM!", A2: "#NUM!" }],
  "names made of names": [{ A1: "=n0" + "_" }, [...Array.from({ length: 12 }, (_, i) => `D\tn${i}_\t${Array(200).fill(`n${i + 1}_`).join("+")}`), "D\tn12_\t1"], { A1: "#NAME?" }],
  "a long chain": [rows(50000, (i) => ({ [`A${i}`]: i < 50000 ? `=A${i + 1}+1` : "1" })), [], { A1: 50000 }],
  "a chain that catches errors": [rows(20000, (i) => ({ [`A${i}`]: i < 20000 ? `=IFERROR(SUM(A${i + 1}:B${i + 1},1),0)` : "1" })), [], { A1: 20000 }],
  "a circle": [rows(20000, (i) => ({ [`A${i}`]: `=A${(i % 20000) + 1}+1` })), [], { A1: "#CIRC!" }],
  "text that doubles": [rows(60, (i) => ({ [`A${i}`]: i > 1 ? `=A${i - 1}&A${i - 1}` : '=REPT("x",10000)' })), [], { A60: "#VALUE!" }],
  "many asterisks": [{ A1: "a".repeat(30000), B1: `=COUNTIF(A1:A9,"${"*a".repeat(100)}*b")` }, [], { B1: 0 }],
  "the whole sheet": [{ XFD1048576: "1", ...rows(40, (i) => ({ [`A${i}`]: `=SUM(B${i}:XFD1048576)` })) }, [], {}],
  "whole columns with one cell at the end": [{ H1048576: "1", A1: "=SUM(C:H)", A2: "=COUNTIF(H:H,1)" }, [], { A1: 1, A2: 1 }],
  "an array formula over the sheet": [{ XFD1048576: "1", A1: "=B1:C1048576+1\tar=A1:XFD1048576" }, [], {}],
  "endless brackets": [{ A1: "=" + "(".repeat(30000) + "1" + ")".repeat(30000), A2: "=" + "-".repeat(30000) + "1", A3: "=A1+1", A4: "=" + Array(4000).fill("1").join("+") }, [], { A1: "#VALUE!", A2: "#VALUE!", A4: 4000 }],
  "very many digits": [{ A1: `=TEXT(1.5,"0.${"0".repeat(200)}")`, A2: `=TEXT(1.5,"0.${"0".repeat(200)}E+0")` }, [], {}],
};
for (const [what, [cells, lines, want]] of Object.entries(prepared)) within(what, 60, () => { const v = sheet(cells, lines); for (const r of new Set([...Object.keys(want), "A1", "A2"])) { const got = v(r); if (r in want) check(`${what}, ${r}`, got, want[r]); } });

// ---- charts
const chart = (vals, kind = "line") => web.chartPicture({ kind }, [], [{ name: "s", vals }], 400, 300);
within("charts", 60, () => {
  for (const kind of ["line", "col", "bar", "area", "scatter", "pie"]) for (const vals of [[1e-300, 2e-300], [5e-324], [1e300, -1e300], [NaN, "x", Infinity], [], Array(300000).fill(1)]) { const svg = chart(vals, kind); if (svg.length > 5e6 || /NaN|Infinity/.test(svg)) { failed++; console.error(`${kind} chart of ${vals.length} values: ${svg.length} characters`); } }
});

// ---- lines with odd values
const drawn = vm.runInNewContext(`(() => {
  const t = (k) => k, icon = () => "", offPath = (p) => p, info = { item: 1 }, W = true, r1 = (x) => Math.round(x * 10) / 10, P = { lines: [], scale: 1, colors: {} };
  ${cut("const DOC_TEXT = new Set(", "// Text from elsewhere is searched in one pass.")}
  ${cut("const MATH_SYM = ", "const mathEnc = ")}
  ${cut("function chartPicture(", "function isSheetItem(")}
  ${cut("const PS_AN = ", "// The points of a motion path")}
  ${cut("const PS_KINDS = ", "async function openSlides(")}
  ${cut("const PD_KINDS = ", "async function openPdf(")}
  ${cut("const WB_KIND = ", "const WB_NOTES = ")}
  const slide = (() => { ${cut("const lvlOf = ", "// Morph: elements found", "async function openSlides(")} return (v) => elemHtml(v, 1, { prompts: true }); })();
  const pdf = (() => { ${cut("const box = (p) =>", "function fitScale()", "async function openPdf(")} ${cut("const X = (p, x) =>", "// A pointer event", "async function openPdf(")} ${cut("function annBox(", "function drawOverlay(", "async function openPdf(")} const sheet = { o: 0, b: [0, 0, 595, 842] }; return (tag, v) => tag === "P" ? String(box(v).w + rot(v)) : tag === "A" ? annSvg(v, sheet) + annHtml(v, sheet) + JSON.stringify(annBox(v, sheet)) : ""; })();
  const board = (() => { ${cut("const svgEsc = ", "function draw()", "async function openBoard(")} ${cut("function moved(", "svg.addEventListener", "async function openBoard(")} return (v) => shape("a", v) + shape("a", moved(v, 1, 1)); })();
  const line = (raw) => { const tag = raw[0]; if (tag === "I") { const v = WB_KIND(docSafe(JSON.parse(raw.slice(2)))); return v ? board(v) : ""; } if ("PA".includes(tag)) { const l = pdLine(raw); return l ? pdf(tag, l.v) : ""; } const l = psLine(raw); return l ? slide(l.v) : ""; };
  return { line, kinds: (raw) => JSON.stringify("PAV".includes(raw[0]) ? pdLine(raw).v : psLine(raw).v), mathMl };
})()`, { console });
const run = (t) => ({ paras: [{ a: "c", lvl: 1, bu: "1.", ls: 1.5, sb: 6, sa: 6, runs: [{ t, b: true, sz: 18, c: "#ff0000", f: "Calibri", hl: "#ffff00", bl: 30, sp: 1, cap: "all" }] }] }), look = { sz: [18, 16], a: ["l", "c"], bu: ["", "•"], c: "#000000", f: "Calibri", anchor: "ctr", ins: [7, 3, 7, 3] }, at = { x: 10, y: 20, w: 300, h: 100 };
const lines = [
  ["E", { id: "e1", s: "s1", k: "sp", ...at, rot: 5, fh: true, geom: "roundRect", fill: "#4a62d2", line: "#1f2a44", lw: 1, ph: "title", va: "b", def: look, ...run("Text") }],
  ["E", { id: "e2", s: "s1", k: "obj", what: "table", ...at, def: look, tbl: { cols: [100, 200], rows: [30], cells: [[{ ...run("Cell"), fill: "#fff2cc" }, {}]] } }],
  ["E", { id: "e3", s: "s1", k: "obj", what: "chart", ...at, chart: { kind: "col", title: "T", cats: ["a", "b"], series: [{ name: "n", vals: [1, null], color: "#4472c4" }] } }],
  ["E", { id: "e4", s: "s1", k: "obj", what: "group", ...at, kids: [{ id: "k", k: "line", ...at, line: "#000000", lw: 1 }] }],
  ["P", { o: 0, r: 90, b: [0, 0, 595, 842] }], ["V", { n: "field", t: "ch", v: "a", o: [["a", "A"]], w: [{ p: 0, r: [1, 2, 3, 4], on: "Yes" }] }],
  ["A", { id: "a1", p: 0, k: "strike", q: [1, 2, 3, 4, 5, 6, 7, 8], c: "#ffd400", op: 0.5 }], ["A", { id: "a2", p: 0, k: "ink", ink: [[1, 2, 3, 4]], w: 2, c: "#000000" }],
  ["A", { id: "a3", p: 0, k: "text", r: [1, 2, 3, 4], t: "Text", fs: 12, bg: "#ffffff", c: "#000000" }], ["A", { id: "a4", p: 0, k: "note", r: [1, 2, 3, 4], t: "Text", au: "Ben" }],
  ["I", { k: "ink", p: [1, 2, 3, 4], c: "#1b1f27", w: 3 }], ["I", { k: "text", x: 1, y: 2, s: 22, c: "#1b1f27", t: "Text" }], ["I", { k: "note", ...at, c: "#ffe066", t: "Text" }], ["I", { k: "arrow", x: 1, y: 2, x2: 30, y2: 40, c: "#1b1f27", w: 3 }],
];
const odd = [null, 4294967295, -7, 1e99, "constructor", "__proto__", "", "99999", "\n".repeat(3e5), [], {}, [null], [[1]], true];
let tried = 0;
within("odd lines", 60, () => {
  for (const [tag, v] of lines) {
    if (tag !== "I") check("a line that is right stays as it is", drawn.kinds(`${tag} ${JSON.stringify(v)}`), JSON.stringify(v));
    const go = (what) => { tried++; try { drawn.line(`${tag} ${JSON.stringify(v)}`); } catch (e) { failed++; console.error(`${tag} ${v.k || ""} ${what}: ${e}`); } };
    const walk = (o, place) => { for (const k of Object.keys(o)) { const was = o[k]; for (const w of odd) { o[k] = w; go(`${place}.${k} = ${JSON.stringify(w).slice(0, 20)}`); } if (!Array.isArray(o)) { delete o[k]; go(`without ${place}.${k}`); } o[k] = was; if (was && typeof was === "object") walk(was, `${place}.${k}`); } };
    go(""); walk(v, "");
  }
  for (const f of ["1/".repeat(1e5) + "1", "(".repeat(1e5), "x^".repeat(1e5), "\\constructor \\__proto__", "∑_a^b ".repeat(5e4), "a".repeat(3e5)]) { tried++; try { drawn.mathMl(f); } catch (e) { failed++; console.error(`equation ${f.slice(0, 20)}: ${e}`); } }
});

// ---- searches in text from elsewhere
const text = vm.runInNewContext(`(() => {
  ${cut("const cutEnd = ", "const fmtDate = ")}
  ${cut("function meetLinkIn(", "let meetGuest")}
  const inFormula = (f, name, nn) => { const s = { name }; ${cut("const q = (x) => /^[A-Za-z_]", "for (const sh of S.book.sheets)", "function renameSheet(")} return renamed(f); };
  return { cutEnd, nameAddr, loadsWeb, meetLinkIn, inFormula };
})()`);
const join = `https://mail.example.com/meet/join/${"0a".repeat(16)}`;
check("the end cut off", ["Item 12", "12", "Item", ""].map((x) => text.cutEnd(x, "0123456789")), ["Item ", "", "Item", ""]);
check("name and address", ['"Ben <x> B." <ben@example.com>', "<ben@example.com>", "ben@example.com", "a <>", "a> <b"].map(text.nameAddr), [{ name: "Ben <x> B.", email: "ben@example.com" }, { name: "", email: "ben@example.com" }, null, null, null]);
check("pictures from the web", ['<img src="https://a.example/p.png">', "<td background = 'http://a.example/p'>", "<p style=\"background: url( 'https://a.example/p')\">", "<image href=https://a.example/p>"].map(text.loadsWeb), [true, true, true, true]);
check("nothing from the web", ['<img src="cid:1">', "<p>https://a.example</p>", '<img src="data:image/png;base64,AA==">'].map(text.loadsWeb), [false, false, false]);
const links = vm.runInNewContext(`(() => { ${cut("const esc = ", "// Text from elsewhere is searched")} ${cut("function mailTarget(", "// Links of a message open")} ${cut("function textLinks(", "// Message HTML reduced")} return { mailTarget, textLinks }; })()`);
check("where links of a mail lead", ["\n https://a.example/1", "//a.example/2", "www.a.example", "mailto:a@a.example", "java\nscript:x()", "data:text/html,x", "page.html", "#top"].map((x) => links.mailTarget(x)), ["https://a.example/1", "https://a.example/2", "https://www.a.example", "mailto:a@a.example", null, null, null, null]);
check("addresses in a plain mail", links.textLinks('<b> https://a.example/?a=1&b=2. "x"'), '&lt;b&gt; <a href="https://a.example/?a=1&amp;b=2" target="_blank" rel="noopener noreferrer">https://a.example/?a=1&amp;b=2</a>. &quot;x&quot;');
check("the link of a meeting", [`Join: <${join}>.`, `see (${join}abc)`, "https://mail.example.com/meet/join/0a", `ftp://x ${join}`].map(text.meetLinkIn), [join, join, "", join]);
check("a sheet renamed in formulas", ["Data!A1+'data'!B2+DataX!C3", "'It''s'!A1&\"Data\"", "SUM(Data!A1:B2)"].map((f) => text.inFormula(f, "Data", "New one")), ["'New one'!A1+'New one'!B2+DataX!C3", "'It''s'!A1&\"Data\"", "SUM('New one'!A1:B2)"]);
check("a sheet with an apostrophe renamed", text.inFormula("'It''s'!A1", "It's", "Data"), "Data!A1");
within("searches in long texts", 20, () => {
  for (const x of ["<", "'", "'a", "''a", "1", " ", "src", "src=", "src= ", "url(", "href:(", "http://", "https://a/meet/join/", "a!", "\"<", "_a."].map((x) => x.repeat(1e6 / x.length))) for (const y of [x, x + ">", "'" + x, "src" + x, "http://" + x, x + "x"]) {
    text.cutEnd(y, "0123456789"); text.nameAddr(y); text.loadsWeb(y); text.meetLinkIn(y); text.inFormula(y, "Data", "New");
  }
});

console.log(failed ? `${failed} failed` : `${Object.keys(formulas).length} formulas and ${Object.keys(prepared).length} prepared tables are fine, ${tried} odd lines were drawn`);
process.exit(failed ? 1 : 0);
