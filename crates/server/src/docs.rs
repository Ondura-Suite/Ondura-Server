//! The documentation as HTML: the Markdown guides in `docs/` (and the
//! README as the overview) are built into the program and rendered by a
//! small Markdown renderer of our own, so the HTML is always the
//! documentation of exactly this version.
//!
//! Served at `/docs/` (overview), `/docs/<page>` and `/docs/search.json`,
//! pictures at `/docs/screenshots/<file>`; `ondura-server docs --out <dir>`
//! writes the same pages as static files with relative links. Every page
//! has the list of guides, a table of contents of its sections and a search
//! over all sections (in the browser, from the search index).

use std::fmt::Write as _;

/// A guide: address, title for the navigation, Markdown.
pub struct Page {
    pub slug: &'static str,
    pub title: &'static str,
    pub group: &'static str,
    pub source: &'static str,
    pub markdown: &'static str,
}

pub const PAGES: &[Page] = &[
    Page { slug: "index", title: "Overview", group: "Start", source: "README.md", markdown: include_str!("../../../README.md") },
    Page { slug: "admin", title: "Admin guide", group: "Running the server", source: "docs/admin.md", markdown: include_str!("../../../docs/admin.md") },
    Page { slug: "security", title: "Security", group: "Running the server", source: "SECURITY.md", markdown: include_str!("../../../SECURITY.md") },
    Page { slug: "webmail", title: "Web app", group: "Using Ondura", source: "docs/webmail.md", markdown: include_str!("../../../docs/webmail.md") },
    Page { slug: "cloud", title: "Files, sites and Office", group: "Using Ondura", source: "docs/cloud.md", markdown: include_str!("../../../docs/cloud.md") },
    Page { slug: "collab", title: "Collaborative documents", group: "Using Ondura", source: "docs/collab.md", markdown: include_str!("../../../docs/collab.md") },
    Page { slug: "imap", title: "IMAP and POP3", group: "Clients", source: "docs/imap.md", markdown: include_str!("../../../docs/imap.md") },
    Page { slug: "nextcloud", title: "Nextcloud clients", group: "Clients", source: "docs/nextcloud.md", markdown: include_str!("../../../docs/nextcloud.md") },
    Page { slug: "roadmap", title: "Roadmap", group: "Development", source: "docs/roadmap.md", markdown: include_str!("../../../docs/roadmap.md") },
    Page { slug: "client-api", title: "Client API", group: "Development", source: "docs/client-api.md", markdown: include_str!("../../../docs/client-api.md") },
    Page { slug: "development", title: "Development", group: "Development", source: "docs/development.md", markdown: include_str!("../../../docs/development.md") },
    Page { slug: "fuzzing", title: "Fuzzing", group: "Development", source: "docs/fuzzing.md", markdown: include_str!("../../../docs/fuzzing.md") },
];

/// Pictures the guides show.
pub const PICTURES: &[(&str, &[u8])] = &[
    ("admin-center.png", include_bytes!("../../../docs/screenshots/admin-center.png")),
    ("calendar.png", include_bytes!("../../../docs/screenshots/calendar.png")),
    ("cloud.png", include_bytes!("../../../docs/screenshots/cloud.png")),
    ("excel.png", include_bytes!("../../../docs/screenshots/excel.png")),
    ("home.png", include_bytes!("../../../docs/screenshots/home.png")),
    ("meet.png", include_bytes!("../../../docs/screenshots/meet.png")),
    ("pdf.png", include_bytes!("../../../docs/screenshots/pdf.png")),
    ("powerpoint.png", include_bytes!("../../../docs/screenshots/powerpoint.png")),
    ("sites.png", include_bytes!("../../../docs/screenshots/sites.png")),
    ("tasks.png", include_bytes!("../../../docs/screenshots/tasks.png")),
    ("webmail.png", include_bytes!("../../../docs/screenshots/webmail.png")),
    ("word.png", include_bytes!("../../../docs/screenshots/word.png")),
];

pub fn page(slug: &str) -> Option<&'static Page> {
    PAGES.iter().find(|p| p.slug == slug)
}

pub fn picture(name: &str) -> Option<&'static [u8]> {
    PICTURES.iter().find(|(n, _)| *n == name).map(|(_, b)| *b)
}

// --------------------------------------------------------------- Markdown

/// How links leave a page: the server (`/docs/admin`) or static files
/// (`admin.html`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Links {
    Server,
    Static,
}

impl Links {
    fn page(self, slug: &str) -> String {
        match (self, slug) {
            (Links::Server, "index") => "/docs/".into(),
            (Links::Server, s) => format!("/docs/{s}"),
            (Links::Static, s) => format!("{s}.html"),
        }
    }
    fn asset(self, name: &str) -> String {
        match self {
            Links::Server => format!("/docs/{name}"),
            Links::Static => name.to_string(),
        }
    }
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            _ => o.push(c),
        }
    }
    o
}

