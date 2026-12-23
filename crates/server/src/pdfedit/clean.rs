//! What a PDF still carries of things its pages no longer show.
//!
//! Taking a page out of the list, or what a mark covers out of a page, is
//! not enough: the form keeps the values of their fields, the structure for
//! screen readers repeats their texts and describes their pictures, bookmarks
//! repeat their headings, and many programs give all pages one common list of
//! pictures and fonts. Before the file is written anew, what belongs to them
//! is taken out there too.

use super::pagetext::{each, page_content};
use super::*;

/// The lists of a page's resources that lead to something drawn or written.
/// The first three hold pictures and texts.
pub(super) const KINDS: [&str; 5] = ["XObject", "Pattern", "Properties", "Font", "ExtGState"];

impl Changes {
    fn resolve(&self, pdf: &Pdf, o: Option<&Obj>) -> Obj {
        match o {
            Some(Obj::Ref(n, _)) => self.current(pdf, *n),
            Some(o) => o.clone(),
            None => Obj::Null,
        }
    }
    fn dict(&self, pdf: &Pdf, o: Option<&Obj>) -> Dict {
        match self.resolve(pdf, o) {
            Obj::Dict(d) | Obj::Stream(d, _) => d,
            _ => Dict::default(),
        }
    }
    fn list(&self, pdf: &Pdf, o: Option<&Obj>) -> Vec<Obj> {
        match self.resolve(pdf, o) {
            Obj::Array(a) => a,
            _ => Vec::new(),
        }
    }
}

fn number(o: &Obj) -> Option<u32> {
    if let Obj::Ref(n, _) = o { Some(*n) } else { None }
}

/// The document's catalog and its object number.
fn catalog(pdf: &Pdf, ch: &Changes) -> Option<(u32, Dict)> {
    let num = pdf.trailer.get("Root").and_then(number)?;
    Some((num, ch.current(pdf, num).dict()?.clone()))
}

/// Changes a dictionary of the catalog, wherever it stands.
fn in_catalog(pdf: &Pdf, ch: &mut Changes, key: &str, change: impl FnOnce(&Changes, &mut Dict)) {
    let Some((root, mut cat)) = catalog(pdf, ch) else { return };
    let Some(at) = cat.get(key).cloned() else { return };
    let mut d = ch.dict(pdf, Some(&at));
    change(ch, &mut d);
    match at {
        Obj::Ref(n, _) => ch.set(pdf, n, Obj::Dict(d)),
        _ => {
            cat.set(key, Obj::Dict(d));
            ch.set(pdf, root, Obj::Dict(cat));
        }
    }
}

/// Takes the pages in `dropped` out of what all pages share. What was theirs
/// alone joins them there.
pub(super) fn detach(pdf: &Pdf, model: &Model, ch: &mut Changes, dropped: &mut HashSet<u32>) -> Result<()> {
    let pages = dropped.clone();
    let (gone, kept): (Vec<&Page>, Vec<&Page>) = model.pages.iter().partition(|p| pages.contains(&p.num));
    // Some programs put one and the same note or link on several pages.
    let kept: HashSet<u32> = kept.iter().flat_map(|p| p.annots.iter().filter_map(number)).collect();
    dropped.extend(gone.iter().flat_map(|p| p.annots.iter().filter_map(number)).filter(|n| !kept.contains(n)));
    drop_fields(pdf, ch, dropped, Some(&kept));
    structure(pdf, ch, dropped, &pages, None);
    drop_bookmarks(pdf, ch, dropped, &pages);
    drop_previews(pdf, ch, model);
    let loose = gone.iter().filter_map(|p| p.resources.as_ref()).flat_map(|r| behind(pdf, ch, r, &KINDS[..3])).collect();
    tidy(pdf, ch, dropped, &loose, false)
}

