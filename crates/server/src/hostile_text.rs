//! Text from outside, one character or one number at a time: whatever a
//! sender, a website or a file puts where a parser expects an ASCII letter
//! or a sensible number, the parser answers and never panics. A panic ends
//! the request at best; in a background worker it stops the work of
//! everybody, again and again as long as the text is there.
//!
//! Unlike the randomised tests (`tests/fuzz_smoke.rs`) these try every
//! position of a sample. What they are after: a string cut at a byte that is
//! in the middle of a character, and dates and counts that overflow.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Once;

/// Characters of two to four bytes, spaces that aren't ASCII, characters
/// whose lower case has another length, and control characters. The first
/// three do for a long sample.
const ODD: [&str; 9] = ["ä", "\u{3000}", "😀", "€", "\u{a0}", "İ", "\u{212a}", "\0", "\r"];

const NUMBERS: [&str; 9] = ["", "0", "-1", "99", "4294967295", "2147483648", "9223372036854775807", "99999999999999999999999", "+262142"];

/// Every variant of `sample`: each character replaced by, and each position
/// filled with, an odd one; each number replaced by an extreme one; cut off
/// anywhere.
fn variants(sample: &str) -> Vec<String> {
    let mut out = Vec::new();
    let odd = if sample.len() > 300 { &ODD[..3] } else { &ODD[..] };
    for (i, c) in sample.char_indices().chain([(sample.len(), '\0')]) {
        let after = sample.get(i + c.len_utf8()..).unwrap_or("");
        for odd in odd {
            out.push(format!("{}{odd}{}", &sample[..i], &sample[i..]));
            out.push(format!("{}{odd}{after}", &sample[..i]));
        }
        out.push(sample[..i].to_string());
    }
    let digits: Vec<bool> = sample.bytes().map(|b| b.is_ascii_digit()).collect();
    let mut i = 0;
    while i < digits.len() {
        let end = i + digits[i..].iter().take_while(|d| **d).count();
        if end > i {
            for n in NUMBERS {
                out.push(format!("{}{n}{}", &sample[..i], &sample[end..]));
            }
            i = end;
        } else {
            i += 1;
        }
    }
    out
}

/// Runs `f` on every variant of the samples; reports each place that
/// panicked once.
fn holds(what: &str, samples: &[&str], f: impl Fn(&str)) {
    // Panics in here are noted instead of printed; the hook is the process's.
    thread_local!(static AT: RefCell<Option<String>> = const { RefCell::new(None) });
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let print = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |i| {
            if !AT.with(|a| a.borrow_mut().as_mut().map(|a| *a = format!("{i}")).is_some()) {
                print(i);
            }
        }));
    });
    AT.with(|a| *a.borrow_mut() = Some(String::new()));
    let mut broken: BTreeMap<String, String> = BTreeMap::new();
    for s in samples {
        for v in variants(s) {
            if catch_unwind(AssertUnwindSafe(|| f(&v))).is_err() {
                let at = AT.with(|a| a.borrow().clone()).unwrap_or_default();
                // The place and the kind of message, without the values in it.
                let place = at.chars().filter(|c| !c.is_ascii_digit()).take(120).collect();
                broken.entry(place).or_insert_with(|| format!("{at}\n    on {v:?}"));
            }
        }
    }
    AT.with(|a| *a.borrow_mut() = None);
    assert!(broken.is_empty(), "{what}: {} places\n{}", broken.len(), broken.values().cloned().collect::<Vec<_>>().join("\n"));
}

const INVITE: &str = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:a\r\nSUMMARY:S\\, x\r\nDTSTART;TZID=W. Europe Standard Time:20261102T090000\r\nDTEND;VALUE=DATE:20261103\r\nRRULE:FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,2TU;COUNT=10;WKST=MO\r\nEXDATE:20261109T090000Z\r\nORGANIZER;CN=\"M B\":mailto:m@x.y\r\nATTENDEE;CN=N;PARTSTAT=ACCEPTED:mailto:n@x.y\r\nSEQUENCE:3\r\nBEGIN:VALARM\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

