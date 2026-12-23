//! Randomised smoke tests for the untrusted-input parsers.
//!
//! These are not a substitute for coverage-guided fuzzing (see `fuzz/` and
//! `docs/fuzzing.md`), but they run on stable Rust in CI and catch the obvious
//! panics — out-of-bounds slicing, `unwrap` on malformed input, runaway
//! recursion — by throwing many random and mutated inputs at each parser and
//! asserting none of them panics.
//!
//! The tests at the end check the writers: texts typed by others stay texts
//! in the mails, calendars, contacts and pages the server makes of them.

use std::panic::{catch_unwind, AssertUnwindSafe};

/// Tiny deterministic PRNG (xorshift64*). Deterministic so a failure reproduces.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn byte(&mut self) -> u8 {
        (self.next() & 0xff) as u8
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Produce one input: either random bytes, or a mutated copy of a seed.
fn generate(rng: &mut Rng, seeds: &[Vec<u8>]) -> Vec<u8> {
    let mode = rng.below(3);
    if mode == 0 || seeds.is_empty() {
        let len = rng.below(512);
        return (0..len).map(|_| rng.byte()).collect();
    }
    let mut buf = seeds[rng.below(seeds.len())].clone();
    // Apply a handful of mutations: bit flips, overwrites, insertions, deletions.
    let rounds = 1 + rng.below(16);
    for _ in 0..rounds {
        if buf.is_empty() {
            buf.push(rng.byte());
            continue;
        }
        match rng.below(4) {
            0 => {
                let i = rng.below(buf.len());
                buf[i] ^= 1 << rng.below(8);
            }
            1 => {
                let i = rng.below(buf.len());
                buf[i] = rng.byte();
            }
            2 => {
                let i = rng.below(buf.len() + 1);
                buf.insert(i, rng.byte());
            }
            _ => {
                let i = rng.below(buf.len());
                buf.remove(i);
            }
        }
    }
    buf
}

const ITERATIONS: usize = 100_000;

#[test]
fn xml_parser_never_panics() {
    let seeds: Vec<Vec<u8>> = [
        r#"<?xml version="1.0"?><soap:Envelope xmlns:soap="x"><soap:Body><m:GetItem xmlns:m="y"><m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape></m:GetItem></soap:Body></soap:Envelope>"#,
        r#"<a b="c&amp;d">text &lt;here&gt; <child/></a>"#,
        r#"<x><![CDATA[ raw < & > ]]></x>"#,
    ]
    .iter()
    .map(|s| s.as_bytes().to_vec())
    .collect();

    let mut rng = Rng(0x1234_5678_9abc_def0);
    for _ in 0..ITERATIONS {
        let input = generate(&mut rng, &seeds);
        let result = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(text) = std::str::from_utf8(&input) {
                let _ = ondura_server::xml::Node::parse(text);
            }
        }));
        assert!(result.is_ok(), "xml parser panicked on input: {input:?}");
    }
}

#[test]
fn mime_parser_never_panics() {
    let seeds: Vec<Vec<u8>> = [
        "From: a@b.c\r\nTo: d@e.f\r\nSubject: Hi\r\nContent-Type: text/plain\r\n\r\nBody\r\n",
        "Content-Type: multipart/mixed; boundary=xx\r\n\r\n--xx\r\nContent-Type: text/plain\r\n\r\nhi\r\n--xx--\r\n",
        "Subject: =?utf-8?B?SGVsbG8=?=\r\nDate: Mon, 1 Jan 2024 00:00:00 +0000\r\n\r\n",
    ]
    .iter()
    .map(|s| s.as_bytes().to_vec())
    .collect();

    let mut rng = Rng(0x0fed_cba9_8765_4321);
    for _ in 0..ITERATIONS {
        let input = generate(&mut rng, &seeds);
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _ = ondura_server::mime::parse_meta(&input);
        }));
        assert!(result.is_ok(), "mime parser panicked on input: {input:?}");
    }
}

#[test]
fn ical_parser_never_panics() {
    let seeds: Vec<Vec<u8>> = [
        "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:1\r\nDTSTART:20240101T100000Z\r\nDTEND:20240101T110000Z\r\nSUMMARY:Meet\r\nRRULE:FREQ=WEEKLY;COUNT=5\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:Europe/Berlin\r\nEND:VTIMEZONE\r\nEND:VCALENDAR\r\n",
    ]
    .iter()
    .map(|s| s.as_bytes().to_vec())
    .collect();

    let mut rng = Rng(0xdead_beef_cafe_babe);
    for _ in 0..ITERATIONS {
        let input = generate(&mut rng, &seeds);
        let result = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(text) = std::str::from_utf8(&input) {
                let _ = ondura_server::ical::parse(text);
            }
        }));
        assert!(result.is_ok(), "ical parser panicked on input: {input:?}");
    }
}

// ------------------------------------------------- texts of others, written

/// Pieces that mean something in one of the formats the server writes.
const PIECES: &[&str] = &[
    "\r\n", "\n", "\r", "\r\n ", "\u{85}", "\u{2028}", "\u{b}", "\0", "\t", " ", "a", "\u{fc}", "\u{1f600}", "\"", "'", ";", ":", ",", "\\", "<", ">", "&", "=", "--", "\r\n\r\n", "Bcc: x@example.net", "Subject: x",
    "=?utf-8?Q?", "?=", "BEGIN:VEVENT", "END:VEVENT", "END:VCALENDAR", "BEGIN:VCARD", "END:VCARD", "ATTENDEE:mailto:x@example.net", "EMAIL:x@example.net", "DTSTART:20200101T000000Z", "@example.net", "<script>", "</b>",
    "<img src=x onerror=alert(1)>", "<a href=\"java\tscript:alert(1)\">", "<!--", "-->", " style=\"", " onclick=", "https://example.net/", "](javascript:alert(1))", "[a](", "![", "`", "**",
];

