//! Sensitivity labels for mail and files, set up in the Admin Center
//! (table `sensitivity_labels`).
//!
//! A label has a name, a colour and a description, and can
//! - keep mail and files **inside the organisation**: mail with the label
//!   can't go to addresses outside the server's domains (also not through
//!   distribution lists), and files with it can't get share links;
//! - require **encryption**: mail with the label is only sent S/MIME
//!   encrypted.
//!
//! Mail carries its label in the header `X-Ondura-Label` (and `Sensitivity:
//! Company-Confidential` when the label restricts it), whichever program
//! sent it; the checks run in [`crate::smtp::submit::send`]. Files keep
//! theirs in `item_labels`.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::db::{OptionalExtension, params};
use crate::store::{Store, now};

pub const HEADER: &str = "X-Ondura-Label";
const MAX_LABELS: i64 = 50;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Label {
    pub id: i64,
    pub name: String,
    pub color: String,
    pub description: String,
    pub internal_only: bool,
    pub encrypt: bool,
    /// Order in lists (lowest first).
    pub sort: i64,
}

impl Label {
    pub fn clean(mut self) -> Result<Label> {
        self.name = self.name.trim().chars().filter(|c| !c.is_control() && *c != ';').take(60).collect();
        if self.name.is_empty() {
            bail!("A label needs a name.");
        }
        self.description = self.description.trim().chars().take(500).collect();
        if !(self.color.len() == 7 && self.color.starts_with('#') && self.color[1..].chars().all(|c| c.is_ascii_hexdigit())) {
            self.color = "#5a75e1".into();
        }
        Ok(self)
    }

    /// Whether mail with this label says so in a `Sensitivity` header.
    pub fn restricted(&self) -> bool {
        self.internal_only || self.encrypt
    }
}

fn row(r: &crate::db::Row) -> Result<Label> {
    Ok(Label { id: r.get(0)?, name: r.get(1)?, color: r.get(2)?, description: r.get(3)?, internal_only: r.get::<_, i64>(4)? != 0, encrypt: r.get::<_, i64>(5)? != 0, sort: r.get(6)? })
}

impl Store {
    pub fn labels(&self) -> Result<Vec<Label>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, name, color, description, internal_only, encrypt, sort FROM sensitivity_labels ORDER BY sort, id")?;
        let rows = st.query_map(params![], row)?;
        Ok(rows)
    }

    pub fn label(&self, id: i64) -> Result<Option<Label>> {
        Ok(self.labels()?.into_iter().find(|l| l.id == id))
    }

    pub fn label_by_name(&self, name: &str) -> Result<Option<Label>> {
        Ok(self.labels()?.into_iter().find(|l| l.name.eq_ignore_ascii_case(name.trim())))
    }

    pub fn save_label(&self, l: &Label) -> Result<i64> {
        let l = l.clone().clean()?;
        if self.labels()?.iter().any(|x| x.id != l.id && x.name.eq_ignore_ascii_case(&l.name)) {
            bail!("There is already a label with this name.");
        }
        let db = self.db();
        if l.id > 0 {
            db.execute(
                "UPDATE sensitivity_labels SET name = ?1, color = ?2, description = ?3, internal_only = ?4, encrypt = ?5, sort = ?6 WHERE id = ?7",
                params![l.name, l.color, l.description, l.internal_only as i64, l.encrypt as i64, l.sort, l.id],
            )?;
            return Ok(l.id);
        }
        let n: i64 = db.query_row("SELECT COUNT(*) FROM sensitivity_labels", params![], |r| r.get(0))?;
        if n >= MAX_LABELS {
            bail!("At most {MAX_LABELS} labels.");
        }
        db.query_row(
            "INSERT INTO sensitivity_labels (name, color, description, internal_only, encrypt, sort) VALUES (?1, ?2, ?3, ?4, ?5, ?6) RETURNING id",
            params![l.name, l.color, l.description, l.internal_only as i64, l.encrypt as i64, l.sort],
            |r| r.get(0),
        )
    }

    pub fn delete_label(&self, id: i64) -> Result<()> {
        let db = self.db();
        db.execute("DELETE FROM item_labels WHERE label_id = ?1", [id])?;
        db.execute("DELETE FROM sensitivity_labels WHERE id = ?1", [id])?;
        Ok(())
    }

    /// The label of a file or folder.
    pub fn item_label(&self, item: i64) -> Result<Option<Label>> {
        let id: Option<i64> = self.db_read().query_row("SELECT label_id FROM item_labels WHERE item_id = ?1", [item], |r| r.get(0)).optional()?;
        match id {
            Some(id) => self.label(id),
            None => Ok(None),
        }
    }

    /// Labels of many items at once (for lists): item → label id.
    pub fn item_labels(&self, items: &[i64]) -> Result<std::collections::HashMap<i64, i64>> {
        let mut out = std::collections::HashMap::new();
        if items.is_empty() {
            return Ok(out);
        }
        let db = self.db_read();
        let st = db.prepare("SELECT item_id, label_id FROM item_labels")?;
        let rows: Vec<(i64, i64)> = st.query_map(params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let want: std::collections::HashSet<i64> = items.iter().copied().collect();
        for (i, l) in rows {
            if want.contains(&i) {
                out.insert(i, l);
            }
        }
        Ok(out)
    }

    pub fn set_item_label(&self, item: i64, label: Option<i64>, by: i64) -> Result<()> {
        let db = self.db();
        match label {
            Some(l) => db.execute(
                "INSERT INTO item_labels (item_id, label_id, by_id, at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (item_id) DO UPDATE SET label_id = excluded.label_id, by_id = excluded.by_id, at = excluded.at",
                params![item, l, by, now()],
            )?,
            None => db.execute("DELETE FROM item_labels WHERE item_id = ?1", [item])?,
        };
        Ok(())
    }

    /// Whether an item, or a folder it is in, has a label that keeps it
    /// inside the organisation.
    pub fn kept_inside(&self, item: i64) -> Result<Option<Label>> {
        let mut cur = Some(item);
        let mut depth = 0;
        while let Some(id) = cur {
            if let Some(l) = self.item_label(id)?.filter(|l| l.internal_only) {
                return Ok(Some(l));
            }
            cur = self.drive_item(id)?.and_then(|it| it.parent_id);
            depth += 1;
            if depth > 64 {
                break;
            }
        }
        Ok(None)
    }
}