/// What is done with an invitation once it is in the calendar.
fn use_events(text: &str) {
    use crate::ical;
    for e in ical::parse(text).events {
        let day = 86_400;
        for from in [e.start - day, 1_790_000_000] {
            let _ = e.occurrences(from, from.saturating_add(62 * day));
        }
        let _ = e.last_end();
        let _ = ical::summary_text(&e);
        let _ = ical::write(&e, &ical::WriteOptions { method: "REQUEST", reply_from: None, occurrence: Some(e.start) });
        let _ = ical::write(&e, &ical::WriteOptions { method: "PUBLISH", reply_from: None, occurrence: None });
        let prefs = crate::eas::convert::BodyPrefs::default();
        let _ = crate::eas::convert::event(&e, &prefs, 16.1, &["n@x.y".into()], &crate::model::Person::new("N", "n@x.y"));
        if let Some(r) = &e.recurrence {
            let _ = crate::ews::write::recurrence_xml(r, e.start, e.zone());
        }
        let _ = crate::webmail::calendar_api::meeting_link(&e.body);
    }
}

#[test]
fn invitations() {
    holds("weekly", &[INVITE], use_events);
}

#[test]
fn other_series() {
    let series = |rule: &str, start: &str| format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:a\nDTSTART{start}\nDURATION:P1DT2H\nRRULE:{rule}\nRECURRENCE-ID:20261102T090000Z\nEND:VEVENT\nBEGIN:VEVENT\nUID:a\nDTSTART{start}\nDURATION:P1W\nRRULE:{rule}\nEND:VEVENT\nEND:VCALENDAR\n");
    let samples = [
        series("FREQ=DAILY;INTERVAL=2;UNTIL=20270101T000000Z", ":20261102T090000Z"),
        series("FREQ=MONTHLY;BYMONTHDAY=31;INTERVAL=1", ":20261031T090000"),
        series("FREQ=MONTHLY;BYDAY=-1FR", ";VALUE=DATE:20261031"),
        series("FREQ=YEARLY;BYMONTH=2;BYMONTHDAY=29;INTERVAL=1", ":20280229T090000"),
        series("FREQ=YEARLY;BYMONTH=11;BYDAY=TH;BYSETPOS=4", ":20261126T090000"),
    ];
    holds("series", &samples.iter().map(String::as_str).collect::<Vec<_>>(), use_events);
}

#[test]
fn calendar_objects_from_apps() {
    let todo = "BEGIN:VCALENDAR\nBEGIN:VTODO\nUID:t\nSUMMARY:x\nDTSTART:20261102T090000Z\nDUE;VALUE=DATE:20261104\nPERCENT-COMPLETE:40\nPRIORITY:5\nRRULE:FREQ=WEEKLY;BYDAY=MO\nCATEGORIES:a,b\nBEGIN:VALARM\nTRIGGER;RELATED=END:-PT15M\nEND:VALARM\nEND:VTODO\nEND:VCALENDAR\n";
    holds("tasks", &[todo], |t| {
        if let Some((task, uid)) = crate::ical::parse_todo(t) {
            let _ = crate::ical::write_todo(&task, &uid, crate::model::default_tz(), 1_790_000_000);
        }
    });
    let card = "BEGIN:VCARD\nVERSION:3.0\nFN:M B\nN:B;M;;;\nBDAY:1980-05-21\nTEL;TYPE=CELL:+49 1\nADR;TYPE=HOME:;;S 1;C;;1;D\nNOTE;ENCODING=QUOTED-PRINTABLE:a=C3=A4=\nb\nEND:VCARD\n";
    holds("contacts", &[card, &card.replace("1980-05-21", "19800521")], |t| {
        for c in crate::contacts::parse_vcards(t) {
            let _ = crate::contacts::to_vcard(&c, None);
            let _ = crate::eas::convert::contact(&c, &Default::default(), 16.1);
        }
    });
    let long = format!("BEGIN:VCARD\nFN:M\nNOTE;ENCODING=QUOTED-PRINTABLE:{}b\nEND:VCARD\n", "a=\n".repeat(500_000));
    quick("a contact with a line in many pieces", || assert_eq!(crate::contacts::parse_vcards(&long)[0].notes.len(), 500_001));
}