/// Takes the widgets in `dropped`, and those of pages in it that aren't on
/// one that is `kept`, out of the form, with the fields that have none left.
/// Without `kept` (a redaction) a field goes with the first of its widgets,
/// and a value it shares with others too.
pub(super) fn drop_fields(pdf: &Pdf, ch: &mut Changes, dropped: &mut HashSet<u32>, kept: Option<&HashSet<u32>>) {
    struct Node {
        num: u32,
        parent: Option<usize>,
        /// Has a name: a field, not just one of the places it is shown at.
        named: bool,
        kids: usize,
        left: usize,
        hit: bool,
        /// Something below it went.
        bare: bool,
        gone: bool,
    }
    let wipe = kept.is_none();
    let Some((_, cat)) = catalog(pdf, ch) else { return };
    let form = ch.dict(pdf, cat.get("AcroForm"));
    let mut nodes: Vec<Node> = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |nodes: &mut Vec<Node>, list: Vec<Obj>, parent: Option<usize>| {
        for num in list.iter().filter_map(number).filter(|n| seen.insert(*n)) {
            nodes.push(Node { num, parent, named: false, kids: 0, left: 0, hit: false, bare: false, gone: false });
        }
    };
    add(&mut nodes, ch.list(pdf, form.get("Fields")), None);
    let mut i = 0;
    while i < nodes.len() {
        let d = ch.dict(pdf, Some(&Obj::Ref(nodes[i].num, 0)));
        let before = nodes.len();
        add(&mut nodes, ch.list(pdf, d.get("Kids")), Some(i));
        let kids = nodes.len() - before;
        if kept.is_some_and(|k| !k.contains(&nodes[i].num)) && d.get("P").and_then(number).is_some_and(|p| dropped.contains(&p)) {
            dropped.insert(nodes[i].num);
        }
        nodes[i].named = d.get("T").is_some();
        (nodes[i].kids, nodes[i].left) = (kids, kids);
        i += 1;
    }
    // Backwards: parents stand before their children.
    for i in (0..nodes.len()).rev() {
        let n = &mut nodes[i];
        n.gone = dropped.contains(&n.num) || (n.kids > 0 && n.left == 0) || (wipe && n.hit);
        let (parent, gone, named, touched) = (n.parent, n.gone, n.named, n.gone || n.bare);
        if gone {
            dropped.insert(n.num);
        }
        if let Some(p) = parent.map(|p| &mut nodes[p]) {
            p.left -= usize::from(gone);
            p.hit |= gone && !named;
            p.bare |= touched;
        }
    }
    let touched = nodes.iter().any(|n| n.gone);
    for n in nodes.iter().filter(|n| !n.gone && n.bare) {
        let mut d = ch.dict(pdf, Some(&Obj::Ref(n.num, 0)));
        let kids = ch.list(pdf, d.get("Kids")).into_iter().filter(|k| number(k).is_none_or(|k| !dropped.contains(&k))).collect();
        d.set("Kids", Obj::Array(kids));
        if wipe {
            for key in ["V", "DV", "RV", "I"] {
                d.remove(key);
            }
        }
        ch.set(pdf, n.num, Obj::Dict(d));
    }
    if !(touched || wipe && form.get("XFA").is_some()) {
        return;
    }
    in_catalog(pdf, ch, "AcroForm", |ch, form| {
        for key in ["Fields", "CO"] {
            if form.get(key).is_some() {
                let left = ch.list(pdf, form.get(key)).into_iter().filter(|f| number(f).is_none_or(|f| !dropped.contains(&f))).collect();
                form.set(key, Obj::Array(left));
            }
        }
        // The same form once more, with all its values.
        form.remove("XFA");
    });
}

#[derive(Clone, Copy, PartialEq)]
enum Fate {
    Same,
    Changed,
    Gone,
}

/// The structure for screen readers, settled for some pages.
struct Structure<'a> {
    pdf: &'a Pdf<'a>,
    ch: &'a mut Changes,
    dropped: &'a mut HashSet<u32>,
    pages: &'a HashSet<u32>,
    /// The pages stay, but objects no longer on them don't (`None`: the pages go).
    loose: Option<&'a HashSet<u32>>,
    fates: HashMap<u32, Fate>,
}

/// Something on a page, not an element of the structure.
fn is_content(d: &Dict) -> bool {
    matches!(d.get("Type").and_then(Obj::name), Some("MCR" | "OBJR")) || d.get("MCID").is_some()
}

impl Structure<'_> {
    /// What an element holds: elements, marked content, objects on a page.
    fn kids(&self, d: &Dict) -> Vec<Obj> {
        match d.get("K") {
            None => Vec::new(),
            Some(k) => match self.ch.resolve(self.pdf, Some(k)) {
                Obj::Array(a) => a,
                _ => vec![k.clone()],
            },
        }
    }

    /// The elements below, with the page they are on unless they say another.
    fn below(&self, d: &Dict, page: Option<u32>, depth: usize, out: &mut Vec<(u32, Option<u32>)>) {
        let page = d.get("Pg").and_then(number).or(page);
        for k in self.kids(d) {
            match &k {
                Obj::Ref(n, _) => out.push((*n, page)),
                Obj::Dict(d) if depth < 32 && !is_content(d) => self.below(d, page, depth + 1, out),
                _ => {}
            }
        }
    }

    /// What becomes of something on `page`.
    fn on(&self, page: Option<u32>, object: Option<u32>) -> Fate {
        if object.is_some_and(|o| self.dropped.contains(&o)) {
            return Fate::Gone;
        }
        match (page.is_some_and(|p| self.pages.contains(&p)), self.loose) {
            (false, _) => Fate::Same,
            (true, None) => Fate::Gone,
            (true, Some(loose)) if object.is_some_and(|o| loose.contains(&o)) => Fate::Gone,
            (true, Some(_)) => Fate::Changed,
        }
    }

    fn content(&self, d: &Dict, page: Option<u32>) -> Fate {
        self.on(d.get("Pg").and_then(number).or(page), d.get("Obj").and_then(number))
    }

    fn settle(&self, d: &mut Dict, page: Option<u32>, depth: usize) -> Fate {
        let page = d.get("Pg").and_then(number).or(page);
        let kids = self.kids(d);
        let had = kids.len();
        let mut left = Vec::with_capacity(had);
        // Without anything in it, it may still describe a picture there.
        let mut touched = had == 0 && self.on(page, None) != Fate::Same;
        for mut k in kids {
            let fate = match &mut k {
                Obj::Int(_) => self.on(page, None),
                Obj::Ref(n, _) => match self.fates.get(n) {
                    Some(f) => *f,
                    None => match self.ch.current(self.pdf, *n) {
                        Obj::Dict(d) if is_content(&d) => self.content(&d, page),
                        _ => Fate::Same,
                    },
                },
                Obj::Dict(d) if is_content(d) => self.content(d, page),
                Obj::Dict(d) if depth < 32 => self.settle(d, page, depth + 1),
                _ => Fate::Same,
            };
            touched |= fate != Fate::Same;
            if fate != Fate::Gone {
                left.push(k);
            }
        }
        if left.is_empty() && (had > 0 || touched && self.loose.is_none()) {
            return Fate::Gone;
        }
        if !touched {
            return Fate::Same;
        }
        if had > 0 {
            d.set("K", Obj::Array(left));
        }
        // These stand for all that is in it.
        for key in ["ActualText", "Alt", "E", "T", "AF", "Phoneme"] {
            d.remove(key);
        }
        if let Some(a) = d.get("A") {
            let attributes = match self.ch.resolve(self.pdf, Some(a)) {
                Obj::Array(a) => a.iter().map(|a| self.ch.resolve(self.pdf, Some(a))).collect(),
                a => vec![a],
            };
            let plain: Vec<Obj> = attributes.into_iter().filter_map(plain_attributes).collect();
            if plain.is_empty() { d.remove("A") } else { d.set("A", Obj::Array(plain)) }
        }
        Fate::Changed
    }
}