/// The label a message names in its header.
pub fn of_mail(store: &Store, raw: &[u8]) -> Result<Option<Label>> {
    // Folded lines joined; a name with umlauts may come as RFC 2047 words.
    let head = String::from_utf8_lossy(&raw[..crate::mime::find_header_end(raw)]).replace("\r\n ", " ").replace("\r\n\t", " ").replace("\n ", " ");
    let Some(name) = head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(HEADER)).map(|(_, v)| v.trim().to_string())) else { return Ok(None) };
    let name = if name.contains("=?") { mail_parser::MessageParser::default().parse(format!("Subject: {name}\r\n\r\n").as_bytes()).and_then(|m| m.subject().map(str::to_string)).unwrap_or(name) } else { name };
    store.label_by_name(&name)
}

/// Refuse what a message's label doesn't allow.
pub fn check_mail(store: &Store, raw: &[u8], recipients: &[String]) -> Result<()> {
    let Some(l) = of_mail(store, raw)? else { return Ok(()) };
    if l.internal_only {
        let outside: Vec<&String> = recipients.iter().filter(|r| !r.rsplit_once('@').is_some_and(|(_, d)| store.is_local_domain(d))).collect();
        if !outside.is_empty() {
            bail!("Mail labelled \u{201c}{}\u{201d} stays inside the organisation; it can't go to {}.", l.name, outside.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "));
        }
    }
    if l.encrypt && !crate::smime::is_encrypted(raw) {
        bail!("Mail labelled \u{201c}{}\u{201d} must be sent encrypted (S/MIME).", l.name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_on_mail_and_files() {
        let (app, user) = crate::app::App::test();
        let s = &app.store;
        let intern = s.save_label(&Label { name: "Intern".into(), internal_only: true, ..Default::default() }).unwrap();
        let secret = s.save_label(&Label { name: "Streng vertraulich".into(), internal_only: true, encrypt: true, color: "#c00000".into(), ..Default::default() }).unwrap();
        assert!(s.save_label(&Label { name: "intern".into(), ..Default::default() }).is_err());
        assert_eq!(s.labels().unwrap().len(), 2);
        let mail = |label: &str, ct: &str| format!("From: niklas@example.com\r\nX-Ondura-Label: {label}\r\nContent-Type: {ct}\r\nSubject: x\r\n\r\nx").into_bytes();
        let inside = vec!["anna@example.com".to_string()];
        let outside = vec!["anna@example.com".to_string(), "max@other.org".to_string()];
        assert!(check_mail(s, &mail("Intern", "text/plain"), &inside).is_ok());
        assert!(check_mail(s, &mail("intern", "text/plain"), &outside).unwrap_err().to_string().contains("max@other.org"));
        assert!(check_mail(s, &mail("Streng vertraulich", "text/plain"), &inside).is_err());
        assert!(check_mail(s, &mail("Streng vertraulich", "application/pkcs7-mime; smime-type=enveloped-data"), &inside).is_ok());
        // Signed isn't encrypted, and neither is a mail that only names it.
        for readable in ["application/pkcs7-mime; smime-type=signed-data", "text/plain\r\nComments: application/pkcs7-mime"] {
            assert!(check_mail(s, &mail("Streng vertraulich", readable), &inside).is_err(), "{readable}");
        }
        assert!(check_mail(s, &mail("Unbekannt", "text/plain"), &outside).is_ok());
        // As other mail programs write it: an encoded word, folded.
        let geheim = s.save_label(&Label { name: "Geschäftlich – nur intern".into(), internal_only: true, ..Default::default() }).unwrap();
        let encoded = "=?utf-8?b?R2VzY2jDpGZ0bGljaCDigJMg?=\r\n =?utf-8?b?bnVyIGludGVybg==?=";
        assert_eq!(of_mail(s, &mail(encoded, "text/plain")).unwrap().map(|l| l.id), Some(geheim));
        assert!(check_mail(s, &mail(encoded, "text/plain"), &outside).is_err());
        // A labelled folder keeps what is in it inside.
        let drive = s.ensure_personal_drive(user.id).unwrap();
        let folder = s.create_drive_folder(drive, None, "Personal", user.id).unwrap();
        let file = s.create_drive_folder(drive, Some(folder), "Unterordner", user.id).unwrap();
        assert!(s.kept_inside(file).unwrap().is_none());
        s.set_item_label(folder, Some(intern), user.id).unwrap();
        assert_eq!(s.kept_inside(file).unwrap().unwrap().id, intern);
        assert_eq!(s.item_labels(&[folder, file]).unwrap().len(), 1);
        s.delete_label(intern).unwrap();
        assert!(s.kept_inside(file).unwrap().is_none());
        assert!(s.label(secret).unwrap().unwrap().restricted());
    }
}