#[test]
fn links_in_text() {
    let token = "0123456789abcdef0123456789abcdef";
    holds("meeting link", &[&format!("Join: https://mail.example.com/meet/join/{token} now")], |t| {
        let _ = crate::webmail::calendar_api::meeting_link(t);
    });
    holds("link preview", &["<title>A &amp; b</title><meta property=\"og:title\" content='x &#65;'><meta name=description content=y><meta property=\"og:image\" content=\"/a.png\">"], |t| {
        let _ = crate::webmail::chat_api::link_meta(t, "https://example.com/a");
    });
    holds("link hosts", &["see https://a.b.example.co.uk:80/x and www.example.com. mailto:a@b.c"], |t| {
        for h in crate::antispam::link_hosts(t) {
            let _ = crate::antispam::registered_domain(&h);
        }
    });
    holds("mentions", &["Hi @Max Becker, see (max@example.com) and @max."], |t| {
        let _ = crate::chat::mentions(t, "Max Becker", "max@example.com");
        let _ = crate::chat::mentions("Hi @Max Becker", t, t);
    });
}

const MAIL: &str = "Return-Path: <a@b.c>\r\nFrom: \"A, B\" <a@b.c>\r\nTo: d@e.f, G <h@i.j>\r\nBcc: k@l.m\r\nSubject: =?utf-8?Q?H=C3=A4?= x\r\nDate: Mon, 1 Jan 2024 00:00:00 +0000\r\nMessage-ID: <1@b.c>\r\nDisposition-Notification-To: A <a@b.c>\r\nList-Unsubscribe: <https://b.c/u>\r\nContent-Type: multipart/mixed; boundary=\"x\"\r\n\r\n--x\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Hi &amp; <b>x</b>&#65;</p>\r\n--x\r\nContent-Type: application/pdf; name=\"a b.pdf\"\r\nContent-Disposition: attachment; filename=\"a b.pdf\"\r\nContent-ID: <i>\r\nContent-Transfer-Encoding: base64\r\n\r\nUERG\r\n--x--\r\n";

#[test]
fn mail() {
    use crate::mime;
    holds("message", &[MAIL], |t| {
        let raw = t.as_bytes();
        let _ = (mime::parse_meta(raw), mime::authors(raw), mime::sender(raw), mime::bodies(raw), mime::files_of(raw), mime::recipients(raw));
        let _ = (crate::smtp::author::author(raw, &[]), mime::author_names(raw));
        let _ = (mime::strip_bcc(raw), mime::remove_header(raw, "Subject"), mime::settle_lines(raw).len(), mime::complete_headers(raw, "h"));
        let _ = (mime::combine_with_original(raw, raw, true), mime::combine_with_original(raw, raw, false));
        let _ = (crate::mdn::requested(raw), crate::mdn::parse(raw));
        let _ = crate::mdn::build(&crate::model::Person::new("A", "a@b.c"), "a@b.c", raw, "S", "h");
        let _ = (crate::transport::add_disclaimer(raw, "x"), crate::focused::looks_bulk(raw, "a@b.c"));
        let _ = (crate::smime::is_smime(raw), crate::smime::is_encrypted(raw));
        let _ = crate::webmail::mailbox_io::flags_from_headers(raw);
    });
}

#[test]
fn mail_scores() {
    let mail = "From: \"A\" <a@b.c>\r\nTo: d@e.f\r\nSubject: Win 1\r\nDate: Mon, 1 Jan 2024 00:00:00 +0000\r\nMessage-ID: <1@b.c>\r\n\r\nhttp://1.2.3.4/x a@b.c\r\n";
    holds("scores", &[mail], |t| {
        let raw = t.as_bytes();
        let mut score = crate::antispam::Score::default();
        crate::antispam::score_message(raw, 1_790_000_000, &mut score);
        crate::antispam::score_addressing(raw, &["d@e.f".into()], &|_| false, &mut score);
        let _ = (crate::antispam::message_domains(raw, "a@b.c"), crate::antispam::bayes::tokens(raw));
        let _ = crate::dlp::attachments_text(raw);
    });
    holds("text", &["<p style='x'>a &nbsp;&#x41;&bogus;</p><script>x</script><br/>IBAN DE89 3704 0044 0532 0130 00, Visa 4111 1111 1111 1111"], |t| {
        let text = crate::mime::html_to_text(t);
        let _ = (crate::dlp::ibans(&text), crate::dlp::cards(&text), crate::mime::text_to_html(t));
    });
}