/// GitHub-style heading anchors.
pub fn slugify(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { Some(c) } else if c == ' ' { Some('-') } else { None })
        .collect()
}

/// Where a link in a guide points, for these pages.
fn target(href: &str, links: Links) -> String {
    let (path, frag) = match href.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (href, None),
    };
    if path.contains("://") || path.starts_with("mailto:") {
        return href.to_string();
    }
    let with = |base: String| match frag {
        Some(f) => format!("{base}#{f}"),
        None => base,
    };
    if path.is_empty() {
        return href.to_string();
    }
    let file = path.trim_start_matches("./").trim_start_matches("docs/").trim_start_matches("../");
    if let Some(name) = file.strip_prefix("screenshots/") {
        return links.asset(&format!("screenshots/{name}"));
    }
    if file.ends_with("admin/logo.svg") {
        return match links {
            Links::Server => "/mail/logo.svg".into(),
            Links::Static => "logo.svg".into(),
        };
    }
    if file == "README.md" {
        return with(links.page("index"));
    }
    if let Some(p) = PAGES.iter().find(|p| p.source.ends_with(file) && file.ends_with(".md")) {
        return with(links.page(p.slug));
    }
    // Anything else (sources, the license) lives in the repository.
    let mut rel = path.trim_start_matches("./");
    while let Some(r) = rel.strip_prefix("../") {
        rel = r;
    }
    format!("https://github.com/Ondura-Suite/Ondura-Server/blob/main/{rel}")
}

