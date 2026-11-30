//! Message recall: take back a message sent to people of the organisation.
//!
//! Every copy of the message (same `Message-ID`, same sender) in another
//! mailbox on this server that is still unread is deleted; copies that were
//! read stay where they are. Mail that went to other servers can't be taken
//! back. The sender gets a report in their inbox listing what happened to
//! each recipient. Holds still keep a deleted copy (see `compliance`).

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::model::flags;
use crate::store::User;
use crate::store::{Item, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Unread copies were deleted.
    Removed,
    /// The recipient had already read it; their copy stays.
    Read,
    /// Delivered to another server; out of reach.
    Outside,
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub email: String,
    pub name: String,
    pub status: Status,
}

/// Recall `sent`, a message from the mailbox of `user`. Only messages they
/// sent themselves (from one of their send-as addresses) can be recalled.
pub fn recall(store: &Store, user: &User, sent: &Item) -> Result<Vec<Outcome>> {
    let Some(message_id) = sent.message_id.as_deref().filter(|m| m.len() > 2) else {
        bail!("This message can't be recalled.");
    };
    let mine: Vec<String> = store.send_as_addresses(user.id)?.into_iter().map(|a| a.to_ascii_lowercase()).collect();
    let from_me = |i: &Item| i.sender.as_ref().is_some_and(|p| mine.contains(&p.email.to_ascii_lowercase()));
    if sent.user_id != user.id || !from_me(sent) {
        bail!("Only messages you sent can be recalled.");
    }
    // Per mailbox: read wins, since that copy stays.
    let mut per: BTreeMap<i64, Status> = BTreeMap::new();
    for copy in store.mail_by_message_id(message_id)? {
        if copy.user_id == user.id || !from_me(&copy) || copy.flags & flags::DRAFT != 0 {
            continue;
        }
        let status = if copy.flags & flags::READ != 0 {
            Status::Read
        } else {
            store.delete_item(copy.id, "recall")?;
            Status::Removed
        };
        let e = per.entry(copy.user_id).or_insert(status);
        if status == Status::Read {
            *e = Status::Read;
        }
    }
    let mut out = Vec::new();
    for (uid, status) in per {
        if let Some(u) = store.user(uid)? {
            out.push(Outcome { email: u.email, name: u.name, status });
        }
    }
    // Recipients that aren't on this server (lists and local addresses are
    // covered by the copies above).
    let r = &sent.recipients;
    for p in r.to.iter().chain(&r.cc).chain(&r.bcc) {
        let addr = p.email.to_ascii_lowercase();
        let local = store.resolve_address(&addr)?.is_some() || store.group_by_address(&addr)?.is_some();
        if !local && !out.iter().any(|o| o.email.eq_ignore_ascii_case(&addr)) {
            out.push(Outcome { email: p.email.clone(), name: p.name.clone(), status: Status::Outside });
        }
    }
    store.audit(
        &user.email,
        "mail.recall",
        &format!("{message_id}: {} removed, {} read", out.iter().filter(|o| o.status == Status::Removed).count(), out.iter().filter(|o| o.status == Status::Read).count()),
    );
    Ok(out)
}

/// Subject, plain text and HTML of the report for the sender.
pub fn report(subject: &str, outcomes: &[Outcome], de: bool) -> (String, String, String) {
    let title = if de { format!("Rückrufbericht: {subject}") } else { format!("Recall report: {subject}") };
    let label = |s: Status| match (s, de) {
        (Status::Removed, false) => "removed — it hadn't been read",
        (Status::Removed, true) => "entfernt – sie war noch ungelesen",
        (Status::Read, false) => "not removed — it had already been read",
        (Status::Read, true) => "nicht entfernt – sie wurde schon gelesen",
        (Status::Outside, false) => "not removed — it went to another mail server",
        (Status::Outside, true) => "nicht entfernt – sie ging an einen anderen Mailserver",
    };
    let intro = if de {
        format!("Ergebnis des Rückrufs der Nachricht „{subject}“:")
    } else {
        format!("Result of recalling the message \u{201c}{subject}\u{201d}:")
    };
    let none = if de { "Keine Empfänger auf diesem Server." } else { "No recipients on this server." };
    let who = |o: &Outcome| if o.name.is_empty() { o.email.clone() } else { format!("{} <{}>", o.name, o.email) };
    let mut text = format!("{intro}\n\n");
    let mut html = format!("<p>{}</p><ul>", esc(&intro));
    for o in outcomes {
        text.push_str(&format!("- {}: {}\n", who(o), label(o.status)));
        html.push_str(&format!("<li><b>{}</b>: {}</li>", esc(&who(o)), label(o.status)));
    }
    if outcomes.is_empty() {
        text.push_str(none);
        text.push('\n');
        html.push_str(&format!("<li>{none}</li>"));
    }
    html.push_str("</ul>");
    (title, text, html)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_lists_every_recipient() {
        let o = vec![
            Outcome { email: "anna@x.example".into(), name: "Anna".into(), status: Status::Removed },
            Outcome { email: "bob@y.example".into(), name: String::new(), status: Status::Outside },
        ];
        let (s, t, h) = report("Budget", &o, false);
        assert_eq!(s, "Recall report: Budget");
        assert!(t.contains("Anna <anna@x.example>: removed"));
        assert!(t.contains("bob@y.example: not removed"));
        assert!(h.contains("<b>Anna &lt;anna@x.example&gt;</b>"));
        let (s, t, _) = report("Budget", &[], true);
        assert_eq!(s, "Rückrufbericht: Budget");
        assert!(t.contains("Keine Empfänger"));
    }
}
