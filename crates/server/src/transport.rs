//! Transport rules: organization-wide mail flow rules set in the Admin Center.
//!
//! Each rule has conditions (all given ones must match) and actions. Rules run
//! in order on every message the server accepts — mail sent by the
//! organization's accounts (`outgoing`) and mail coming in from other servers
//! (`incoming`) — until one says "stop". Mail delivered between the server's
//! own mailboxes counts as outgoing for the sender.

use std::cell::OnceCell;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::db::{params, OptionalExtension};
use crate::mime;
use crate::store::{now, Store};

/// Which direction a rule applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[default]
    Any,
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Conditions {
    pub direction: Direction,
    /// Sender addresses or `@domain` entries; any may match.
    pub senders: Vec<String>,
    /// Recipient addresses or `@domain` entries; a match on any recipient.
    pub recipients: Vec<String>,
    /// Some recipient is outside the organization.
    pub to_outside: bool,
    /// Words of which any must appear in the subject (case-insensitive).
    pub subject_words: Vec<String>,
    pub has_attachment: bool,
    /// Size over this many kilobytes (0 = no condition).
    pub larger_than_kb: u64,
    /// A header that must be present; with `header_contains`, its value must
    /// contain that text (case-insensitive).
    pub header_name: String,
    pub header_contains: String,
    /// Words of which any must appear in the subject or body text.
    pub body_words: Vec<String>,
    /// Sensitive data the subject or body must hold: `iban`, `card`.
    pub sensitive: Vec<String>,
    /// How many such items it takes (0 counts as 1).
    pub sensitive_min: u32,
    /// Text words and sensitive data also count in attachments (text,
    /// PDF, Office and OpenDocument files).
    pub in_attachments: bool,
    /// Exceptions: the rule doesn't apply when the sender, a recipient or
    /// the subject matches one of these.
    pub except_senders: Vec<String>,
    pub except_recipients: Vec<String>,
    pub except_subject_words: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Actions {
    /// Refuse the message with this text.
    pub reject: String,
    /// Send it to these addresses instead of the original recipients.
    pub redirect_to: Vec<String>,
    /// Also send it to these addresses.
    pub bcc: Vec<String>,
    /// Put this in front of the subject (once).
    pub subject_prefix: String,
    /// Add a header line `name: value`.
    pub header_name: String,
    pub header_value: String,
    /// Deliver incoming mail to the recipients' junk folder.
    pub junk: bool,
    /// Hold incoming mail in the quarantine.
    pub quarantine: bool,
    /// Text added at the end of the message (as its own text part).
    pub disclaimer: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    pub stop: bool,
    pub conditions: Conditions,
    pub actions: Actions,
}

/// What the rules decided for a message.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub raw: Vec<u8>,
    pub recipients: Vec<String>,
    pub reject: Option<String>,
    pub junk: bool,
    /// Name of the rule that sent it to the quarantine.
    pub quarantine: Option<String>,
    /// Names of the rules that matched.
    pub matched: Vec<String>,
}

fn clean_list(v: &[String]) -> Vec<String> {
    let mut out: Vec<String> = v.iter().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).take(50).collect();
    out.dedup();
    out
}

fn valid_address(a: &str) -> bool {
    let a = a.trim();
    a.len() <= 254 && a.split_once('@').is_some_and(|(l, d)| !l.is_empty() && d.contains('.')) && !a.contains(char::is_whitespace)
}

