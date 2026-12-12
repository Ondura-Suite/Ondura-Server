//! Equations in the editors: a linear form people type (a subset of the
//! linear format word processors use, with `\name` for symbols) and Office
//! Math (OMML) in the file.
//!
//! - `a/b` is a fraction, `x^2` and `x_i` are scripts (`x_i^2` both),
//!   `√x` or `\sqrt x` a root, `∑_(i=1)^n i` (`\sum`, `\int`, `\prod`) an
//!   n-ary operator with its limits and what follows as its body.
//! - `( )`, `[ ]` and `{ }` group; around an operand of `/`, `^`, `_` and
//!   roots the outer round brackets only group and are not shown.
//! - `\alpha` … `\omega`, `\Gamma` … `\Omega`, `\infty`, `\pm`, `\times`,
//!   `\cdot`, `\div`, `\le`, `\ge`, `\ne`, `\approx`, `\to`, `\partial`,
//!   `\in`, `\cdots`, `\deg` give their symbols.
//!
//! Reading a file goes the other way: the OMML of an equation becomes its
//! linear form, shown by the editor; equations nobody edits stay as they
//! are in the file.

use crate::xlsxkeep::{events, get_attr, local, unescape, EvKind};
use crate::xml::escape as x;

const SYMBOLS: [(&str, char); 63] = [
    ("alpha", 'α'), ("beta", 'β'), ("gamma", 'γ'), ("delta", 'δ'), ("epsilon", 'ε'), ("zeta", 'ζ'), ("eta", 'η'), ("theta", 'θ'), ("iota", 'ι'), ("kappa", 'κ'), ("lambda", 'λ'), ("mu", 'μ'),
    ("nu", 'ν'), ("xi", 'ξ'), ("pi", 'π'), ("rho", 'ρ'), ("sigma", 'σ'), ("tau", 'τ'), ("upsilon", 'υ'), ("phi", 'φ'), ("chi", 'χ'), ("psi", 'ψ'), ("omega", 'ω'), ("Gamma", 'Γ'),
    ("Delta", 'Δ'), ("Theta", 'Θ'), ("Lambda", 'Λ'), ("Xi", 'Ξ'), ("Pi", 'Π'), ("Sigma", 'Σ'), ("Phi", 'Φ'), ("Psi", 'Ψ'), ("Omega", 'Ω'), ("sqrt", '√'), ("sum", '∑'), ("int", '∫'),
    ("prod", '∏'), ("infty", '∞'), ("pm", '±'), ("times", '×'), ("cdot", '⋅'), ("div", '÷'), ("le", '≤'), ("ge", '≥'), ("ne", '≠'), ("approx", '≈'), ("to", '→'), ("partial", '∂'),
    ("in", '∈'), ("cdots", '⋯'), ("deg", '°'), ("oint", '∮'), ("cup", '∪'), ("cap", '∩'), ("forall", '∀'), ("exists", '∃'), ("nabla", '∇'), ("mp", '∓'), ("equiv", '≡'), ("propto", '∝'),
    ("leftarrow", '←'), ("Rightarrow", '⇒'), ("Leftrightarrow", '⇔'),
];

const NARY: [char; 4] = ['∑', '∫', '∏', '∮'];

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Text(String),
    Op(char),
    Open(char),
    Close(char),
    Slash,
    Caret,
    Under,
    Root,
    Nary(char),
}

