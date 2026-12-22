//! Read receipts (message disposition notifications, RFC 8098).
//!
//! A sender asks for one with `Disposition-Notification-To`. The reader's
//! web app shows a bar; *Send* writes a `multipart/report` with a
//! `message/disposition-notification` part to that address, *Don't send*
//! only records the answer (table `mdn_answered`, so the question isn't
//! asked again). Receipts that come back are recorded for the original
//! sender (table `mail_receipts`) and shown on the sent message.

use anyhow::Result;

use crate::db::{OptionalExtension, params};
use crate::mime::{self, Outgoing};
use crate::model::Person;
use crate::store::{Store, now};

/// A receipt that arrived for a message someone here sent.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Receipt {
    pub recipient: String,
    /// `displayed`, `deleted`, `dispatched`, `processed`, …
    pub disposition: String,
    pub at: i64,
}

/// The address a read receipt is asked for, if any.
pub fn requested(raw: &[u8]) -> Option<String> {
    let v = header(raw, "Disposition-Notification-To")?;
    let first = v.split(',').next()?.trim();
    let addr = match (first.rfind('<'), first.rfind('>')) {
        (Some(a), Some(b)) if a < b => &first[a + 1..b],
        _ => first,
    };
    let addr = addr.trim().to_string();
    (addr.contains('@') && !addr.contains(char::is_whitespace)).then_some(addr)
}

/// Value of a top-level header (unfolded, without control characters: it
/// goes into the receipt), if present.
fn header(raw: &[u8], name: &str) -> Option<String> {
    let head = String::from_utf8_lossy(&raw[..mime::find_header_end(raw)]).replace("\r\n", "\n");
    let mut out: Option<String> = None;
    for line in head.split('\n') {
        if line.starts_with([' ', '\t']) {
            if let Some(o) = out.as_mut() {
                o.push(' ');
                o.push_str(line.trim());
            }
            continue;
        }
        if out.is_some() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            out = Some(v.trim().to_string());
        }
    }
    out.map(|v| v.replace(|c: char| c.is_control(), " "))
}

/// The read receipt `reader` sends for `original` (the raw message they
/// read) to `to`.
pub fn build(reader: &Person, to: &str, original: &[u8], subject: &str, hostname: &str) -> Outgoing {
    let message_id = header(original, "Message-ID").unwrap_or_default();
    let original_recipient = header(original, "Original-Recipient");
    let text = format!(
        "This is a read receipt for the message \u{201c}{subject}\u{201d} sent to {}.\r\n\r\nThe message was displayed on {}. This doesn't confirm that it was read or understood.\r\n",
        reader.email,
        chrono::Utc::now().to_rfc2822()
    );
    let mut report = format!("Reporting-UA: {hostname}; Ondura Server\r\n");
    if let Some(o) = original_recipient {
        report.push_str(&format!("Original-Recipient: {o}\r\n"));
    }
    report.push_str(&format!("Final-Recipient: rfc822;{}\r\n", reader.email));
    if !message_id.is_empty() {
        report.push_str(&format!("Original-Message-ID: {message_id}\r\n"));
    }
    report.push_str("Disposition: manual-action/MDN-sent-manually; displayed\r\n");
    Outgoing {
        from: reader.clone(),
        to: vec![Person::new("", to.to_string())],
        subject: format!("Read: {subject}"),
        text,
        attachment: Some(("message/disposition-notification".into(), String::new(), report.into_bytes())),
        multipart_report: Some("disposition-notification".into()),
        headers: vec![("Auto-Submitted".into(), "auto-replied".into())],
        in_reply_to: (!message_id.is_empty()).then_some(message_id),
        ..Default::default()
    }
}