/// Attributes of an element without texts (the summary of a table, say) and
/// without what a program noted about it.
fn plain_attributes(a: Obj) -> Option<Obj> {
    match a {
        Obj::Dict(mut d) | Obj::Stream(mut d, _) => {
            d.0.retain(|(k, v)| k != "Length" && k != "Filter" && !matches!(v, Obj::Str(_)));
            (d.get("O").and_then(Obj::name) != Some("UserProperties")).then_some(Obj::Dict(d))
        }
        // The revision of the one before.
        Obj::Int(_) => None,
        other => Some(other),
    }
}

/// Takes what is on `pages` out of the structure for screen readers, and the
/// texts that stand for it. With `loose` the pages stay: only the texts go,
/// and objects no longer on them.
pub(super) fn structure(pdf: &Pdf, ch: &mut Changes, dropped: &mut HashSet<u32>, pages: &HashSet<u32>, loose: Option<&HashSet<u32>>) {
    let Some((_, cat)) = catalog(pdf, ch) else { return };
    let Some(at) = cat.get("StructTreeRoot") else { return };
    let mut root = ch.dict(pdf, Some(at));
    let mut s = Structure { pdf, ch: &mut *ch, dropped, pages, loose, fates: HashMap::new() };
    let mut parts = Vec::new();
    s.below(&root, None, 0, &mut parts);
    let mut seen: HashSet<u32> = parts.iter().map(|p| p.0).collect();
    let mut i = 0;
    while let Some((num, page)) = parts.get(i).copied() {
        i += 1;
        let Obj::Dict(d) = s.ch.current(pdf, num) else { continue };
        if !is_content(&d) {
            let mut more = Vec::new();
            s.below(&d, page, 0, &mut more);
            parts.extend(more.into_iter().filter(|p| seen.insert(p.0)));
        }
    }
    // Backwards: what an element holds is settled first.
    for (num, page) in parts.into_iter().rev() {
        let Obj::Dict(mut d) = s.ch.current(pdf, num) else { continue };
        if is_content(&d) {
            continue;
        }
        let fate = s.settle(&mut d, page, 0);
        s.fates.insert(num, fate);
        match fate {
            Fate::Same => {}
            Fate::Changed => s.ch.set(pdf, num, Obj::Dict(d)),
            Fate::Gone => {
                s.dropped.insert(num);
            }
        }
    }
    match s.settle(&mut root, None, 0) {
        Fate::Same => {}
        Fate::Changed => in_catalog(pdf, ch, "StructTreeRoot", |_, d| *d = root),
        Fate::Gone => {
            if let Some((num, mut cat)) = catalog(pdf, ch) {
                cat.remove("StructTreeRoot");
                cat.remove("MarkInfo");
                ch.set(pdf, num, Obj::Dict(cat));
            }
        }
    }
}