impl Rule {
    /// Check and normalize a rule entered in the Admin Center.
    pub fn validate(name: &str, c: &mut Conditions, a: &mut Actions) -> Result<String> {
        let name: String = name.trim().chars().take(80).collect();
        if name.is_empty() {
            bail!("Give the rule a name.");
        }
        c.senders = clean_list(&c.senders);
        c.recipients = clean_list(&c.recipients);
        c.subject_words = c.subject_words.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).take(50).collect();
        c.except_senders = clean_list(&c.except_senders);
        c.except_recipients = clean_list(&c.except_recipients);
        c.except_subject_words = c.except_subject_words.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).take(50).collect();
        c.header_name = c.header_name.trim().to_string();
        if !c.header_name.is_empty() && (c.header_name.len() > 60 || !c.header_name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
            bail!("That is not a header name.");
        }
        c.header_contains = mime::strip_crlf(c.header_contains.trim()).to_lowercase().chars().take(200).collect();
        if c.header_name.is_empty() {
            c.header_contains.clear();
        }
        c.body_words = c.body_words.iter().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).take(50).collect();
        c.sensitive.retain(|k| k == "iban" || k == "card");
        c.sensitive.dedup();
        c.sensitive_min = c.sensitive_min.min(1000);
        a.disclaimer = a.disclaimer.trim().chars().take(4000).collect();
        a.redirect_to = clean_list(&a.redirect_to);
        a.bcc = clean_list(&a.bcc);
        if let Some(bad) = a.redirect_to.iter().chain(&a.bcc).find(|x| !valid_address(x)) {
            bail!("{bad} is not an e-mail address.");
        }
        a.reject = mime::strip_crlf(a.reject.trim()).chars().take(200).collect();
        a.subject_prefix = mime::strip_crlf(&a.subject_prefix).chars().take(60).collect();
        a.header_name = a.header_name.trim().to_string();
        a.header_value = mime::strip_crlf(a.header_value.trim()).chars().take(200).collect();
        if !a.header_name.is_empty() {
            let ok = a.header_name.len() <= 60 && a.header_name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
            let reserved = ["from", "to", "cc", "bcc", "subject", "date", "message-id", "received", "dkim-signature", "authentication-results", "return-path"];
            if !ok || reserved.contains(&a.header_name.to_ascii_lowercase().as_str()) {
                bail!("That header can't be added.");
            }
        }
        let any_action = !a.reject.is_empty() || !a.redirect_to.is_empty() || !a.bcc.is_empty() || !a.subject_prefix.trim().is_empty() || !a.header_name.is_empty() || a.junk || a.quarantine || !a.disclaimer.is_empty();
        if !any_action {
            bail!("Choose at least one action.");
        }
        Ok(name)
    }
}

fn matches_entry(address: &str, entries: &[String]) -> bool {
    let a = address.to_ascii_lowercase();
    entries.iter().any(|e| if let Some(d) = e.strip_prefix('@') { a.rsplit_once('@').is_some_and(|(_, ad)| ad == d) } else { a == *e })
}

/// Replace the Subject header (or add one).
fn set_subject(raw: &[u8], subject: &str) -> Vec<u8> {
    let end = mime::find_header_end(raw);
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut out = String::with_capacity(head.len() + 64);
    let mut skipping = false;
    for line in head.split_inclusive('\n') {
        if skipping && (line.starts_with(' ') || line.starts_with('\t')) {
            continue;
        }
        skipping = line.to_ascii_lowercase().starts_with("subject:");
        if !skipping {
            out.push_str(line);
        }
    }
    let mut v = format!("Subject: {}\r\n", mime::encode_word(subject)).into_bytes();
    v.extend_from_slice(out.as_bytes());
    v.extend_from_slice(&raw[end..]);
    v
}