fn tokens(s: &str) -> Vec<Tok> {
    let cs: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        i += 1;
        let c = if c == '\\' {
            let start = i;
            while i < cs.len() && cs[i].is_ascii_alphabetic() {
                i += 1;
            }
            let name: String = cs[start..i].iter().collect();
            match SYMBOLS.iter().find(|(n, _)| *n == name) {
                Some((_, ch)) => *ch,
                None if name.is_empty() => match cs.get(i) {
                    Some(&ch) => {
                        i += 1;
                        out.push(Tok::Text(ch.to_string()));
                        continue;
                    }
                    None => continue,
                },
                None => {
                    out.push(Tok::Text(name));
                    continue;
                }
            }
        } else {
            c
        };
        match c {
            ' ' | '\t' | '\n' => {}
            '(' | '[' | '{' => out.push(Tok::Open(c)),
            ')' | ']' | '}' => out.push(Tok::Close(c)),
            '/' => out.push(Tok::Slash),
            '^' => out.push(Tok::Caret),
            '_' => out.push(Tok::Under),
            '√' => out.push(Tok::Root),
            c if NARY.contains(&c) => out.push(Tok::Nary(c)),
            c if c.is_ascii_digit() || c == '.' || c == ',' => {
                let mut n = c.to_string();
                while i < cs.len() && (cs[i].is_ascii_digit() || ((cs[i] == '.' || cs[i] == ',') && cs.get(i + 1).is_some_and(|d| d.is_ascii_digit()))) {
                    n.push(cs[i]);
                    i += 1;
                }
                out.push(Tok::Text(n));
            }
            c if c.is_alphanumeric() || c == '\'' || c == '′' => out.push(Tok::Text(c.to_string())),
            c => out.push(Tok::Op(c)),
        }
    }
    out
}

/// An equation as a tree.
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Run(String),
    Frac(Vec<Node>, Vec<Node>),
    Scr(Vec<Node>, Option<Vec<Node>>, Option<Vec<Node>>),
    Rad(Vec<Node>),
    Delim(char, char, Vec<Node>),
    Nary(char, Option<Vec<Node>>, Option<Vec<Node>>, Vec<Node>),
}

struct Parser {
    t: Vec<Tok>,
    i: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i)
    }
    fn seq(&mut self) -> Vec<Node> {
        let mut out = Vec::new();
        while let Some(t) = self.peek() {
            if matches!(t, Tok::Close(_)) {
                break;
            }
            let before = self.i;
            out.extend(self.frac());
            if self.i == before {
                self.i += 1;
            }
        }
        out
    }
    /// An operand: a group's round brackets only group.
    fn operand(n: Vec<Node>) -> Vec<Node> {
        match n.as_slice() {
            [Node::Delim('(', ')', body)] => body.clone(),
            _ => n,
        }
    }
    fn frac(&mut self) -> Vec<Node> {
        let mut a = self.scripted();
        while self.peek() == Some(&Tok::Slash) {
            self.i += 1;
            let b = self.scripted();
            a = vec![Node::Frac(Self::operand(a), Self::operand(b))];
        }
        a
    }
    fn scripts(&mut self) -> (Option<Vec<Node>>, Option<Vec<Node>>) {
        let (mut sub, mut sup) = (None, None);
        loop {
            match self.peek() {
                Some(Tok::Under) if sub.is_none() => {
                    self.i += 1;
                    sub = Some(Self::operand(self.primary()));
                }
                Some(Tok::Caret) if sup.is_none() => {
                    self.i += 1;
                    sup = Some(Self::operand(self.primary()));
                }
                _ => return (sub, sup),
            }
        }
    }
    fn scripted(&mut self) -> Vec<Node> {
        let base = self.primary();
        if matches!(base.as_slice(), [Node::Nary(..)]) {
            return base;
        }
        let (sub, sup) = self.scripts();
        if sub.is_none() && sup.is_none() {
            base
        } else {
            vec![Node::Scr(base, sub, sup)]
        }
    }
    fn primary(&mut self) -> Vec<Node> {
        if self.depth > 60 {
            self.i = self.t.len();
            return Vec::new();
        }
        let Some(t) = self.peek().cloned() else { return Vec::new() };
        self.i += 1;
        self.depth += 1;
        let out = match t {
            Tok::Text(s) => vec![Node::Run(s)],
            Tok::Op(c) => vec![Node::Run(c.to_string())],
            Tok::Open(c) => {
                let body = self.seq();
                let close = match self.peek() {
                    Some(Tok::Close(e)) => {
                        let e = *e;
                        self.i += 1;
                        e
                    }
                    _ => match c {
                        '[' => ']',
                        '{' => '}',
                        _ => ')',
                    },
                };
                vec![Node::Delim(c, close, body)]
            }
            Tok::Root => vec![Node::Rad(Self::operand(self.primary()))],
            Tok::Nary(c) => {
                let (sub, sup) = self.scripts();
                let body = if matches!(self.peek(), None | Some(Tok::Close(_))) { Vec::new() } else { Self::operand(self.frac()) };
                vec![Node::Nary(c, sub, sup, body)]
            }
            Tok::Close(c) => vec![Node::Run(c.to_string())],
            Tok::Slash => vec![Node::Run("/".into())],
            Tok::Caret => vec![Node::Run("^".into())],
            Tok::Under => vec![Node::Run("_".into())],
        };
        self.depth -= 1;
        out
    }
}