/// A text somebody else typed: a few of the pieces, some of them often.
fn text(rng: &mut Rng) -> String {
    (0..rng.below(7)).map(|_| PIECES[rng.below(PIECES.len())].repeat(if rng.below(20) == 0 { 40 } else { 1 })).collect()
}

/// Names, addresses, file names and the like go into a mail the server
/// writes, and none of them adds a header line or a part.
#[test]
fn texts_add_no_header_to_a_mail() {
    use ondura_server::{mime, model::Person};
    let mut rng = Rng(0x1357_9bdf_0246_8ace);
    for _ in 0..5_000 {
        let mut t = || text(&mut rng);
        let mail = mime::Outgoing {
            from: Person::new(t(), t()),
            to: vec![Person::new(t(), t()), Person::new(t(), t())],
            cc: vec![Person::new(t(), t())],
            subject: t(),
            text: t(),
            html: Some(t()),
            calendar: Some(("REQUEST".into(), t())),
            headers: vec![("X-Own".into(), t())],
            in_reply_to: Some(t()),
            files: vec![
                mime::File { name: t(), content_type: t(), data: b"data".to_vec(), content_id: Some(t()), inline: true },
                mime::File { name: t(), content_type: t(), data: b"data".to_vec(), content_id: None, inline: false },
            ],
            ..Default::default()
        }
        .build("mail.example.com");
        let raw = String::from_utf8(mail).unwrap();
        let head = &raw[..mime::find_header_end(raw.as_bytes())];
        let names: Vec<&str> = head.trim_end().split("\r\n").map(|l| l.split(':').next().unwrap()).collect();
        assert_eq!(names, ["From", "To", "Cc", "Subject", "Date", "Message-ID", "In-Reply-To", "References", "X-Own", "MIME-Version", "Content-Type"], "{head:?}");
        assert!(!raw.replace("\r\n", "").contains(['\r', '\n']), "{raw:?}");
        // The message, its two containers, three texts and two files.
        assert_eq!(raw.matches("\r\nContent-Type: ").count(), 7, "{raw:?}");
    }
}

/// An event written out is one event with the same guests, and a contact one
/// contact with the same addresses.
#[test]
fn texts_add_no_entry_to_a_calendar_or_an_address_book() {
    use ondura_server::contacts::{parse_vcards, to_vcard};
    use ondura_server::ical::{parse, write_many};
    use ondura_server::model::{Address, Attendee, Contact, Event, Person};
    let mut rng = Rng(0x0bad_cafe_dead_10cc);
    for _ in 0..5_000 {
        let mut t = || text(&mut rng);
        let guest = Attendee { person: Person::new(t(), t()), ..Default::default() };
        let event = || Event { start: 1_800_000_000, end: 1_800_003_600, tz: "Europe/Berlin".into(), ..Default::default() };
        let one = Event { uid: t(), subject: t(), location: t(), body: t(), categories: vec![t(), t()], organizer: Some(Person::new(t(), t())), attendees: vec![guest], online_meeting_url: Some(t()), ..event() };
        let next = Event { uid: "next".into(), subject: "Next".into(), ..event() };
        let ics = write_many(&[one, next], &t());
        let lines = |l: &str| ics.split("\r\n").filter(|x| *x == l).count();
        assert_eq!((lines("BEGIN:VEVENT"), lines("END:VEVENT"), lines("END:VCALENDAR")), (2, 2, 1), "{ics:?}");
        let back = parse(&ics).events;
        assert!(back.len() <= 2 && back.iter().all(|e| e.start == 1_800_000_000 && e.attendees.len() <= 1), "{ics:?}");
        assert!(back.iter().any(|e| e.uid == "next" && e.subject == "Next" && e.attendees.is_empty()), "{ics:?}");

        let home = Address { street: t(), city: t(), ..Default::default() };
        let c = Contact { display_name: t(), first_name: t(), last_name: t(), company: t(), emails: vec![t()], mobile_phone: t(), web_page: t(), notes: t(), categories: vec![t()], home_address: home, ..Default::default() };
        let card = to_vcard(&c, Some(&t()));
        let back = parse_vcards(&card);
        assert!(back.len() <= 1 && back.iter().all(|c| c.emails.len() <= 1), "{card:?}");
    }
}

/// Tags and attributes of what the server makes of HTML and Markdown typed
/// by others: none that run or load something from elsewhere.
#[test]
fn texts_add_no_script_to_a_page() {
    use ondura_server::collab::markdown;
    let mut rng = Rng(0x5eed_5eed_5eed_5eed);
    for _ in 0..20_000 {
        let t = text(&mut rng);
        for html in [ondura_server::signatures::clean_html(&t), markdown::to_html(&markdown::parse(&t)), ondura_server::mime::text_to_html(&t)] {
            for tag in html.split('<').skip(1) {
                let (tag, _) = tag.split_once('>').unwrap_or_else(|| panic!("open tag in {html:?}"));
                let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
                assert!(!["script", "style", "iframe", "object", "embed", "svg", "math", "form", "link", "meta", "base"].contains(&name.as_str()), "{html:?}");
                // Only what stands outside of the quotes is an attribute.
                let attributes: String = tag.split('"').step_by(2).collect::<String>().to_ascii_lowercase();
                assert!(!attributes.split_whitespace().any(|a| a.starts_with("on")), "{html:?}");
                assert!(!tag.to_ascii_lowercase().replace(char::is_whitespace, "").contains("=\"javascript:"), "{html:?}");
            }
        }
    }
}