/// Takes out the bookmarks that lead to `pages`: their titles mostly are
/// headings from there.
fn drop_bookmarks(pdf: &Pdf, ch: &mut Changes, dropped: &mut HashSet<u32>, pages: &HashSet<u32>) {
    struct Mark {
        num: u32,
        kids: Vec<usize>,
        /// How many bookmarks are seen below it.
        shown: i64,
        changed: bool,
        gone: bool,
    }
    let Some((_, cat)) = catalog(pdf, ch) else { return };
    let Some(top) = cat.get("Outlines").and_then(number) else { return };
    let named = destinations(pdf, ch, &cat);
    let leads_there = |ch: &Changes, d: &Dict| {
        let mut to = ch.resolve(pdf, d.get("Dest").or(ch.dict(pdf, d.get("A")).get("D")));
        if let Some(name) = destination_name(&to) {
            to = ch.resolve(pdf, named.get(&name));
        }
        if let Obj::Dict(d) = &to {
            to = ch.resolve(pdf, d.get("D"));
        }
        to.array().and_then(<[Obj]>::first).and_then(number).is_some_and(|p| pages.contains(&p))
    };
    let mark = |num| Mark { num, kids: Vec::new(), shown: 0, changed: false, gone: false };
    let mut marks = vec![mark(top)];
    let mut seen = HashSet::from([top]);
    let mut i = 0;
    while i < marks.len() {
        let mut next = ch.dict(pdf, Some(&Obj::Ref(marks[i].num, 0))).get("First").and_then(number);
        while let Some(num) = next.filter(|n| seen.insert(*n)) {
            let at = marks.len();
            marks[i].kids.push(at);
            marks.push(mark(num));
            next = ch.dict(pdf, Some(&Obj::Ref(num, 0))).get("Next").and_then(number);
        }
        i += 1;
    }
    for i in (0..marks.len()).rev() {
        let num = marks[i].num;
        let mut d = ch.dict(pdf, Some(&Obj::Ref(num, 0)));
        let left: Vec<usize> = marks[i].kids.iter().copied().filter(|k| !marks[*k].gone).collect();
        let dead = i > 0 && leads_there(ch, &d);
        if dead && left.is_empty() {
            marks[i].gone = true;
            dropped.insert(num);
            continue;
        }
        let open = i == 0 || ch.resolve(pdf, d.get("Count")).num().is_some_and(|c| c > 0.0);
        let below: i64 = left.iter().map(|k| 1 + marks[*k].shown).sum();
        marks[i].shown = if open { below } else { 0 };
        marks[i].changed = left.len() < marks[i].kids.len() || left.iter().any(|k| marks[*k].changed);
        if dead {
            d.remove("Dest");
            d.remove("A");
        } else if !marks[i].changed {
            continue;
        }
        for key in ["First", "Last", "Count"] {
            d.remove(key);
        }
        if let (Some(first), Some(last)) = (left.first(), left.last()) {
            d.set("First", Obj::Ref(marks[*first].num, pdf.generation(marks[*first].num)));
            d.set("Last", Obj::Ref(marks[*last].num, pdf.generation(marks[*last].num)));
            d.set("Count", Obj::Int(if open { below } else { -below }));
        }
        ch.set(pdf, num, Obj::Dict(d));
        for (at, k) in left.iter().enumerate() {
            let num = marks[*k].num;
            let mut d = ch.dict(pdf, Some(&Obj::Ref(num, 0)));
            for (key, other) in [("Prev", at.checked_sub(1)), ("Next", Some(at + 1))] {
                match other.and_then(|o| left.get(o)).map(|o| marks[*o].num) {
                    Some(other) => d.set(key, Obj::Ref(other, pdf.generation(other))),
                    None => d.remove(key),
                }
            }
            ch.set(pdf, num, Obj::Dict(d));
        }
    }
}

fn destination_name(o: &Obj) -> Option<Vec<u8>> {
    match o {
        Obj::Str(s) => Some(s.clone()),
        Obj::Name(n) => Some(n.chars().map(|c| c as u8).collect()),
        _ => None,
    }
}

/// Places in the document that have a name.
fn destinations(pdf: &Pdf, ch: &Changes, cat: &Dict) -> HashMap<Vec<u8>, Obj> {
    let mut out: HashMap<Vec<u8>, Obj> = ch.dict(pdf, cat.get("Dests")).0.into_iter().map(|(k, v)| (k.chars().map(|c| c as u8).collect(), v)).collect();
    let mut todo: Vec<Obj> = ch.dict(pdf, cat.get("Names")).get("Dests").cloned().into_iter().collect();
    let mut seen = HashSet::new();
    while let Some(node) = todo.pop() {
        if number(&node).is_some_and(|n| !seen.insert(n)) {
            continue;
        }
        let d = ch.dict(pdf, Some(&node));
        todo.extend(ch.list(pdf, d.get("Kids")).into_iter().filter(|k| number(k).is_some()));
        for [name, place] in ch.list(pdf, d.get("Names")).as_chunks::<2>().0 {
            if let Some(name) = destination_name(&ch.resolve(pdf, Some(name))) {
                out.insert(name, place.clone());
            }
        }
    }
    out
}

/// Takes out what programs keep of the whole document: their own copy of it,
/// with the catalog or a page, and small pictures of its pages among the
/// properties.
pub(super) fn drop_previews(pdf: &Pdf, ch: &mut Changes, model: &Model) {
    for page in &model.pages {
        let mut d = ch.dict(pdf, Some(&Obj::Ref(page.num, 0)));
        if d.get("PieceInfo").is_some() {
            d.remove("PieceInfo");
            ch.set(pdf, page.num, Obj::Dict(d));
        }
    }
    let Some((num, mut cat)) = catalog(pdf, ch) else { return };
    let mut any = cat.get("PieceInfo").is_some();
    cat.remove("PieceInfo");
    if let Obj::Stream(d, raw) = ch.resolve(pdf, cat.get("Metadata")) {
        let pictures = |xml: &[u8]| find(xml, b"Thumbnails", 0).is_some() || find(xml, b"xmpGImg", 0).is_some();
        // UTF-16 or not.
        let xml: Vec<u8> = decode(&d, &raw).unwrap_or_default().into_iter().filter(|b| *b != 0).collect();
        if xml.is_empty() || pictures(&xml) {
            any = true;
            cat.remove("Metadata");
        }
    }
    if any {
        ch.set(pdf, num, Obj::Dict(cat));
    }
}

/// The objects a list of resources leads to: itself, the lists in it of
/// these `kinds`, and what they name.
pub(super) fn behind(pdf: &Pdf, ch: &Changes, res: &Obj, kinds: &[&str]) -> Vec<u32> {
    let d = ch.dict(pdf, Some(res));
    let mut out: Vec<u32> = number(res).into_iter().collect();
    for list in kinds.iter().filter_map(|k| d.get(k)) {
        out.extend(number(list));
        out.extend(ch.dict(pdf, Some(list)).0.iter().filter_map(|(_, o)| number(o)));
    }
    out
}