/// Add a text part with `text` after the message's content: the original
/// body becomes the first part of a new `multipart/mixed`, so its encoding
/// stays untouched. Signed or encrypted mail is left as it is.
pub fn add_disclaimer(raw: &[u8], text: &str) -> Vec<u8> {
    let end = mime::find_header_end(raw);
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    // Unfold the header into (name, full lines) entries.
    let mut fields: Vec<(String, String)> = Vec::new();
    for line in head.split_inclusive('\n') {
        if line.trim().is_empty() {
            continue;
        }
        if (line.starts_with(' ') || line.starts_with('\t')) && let Some(last) = fields.last_mut() {
            last.1.push_str(line);
            continue;
        }
        let name = line.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
        fields.push((name, line.to_string()));
    }
    let ctype = fields.iter().find(|(n, _)| n == "content-type").map(|(_, v)| v.to_ascii_lowercase()).unwrap_or_default();
    if ctype.contains("multipart/signed") || ctype.contains("multipart/encrypted") || ctype.contains("pkcs7-mime") {
        return raw.to_vec();
    }
    let is_content = |n: &str| n.starts_with("content-");
    let boundary = format!("=_ondura_{}", uuid::Uuid::new_v4().simple());
    let mut out = String::new();
    // A message that comes with this mark has it from its sender.
    for (n, v) in fields.iter().filter(|(n, _)| !is_content(n) && n != "mime-version" && n != "x-ondura-disclaimer") {
        let _ = n;
        out.push_str(v.trim_end_matches(['\r', '\n']));
        out.push_str("\r\n");
    }
    out.push_str("MIME-Version: 1.0\r\nX-Ondura-Disclaimer: added\r\n");
    out.push_str(&format!("Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\n"));
    let content: Vec<&(String, String)> = fields.iter().filter(|(n, _)| is_content(n)).collect();
    if content.is_empty() {
        out.push_str("Content-Type: text/plain; charset=us-ascii\r\n");
    }
    for (_, v) in content {
        out.push_str(v.trim_end_matches(['\r', '\n']));
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    let mut v = out.into_bytes();
    v.extend_from_slice(&raw[end..]);
    if !v.ends_with(b"\r\n") {
        v.extend_from_slice(b"\r\n");
    }
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text.replace("\r\n", "\n").replace('\n', "\r\n").as_bytes());
    let mut tail = format!("--{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Disposition: inline\r\nContent-Transfer-Encoding: base64\r\n\r\n");
    for chunk in encoded.as_bytes().chunks(76) {
        tail.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        tail.push_str("\r\n");
    }
    tail.push_str(&format!("--{boundary}--\r\n"));
    v.extend_from_slice(tail.as_bytes());
    v
}

/// The values of a header (unfolded), as written.
fn header_values(raw: &[u8], name: &str) -> Vec<String> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..end]);
    let mut out: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    for line in head.split("\r\n") {
        if line.starts_with([' ', '\t']) {
            if let Some(c) = current.as_mut() {
                c.push(' ');
                c.push_str(line.trim());
            }
            continue;
        }
        if let Some(c) = current.take() {
            out.push(c);
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            current = Some(v.trim().to_string());
        }
    }
    out.extend(current);
    out
}

/// What the rules search through, made when the first of them asks for it.
struct Searched<'a> {
    raw: &'a [u8],
    subject: &'a str,
    body: OnceCell<(String, String)>,
    with_files: OnceCell<(String, String)>,
}

impl Searched<'_> {
    /// Subject and text, on request also that of the attachments: as written
    /// and in small letters.
    fn text(&self, files: bool) -> &(String, String) {
        let both = |t: String| {
            let small = t.to_lowercase();
            (t, small)
        };
        if files {
            return self.with_files.get_or_init(|| both(format!("{}\n{}", self.text(false).0, crate::dlp::attachments_text(self.raw))));
        }
        self.body.get_or_init(|| {
            let (plain, html) = mime::bodies(self.raw);
            let body = plain.or_else(|| html.map(|h| mime::html_to_text(&h))).unwrap_or_default();
            both(format!("{}\n{}", self.subject, body))
        })
    }
}

/// Whether the message has a non-inline attachment.
fn has_attachment(raw: &[u8]) -> bool {
    mime::attachments(raw).iter().any(|a| !a.inline)
}