fn inline(s: &str, links: Links) -> String {
    let b: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let find = |from: usize, pat: &[char]| -> Option<usize> { (from..b.len().saturating_sub(pat.len() - 1)).find(|&k| b[k..k + pat.len()] == *pat) };
    let text = |a: usize, z: usize| -> String { b[a..z].iter().collect() };
    while i < b.len() {
        let c = b[i];
        if c == '\\' && i + 1 < b.len() && "\\`*_[]()#+-.!<>|".contains(b[i + 1]) {
            out.push_str(&esc(&b[i + 1].to_string()));
            i += 2;
            continue;
        }
        if c == '`' {
            let n = b[i..].iter().take_while(|x| **x == '`').count();
            let fence: Vec<char> = vec!['`'; n];
            if let Some(e) = find(i + n, &fence) {
                out.push_str(&format!("<code>{}</code>", esc(text(i + n, e).trim())));
                i = e + n;
                continue;
            }
            out.push_str(&"`".repeat(n));
            i += n;
            continue;
        }
        let image = c == '!' && b.get(i + 1) == Some(&'[');
        if c == '[' || image {
            let open = if image { i + 1 } else { i };
            // The matching ']' then '(...)'.
            let mut depth = 0;
            let mut close = None;
            for (k, ch) in b.iter().enumerate().skip(open) {
                match ch {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(k);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(cl) = close
                && b.get(cl + 1) == Some(&'(')
                && let Some(end) = (cl + 2..b.len()).find(|&k| b[k] == ')')
            {
                let label = text(open + 1, cl);
                let href = text(cl + 2, end);
                let href = href.split_whitespace().next().unwrap_or("").to_string();
                let t = target(&href, links);
                if image {
                    out.push_str(&format!("<img src=\"{}\" alt=\"{}\" loading=\"lazy\">", esc(&t), esc(&label)));
                } else {
                    let ext = t.contains("://");
                    out.push_str(&format!("<a href=\"{}\"{}>{}</a>", esc(&t), if ext { " rel=\"noopener\"" } else { "" }, inline(&label, links)));
                }
                i = end + 1;
                continue;
            }
        }
        if c == '*' {
            let strong = b.get(i + 1) == Some(&'*');
            let pat: &[char] = if strong { &['*', '*'] } else { &['*'] };
            let start = i + pat.len();
            if b.get(start).is_some_and(|x| !x.is_whitespace())
                && let Some(e) = find(start + 1, pat).filter(|e| !b[*e - 1].is_whitespace())
            {
                let tag = if strong { "strong" } else { "em" };
                out.push_str(&format!("<{tag}>{}</{tag}>", inline(&text(start, e), links)));
                i = e + pat.len();
                continue;
            }
        }
        if c == '<' && let Some(e) = (i + 1..b.len()).find(|&k| b[k] == '>') {
            let inner = text(i + 1, e);
            if inner.starts_with("http://") || inner.starts_with("https://") {
                out.push_str(&format!("<a href=\"{0}\" rel=\"noopener\">{0}</a>", esc(&inner)));
                i = e + 1;
                continue;
            }
        }
        out.push_str(&esc(&c.to_string()));
        i += 1;
    }
    out
}

/// A heading of a rendered page.
pub struct Heading {
    pub level: usize,
    pub id: String,
    pub text: String,
}

struct Ctx {
    links: Links,
    headings: Vec<Heading>,
    ids: std::collections::HashMap<String, usize>,
}

fn indent(l: &str) -> usize {
    l.chars().take_while(|c| *c == ' ').count()
}

/// A list item marker: (indent, ordered, content start).
fn marker(l: &str) -> Option<(usize, bool, usize)> {
    let ind = indent(l);
    let rest = &l[ind..];
    if let Some(r) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")).or_else(|| rest.strip_prefix("+ ")) {
        return Some((ind, false, l.len() - r.len()));
    }
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && digits < 4 && rest[digits..].starts_with(". ") {
        return Some((ind, true, ind + digits + 2));
    }
    None
}

fn is_html_block(l: &str) -> bool {
    let t = l.trim_start();
    ["<p", "</p", "<h1", "<h2", "<div", "</div", "<img", "<br", "<table", "</table", "<details", "</details", "<summary"].iter().any(|p| t.starts_with(p))
}

fn table_row(l: &str) -> Vec<String> {
    let t = l.trim().trim_start_matches('|').trim_end_matches('|');
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut code = false;
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '`' => {
                code = !code;
                cur.push(c);
            }
            '|' if !code => cells.push(std::mem::take(&mut cur).trim().to_string()),
            _ => cur.push(c),
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn blocks(lines: &[&str], ctx: &mut Ctx, out: &mut String) {
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        let t = l.trim();
        if t.is_empty() {
            i += 1;
            continue;
        }
        // Fenced code.
        if t.starts_with("```") {
            let lang = t.trim_start_matches('`').trim();
            let mut j = i + 1;
            let mut code = String::new();
            while j < lines.len() && !lines[j].trim_start().starts_with("```") {
                code.push_str(lines[j]);
                code.push('\n');
                j += 1;
            }
            let cls = if lang.is_empty() { String::new() } else { format!(" class=\"lang-{}\"", esc(lang)) };
            let _ = writeln!(out, "<pre><code{cls}>{}</code></pre>", esc(&code));
            i = j + 1;
            continue;
        }
        // Headings.
        if t.starts_with('#') {
            let level = t.chars().take_while(|c| *c == '#').count();
            if (1..=6).contains(&level) && t[level..].starts_with(' ') {
                let text = t[level..].trim().trim_end_matches('#').trim();
                let mut id = slugify(text);
                let n = ctx.ids.entry(id.clone()).or_insert(0);
                if *n > 0 {
                    id = format!("{id}-{n}");
                }
                *n += 1;
                let html = inline(text, ctx.links);
                let _ = writeln!(out, "<h{level} id=\"{0}\">{html}<a class=\"anchor\" href=\"#{0}\" aria-label=\"Link\">#</a></h{level}>", esc(&id));
                ctx.headings.push(Heading { level, id, text: text.replace('`', "").replace("**", "").replace('*', "") });
                i += 1;
                continue;
            }
        }
        if t == "---" || t == "***" || t == "___" {
            out.push_str("<hr>\n");
            i += 1;
            continue;
        }
        if is_html_block(t) {
            let mut j = i;
            let mut raw = String::new();
            while j < lines.len() && !lines[j].trim().is_empty() {
                raw.push_str(lines[j]);
                raw.push('\n');
                j += 1;
            }
            // Only our own README has these; paths become ours.
            out.push_str(&raw.replace("crates/server/src/admin/logo.svg", &target("crates/server/src/admin/logo.svg", ctx.links)));
            i = j;
            continue;
        }
        // Tables.
        if t.starts_with('|') && lines.get(i + 1).is_some_and(|n| n.trim().starts_with('|') && n.contains("---")) {
            let head = table_row(t);
            out.push_str("<div class=\"table\"><table><thead><tr>");
            for h in &head {
                let _ = write!(out, "<th>{}</th>", inline(h, ctx.links));
            }
            out.push_str("</tr></thead><tbody>\n");
            let mut j = i + 2;
            while j < lines.len() && lines[j].trim().starts_with('|') {
                out.push_str("<tr>");
                for c in table_row(lines[j]) {
                    let _ = write!(out, "<td>{}</td>", inline(&c, ctx.links));
                }
                out.push_str("</tr>\n");
                j += 1;
            }
            out.push_str("</tbody></table></div>\n");
            i = j;
            continue;
        }
        // Quotes.
        if t.starts_with('>') {
            let mut j = i;
            let mut inner: Vec<String> = Vec::new();
            while j < lines.len() && lines[j].trim_start().starts_with('>') {
                let s = lines[j].trim_start().trim_start_matches('>');
                inner.push(s.strip_prefix(' ').unwrap_or(s).to_string());
                j += 1;
            }
            let refs: Vec<&str> = inner.iter().map(String::as_str).collect();
            out.push_str("<blockquote>\n");
            blocks(&refs, ctx, out);
            out.push_str("</blockquote>\n");
            i = j;
            continue;
        }
        // Lists.
        if let Some((base, ordered, _)) = marker(l) {
            let tag = if ordered { "ol" } else { "ul" };
            let _ = writeln!(out, "<{tag}>");
            let mut j = i;
            while j < lines.len() {
                let Some((ind, ord, start)) = marker(lines[j]) else { break };
                if ind != base || ord != ordered {
                    break;
                }
                // The item: its first line and everything indented below it.
                let mut item: Vec<String> = vec![lines[j][start..].to_string()];
                let mut k = j + 1;
                let mut loose = false;
                while k < lines.len() {
                    let n = lines[k];
                    if n.trim().is_empty() {
                        // A blank line goes on only when the list does.
                        let next = lines[k + 1..].iter().find(|x| !x.trim().is_empty());
                        match next {
                            Some(x) if indent(x) > base => {
                                loose = true;
                                item.push(String::new());
                                k += 1;
                                continue;
                            }
                            _ => break,
                        }
                    }
                    if marker(n).is_some_and(|(ind, _, _)| ind <= base) {
                        break;
                    }
                    if indent(n) <= base && marker(n).is_none() && item.last().is_some_and(String::is_empty) {
                        break;
                    }
                    let cut = indent(n).min(start.max(base + 2));
                    item.push(n[cut.min(n.len())..].to_string());
                    k += 1;
                }
                let refs: Vec<&str> = item.iter().map(String::as_str).collect();
                let mut inner = String::new();
                blocks(&refs, ctx, &mut inner);
                // Tight items without their paragraph.
                if !loose
                    && inner.starts_with("<p>")
                    && let Some(end) = inner.find("</p>\n")
                {
                    inner = format!("{}{}", &inner[3..end], &inner[end + 5..]);
                }
                let _ = writeln!(out, "<li>{}</li>", inner.trim_end());
                j = k;
                while j < lines.len() && lines[j].trim().is_empty() && lines[j + 1..].iter().find(|x| !x.trim().is_empty()).and_then(|x| marker(x)).is_some_and(|(ind, o, _)| ind == base && o == ordered) {
                    j += 1;
                }
            }
            let _ = writeln!(out, "</{tag}>");
            i = j;
            continue;
        }
        // A paragraph: up to a blank line or another block.
        let mut j = i;
        let mut text = String::new();
        while j < lines.len() {
            let n = lines[j];
            let nt = n.trim();
            if nt.is_empty() || (j > i && (nt.starts_with('#') || nt.starts_with("```") || marker(n).is_some_and(|(ind, _, _)| ind == 0) || (nt.starts_with('|') && j + 1 < lines.len() && lines[j + 1].contains("---")) || nt.starts_with('>'))) {
                break;
            }
            if !text.is_empty() {
                text.push(if text.ends_with("  ") { '\u{1}' } else { ' ' });
            }
            text.push_str(nt);
            j += 1;
        }
        let html = inline(&text, ctx.links).replace('\u{1}', "<br>");
        let _ = writeln!(out, "<p>{html}</p>");
        i = j;
    }
}

/// Markdown to HTML, with the page's headings.
pub fn render(md: &str, links: Links) -> (String, Vec<Heading>) {
    let lines: Vec<&str> = md.lines().collect();
    let mut ctx = Ctx { links, headings: Vec::new(), ids: Default::default() };
    let mut out = String::new();
    blocks(&lines, &mut ctx, &mut out);
    (out, ctx.headings)
}

// --------------------------------------------------------------- pages

const STYLE: &str = r##"
/* The colours and panes of the web app: frosted glass in front of a softly lit ground. */
:root { color-scheme: light; --bg: #f2f6fc; --glow: rgba(64, 177, 254, .34); --glow2: rgba(49, 103, 237, .15); --surface: rgba(255, 255, 255, .78); --solid: #fff; --text: #10162e; --muted: #4e5872; --border: rgba(18, 32, 92, .12); --tint: #2b55db; --code: rgba(24, 48, 130, .055); --rim: inset 1px 1px 0 rgba(255, 255, 255, .95), 0 0 0 1px rgba(18, 32, 92, .05); --shade: rgba(18, 32, 92, .26); --marker: linear-gradient(#40b1fe, #3167ed); }
@media (prefers-color-scheme: dark) { :root { color-scheme: dark; --bg: #141724; --glow: rgba(49, 103, 237, .28); --glow2: rgba(35, 57, 193, .38); --surface: rgba(38, 43, 64, .6); --solid: #212639; --text: #eceffa; --muted: #a3abc2; --border: rgba(255, 255, 255, .11); --tint: #a3c0fb; --code: rgba(0, 0, 0, .24); --rim: inset 1px 1px 0 rgba(255, 255, 255, .12), 0 0 0 1px rgba(2, 4, 14, .38); --shade: rgba(2, 4, 14, .66); } }
* { box-sizing: border-box; }
body { margin: 0; font: 15px/1.6 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif; background: var(--bg); color: var(--text); }
body::before { content: ""; position: fixed; z-index: -1; inset: 0; background: radial-gradient(62vw 58vh at 0 0, var(--glow), transparent 74%), radial-gradient(46vw 52vh at 100% 0, var(--glow2), transparent 72%), radial-gradient(64vw 62vh at 100% 100%, var(--glow), transparent 74%); }
a { color: var(--tint); text-decoration: none; } a:hover { text-decoration: underline; }
header { position: sticky; top: 0; z-index: 5; display: flex; align-items: center; gap: 12px; padding: 10px 20px; background: color-mix(in srgb, var(--bg) 58%, transparent); -webkit-backdrop-filter: blur(22px) saturate(1.5); backdrop-filter: blur(22px) saturate(1.5); }
header .brand { display: flex; align-items: center; gap: 10px; font-weight: 700; color: var(--text); }
header .brand img { width: 28px; height: 28px; }
header .brand span { color: var(--muted); font-weight: 500; }
header .sp { flex: 1; }
#q { width: min(360px, 40vw); padding: 7px 12px; border: 1px solid var(--border); border-radius: 9px; background: var(--surface); color: var(--text); font: inherit; }
#menu { display: none; background: none; border: 0; color: var(--text); font-size: 22px; cursor: pointer; }
.layout { display: grid; grid-template-columns: 250px minmax(0, 1fr) 230px; gap: 0; max-width: 1500px; margin: 0 auto; }
nav.pages, nav.toc { position: sticky; top: 53px; align-self: start; max-height: calc(100vh - 53px); overflow: auto; padding: 18px 14px; font-size: 14px; }
nav.pages h4 { margin: 14px 8px 4px; font-size: 11.5px; text-transform: uppercase; letter-spacing: .06em; color: var(--muted); }
nav.pages a { position: relative; display: block; padding: 5px 10px; border-radius: 8px; color: var(--text); } nav.pages a:hover { background: var(--code); text-decoration: none; }
nav.pages a.on { background: var(--surface); box-shadow: var(--rim), 0 6px 16px -10px var(--shade); font-weight: 600; }
nav.pages a.on::before { content: ""; position: absolute; left: 0; top: 7px; bottom: 7px; width: 3px; border-radius: 3px; background: var(--marker); }
nav.toc { border-left: 1px solid var(--border); }
nav.toc b { display: block; margin-bottom: 6px; font-size: 12px; text-transform: uppercase; letter-spacing: .06em; color: var(--muted); }
nav.toc a { display: block; padding: 2px 0; color: var(--muted); font-size: 13px; }
nav.toc a.l3 { padding-left: 12px; }
nav.toc a.on { color: var(--tint); }
main { padding: 28px 40px 80px; min-width: 0; }
article { background: var(--surface); border-radius: 18px; box-shadow: var(--rim), 0 16px 36px -16px var(--shade); padding: 32px 40px; }
article h1 { font-size: 30px; margin: 0 0 16px; line-height: 1.2; }
article h2 { font-size: 22px; margin: 36px 0 12px; padding-top: 12px; border-top: 1px solid var(--border); }
article h3 { font-size: 18px; margin: 26px 0 8px; } article h4 { font-size: 15.5px; margin: 20px 0 6px; }
article .anchor { margin-left: 8px; color: var(--muted); opacity: 0; font-weight: 400; }
article h1:hover .anchor, article h2:hover .anchor, article h3:hover .anchor, article h4:hover .anchor { opacity: 1; }
article img { max-width: 100%; border-radius: 10px; border: 1px solid var(--border); }
article p[align="center"] img { border: 0; }
code { font: 13px/1.5 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; background: var(--code); padding: 1px 5px; border-radius: 5px; overflow-wrap: anywhere; }
pre { background: var(--code); padding: 14px 16px; border-radius: 10px; overflow: auto; } pre code { padding: 0; background: none; overflow-wrap: normal; }
blockquote { position: relative; margin: 14px 0; padding: 4px 18px; color: var(--muted); } blockquote::before { content: ""; position: absolute; left: 0; top: 0; bottom: 0; width: 4px; border-radius: 4px; background: var(--marker); }
.table { overflow: auto; margin: 14px 0; } table { border-collapse: collapse; font-size: 14px; } th, td { border: 1px solid var(--border); padding: 6px 10px; text-align: left; vertical-align: top; } th { background: var(--code); }
li { margin: 3px 0; } hr { border: 0; border-top: 1px solid var(--border); margin: 24px 0; }
footer { margin-top: 18px; color: var(--muted); font-size: 12.5px; text-align: center; }
#results { position: absolute; right: 20px; top: 52px; width: min(560px, 92vw); max-height: 70vh; overflow: auto; background: var(--solid); border-radius: 14px; box-shadow: var(--rim), 0 28px 56px -14px var(--shade), 0 8px 18px -6px var(--shade); padding: 6px; display: none; }
#results a { display: block; padding: 8px 10px; border-radius: 8px; color: var(--text); } #results a:hover, #results a.sel { background: color-mix(in srgb, var(--tint) 12%, transparent); text-decoration: none; }
#results small { display: block; color: var(--muted); } #results mark { background: color-mix(in srgb, var(--tint) 30%, transparent); color: inherit; border-radius: 3px; }
@media (max-width: 1150px) { .layout { grid-template-columns: 230px minmax(0, 1fr); } nav.toc { display: none; } }
@media (max-width: 800px) { header .brand span { display: none; } #q { width: auto; flex: 1; min-width: 0; } header .sp { display: none; } .layout { display: block; } nav.pages { display: none; position: fixed; align-self: stretch; top: 53px; left: 0; bottom: 0; width: 270px; max-height: none; background: var(--solid); box-shadow: 0 28px 56px -14px var(--shade); z-index: 6; } nav.pages.open { display: block; } #menu { display: block; } main { padding: 14px; } article { padding: 20px; } }
/* One guide fades into the next; the search results and (on phones) the list of guides open and close. */
@media (prefers-reduced-motion: no-preference) {
  @view-transition { navigation: auto; }
  nav.pages a, #results a, nav.toc a { transition: background-color .14s ease, color .14s ease; } article .anchor { transition: opacity .14s ease; }
  #results { transform-origin: 90% 0; transition: opacity .14s ease, transform .22s cubic-bezier(.25, 1, .5, 1), display .14s allow-discrete; } #results[style*="none"] { opacity: 0; transform: scale(.96); }
  @starting-style { #results { opacity: 0; transform: scale(.94); } }
}
@media (max-width: 800px) and (prefers-reduced-motion: no-preference) {
  nav.pages { transform: translateX(-102%); transition: transform .2s cubic-bezier(.4, 0, 1, .7), display .2s allow-discrete; } nav.pages.open { transform: none; transition: transform .34s cubic-bezier(.25, 1, .5, 1), display .34s allow-discrete; }
  @starting-style { nav.pages.open { transform: translateX(-102%); } }
}
@media print { header, nav { display: none !important; } .layout { display: block; } main { padding: 0; } body::before { display: none; } article { box-shadow: none; padding: 0; } }
"##;

/// The guides' only script (named in their Content-Security-Policy, see
/// `http::docs_response`).
pub const SCRIPT: &str = r##"
(() => {
  const q = document.getElementById("q"), box = document.getElementById("results");
  let index = null, sel = 0;
  const load = async () => { if (!index) { try { index = await (await fetch(document.body.dataset.search)).json(); } catch (e) { index = []; } } return index; };
  const esc = (s) => s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
  const show = async () => {
    const words = q.value.toLowerCase().split(/\s+/).filter((w) => w.length > 1);
    if (!words.length) { box.style.display = "none"; return; }
    const list = (await load()).map((s) => {
      const hay = (s.t + " " + s.x).toLowerCase();
      if (!words.every((w) => hay.includes(w))) return null;
      const score = words.reduce((n, w) => n + (s.t.toLowerCase().includes(w) ? 10 : 0) + (hay.split(w).length - 1), 0);
      return { s, score };
    }).filter(Boolean).sort((a, b) => b.score - a.score).slice(0, 25);
    const mark = (t) => { let h = esc(t); for (const w of words) h = h.replace(new RegExp("(" + w.replace(/[.*+?^${}()|[\]\\]/g, "\\$&") + ")", "gi"), "<mark>$1</mark>"); return h; };
    const snip = (x) => { const lx = x.toLowerCase(), at = Math.max(0, lx.indexOf(words[0]) - 60); return (at ? "…" : "") + x.slice(at, at + 180) + "…"; };
    box.innerHTML = list.length ? list.map((r, i) => `<a href="${r.s.u}"${i === sel ? ' class="sel"' : ""}><b>${mark(r.s.t)}</b><small>${esc(r.s.p)}</small><small>${mark(snip(r.s.x))}</small></a>`).join("") : `<div style="padding:10px;color:var(--muted)">${esc(document.body.dataset.none)}</div>`;
    box.style.display = "block";
  };
  q.addEventListener("input", () => { sel = 0; show(); });
  q.addEventListener("keydown", (e) => {
    const items = box.querySelectorAll("a");
    if (e.key === "ArrowDown" || e.key === "ArrowUp") { e.preventDefault(); sel = Math.max(0, Math.min(items.length - 1, sel + (e.key === "ArrowDown" ? 1 : -1))); items.forEach((a, i) => a.classList.toggle("sel", i === sel)); }
    else if (e.key === "Enter" && items[sel]) location.href = items[sel].href;
    else if (e.key === "Escape") { box.style.display = "none"; q.blur(); }
  });
  document.addEventListener("click", (e) => { if (!box.contains(e.target) && e.target !== q) box.style.display = "none"; });
  document.addEventListener("keydown", (e) => { if (e.key === "/" && document.activeElement !== q) { e.preventDefault(); q.focus(); } });
  document.getElementById("menu").onclick = () => document.querySelector("nav.pages").classList.toggle("open");
  // The section in view is marked in the table of contents.
  const toc = [...document.querySelectorAll("nav.toc a")];
  if (toc.length && "IntersectionObserver" in window) {
    const ob = new IntersectionObserver((es) => { for (const e of es) if (e.isIntersecting) toc.forEach((a) => a.classList.toggle("on", a.getAttribute("href") === "#" + e.target.id)); }, { rootMargin: "0px 0px -75% 0px" });
    document.querySelectorAll("article h2[id], article h3[id]").forEach((h) => ob.observe(h));
  }
})();
"##;

/// A whole HTML page of a guide.
pub fn html_page(p: &Page, links: Links, version: &str) -> String {
    let (body, heads) = render(p.markdown, links);
    let mut nav = String::new();
    let mut group = "";
    for g in PAGES {
        if g.group != group {
            group = g.group;
            let _ = write!(nav, "<h4>{}</h4>", esc(group));
        }
        let _ = write!(nav, "<a href=\"{}\"{}>{}</a>", esc(&links.page(g.slug)), if g.slug == p.slug { " class=\"on\"" } else { "" }, esc(g.title));
    }
    let mut toc = String::new();
    for h in heads.iter().filter(|h| h.level == 2 || h.level == 3) {
        let _ = write!(toc, "<a class=\"l{}\" href=\"#{}\">{}</a>", h.level, esc(&h.id), esc(&h.text));
    }
    let logo = target("crates/server/src/admin/logo.svg", links);
    let search = links.asset("search.json");
    let edit = format!("https://github.com/Ondura-Suite/Ondura-Server/blob/main/{}", p.source);
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title} – Ondura Server documentation</title><link rel=\"icon\" href=\"{logo}\"><style>{STYLE}</style></head>\
         <body data-search=\"{search}\" data-none=\"Nothing found.\"><header><button id=\"menu\" aria-label=\"Menu\">☰</button>\
         <a class=\"brand\" href=\"{home}\"><img src=\"{logo}\" alt=\"\">Ondura Server <span>Documentation {version}</span></a><div class=\"sp\"></div>\
         <input id=\"q\" type=\"search\" placeholder=\"Search the documentation (/)\" autocomplete=\"off\"><div id=\"results\"></div></header>\
         <div class=\"layout\"><nav class=\"pages\">{nav}</nav><main><article>{body}</article>\
         <footer>Ondura Server {version} · generated from <a href=\"{edit}\">{source}</a></footer></main>\
         <nav class=\"toc\">{tocbox}</nav></div><script>{SCRIPT}</script></body></html>\n",
        title = esc(p.title),
        home = esc(&links.page("index")),
        search = esc(&search),
        version = esc(version),
        edit = esc(&edit),
        source = esc(p.source),
        tocbox = if toc.is_empty() { String::new() } else { format!("<b>On this page</b>{toc}") },
    )
}

/// The search index: one entry per section (`t` title, `p` page, `u`
/// address, `x` plain text).
pub fn search_index(links: Links) -> String {
    let mut out = Vec::new();
    for p in PAGES {
        let (html, _) = render(p.markdown, links);
        // Sections split at h2/h3, text without tags.
        let mut title = p.title.to_string();
        let mut id = String::new();
        let mut text = String::new();
        let mut push = |title: &str, id: &str, text: &str| {
            let x: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !x.is_empty() || !id.is_empty() {
                let u = if id.is_empty() { links.page(p.slug) } else { format!("{}#{id}", links.page(p.slug)) };
                out.push(serde_json::json!({ "t": title, "p": p.title, "u": u, "x": x.chars().take(4000).collect::<String>() }));
            }
        };
        for line in html.lines() {
            if (line.starts_with("<h2 id=\"") || line.starts_with("<h3 id=\"")) && let Some(rest) = line.get(8..) {
                push(&title, &id, &text);
                text.clear();
                id = rest.split('"').next().unwrap_or("").to_string();
                title = strip_tags(line).trim_end_matches('#').trim().to_string();
                continue;
            }
            text.push(' ');
            text.push_str(&strip_tags(line));
        }
        push(&title, &id, &text);
    }
    serde_json::Value::Array(out).to_string()
}

fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut tag = false;
    for c in s.chars() {
        match c {
            '<' => tag = true,
            '>' => tag = false,
            _ if !tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&amp;", "&")
}

/// Writes all pages as static files into `dir`.
pub fn export(dir: &std::path::Path, version: &str) -> anyhow::Result<usize> {
    std::fs::create_dir_all(dir.join("screenshots"))?;
    for p in PAGES {
        std::fs::write(dir.join(format!("{}.html", p.slug)), html_page(p, Links::Static, version))?;
    }
    for (name, bytes) in PICTURES {
        std::fs::write(dir.join("screenshots").join(name), bytes)?;
    }
    std::fs::write(dir.join("search.json"), search_index(Links::Static))?;
    std::fs::write(dir.join("logo.svg"), crate::admin::LOGO)?;
    Ok(PAGES.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown() {
        let (h, heads) = render(
            "# Title\n\nSome *em* and **strong** with `a <b>` and [admin](admin.md#mailboxes).\nNext line.\n\n- one\n- two with\n  more\n  - inner\n\n1. first\n2. second\n\n| A | B |\n| --- | --- |\n| `x\\|y` | z |\n\n```toml\n[a]\nb = \"<c>\"\n```\n\n> quote\n\n![Home](screenshots/home.png)\n\n## Two\n## Two\n",
            Links::Server,
        );
        assert!(h.contains("<h1 id=\"title\">Title"), "{h}");
        assert!(h.contains("<p>Some <em>em</em> and <strong>strong</strong> with <code>a &lt;b&gt;</code> and <a href=\"/docs/admin#mailboxes\">admin</a>. Next line.</p>"), "{h}");
        assert!(h.contains("<li>two with more<ul>\n<li>inner</li>"), "{h}");
        assert!(h.contains("<ol>\n<li>first</li>\n<li>second</li>\n</ol>"), "{h}");
        assert!(h.contains("<td><code>x|y</code></td>"), "{h}");
        assert!(h.contains("<pre><code class=\"lang-toml\">[a]\nb = &quot;&lt;c&gt;&quot;\n</code></pre>"), "{h}");
        assert!(h.contains("<blockquote>\n<p>quote</p>"), "{h}");
        assert!(h.contains("src=\"/docs/screenshots/home.png\""), "{h}");
        assert_eq!(heads.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), ["title", "two", "two-1"]);
        assert_eq!(target("docs/cloud.md", Links::Static), "cloud.html");
        assert_eq!(target("../LICENSE", Links::Server), "https://github.com/Ondura-Suite/Ondura-Server/blob/main/LICENSE");
    }

    /// Every guide in `docs/` is part of the HTML documentation, and every
    /// link between guides points at a section that exists.
    #[test]
    fn all_guides_and_links() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.ends_with(".md") {
                assert!(PAGES.iter().any(|p| p.source == format!("docs/{name}")), "docs/{name} is missing from docs::PAGES");
            }
            if name == "screenshots" {
                for s in std::fs::read_dir(e.path()).unwrap().flatten() {
                    let n = s.file_name().to_string_lossy().into_owned();
                    assert!(picture(&n).is_some(), "docs/screenshots/{n} is missing from docs::PICTURES");
                }
            }
        }
        let ids: std::collections::HashMap<&str, Vec<String>> = PAGES.iter().map(|p| (p.slug, render(p.markdown, Links::Server).1.into_iter().map(|h| h.id).collect())).collect();
        for p in PAGES {
            let (html, _) = render(p.markdown, Links::Server);
            for part in html.split("href=\"").skip(1) {
                let href = part.split('"').next().unwrap_or("");
                let (path, frag) = href.split_once('#').unwrap_or((href, ""));
                let slug = if path.is_empty() { p.slug } else if path == "/docs/" { "index" } else if let Some(s) = path.strip_prefix("/docs/") { s } else { continue };
                if slug.starts_with("screenshots/") || slug == "search.json" {
                    assert!(picture(slug.trim_start_matches("screenshots/")).is_some() || slug == "search.json", "{}: {href}", p.source);
                    continue;
                }
                let known = ids.get(slug).unwrap_or_else(|| panic!("{}: link to unknown page {href}", p.source));
                assert!(frag.is_empty() || known.iter().any(|i| i == frag), "{}: link to unknown section {href}", p.source);
            }
        }
        // The admin guide's list of contents names every section.
        let admin = page("admin").unwrap().markdown;
        for h in admin.lines().filter_map(|l| l.strip_prefix("## ")) {
            assert!(admin.contains(&format!("](#{})", slugify(h))), "admin.md: \"{h}\" is missing from the contents list");
        }
        // Pages and the index build.
        assert!(html_page(&PAGES[1], Links::Server, "0").contains("On this page"));
        assert!(search_index(Links::Server).len() > 10_000);
    }
}