/// What content asks its resources for.
#[derive(Default)]
pub(super) struct Used {
    names: HashSet<(&'static str, String)>,
    /// Not all of it could be read.
    all: bool,
}

/// What `contents` use of `res`, also through forms, patterns and fonts that
/// bring no resources of their own: these take the ones they are used with.
pub(super) fn used(pdf: &Pdf, ch: &Changes, contents: Vec<Vec<u8>>, res: &Dict) -> Used {
    let lists = KINDS.map(|k| (k, ch.dict(pdf, res.get(k))));
    let mut used = Used::default();
    let mut seen = HashSet::new();
    let mut todo = contents;
    while let Some(content) = todo.pop() {
        let mut new = Vec::new();
        let read = each(&content, |op| {
            let kind = match &*op.name {
                "Do" => "XObject",
                "Tf" => "Font",
                "gs" => "ExtGState",
                "scn" | "SCN" => "Pattern",
                "BDC" | "DP" => "Properties",
                _ => return Ok(()),
            };
            if let Some(name) = op.args.iter().rev().find_map(Obj::name)
                && used.names.insert((kind, name.to_string()))
            {
                new.push((kind, name.to_string()));
            }
            Ok(())
        });
        used.all |= read.is_err();
        for (kind, name) in new {
            let Some(o) = lists.iter().find(|(k, _)| *k == kind).and_then(|(_, list)| list.get(&name)) else { continue };
            if number(o).is_some_and(|n| !seen.insert(n)) {
                continue;
            }
            let x = match (kind, ch.resolve(pdf, Some(o))) {
                ("Properties", _) => continue,
                ("ExtGState", Obj::Dict(d)) => ch.resolve(pdf, ch.dict(pdf, d.get("SMask")).get("G")),
                (_, x) => x,
            };
            if x.dict().is_none_or(|d| d.get("Resources").is_some()) {
                continue;
            }
            for content in drawn(pdf, ch, &x) {
                match content {
                    Ok(c) => todo.push(c),
                    Err(_) => used.all = true,
                }
            }
        }
    }
    used
}

/// The content of a form or pattern, of all glyphs of a font that are drawn,
/// or of a page outside the list of pages.
fn drawn(pdf: &Pdf, ch: &Changes, x: &Obj) -> Vec<Result<Vec<u8>>> {
    match x {
        Obj::Stream(d, _) if d.get("Subtype").and_then(Obj::name) == Some("Image") => vec![],
        Obj::Stream(d, raw) => vec![decode(d, raw)],
        Obj::Dict(d) if d.get("CharProcs").is_some() => {
            let glyphs = ch.dict(pdf, d.get("CharProcs")).0;
            glyphs.iter().filter_map(|(_, g)| if let Obj::Stream(d, raw) = ch.resolve(pdf, Some(g)) { Some(decode(&d, &raw)) } else { None }).collect()
        }
        Obj::Dict(d) => {
            let mut out = vec![page_content(&|o| ch.resolve(pdf, Some(o)), d)];
            // Notes drawn without resources of their own.
            for note in ch.list(pdf, d.get("Annots")) {
                for (_, look) in ch.dict(pdf, ch.dict(pdf, Some(&note)).get("AP")).0 {
                    let states = match ch.resolve(pdf, Some(&look)) {
                        Obj::Dict(d) => d.0.iter().map(|(_, s)| ch.resolve(pdf, Some(s))).collect(),
                        one => vec![one],
                    };
                    out.extend(states.iter().filter_map(|s| match s {
                        Obj::Stream(d, raw) if d.get("Resources").is_none() => Some(decode(d, raw)),
                        _ => None,
                    }));
                }
            }
            out
        }
        _ => vec![],
    }
}

/// `res` without what isn't used of it. `None`: all of it is.
pub(super) fn pruned(pdf: &Pdf, ch: &Changes, res: &Dict, used: &Used) -> Option<Dict> {
    if used.all {
        return None;
    }
    let mut out = res.clone();
    let mut any = false;
    for kind in KINDS {
        let list = ch.dict(pdf, res.get(kind)).0;
        let had = list.len();
        let left: Vec<_> = list.into_iter().filter(|(name, _)| used.names.contains(&(kind, name.clone()))).collect();
        if left.len() < had {
            any = true;
            if left.is_empty() { out.remove(kind) } else { out.set(kind, Obj::Dict(Dict(left))) }
        }
    }
    any.then_some(out)
}

/// Takes out of the resources still in use what only content that is gone
/// has used: `loose` holds the objects that led there. What can't be read
/// keeps all of its own, or with `strict` is an error.
pub(super) fn tidy(pdf: &Pdf, ch: &mut Changes, dropped: &HashSet<u32>, loose: &HashSet<u32>, strict: bool) -> Result<()> {
    let Some((_, cat)) = catalog(pdf, ch) else { return Ok(()) };
    let Some(top) = cat.get("Pages").and_then(number).filter(|_| !loose.is_empty()) else { return Ok(()) };
    let mentions = |ch: &Changes, res: &Obj| behind(pdf, ch, res, &KINDS).iter().any(|n| loose.contains(n));
    let still_used = |ch: &Changes, x: &Obj, list: &Dict| -> Result<Option<Dict>> {
        let (read, broken): (Vec<_>, Vec<_>) = drawn(pdf, ch, x).into_iter().partition(Result::is_ok);
        let mut used = used(pdf, ch, read.into_iter().flatten().collect(), list);
        used.all |= !broken.is_empty();
        if used.all && strict {
            bail!("Another page of this PDF can't be read, and may still hold what was marked.");
        }
        Ok(pruned(pdf, ch, list, &used))
    };
    // Pages, with what they take from the nodes above them.
    let mut todo = vec![(top, None)];
    let mut seen = HashSet::new();
    while let Some((num, above)) = todo.pop() {
        if dropped.contains(&num) || !seen.insert(num) {
            continue;
        }
        let mut d = ch.dict(pdf, Some(&Obj::Ref(num, 0)));
        let own = d.get("Resources").cloned();
        let kids = ch.list(pdf, d.get("Kids"));
        let Some(res) = own.clone().or(above) else {
            todo.extend(kids.iter().filter_map(number).map(|k| (k, None)));
            continue;
        };
        let loose_here = mentions(ch, &res);
        if !kids.is_empty() && d.get("Type").and_then(Obj::name) != Some("Page") {
            todo.extend(kids.iter().filter_map(number).map(|k| (k, Some(res.clone()))));
            // Each page below gets what it uses.
            if own.is_some() && loose_here {
                d.remove("Resources");
                ch.set(pdf, num, Obj::Dict(d));
            }
            continue;
        }
        if !loose_here {
            continue;
        }
        let list = ch.dict(pdf, Some(&res));
        match still_used(ch, &Obj::Dict(d.clone()), &list)? {
            Some(new) => d.set("Resources", Obj::Dict(new)),
            None if own.is_none() => d.set("Resources", res),
            None => continue,
        }
        ch.set(pdf, num, Obj::Dict(d));
    }
    // Forms, patterns and drawn fonts, wherever they are used.
    for num in reachable(pdf, ch, dropped) {
        if seen.contains(&num) {
            continue;
        }
        let mut x = ch.current(pdf, num);
        let Some(res) = x.dict().and_then(|d| d.get("Resources")).filter(|r| mentions(ch, r)) else { continue };
        let list = ch.dict(pdf, Some(res));
        if let (Some(new), Obj::Dict(d) | Obj::Stream(d, _)) = (still_used(ch, &x, &list)?, &mut x) {
            d.set("Resources", Obj::Dict(new));
            ch.set(pdf, num, x);
        }
    }
    // Of the form's own list only fonts are used by their names, and none that is drawn.
    let form = ch.dict(pdf, cat.get("AcroForm"));
    if form.get("DR").is_some_and(|r| mentions(ch, r)) {
        in_catalog(pdf, ch, "AcroForm", |ch, form| {
            let mut list = ch.dict(pdf, form.get("DR"));
            let mut fonts = ch.dict(pdf, list.get("Font"));
            fonts.0.retain(|(_, f)| ch.dict(pdf, Some(f)).get("CharProcs").is_none());
            for kind in KINDS {
                list.remove(kind);
            }
            form.set("DR", Obj::Dict(list.with("Font", Obj::Dict(fonts))));
        });
    }
    Ok(())
}

/// The objects still used by the document, from its catalog and properties on.
pub(super) fn reachable(pdf: &Pdf, ch: &Changes, dropped: &HashSet<u32>) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    let mut todo: Vec<u32> = ["Root", "Info"].iter().filter_map(|k| pdf.trailer.get(k).and_then(number)).collect();
    while let Some(num) = todo.pop() {
        if out.contains(&num) || dropped.contains(&num) {
            continue;
        }
        let mut o = ch.current(pdf, num);
        if let Obj::Stream(d, _) = &mut o {
            d.remove("Length");
        }
        if !matches!(o, Obj::Null) {
            refs_in(&o, &mut todo);
            out.insert(num);
        }
    }
    out
}