/// The tree of a linear form.
pub fn parse(s: &str) -> Vec<Node> {
    let mut p = Parser { t: tokens(s), i: 0, depth: 0 };
    let mut out = Vec::new();
    while p.i < p.t.len() {
        out.extend(p.seq());
        if let Some(Tok::Close(c)) = p.peek() {
            out.push(Node::Run(c.to_string()));
            p.i += 1;
        }
    }
    out
}

fn omml_seq(nodes: &[Node], out: &mut String) {
    for n in nodes {
        match n {
            Node::Run(s) => out.push_str(&format!("<m:r><m:t>{}</m:t></m:r>", x(s))),
            Node::Frac(a, b) => {
                out.push_str("<m:f><m:num>");
                omml_seq(a, out);
                out.push_str("</m:num><m:den>");
                omml_seq(b, out);
                out.push_str("</m:den></m:f>");
            }
            Node::Scr(base, sub, sup) => {
                let tag = match (sub, sup) {
                    (Some(_), Some(_)) => "sSubSup",
                    (Some(_), None) => "sSub",
                    _ => "sSup",
                };
                out.push_str(&format!("<m:{tag}><m:e>"));
                omml_seq(base, out);
                out.push_str("</m:e>");
                for (k, v) in [("sub", sub), ("sup", sup)] {
                    if let Some(v) = v {
                        out.push_str(&format!("<m:{k}>"));
                        omml_seq(v, out);
                        out.push_str(&format!("</m:{k}>"));
                    }
                }
                out.push_str(&format!("</m:{tag}>"));
            }
            Node::Rad(e) => {
                out.push_str("<m:rad><m:radPr><m:degHide m:val=\"1\"/></m:radPr><m:deg/><m:e>");
                omml_seq(e, out);
                out.push_str("</m:e></m:rad>");
            }
            Node::Delim(a, b, e) => {
                out.push_str("<m:d>");
                if (*a, *b) != ('(', ')') {
                    out.push_str(&format!("<m:dPr><m:begChr m:val=\"{}\"/><m:endChr m:val=\"{}\"/></m:dPr>", x(&a.to_string()), x(&b.to_string())));
                }
                out.push_str("<m:e>");
                omml_seq(e, out);
                out.push_str("</m:e></m:d>");
            }
            Node::Nary(c, sub, sup, e) => {
                out.push_str(&format!("<m:nary><m:naryPr><m:chr m:val=\"{c}\"/>{}{}{}</m:naryPr>", if *c == '∫' || *c == '∮' { "" } else { "<m:limLoc m:val=\"undOvr\"/>" }, if sub.is_none() { "<m:subHide m:val=\"1\"/>" } else { "" }, if sup.is_none() { "<m:supHide m:val=\"1\"/>" } else { "" }));
                for (k, v) in [("sub", sub), ("sup", sup)] {
                    out.push_str(&format!("<m:{k}>"));
                    if let Some(v) = v {
                        omml_seq(v, out);
                    }
                    out.push_str(&format!("</m:{k}>"));
                }
                out.push_str("<m:e>");
                omml_seq(e, out);
                out.push_str("</m:e></m:nary>");
            }
        }
    }
}