#[test]
fn html_and_markup() {
    holds("signature", &["<div style=\"color:red\" onclick=x>a<img src=\"https://x.y/a.png\" alt='b'><!-- c --><a href=https://x>l</a>&amp;<script>x</script></div>"], |t| {
        let _ = crate::signatures::clean_html(t);
    });
    holds("documents", &["# T\n\n- a **b** `c` [l](https://x.y) ![i](/mail/api/image/00)\n  - n\n1. x\n2) y\n\n> q\n\n|a|b|\n|-|-|\n|1|2|\n\n```\ncode\n```\n---\n"], |t| {
        let blocks = crate::collab::markdown::parse(t);
        let _ = (crate::collab::markdown::to_html(&blocks), crate::chat::plain(t, true), crate::sites::excerpt(t, 40));
    });
    holds("logo", &["<svg xmlns=\"http://www.w3.org/2000/svg\" version=\"1.2\" baseProfile=\"tiny-ps\" viewBox=\"0 0 10 10\"><title>a</title><style>/*x*/.a{fill:url(#b)}</style><path class=\"a\" d=\"M0 0\"/></svg>"], |t| {
        let _ = crate::bimi::normalize(t.as_bytes(), "x");
        let _ = crate::bimi::record_location(t);
    });
    holds("logo record", &["v=BIMI1; l=https://x.y/a.svg; a=;"], |t| {
        let _ = crate::bimi::record_location(t);
    });
}

#[test]
fn documents() {
    let rtf = "{\\rtf1\\ansi{\\fonttbl{\\f0 A;}}\\u228 ?a\\'e4b\\par \\b0 x\\{y\\~z\\tab q}";
    holds("rtf", &[rtf], |t| {
        let _ = crate::officeprev::rtf_paragraphs(t.as_bytes());
        // As Windows programs write it: one byte per character.
        let latin: Vec<u8> = t.chars().map(|c| u8::try_from(c as u32).unwrap_or(b'?')).collect();
        let _ = crate::officeprev::rtf_paragraphs(&latin);
    });
    holds("dates in documents", &["Rechnung vom 21.05.2026, 3. Mai 2026, 2026-05-21, May 3, 2026"], |t| {
        let _ = (crate::dms::dates::find(t), crate::dms::dates::clean(t));
        let _ = (crate::dms::learn::terms(t, 1000), crate::dms::title_from_name(t));
    });
    holds("cell references", &["=SUM('My Sheet'!$A$1:B20)+A1&\"x\""], |t| {
        let _ = (crate::sheetfile::shift_formula(t, 1, 1), crate::sheetfile::parse_ref(t), crate::sheetfile::typed_value(t));
        let _ = (crate::odswrite::formula(t), crate::odf::formula(t), crate::mathlin::parse(t));
    });
    holds("found text", &["Ein Text mit dem gesuchten Wort und noch viel mehr Text dahinter, damit es lang genug ist, um am Ende gekuerzt zu werden."], |t| {
        let _ = (crate::filetext::snippet(t, "wort"), crate::filetext::snippet(&t.to_lowercase(), "wort"), crate::filetext::normalize(t));
    });
}

#[test]
fn requests() {
    holds("addresses", &["/meet/join/0123?x=1&y=%C3%A4+b%zz"], |t| {
        let _ = (crate::http::percent_decode(t, true), crate::admin::urldecode(t), crate::caldav::pct_decode(t));
        let _ = (crate::apphosts::app_of_path(t), crate::webmail::mail_api::decode(t), crate::webmail::mail_api::query_param(t, "y"));
        let _ = crate::audit::Filter::from_query(t);
    });
    holds("sync query", &["Cmd=Sync&User=a@b.c&DeviceId=abc&DeviceType=x", "jAkJBAt1c2VyMQZTUAAA"], |t| {
        let _ = crate::eas::parse_query(t);
    });
    holds("dates", &["2026-05-21T10:20:30.000Z", "20260521T102030Z", "2026-05-21T10:20:30+02:00"], |t| {
        let _ = (crate::eas::convert::parse_date(t), crate::ews::read::parse_time(t, chrono_tz::Europe::Berlin), crate::caldav::parse_utc(t));
    });
    holds("zones", &["W. Europe Standard Time", "Europe/Berlin", "(UTC+01:00) Berlin"], |t| {
        let _ = crate::tzinfo::from_windows_name(t);
    });
    holds("directory filter", &["(&(objectClass=user)(|(mail=a*b*c)(!(cn>=x\\2a))))"], |t| {
        let _ = crate::ldap::parse_filter(t);
    });
    holds("item ids", &["i12.34", "12/2026-05-21", "f-3"], |t| {
        let _ = (crate::ews::parse_item_id(t), crate::eas::item_id(t));
    });
}

