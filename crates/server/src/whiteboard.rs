//! Whiteboards: `.whiteboard` files drawn on together in the browser (on
//! their own from Files, or beside a call in Ondura Meet).
//!
//! The file is plain text and is also the text the editors share while it
//! is open, one line per thing on the board, so changes by different people
//! merge line by line:
//!
//! ```text
//! W⇥1
//! I⇥<id>⇥{"k":"ink","c":"#1f3a93","w":3,"p":[x,y,x,y,…]}
//! I⇥<id>⇥{"k":"note","x":…,"y":…,"w":…,"h":…,"c":"#ffe066","t":"text"}
//! ```
//!
//! (⇥ stands for a tab.) Kinds: `ink` and `hl` (pen and highlighter strokes), `note` (sticky
//! note), `text`, `rect`, `ellipse`, `line`, `arrow`. Later lines are drawn
//! on top. Unknown lines are kept as they are.

use serde_json::Value;

pub const HEADER: &str = "W\t1";
pub const CONTENT_TYPE: &str = "application/x-ondura-whiteboard";

/// A new, empty board.
pub fn empty() -> Vec<u8> {
    format!("{HEADER}\n").into_bytes()
}

/// The text the editors share, from the file (an empty or foreign file
/// starts as an empty board).
pub fn session_text(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    if text.lines().next().is_some_and(|l| l.trim_end() == HEADER) {
        let mut t = text.replace("\r\n", "\n");
        if !t.ends_with('\n') {
            t.push('\n');
        }
        t
    } else {
        format!("{HEADER}\n")
    }
}

/// The things on the board, in drawing order.
pub fn items(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|l| {
            let mut parts = l.splitn(3, '\t');
            (parts.next() == Some("I")).then_some(())?;
            parts.next()?;
            serde_json::from_str::<Value>(parts.next()?).ok()
        })
        .collect()
}

fn num(v: &Value, k: &str) -> f64 {
    v[k].as_f64().filter(|x| x.is_finite()).unwrap_or(0.0)
}