/// An object that goes into another file: a page, form, pattern or font only
/// takes along the resources it uses, not all of a list it shares.
pub(super) fn alone(pdf: &Pdf, mut x: Obj) -> Obj {
    let Some(res) = x.dict().and_then(|d| d.get("Resources")) else { return x };
    let ch = Changes::new(pdf);
    let list = pdf.rdict(Some(res));
    let read: Result<Vec<_>> = drawn(pdf, &ch, &x).into_iter().collect();
    if let Ok(contents) = read
        && let Some(own) = pruned(pdf, &ch, &list, &used(pdf, &ch, contents, &list))
        && let Obj::Dict(d) | Obj::Stream(d, _) = &mut x
    {
        d.set("Resources", Obj::Dict(own));
    }
    x
}

#[cfg(test)]
mod tests {
    use super::redact::tests::{file, inside, stream};
    use super::*;

    /// Two pages that share much, and all that tells of the first one.
    fn two_pages() -> Vec<String> {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [20 0 R 22 0 R 25 0 R] /DR << /XObject << /X 10 0 R >> /Font << /Helv 9 0 R /F2 13 0 R >> /ExtGState << /G << /SMask << /G 10 0 R >> >> >> >> >> /StructTreeRoot 30 0 R /Outlines 40 0 R /Names << /Dests << /Names [(eins) [3 0 R /Fit] (zwei) << /D [4 0 R /Fit] >>] >> >> >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 6 0 R /Resources 5 0 R /Annots [20 0 R 23 0 R 26 0 R 28 0 R] >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 7 0 R /Resources 5 0 R /Annots [24 0 R 27 0 R 28 0 R] /PieceInfo << /Prog << /Private (WHOLE-SECRET) >> >> >>".into(),
            "<< /Font << /F1 9 0 R /F2 13 0 R >> /XObject << /Im1 10 0 R /Im2 11 0 R /Fm 12 0 R /Fm2 14 0 R >> >>".into(),
            stream("", "q /Im1 Do Q BT /F2 12 Tf 72 700 Td (PAGE-SECRET) Tj ET"),
            stream("", "q /Im2 Do Q /Fm Do BT /F1 12 Tf 72 700 Td (Zweite) Tj ET"),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 9 9] /Filter /FlateDecode", ""),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            stream("/Type /XObject /Subtype /Image", "PIC-SECRET"),
            stream("/Type /XObject /Subtype /Image", "PIC-OTHER"),
            // A form with the same list.
            stream("/Type /XObject /Subtype /Form /BBox [0 0 9 9] /Resources 5 0 R", "/Im2 Do"),
            "<< /Type /Font /Subtype /Type3 /Name /FONT-SECRET /FontMatrix [1 0 0 1 0 0] /CharProcs << >> >>".into(),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 9 9]", "(Notiz) Tj"),
        ];
        objects.resize(19, "null".into());
        objects.extend([
            // 20: a field of the first page; 22: one on both; 25: one per page below a name.
            "<< /Type /Annot /Subtype /Widget /T (a) /FT /Tx /V (VALUE-SECRET) /Rect [0 0 9 9] >>".to_string(),
            "null".into(),
            "<< /T (b) /FT /Tx /V (Beide) /Kids [23 0 R 24 0 R] >>".into(),
            "<< /Type /Annot /Subtype /Widget /Parent 22 0 R /Rect [0 0 9 9] /MK << /CA (MK-SECRET) >> >>".into(),
            "<< /Type /Annot /Subtype /Widget /Parent 22 0 R /Rect [0 0 9 9] >>".into(),
            "<< /T (c) /Kids [26 0 R 27 0 R] >>".into(),
            "<< /Type /Annot /Subtype /Widget /Parent 25 0 R /T (eins) /FT /Tx /V (KID-SECRET) /Rect [0 0 9 9] >>".into(),
            "<< /Type /Annot /Subtype /Widget /Parent 25 0 R /T (zwei) /FT /Tx /V (Kind) /Rect [0 0 9 9] >>".into(),
            // A link both pages list.
            "<< /Type /Annot /Subtype /Link /Rect [0 0 9 9] /A << /S /URI /URI (https://example.com/) >> /AP << /N 29 0 R /D << /Off 8 0 R >> >> >>".into(),
            // Drawn with what the page has.
            stream("/Type /XObject /Subtype /Form /BBox [0 0 9 9]", "/Fm2 Do"),
            // 30: the structure. The second element is on both pages.
            "<< /Type /StructTreeRoot /K 31 0 R >>".into(),
            "<< /S /Document /P 30 0 R /K [32 0 R 33 0 R 34 0 R] >>".into(),
            "<< /S /P /P 31 0 R /Pg 3 0 R /ActualText (TEXT-SECRET) /K 0 >>".into(),
            "<< /S /Table /P 31 0 R /Alt (BOTH-SECRET) /K [<< /Type /MCR /Pg 3 0 R /MCID 1 >> << /Type /MCR /Pg 4 0 R /MCID 0 >> << /S /Link /Pg 3 0 R /K << /Type /OBJR /Obj 28 0 R >> /Alt (LINK-SECRET) >>] >>".into(),
            "<< /S /P /P 31 0 R /Pg 4 0 R /Alt (Bleibt) /K 1 >>".into(),
        ]);
        objects.resize(39, "null".into());
        objects.extend([
            // 40: bookmarks. The first leads there, with one below it that doesn't.
            "<< /Type /Outlines /First 41 0 R /Last 44 0 R /Count 4 >>".to_string(),
            "<< /Title (Kapitel) /Parent 40 0 R /Next 43 0 R /Dest [3 0 R /Fit] /First 42 0 R /Last 42 0 R /Count 1 >>".into(),
            "<< /Title (Unterkapitel) /Parent 41 0 R /A << /S /GoTo /D (zwei) >> >>".into(),
            "<< /Title (MARK-SECRET) /Parent 40 0 R /Prev 41 0 R /Next 44 0 R /A << /S /GoTo /D (eins) >> >>".into(),
            "<< /Title (Ende) /Parent 40 0 R /Prev 43 0 R /Dest [4 0 R /Fit] >>".into(),
        ]);
        objects
    }

    /// Lists that lead back to themselves.
    fn circles() -> Vec<String> {
        vec![
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R] >> /StructTreeRoot 7 0 R /Outlines 8 0 R /Names << /Dests 9 0 R >> >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /Resources 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 10 0 R /Annots [6 0 R] >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 10 0 R >>".into(),
            "<< /XObject << /F 11 0 R /G 12 0 R >> >>".into(),
            "<< /T (a) /FT /Tx /Kids [6 0 R 6 0 R] /Rect [0 0 9 9] >>".into(),
            "<< /Type /StructTreeRoot /K [13 0 R 7 0 R] >>".into(),
            "<< /First 14 0 R /Last 14 0 R >>".into(),
            "<< /Kids [9 0 R] /Names [(a) [3 0 R /Fit] (b)] >>".into(),
            stream("", "/F Do"),
            stream("/Subtype /Form /BBox [0 0 9 9]", "/F Do /G Do"),
            stream("/Subtype /Form /BBox [0 0 9 9] /Resources 5 0 R", "/F Do /G Do"),
            "<< /S /P /Pg 3 0 R /K [13 0 R 0] >>".into(),
            "<< /Title (x) /First 14 0 R /Next 14 0 R /Dest (a) >>".into(),
        ]
    }

    /// A page taken out leaves nothing of what it showed: in the form, the
    /// structure, the bookmarks, and lists of pictures all pages share.
    #[test]
    fn a_removed_page_is_gone_everywhere() {
        let orig = file(&two_pages());
        let mut st = State::parse(&read_pdf(&orig).unwrap());
        st.pages.remove(0);
        let out = write_onto(&orig, &st.text()).unwrap();
        let all = inside(&out);
        assert!(!all.contains("SECRET"), "{all}");
        for kept in ["PIC-OTHER", "(Zweite)", "(Beide)", "(Kind)", "(Bleibt)", "example.com", "(Kapitel)", "(Unterkapitel)", "(Ende)", "/Helvetica", "(Notiz) Tj"] {
            assert!(all.contains(kept), "{kept} is gone: {all}");
        }
        let pdf = Pdf::load(&out).unwrap();
        let ch = Changes::new(&pdf);
        let at = |n| pdf.rdict(Some(&Obj::Ref(n, 0)));
        assert_eq!(Model::read(&pdf).unwrap().fields.iter().map(|f| f.field.n.clone()).collect::<Vec<_>>(), ["b", "c.zwei"]);
        assert_eq!((at(22).get("Kids"), at(25).get("Kids")), (Some(&Obj::Array(vec![Obj::Ref(24, 0)])), Some(&Obj::Array(vec![Obj::Ref(27, 0)]))));
        assert_eq!(at(31).get("K"), Some(&Obj::Array(vec![Obj::Ref(33, 0), Obj::Ref(34, 0)])));
        assert_eq!(ch.list(&pdf, at(33).get("K")).len(), 1);
        assert_eq!((at(40).get("Count"), at(41).get("Next"), at(41).get("Dest"), at(44).get("Prev")), (Some(&Obj::Int(3)), Some(&Obj::Ref(44, 0)), None, Some(&Obj::Ref(41, 0))));
        // Put into another file, a page brings along only what it uses.
        let sources = |_: &str| Some(orig.clone());
        let mut st = State::parse(&read_pdf(&redact::tests::sample()).unwrap());
        st.pages.push(PageLine { o: 100, r: 0, b: [0.0; 4], s: Some("other.pdf".into()), i: Some(1) });
        let all = inside(&write_with(&redact::tests::sample(), &st.text(), &sources).unwrap());
        assert!(all.contains("PIC-OTHER") && !all.contains("PAGE-SECRET") && !all.contains("FONT-SECRET"), "{all}");
    }

    #[test]
    fn circles_come_to_an_end() {
        let orig = file(&circles());
        let mut st = State::parse(&read_pdf(&orig).unwrap());
        st.pages.remove(0);
        assert_eq!(State::parse(&read_pdf(&write_onto(&orig, &st.text()).unwrap()).unwrap()).pages.len(), 1);
        redact::tests::erased(&orig, &[[0.0, 0.0, 5.0, 5.0]]);
    }

    /// Whatever stands in an object instead of what belongs there.
    #[test]
    fn odd_objects_are_survived() {
        const ODD: [&str; 30] = [
            "99999999999", "-1", "1e400", "0", "0.00001", "null", "[", "]", "<<", ">>", "(", ")", "<", "3 0 R", "5 0 R", "/X", "/F1", "q", "Q", "BT", "ET", "cm", "Do", "Tj", "[(a) 1e9] TJ", "W n", "BI /W 9 ID x EI", "EMC", "/Span << /MCID 0 >> BDC", "0 0 700 900 re f",
        ];
        let mut at = 4711u64;
        let mut below = |n: usize| {
            for (left, by) in [(true, 13), (false, 7), (true, 17)] {
                at ^= if left { at << by } else { at >> by };
            }
            (at % n as u64) as usize
        };
        for objects in [two_pages(), circles()] {
            for _ in 0..300 {
                let mut objects = objects.clone();
                for _ in 0..1 + below(4) {
                    let object = below(objects.len());
                    let mut words: Vec<&str> = objects[object].split(' ').collect();
                    let word = below(words.len());
                    match below(3) {
                        0 => words[word] = ODD[below(ODD.len())],
                        1 => words.insert(word, ODD[below(ODD.len())]),
                        _ => _ = words.remove(word),
                    }
                    objects[object] = words.join(" ");
                }
                let orig = file(&objects);
                let Ok(text) = read_pdf(&orig) else { continue };
                let mut st = State::parse(&text);
                let mark = |p| Annot { id: "m".into(), p, k: "redact".into(), q: vec![60.0, 720.0, 100.0, 720.0, 60.0, 690.0, 100.0, 690.0], ..Default::default() };
                st.annots.extend([mark(0), mark(1)]);
                let _ = redact(&orig, &st.text(), &no_sources);
                if !st.pages.is_empty() {
                    st.pages.remove(0);
                    let _ = write_onto(&orig, &st.text());
                }
            }
        }
    }
}