/// A read receipt in `raw`: (original message id, receipt).
pub fn parse(raw: &[u8]) -> Option<(String, Receipt)> {
    let ctype = header(raw, "Content-Type")?.to_ascii_lowercase();
    if !ctype.starts_with("multipart/report") || !ctype.contains("disposition-notification") {
        return None;
    }
    let text = String::from_utf8_lossy(raw);
    let field = |name: &str| -> Option<String> {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
        })
    };
    let id = field("Original-Message-ID")?;
    let id = format!("<{}>", id.trim_matches(['<', '>', ' ']));
    let recipient = field("Final-Recipient").map(|v| v.rsplit(';').next().unwrap_or_default().trim().to_ascii_lowercase()).filter(|r| r.contains('@'))?;
    let disposition = field("Disposition")
        .and_then(|d| d.rsplit(';').next().map(|x| x.trim().split('/').next().unwrap_or_default().to_ascii_lowercase()))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "displayed".into());
    Some((id, Receipt { recipient, disposition, at: now() }))
}

impl Store {
    /// Whether `user` already answered the receipt request of `message_id`.
    pub fn mdn_answered(&self, user_id: i64, message_id: &str) -> Result<bool> {
        Ok(self.db_read().query_row("SELECT sent FROM mdn_answered WHERE user_id = ?1 AND message_id = ?2", params![user_id, message_id], |r| r.get::<_, i64>(0)).optional()?.is_some())
    }

    pub fn set_mdn_answered(&self, user_id: i64, message_id: &str, sent: bool) -> Result<()> {
        self.db().execute(
            "INSERT INTO mdn_answered (user_id, message_id, sent, at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (user_id, message_id) DO NOTHING",
            params![user_id, message_id, sent as i64, now()],
        )?;
        Ok(())
    }

    /// Record a receipt for a message `user_id` sent (the first one per
    /// recipient counts).
    pub fn add_receipt(&self, user_id: i64, message_id: &str, r: &Receipt) -> Result<()> {
        self.db().execute(
            "INSERT INTO mail_receipts (user_id, message_id, recipient, disposition, at) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (user_id, message_id, recipient) DO NOTHING",
            params![user_id, message_id, r.recipient.as_str(), r.disposition.as_str(), r.at],
        )?;
        Ok(())
    }

    pub fn receipts(&self, user_id: i64, message_id: &str) -> Result<Vec<Receipt>> {
        let db = self.db_read();
        let st = db.prepare("SELECT recipient, disposition, at FROM mail_receipts WHERE user_id = ?1 AND message_id = ?2 ORDER BY at")?;
        let rows = st.query_map(params![user_id, message_id], |r| Ok(Receipt { recipient: r.get(0)?, disposition: r.get(1)?, at: r.get(2)? }))?;
        Ok(rows)
    }

    /// Whether `user_id` has a sent message with this id (receipts are only
    /// recorded for those).
    pub fn sent_message(&self, user_id: i64, message_id: &str) -> Result<bool> {
        Ok(self.mail_by_message_id(message_id)?.iter().any(|i| i.user_id == user_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipts_round_trip() {
        let original = b"From: Niklas <niklas@example.com>\r\nTo: anna@example.com\r\nDisposition-Notification-To: Niklas\r\n <niklas@example.com>\r\nMessage-ID: <m1@example.com>\r\nSubject: Budget\r\n\r\nx";
        assert_eq!(requested(original).as_deref(), Some("niklas@example.com"));
        assert_eq!(requested(b"From: a@b.c\r\nSubject: x\r\n\r\nDisposition-Notification-To: a@b.c\r\n"), None);
        let out = build(&Person::new("Anna", "anna@example.com"), "niklas@example.com", original, "Budget", "mail.example.com");
        let raw = out.build("mail.example.com");
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("multipart/report; report-type=disposition-notification"));
        assert!(text.contains("Content-Type: message/disposition-notification"));
        assert!(text.contains("Subject: Read: Budget"));
        let (id, r) = parse(&raw).unwrap();
        assert_eq!(id, "<m1@example.com>");
        assert_eq!(r.recipient, "anna@example.com");
        assert_eq!(r.disposition, "displayed");
        assert!(parse(original).is_none());
    }
}