/// The OMML of a linear form, as an inline `m:oMath` element.
pub fn omml(linear: &str) -> String {
    let mut out = String::from("<m:oMath xmlns:m=\"http://schemas.openxmlformats.org/officeDocument/2006/math\">");
    omml_seq(&parse(linear), &mut out);
    out.push_str("</m:oMath>");
    out
}

/// An element of OMML read into a small tree.
struct El {
    name: String,
    attrs: Vec<(String, String)>,
    kids: Vec<El>,
    text: String,
}

fn tree(xml: &str) -> Option<El> {
    let evs = events(xml).ok()?;
    let mut stack: Vec<El> = vec![El { name: String::new(), attrs: Vec::new(), kids: Vec::new(), text: String::new() }];
    for (k, e) in evs.iter().enumerate() {
        match &e.kind {
            EvKind::Open { name, attrs } => stack.push(El { name: local(name.as_bytes()), attrs: attrs.clone(), kids: Vec::new(), text: String::new() }),
            EvKind::Empty { name, attrs } => {
                let el = El { name: local(name.as_bytes()), attrs: attrs.clone(), kids: Vec::new(), text: String::new() };
                stack.last_mut()?.kids.push(el);
            }
            EvKind::Close { .. } => {
                let el = stack.pop()?;
                stack.last_mut()?.kids.push(el);
            }
            EvKind::Other => {
                if k > 0
                    && let Some(top) = stack.last_mut()
                    && top.name == "t"
                {
                    top.text.push_str(&unescape(&xml[e.start..e.end]));
                }
            }
        }
        if stack.len() > 200 {
            return None;
        }
    }
    stack.pop()
}

impl El {
    fn kid(&self, n: &str) -> Option<&El> {
        self.kids.iter().find(|k| k.name == n)
    }
    fn prop(&self, pr: &str, n: &str) -> Option<String> {
        self.kid(pr)?.kid(n).and_then(|e| get_attr(&e.attrs, "val").map(unescape))
    }
}

/// A part of a linear form, in round brackets when it needs them to stay
/// one operand.
fn grouped(s: String) -> String {
    let simple = s.chars().count() <= 1 || s.chars().all(|c| c.is_alphanumeric() || c == '.' || c == ',') || (s.starts_with('(') && s.ends_with(')') && balanced_whole(&s));
    if simple { s } else { format!("({s})") }
}