#[test]
fn certificates() {
    use crate::smime::{asn1, cert, crl, ocsp};
    // Times in certificates and revocation lists.
    for (tag, sample) in [(0x17u8, "260521102030Z"), (0x18, "20260521102030Z")] {
        holds("time", &[sample], |t| {
            if t.len() < 128 {
                let mut der = vec![tag, t.len() as u8];
                der.extend_from_slice(t.as_bytes());
                let _ = asn1::parse(&der).map(|n| n.time());
            }
        });
    }
    holds("pem", &["-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"], |t| {
        let _ = (cert::pem_blocks(t, "CERTIFICATE"), cert::Cert::all_from_pem(t), crl::Crl::parse(t.as_bytes()).is_ok(), ocsp::Response::parse(t.as_bytes()).is_ok());
    });
}

/// Text made to cost far more than its length. The work may grow with a
/// text but not with its square: what is tried here took minutes before, so
/// the limit leaves plenty of room for slow machines.
fn quick<T>(what: &str, f: impl FnOnce() -> T) -> T {
    let begun = std::time::Instant::now();
    let out = f();
    assert!(begun.elapsed().as_secs() < 20, "{what} took {:?}", begun.elapsed());
    out
}

fn stamp(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0).unwrap().format("%Y%m%dT%H%M%SZ").to_string()
}

#[test]
fn large_invitations() {
    let start = 1_577_869_200;
    let invitation = |lines: &str| format!("BEGIN:VCALENDAR\nMETHOD:REQUEST\nBEGIN:VEVENT\nUID:a\nDTSTART:{}\nDTEND:{}\n{lines}END:VEVENT\nEND:VCALENDAR\n", stamp(start), stamp(start + 3600));

    // Excluded dates, in one line and in many.
    let dates: Vec<String> = (0..200_000).map(|i| stamp(start + i * 3600)).collect();
    for lines in [format!("RRULE:FREQ=DAILY\nEXDATE:{}\n", dates.join(",")), format!("RRULE:FREQ=DAILY\nEXDATE:{}\n", dates.join("\nEXDATE:"))] {
        let text = invitation(&lines);
        quick("excluded dates", || {
            let e = crate::ical::parse(&text).events.remove(0);
            assert_eq!(e.exceptions.len(), 10_000);
            assert_eq!(e.occurrences(start + 420 * 86_400, start + 427 * 86_400).len(), 7);
        });
    }

    // Changed dates of many series, and parts nested without end.
    let mut text = String::from("BEGIN:VCALENDAR\n");
    for i in 0..40_000 {
        text.push_str(&format!("BEGIN:VEVENT\nUID:u{}\nDTSTART:{}\nRRULE:FREQ=DAILY\nEND:VEVENT\n", i % 20_000, stamp(start)));
        text.push_str(&format!("BEGIN:VEVENT\nUID:u{}\nDTSTART:{}\nRECURRENCE-ID:{}\nEND:VEVENT\n", i % 20_000, stamp(start), stamp(start + i)));
    }
    assert!(quick("changed dates", || crate::ical::parse(&text).events.len()) <= crate::ical::MAX_EVENTS);
    let text = format!("{}{}", "BEGIN:VEVENT\nBEGIN:VALARM\n".repeat(100_000), "TRIGGER:-PT5M\nDTSTART:1\n".repeat(100_000));
    assert!(quick("nested parts", || crate::ical::parse(&text).events.len()) <= crate::ical::MAX_EVENTS);

    // Very many people are cut off, and aren't written once more for every
    // changed date.
    let people: String = (0..20_000).map(|i| format!("ATTENDEE:mailto:person{i}@example.com\n")).collect();
    let mut text = invitation(&format!("RRULE:FREQ=DAILY\nDESCRIPTION:{}\n{people}", "x".repeat(100_000))).replace("END:VCALENDAR\n", "");
    for i in 0..2_000 {
        let day = stamp(start + i * 86_400);
        text.push_str(&format!("BEGIN:VEVENT\nUID:a\nDTSTART:{day}\nRECURRENCE-ID:{day}\nSUMMARY:Another title\nEND:VEVENT\n"));
    }
    let e = crate::ical::parse(&text).events.remove(0);
    assert_eq!((e.attendees.len(), e.exceptions.len()), (5_000, 2_000));
    let written = quick("writing", || crate::ical::write(&e, &crate::ical::WriteOptions { method: "PUBLISH", reply_from: None, occurrence: None }));
    assert!(written.len() < 30_000_000, "{}", written.len());
    assert_eq!(written.matches("SUMMARY:Another title").count(), 2_000);
}