fn color(v: &Value, fallback: &str) -> String {
    match v["c"].as_str() {
        Some(c) if c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|x| x.is_ascii_hexdigit()) => c.to_string(),
        _ => fallback.to_string(),
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The board as an SVG picture (previews in Files, export).
pub fn svg(text: &str) -> String {
    let items = items(text);
    // The area everything covers.
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut grow = |x: f64, y: f64| {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    };
    for v in &items {
        match v["k"].as_str() {
            Some("ink" | "hl") => {
                if let Some(p) = v["p"].as_array() {
                    for c in p.chunks(2) {
                        grow(c[0].as_f64().unwrap_or(0.0), c.get(1).and_then(Value::as_f64).unwrap_or(0.0));
                    }
                }
            }
            Some("note" | "text") => {
                grow(num(v, "x"), num(v, "y"));
                grow(num(v, "x") + num(v, "w").max(120.0), num(v, "y") + num(v, "h").max(30.0));
            }
            Some(_) => {
                grow(num(v, "x"), num(v, "y"));
                grow(num(v, "x2"), num(v, "y2"));
            }
            None => {}
        }
    }
    if items.is_empty() || x0 > x1 {
        (x0, y0, x1, y1) = (0.0, 0.0, 800.0, 450.0);
    }
    let pad = 24.0;
    let (vx, vy, vw, vh) = (x0 - pad, y0 - pad, (x1 - x0 + 2.0 * pad).max(160.0), (y1 - y0 + 2.0 * pad).max(90.0));
    let mut out = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{vx:.0} {vy:.0} {vw:.0} {vh:.0}" width="{:.0}" height="{:.0}"><rect x="{vx:.0}" y="{vy:.0}" width="{vw:.0}" height="{vh:.0}" fill="#ffffff"/>"##,
        vw.min(1600.0),
        vh * vw.min(1600.0) / vw
    );
    for v in &items {
        let c = color(v, "#1b1f27");
        let w = num(v, "w").clamp(1.0, 60.0);
        match v["k"].as_str() {
            Some(k @ ("ink" | "hl")) => {
                let pts: Vec<String> = v["p"].as_array().map(|p| p.chunks(2).filter(|c| c.len() == 2).map(|c| format!("{:.1},{:.1}", c[0].as_f64().unwrap_or(0.0), c[1].as_f64().unwrap_or(0.0))).collect()).unwrap_or_default();
                let op = if k == "hl" { r#" stroke-opacity="0.35""# } else { "" };
                out.push_str(&format!(r#"<polyline points="{}" fill="none" stroke="{c}" stroke-width="{w}" stroke-linecap="round" stroke-linejoin="round"{op}/>"#, pts.join(" ")));
            }
            Some("note") => {
                let (x, y, nw, nh) = (num(v, "x"), num(v, "y"), num(v, "w").max(40.0), num(v, "h").max(40.0));
                out.push_str(&format!(r##"<rect x="{x:.0}" y="{y:.0}" width="{nw:.0}" height="{nh:.0}" fill="{}" stroke="#00000022"/>"##, color(v, "#ffe066")));
                for (i, line) in v["t"].as_str().unwrap_or_default().lines().take(12).enumerate() {
                    out.push_str(&format!(r##"<text x="{:.0}" y="{:.0}" font-family="sans-serif" font-size="16" fill="#1b1f27">{}</text>"##, x + 10.0, y + 26.0 + 20.0 * i as f64, esc(line)));
                }
            }
            Some("text") => {
                let size = num(v, "s").clamp(8.0, 120.0);
                for (i, line) in v["t"].as_str().unwrap_or_default().lines().take(40).enumerate() {
                    out.push_str(&format!(r#"<text x="{:.0}" y="{:.0}" font-family="sans-serif" font-size="{size:.0}" fill="{c}">{}</text>"#, num(v, "x"), num(v, "y") + size * (1.0 + 1.25 * i as f64), esc(line)));
                }
            }
            Some(k @ ("rect" | "ellipse" | "line" | "arrow")) => {
                let (ax, ay, bx, by) = (num(v, "x"), num(v, "y"), num(v, "x2"), num(v, "y2"));
                let fill = match v["f"].as_str() {
                    Some(f) if f.len() == 7 && f.starts_with('#') => f.to_string(),
                    _ => "none".into(),
                };
                match k {
                    "rect" => out.push_str(&format!(r#"<rect x="{:.0}" y="{:.0}" width="{:.0}" height="{:.0}" fill="{fill}" stroke="{c}" stroke-width="{w}"/>"#, ax.min(bx), ay.min(by), (bx - ax).abs(), (by - ay).abs())),
                    "ellipse" => out.push_str(&format!(r#"<ellipse cx="{:.0}" cy="{:.0}" rx="{:.0}" ry="{:.0}" fill="{fill}" stroke="{c}" stroke-width="{w}"/>"#, (ax + bx) / 2.0, (ay + by) / 2.0, (bx - ax).abs() / 2.0, (by - ay).abs() / 2.0)),
                    _ => {
                        out.push_str(&format!(r#"<line x1="{ax:.0}" y1="{ay:.0}" x2="{bx:.0}" y2="{by:.0}" stroke="{c}" stroke-width="{w}" stroke-linecap="round"/>"#));
                        if k == "arrow" {
                            let a = (by - ay).atan2(bx - ax);
                            let l = 10.0 + w * 2.5;
                            let p = |d: f64| format!("{:.0},{:.0}", bx - l * (a + d).cos(), by - l * (a + d).sin());
                            out.push_str(&format!(r#"<polyline points="{} {bx:.0},{by:.0} {}" fill="none" stroke="{c}" stroke-width="{w}" stroke-linecap="round" stroke-linejoin="round"/>"#, p(0.45), p(-0.45)));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out.push_str("</svg>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boards_read_and_draw() {
        assert_eq!(session_text(b""), "W\t1\n");
        assert_eq!(session_text(b"hello"), "W\t1\n");
        let t = "W\t1\r\nI\ta1\t{\"k\":\"ink\",\"c\":\"#ff0000\",\"w\":3,\"p\":[0,0,100,50]}\nI\tn1\t{\"k\":\"note\",\"x\":200,\"y\":10,\"w\":160,\"h\":120,\"t\":\"Idee <1>\\nzweite Zeile\"}\nI\tr1\t{\"k\":\"arrow\",\"x\":0,\"y\":100,\"x2\":150,\"y2\":100,\"c\":\"javascript:\"}\nX\tunknown";
        let s = session_text(t.as_bytes());
        assert!(s.ends_with("X\tunknown\n"));
        assert_eq!(items(&s).len(), 3);
        let svg = svg(&s);
        assert!(svg.starts_with("<svg"));
        assert!(svg.contains(r##"stroke="#ff0000""##));
        assert!(svg.contains("Idee &lt;1&gt;"));
        assert!(svg.contains("zweite Zeile"));
        assert!(!svg.contains("javascript"));
        assert!(svg.contains("<polyline points=\"0.0,0.0 100.0,50.0\""));
    }
}