/// Whether the brackets that open and close `s` belong together.
fn balanced_whole(s: &str) -> bool {
    let mut depth = 0i32;
    let n = s.chars().count();
    for (i, c) in s.chars().enumerate() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 && i + 1 < n {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

fn lin(el: &El, out: &mut String) {
    let part = |n: &str| -> String {
        let mut s = String::new();
        if let Some(k) = el.kid(n) {
            for c in &k.kids {
                lin(c, &mut s);
            }
        }
        s
    };
    match el.name.as_str() {
        "r" => {
            for k in el.kids.iter().filter(|k| k.name == "t") {
                out.push_str(&k.text);
            }
        }
        "f" => out.push_str(&format!("{}/{}", grouped(part("num")), grouped(part("den")))),
        "sSub" => out.push_str(&format!("{}_{}", grouped(part("e")), grouped(part("sub")))),
        "sSup" => out.push_str(&format!("{}^{}", grouped(part("e")), grouped(part("sup")))),
        "sSubSup" => out.push_str(&format!("{}_{}^{}", grouped(part("e")), grouped(part("sub")), grouped(part("sup")))),
        "rad" => {
            let deg = part("deg");
            if deg.is_empty() { out.push_str(&format!("√{}", grouped(part("e")))) } else { out.push_str(&format!("√({deg}&{})", part("e"))) }
        }
        "d" => {
            let beg = el.prop("dPr", "begChr").unwrap_or_else(|| "(".into());
            let end = el.prop("dPr", "endChr").unwrap_or_else(|| ")".into());
            let inner: Vec<String> = el.kids.iter().filter(|k| k.name == "e").map(|k| {
                let mut s = String::new();
                for c in &k.kids {
                    lin(c, &mut s);
                }
                s
            }).collect();
            out.push_str(&format!("{beg}{}{end}", inner.join(",")));
        }
        "nary" => {
            out.push_str(&el.prop("naryPr", "chr").unwrap_or_else(|| "∫".into()));
            let (sub, sup) = (part("sub"), part("sup"));
            if !sub.is_empty() {
                out.push_str(&format!("_{}", grouped(sub)));
            }
            if !sup.is_empty() {
                out.push_str(&format!("^{}", grouped(sup)));
            }
            out.push(' ');
            out.push_str(&part("e"));
        }
        "func" => {
            out.push_str(&part("fName"));
            out.push(' ');
            out.push_str(&grouped(part("e")));
        }
        "acc" | "bar" | "groupChr" | "box" | "borderBox" | "limLow" | "limUpp" | "e" | "oMath" | "oMathPara" | "" => {
            for c in &el.kids {
                if !c.name.ends_with("Pr") {
                    lin(c, out);
                }
            }
        }
        n if n.ends_with("Pr") => {}
        _ => {
            for c in &el.kids {
                lin(c, out);
            }
        }
    }
}

/// The linear form of an equation's OMML (`m:oMath` or `m:oMathPara`).
pub fn linear(omml: &str) -> String {
    let Some(root) = tree(omml) else { return String::new() };
    let mut out = String::new();
    lin(&root, &mut out);
    out.trim().to_string()
}

/// A linear form for a property value of the text forms (no `;`, `=`, tabs
/// or line breaks).
pub fn enc(s: &str) -> String {
    s.replace('%', "%25").replace(';', "%3B").replace('=', "%3D").replace(['\t', '\n'], " ").replace(['\u{1e}', '\u{1f}'], "")
}

/// The linear form of a property value.
pub fn dec(s: &str) -> String {
    s.replace("%3D", "=").replace("%3B", ";").replace("%25", "%")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_to_omml_and_back() {
        for (src, want) in [
            ("x^2+y^2=r^2", "x^2+y^2=r^2"),
            ("(a+b)/(c-d)", "(a+b)/(c-d)"),
            ("\\sqrt(x+1)", "√(x+1)"),
            ("\\sum_(i=1)^n i", "∑_(i=1)^n i"),
            ("x_i^2", "x_i^2"),
            ("E=mc^2", "E=mc^2"),
            ("[a+b]", "[a+b]"),
            ("\\alpha\\le\\beta", "α≤β"),
        ] {
            let o = omml(src);
            assert!(o.starts_with("<m:oMath "), "{o}");
            assert!(events(&o).is_ok(), "{o}");
            assert_eq!(linear(&o), want, "{src} → {o}");
        }
        assert!(omml("a/b").contains("<m:f><m:num><m:r><m:t>a</m:t></m:r></m:num><m:den><m:r><m:t>b</m:t></m:r></m:den></m:f>"));
        assert!(omml("\\sum_(i=1)^n i").contains("<m:chr m:val=\"∑\"/>"));
        // Unbalanced or odd input still gives something.
        for s in ["(((", ")))", "^_/", "\\", "\\unknown x", "√", "∑", "a//b", &"(".repeat(500)] {
            assert!(events(&omml(s)).is_ok(), "{s}");
        }
        assert_eq!(dec(&enc("a=b;c%")), "a=b;c%");
    }
}