#[test]
fn long_sender_lines() {
    use crate::smtp::author::{Author, author};
    for piece in ["@", "(", ")", "\"", "\\", "<", ">", "\"@", "\"a\"", "(a)", "@[", "(@", "@a .", "@ ", "<@", "<a@b.c>", "a@b.c,", "=?utf-8?q?=40?=", "\u{fc}", "@\u{fc}\u{3002} "] {
        for times in [60_000 / piece.len(), 1_000_000 / piece.len()] {
            let one = format!("From: {}\r\n\r\n", piece.repeat(times));
            let many = format!("From: x\r\n{}\r\n", format!("From: {piece}\r\n").repeat(times.min(100_000)));
            for raw in [one, many] {
                let found = quick(piece, || author(raw.as_bytes(), &[]));
                assert!(raw.len() < 100_000 || found == Author::Unclear, "{piece:?}: {found:?}");
            }
        }
    }
}

/// What is read again for every row of a list of messages has an end, and
/// the message is still found by it.
#[test]
fn large_mails_in_lists() {
    let calendar = |text: String| format!("From: a@example.com\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:a\r\nDTSTART:20261201T090000Z\r\n{text}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
    let people: String = (0..6_000).map(|i| format!("Person {i} <p{i}@example.com>,\r\n ")).collect();
    let raw = format!(
        "From: {long} <a@example.com>\r\nTo: {people}x@example.com\r\nCc: {people}y@example.com\r\nSubject: {long}\r\nMessage-ID: <{long}@example.com>\r\nReferences: <first@example.com> {}<last@example.com>\r\n\r\nHello",
        "<between@example.com>\r\n ".repeat(5_000),
        long = "ä".repeat(50_000),
    );
    let m = quick("headers", || crate::mime::parse_meta(raw.as_bytes()).for_lists());
    let row = serde_json::to_string(&(&m.subject, &m.from, &m.to, &m.cc, &m.message_id, &m.references)).unwrap();
    assert!(row.len() < 1_000_000, "{}", row.len());
    assert_eq!((m.subject.chars().count(), m.to.len()), (2_000, 5_000));
    assert_eq!((m.to[0].email.as_str(), m.preview.as_str()), ("p0@example.com", "Hello"));
    let refs = m.references.unwrap();
    assert!(refs.starts_with("<first@example.com> ") && refs.ends_with(" <last@example.com>") && refs.len() <= 16_000);
    assert_eq!(crate::mime::recipients(raw.as_bytes()).len(), 6_002);

    // The lines nothing here reads go first, then the calendar as a whole.
    let m = crate::mime::parse_meta(calendar(format!("SUMMARY:Planning\r\nX-ALT-DESC:{}", "y".repeat(3_000_000))).as_bytes()).for_lists();
    assert_eq!(m.message_class, "IPM.Schedule.Meeting.Request");
    let kept = m.calendar.unwrap();
    assert!(kept.len() < 1_000 && crate::ical::parse(&kept).events[0].subject == "Planning");
    let m = crate::mime::parse_meta(calendar("ATTENDEE:mailto:someone@example.com\r\n".repeat(100_000)).as_bytes()).for_lists();
    assert_eq!((m.message_class.as_str(), m.calendar), ("IPM.Note", None));

    // Each attachment is read once.
    let mut raw = String::from("From: a@example.com\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n");
    for i in 0..9_000 {
        raw.push_str(&format!("--b\r\nContent-Type: text/plain; name=a{i}.txt\r\nContent-Disposition: attachment; filename=a{i}.txt\r\n\r\n{i}\r\n"));
    }
    raw.push_str("--b--\r\n");
    let files = quick("attachments", || crate::mime::files_of(raw.as_bytes()));
    assert_eq!((files.len(), files[777].name.as_str(), files[777].data.as_slice()), (9_000, "a777.txt", &b"777"[..]));
    quick("text of attachments", || crate::dlp::attachments_text(raw.as_bytes()));
}