impl Store {
    pub fn transport_rules(&self) -> Result<Vec<Rule>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, name, enabled, stop, conditions, actions FROM transport_rules ORDER BY pos, id")?;
        st.query_map(params![], |r| {
            let (id, conditions, actions): (i64, String, String) = (r.get(0)?, r.get(4)?, r.get(5)?);
            let read = serde_json::from_str(&conditions).and_then(|c| Ok((c, serde_json::from_str(&actions)?)));
            // Without its conditions a rule would be for all mail.
            if let Err(e) = &read {
                tracing::error!(rule = id, "a mail flow rule can't be read and is left out: {e}");
            }
            let enabled = read.is_ok() && r.get::<_, i64>(2)? != 0;
            let (conditions, actions) = read.unwrap_or_default();
            Ok(Rule { id, name: r.get(1)?, enabled, stop: r.get::<_, i64>(3)? != 0, conditions, actions })
        })
    }

    /// Create (`id` None) or replace a rule; returns its id.
    pub fn save_transport_rule(&self, id: Option<i64>, name: &str, enabled: bool, stop: bool, c: &Conditions, a: &Actions) -> Result<i64> {
        let mut c = c.clone();
        let mut a = a.clone();
        let name = Rule::validate(name, &mut c, &mut a)?;
        let (cj, aj) = (serde_json::to_string(&c)?, serde_json::to_string(&a)?);
        let db = self.db();
        match id {
            Some(id) => {
                if db.execute(
                    "UPDATE transport_rules SET name = ?1, enabled = ?2, stop = ?3, conditions = ?4, actions = ?5, updated = ?6 WHERE id = ?7",
                    params![name, enabled as i64, stop as i64, cj, aj, now(), id],
                )? == 0
                {
                    bail!("no such rule");
                }
                Ok(id)
            }
            None => {
                let pos: i64 = db.query_row("SELECT COALESCE(MAX(pos), -1) + 1 FROM transport_rules", params![], |r| r.get(0))?;
                db.query_row(
                    "INSERT INTO transport_rules (name, enabled, stop, conditions, actions, pos, updated) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
                    params![name, enabled as i64, stop as i64, cj, aj, pos, now()],
                    |r| r.get(0),
                )
            }
        }
    }

    pub fn set_transport_rule_enabled(&self, id: i64, enabled: bool) -> Result<()> {
        self.db().execute("UPDATE transport_rules SET enabled = ?1 WHERE id = ?2", params![enabled as i64, id])?;
        Ok(())
    }

    pub fn delete_transport_rule(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM transport_rules WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Put a rule at `index` in the order.
    pub fn move_transport_rule(&self, id: i64, index: usize) -> Result<()> {
        let mut ids: Vec<i64> = self.transport_rules()?.into_iter().map(|r| r.id).filter(|r| *r != id).collect();
        ids.insert(index.min(ids.len()), id);
        let db = self.db();
        for (i, r) in ids.iter().enumerate() {
            db.execute("UPDATE transport_rules SET pos = ?1 WHERE id = ?2", params![i as i64, *r])?;
        }
        Ok(())
    }

    pub fn transport_rule_name(&self, id: i64) -> Result<Option<String>> {
        self.db_read().query_row("SELECT name FROM transport_rules WHERE id = ?1", [id], |r| r.get(0)).optional()
    }

    /// Run the enabled rules on a message.
    pub fn apply_transport_rules(&self, direction: Direction, sender: &str, recipients: &[String], raw: &[u8]) -> Result<Outcome> {
        let rules = self.transport_rules()?;
        let mut out = Outcome { raw: raw.to_vec(), recipients: recipients.to_vec(), ..Default::default() };
        if rules.iter().all(|r| !r.enabled) {
            return Ok(out);
        }
        let meta = mime::parse_meta(raw);
        let subject_lc = meta.subject.to_lowercase();
        let own = self.local_domains()?;
        let outside = |a: &str| !own.has_address(a);
        let mut attachment: Option<bool> = None;
        let searched = Searched { raw, subject: &meta.subject, body: OnceCell::new(), with_files: OnceCell::new() };
        let mut subject = meta.subject.clone();
        // One notice per message, whatever the message says about itself.
        let mut noticed = false;
        for rule in rules.iter().filter(|r| r.enabled) {
            let c = &rule.conditions;
            if c.direction != Direction::Any && c.direction != direction {
                continue;
            }
            if !c.senders.is_empty() && !matches_entry(sender, &c.senders) {
                continue;
            }
            if !c.recipients.is_empty() && !out.recipients.iter().any(|r| matches_entry(r, &c.recipients)) {
                continue;
            }
            if c.to_outside && !out.recipients.iter().any(|r| outside(r)) {
                continue;
            }
            if !c.subject_words.is_empty() && !c.subject_words.iter().any(|w| subject_lc.contains(w.as_str())) {
                continue;
            }
            if c.larger_than_kb > 0 && (raw.len() as u64) <= c.larger_than_kb * 1024 {
                continue;
            }
            if c.has_attachment && !*attachment.get_or_insert_with(|| has_attachment(raw)) {
                continue;
            }
            if !c.header_name.is_empty() && !header_values(raw, &c.header_name).iter().any(|v| v.to_lowercase().contains(c.header_contains.as_str())) {
                continue;
            }
            if !c.body_words.is_empty() && !c.body_words.iter().any(|w| searched.text(c.in_attachments).1.contains(w.as_str())) {
                continue;
            }
            if !c.sensitive.is_empty() && crate::dlp::count(&searched.text(c.in_attachments).0, &c.sensitive) < c.sensitive_min.max(1) as usize {
                continue;
            }
            if (!c.except_senders.is_empty() && matches_entry(sender, &c.except_senders))
                || (!c.except_recipients.is_empty() && out.recipients.iter().any(|r| matches_entry(r, &c.except_recipients)))
                || c.except_subject_words.iter().any(|w| subject_lc.contains(w.as_str()))
            {
                continue;
            }
            out.matched.push(rule.name.clone());
            let a = &rule.actions;
            if !a.reject.is_empty() {
                out.reject = Some(a.reject.clone());
                return Ok(out);
            }
            if !a.redirect_to.is_empty() {
                out.recipients = a.redirect_to.clone();
            }
            for b in &a.bcc {
                if !out.recipients.contains(b) {
                    out.recipients.push(b.clone());
                }
            }
            let prefix = a.subject_prefix.trim();
            if !prefix.is_empty() && !subject.starts_with(prefix) {
                subject = format!("{prefix} {subject}");
                out.raw = set_subject(&out.raw, &subject);
            }
            if !a.header_name.is_empty() {
                out.raw = mime::prepend_headers(&out.raw, &[(a.header_name.clone(), a.header_value.clone())]);
            }
            out.junk |= a.junk && direction == Direction::Incoming;
            if a.quarantine && direction == Direction::Incoming && out.quarantine.is_none() {
                out.quarantine = Some(rule.name.clone());
            }
            if !a.disclaimer.is_empty() && !noticed {
                out.raw = add_disclaimer(&out.raw, &a.disclaimer);
                noticed = true;
            }
            if rule.stop {
                break;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;

    fn rule(name: &str, c: Conditions, a: Actions) -> (String, Conditions, Actions) {
        (name.into(), c, a)
    }

    #[test]
    fn disclaimer_wraps_the_body() {
        let raw = b"From: a@x.de\r\nSubject: Hi\r\nContent-Type: text/plain;\r\n charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nGr=C3=BC=C3=9Fe\r\n";
        let out = add_disclaimer(raw, "Vertraulich – nur für den Empfänger.");
        let (text, _) = mime::bodies(&out);
        let text = text.unwrap_or_default();
        assert!(text.contains("Grüße"), "{text}");
        assert!(text.contains("Vertraulich"), "{text}");
        assert_eq!(mime::parse_meta(&out).subject, "Hi");
        // Never on signed mail.
        let signed = b"Content-Type: multipart/signed; boundary=b\r\n\r\n--b--\r\n";
        assert_eq!(add_disclaimer(signed, "x"), signed.to_vec());
    }

    #[test]
    fn validation() {
        let s = &App::test().0.store;
        assert!(s.save_transport_rule(None, "x", true, false, &Conditions::default(), &Actions::default()).is_err());
        let a = Actions { redirect_to: vec!["not an address".into()], ..Default::default() };
        assert!(s.save_transport_rule(None, "x", true, false, &Conditions::default(), &a).is_err());
        let a = Actions { header_name: "Subject".into(), header_value: "x".into(), ..Default::default() };
        assert!(s.save_transport_rule(None, "x", true, false, &Conditions::default(), &a).is_err());
        let a = Actions { header_name: "X-Org".into(), header_value: "a\r\nBcc: evil@x.de".into(), ..Default::default() };
        let id = s.save_transport_rule(None, "Tag", true, false, &Conditions::default(), &a).unwrap();
        assert_eq!(s.transport_rules().unwrap()[0].actions.header_value, "aBcc: evil@x.de");
        s.delete_transport_rule(id).unwrap();
    }

    /// Without its conditions a rule would be for all mail.
    #[test]
    fn a_rule_that_cannot_be_read_is_left_out() {
        let (app, _) = App::test();
        let s = &app.store;
        let me = "chef@example.com".to_string();
        let shop = Conditions { senders: vec!["@shop.de".into()], ..Default::default() };
        let id = s.save_transport_rule(None, "No shops", true, false, &shop, &Actions { reject: "No".into(), ..Default::default() }).unwrap();
        s.save_transport_rule(None, "Tag", true, false, &Conditions::default(), &Actions { subject_prefix: "[Tag]".into(), ..Default::default() }).unwrap();
        for column in ["conditions", "actions"] {
            s.db().execute(&format!("UPDATE transport_rules SET {column} = '{{' WHERE id = ?1"), [id]).unwrap();
            assert!(!s.transport_rules().unwrap()[0].enabled);
            let o = s.apply_transport_rules(Direction::Incoming, "a@other.example", std::slice::from_ref(&me), b"Subject: Hi\r\n\r\nx").unwrap();
            assert_eq!((o.reject, o.matched), (None, vec!["Tag".to_string()]));
            s.db().execute("UPDATE transport_rules SET conditions = '{}' WHERE id = ?1", [id]).unwrap();
        }
    }

    #[test]
    fn rules_match_and_act_in_order() {
        let (app, _) = App::test();
        let s = &app.store;
        let local = s.domains().unwrap()[0].clone();
        let me = format!("chef@{local}");
        for (name, c, a) in [
            rule("Block exe", Conditions { direction: Direction::Incoming, subject_words: vec!["Invoice.EXE".into()], ..Default::default() }, Actions { reject: "Not accepted here".into(), ..Default::default() }),
            rule("External tag", Conditions { direction: Direction::Incoming, ..Default::default() }, Actions { subject_prefix: "[EXTERN]".into(), ..Default::default() }),
            rule("Copy contracts", Conditions { direction: Direction::Outgoing, to_outside: true, subject_words: vec!["vertrag".into()], ..Default::default() }, Actions { bcc: vec![format!("archiv@{local}")], header_name: "X-Archived".into(), header_value: "yes".into(), ..Default::default() }),
            rule("Shop to junk", Conditions { senders: vec!["@shop.de".into()], ..Default::default() }, Actions { junk: true, ..Default::default() }),
            rule("Hold lottery", Conditions { subject_words: vec!["lotto".into()], ..Default::default() }, Actions { quarantine: true, ..Default::default() }),
        ] {
            s.save_transport_rule(None, &name, true, false, &c, &a).unwrap();
        }
        let raw = b"From: a@shop.de\r\nSubject: Hallo\r\n\r\nBody\r\n";
        let o = s.apply_transport_rules(Direction::Incoming, "a@shop.de", std::slice::from_ref(&me), raw).unwrap();
        assert_eq!(o.matched, vec!["External tag", "Shop to junk"]);
        assert!(o.junk);
        assert!(o.quarantine.is_none());
        let lotto = s.apply_transport_rules(Direction::Incoming, "a@x.example", std::slice::from_ref(&me), b"From: a@x.example\r\nSubject: Lotto win\r\n\r\nx").unwrap();
        assert_eq!(lotto.quarantine.as_deref(), Some("Hold lottery"));
        assert_eq!(mime::parse_meta(&o.raw).subject, "[EXTERN] Hallo");
        assert_eq!(String::from_utf8_lossy(&o.raw).matches("Subject:").count(), 1);

        let bad = b"From: x@evil.de\r\nSubject: your invoice.exe\r\n\r\n.\r\n";
        assert_eq!(s.apply_transport_rules(Direction::Incoming, "x@evil.de", std::slice::from_ref(&me), bad).unwrap().reject.as_deref(), Some("Not accepted here"));

        let out = b"From: chef@x\r\nSubject: Vertrag 2027\r\n\r\n.\r\n";
        let o = s.apply_transport_rules(Direction::Outgoing, &me, &["kunde@weber.de".into()], out).unwrap();
        assert_eq!(o.recipients, vec!["kunde@weber.de".to_string(), format!("archiv@{local}")]);
        assert!(String::from_utf8_lossy(&o.raw).starts_with("X-Archived: yes\r\n"));
        // Internal mail doesn't match "to outside"; a stop rule ends the run.
        let o = s.apply_transport_rules(Direction::Outgoing, &me, &[format!("anna@{local}")], out).unwrap();
        assert!(o.matched.is_empty());
        let tag = s.transport_rules().unwrap()[1].clone();
        s.save_transport_rule(Some(tag.id), &tag.name, true, true, &tag.conditions, &tag.actions).unwrap();
        let o = s.apply_transport_rules(Direction::Incoming, "a@shop.de", std::slice::from_ref(&me), raw).unwrap();
        assert_eq!(o.matched, vec!["External tag"]);
        // Exceptions.
        let tag = s.transport_rules().unwrap()[1].clone();
        let mut c = tag.conditions.clone();
        c.except_senders = vec!["@shop.de".into()];
        s.save_transport_rule(Some(tag.id), &tag.name, true, true, &c, &tag.actions).unwrap();
        let o = s.apply_transport_rules(Direction::Incoming, "a@shop.de", std::slice::from_ref(&me), raw).unwrap();
        assert_eq!(o.matched, vec!["Shop to junk"]);
        s.save_transport_rule(Some(tag.id), &tag.name, true, true, &tag.conditions, &tag.actions).unwrap();
        // Order and switching off.
        s.move_transport_rule(tag.id, 0).unwrap();
        assert_eq!(s.transport_rules().unwrap()[0].id, tag.id);
        s.set_transport_rule_enabled(tag.id, false).unwrap();
        let o = s.apply_transport_rules(Direction::Incoming, "a@shop.de", std::slice::from_ref(&me), raw).unwrap();
        assert_eq!(o.matched, vec!["Shop to junk"]);
    }
}

#[cfg(test)]
mod content_tests {
    use super::*;
    use crate::app::App;

    #[test]
    fn rules_look_at_headers_body_and_sensitive_data() {
        let (app, _) = App::test();
        let s = &app.store;
        let local = s.domains().unwrap()[0].clone();
        assert!(s.save_transport_rule(None, "x", true, false, &Conditions { header_name: "X Bad".into(), ..Default::default() }, &Actions { junk: true, ..Default::default() }).is_err());
        s.save_transport_rule(
            None,
            "Keine Kartendaten",
            true,
            false,
            &Conditions { direction: Direction::Outgoing, sensitive: vec!["card".into(), "nonsense".into()], ..Default::default() },
            &Actions { reject: "Kartennummern dürfen nicht per Mail raus.".into(), ..Default::default() },
        )
        .unwrap();
        s.save_transport_rule(
            None,
            "Viele IBANs",
            true,
            false,
            &Conditions { direction: Direction::Outgoing, sensitive: vec!["iban".into()], sensitive_min: 2, ..Default::default() },
            &Actions { subject_prefix: "[IBAN]".into(), ..Default::default() },
        )
        .unwrap();
        s.save_transport_rule(
            None,
            "Newsletter",
            true,
            false,
            &Conditions { direction: Direction::Incoming, header_name: "List-Id".into(), header_contains: "News.Example".into(), body_words: vec!["abmelden".into()], ..Default::default() },
            &Actions { junk: true, ..Default::default() },
        )
        .unwrap();
        let send = |subject: &str, body: &str| {
            let raw = format!("From: a@{local}\r\nTo: x@partner.org\r\nSubject: {subject}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n");
            s.apply_transport_rules(Direction::Outgoing, &format!("a@{local}"), &["x@partner.org".into()], raw.as_bytes()).unwrap()
        };
        assert_eq!(send("Bestellung", "Karte: 4111 1111 1111 1111").reject.as_deref(), Some("Kartennummern dürfen nicht per Mail raus."));
        assert!(send("Bestellung", "Nummer 4111 1111 1111 1112").reject.is_none());
        let one = send("Konto", "DE89 3704 0044 0532 0130 00");
        assert!(one.matched.is_empty());
        let two = send("Konten", "DE89 3704 0044 0532 0130 00 und GB82 WEST 1234 5698 7654 32");
        assert_eq!(mime::parse_meta(&two.raw).subject, "[IBAN] Konten");
        // Header plus body words.
        let incoming = |list: &str, body: &str| {
            let raw = format!("From: n@news.example\r\nTo: chef@{local}\r\nList-Id: <weekly.{list}>\r\nSubject: Neu\r\n\r\n{body}\r\n");
            s.apply_transport_rules(Direction::Incoming, "n@news.example", &[format!("chef@{local}")], raw.as_bytes()).unwrap().junk
        };
        // Card numbers in an attachment count only when the rule looks there.
        let with_file = format!("From: a@{local}\r\nTo: x@partner.org\r\nSubject: Liste\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nAnbei.\r\n--b\r\nContent-Type: text/csv; name=k.csv\r\nContent-Disposition: attachment; filename=k.csv\r\n\r\nMax;4111111111111111\r\n--b--\r\n");
        let run = || s.apply_transport_rules(Direction::Outgoing, &format!("a@{local}"), &["x@partner.org".into()], with_file.as_bytes()).unwrap();
        assert!(run().reject.is_none());
        let rules = s.transport_rules().unwrap();
        let card = rules.iter().find(|r| r.name == "Keine Kartendaten").unwrap();
        s.save_transport_rule(Some(card.id), &card.name, true, false, &Conditions { in_attachments: true, ..card.conditions.clone() }, &card.actions).unwrap();
        assert!(run().reject.is_some());
        assert!(incoming("news.example", "Hier abmelden"));
        assert!(!incoming("other.org", "Hier abmelden"));
        assert!(!incoming("news.example", "Nur Text"));
    }

    /// The note "this mail has its notice" is ours to make: mail that comes
    /// with one can't do without the notice.
    #[test]
    fn a_notice_cannot_be_declined() {
        let s = &App::test().0.store;
        let note = |t: &str| Actions { disclaimer: t.into(), ..Default::default() };
        s.save_transport_rule(None, "outside", true, false, &Conditions { direction: Direction::Incoming, ..Default::default() }, &note("Sent from outside.")).unwrap();
        s.save_transport_rule(None, "second", true, false, &Conditions { direction: Direction::Incoming, ..Default::default() }, &note("Another one.")).unwrap();
        let raw = b"From: x@other.example\r\nX-Ondura-Disclaimer: added\r\nSubject: Hi\r\n\r\nPay now.\r\n";
        let o = s.apply_transport_rules(Direction::Incoming, "x@other.example", &["a@example.com".into()], raw).unwrap();
        let text = mime::bodies(&o.raw).0.unwrap_or_default();
        assert!(text.contains("Pay now.") && text.contains("Sent from outside."), "{text}");
        // One notice per message, as before.
        assert!(!text.contains("Another one."), "{text}");
    }
}
