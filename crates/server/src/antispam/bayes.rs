//! A Bayesian spam filter for the whole server, trained by the users: a
//! message moved into a Junk Email folder is learned as spam, one moved out
//! of it as wanted mail; mail from known contacts and the organization is
//! learned as wanted on delivery.
//!
//! Tokens are words of the subject and the body, the sender's domain and the
//! domains of links, each stored as a 64-bit hash with how often it was seen
//! in spam and in wanted mail. A message's spam probability combines its most
//! telling tokens with Robinson's chi-square method (as SpamBayes does).
//! Until enough mail of both kinds has been learned the filter says nothing.

use std::collections::HashSet;

use anyhow::Result;
use sha2::{Digest, Sha256};

use crate::db::{Tx, Val, params};
use crate::store::Store;

/// Messages of each kind needed before the filter gives an opinion.
pub const MIN_TRAINED: i64 = 20;
/// Tokens taken from one message.
const MAX_TOKENS: usize = 1000;
/// Tokens that decide a message's probability.
const INTERESTING: usize = 150;

/// What a learned message was taken for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Spam,
    Ham,
}

/// The distinct tokens of a message.
pub fn tokens(raw: &[u8]) -> Vec<i64> {
    let meta = crate::mime::parse_meta(raw);
    let (text, html) = crate::mime::bodies(raw);
    let body = match (text, html) {
        (Some(t), _) if !t.trim().is_empty() => t,
        (_, Some(h)) => crate::mime::html_to_text(&h),
        (t, None) => t.unwrap_or_default(),
    };
    let mut out: Vec<String> = Vec::new();
    for w in words(&meta.subject) {
        out.push(format!("s:{w}"));
    }
    if let Some(from) = &meta.from {
        if let Some((_, domain)) = from.email.rsplit_once('@') {
            out.push(format!("fd:{}", domain.to_ascii_lowercase()));
        }
        out.push(format!("fa:{}", from.email.to_ascii_lowercase()));
    }
    for p in &meta.reply_to {
        if let Some((_, domain)) = p.email.rsplit_once('@') {
            out.push(format!("rd:{}", domain.to_ascii_lowercase()));
        }
    }
    // Domains of links, also from the HTML part.
    let (_, html) = crate::mime::bodies(raw);
    for src in [body.as_str(), html.as_deref().unwrap_or("")] {
        for part in src.split("://").skip(1) {
            let host: String = part.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-').collect();
            if host.contains('.') {
                out.push(format!("u:{}", host.to_ascii_lowercase()));
            }
        }
    }
    for w in words(&body) {
        out.push(w);
    }
    if meta.has_attachments {
        out.push("attachment".into());
    }
    let mut seen = HashSet::new();
    out.into_iter().map(|t| hash(&t)).filter(|h| seen.insert(*h)).take(MAX_TOKENS).collect()
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '$' || c == '€' || c == '!'))
        .map(|w| w.trim_matches('\'').to_lowercase())
        .filter(|w| (3..=30).contains(&w.chars().count()) && !w.chars().all(|c| c.is_ascii_digit()))
}

/// FNV-1a, 64 bit.
fn hash(token: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in token.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h as i64
}

/// The message's fingerprint, so it is learned once (and relearned when the
/// user changes their mind).
fn fingerprint(raw: &[u8]) -> String {
    // The headers this server added on delivery differ between copies.
    let body = &raw[crate::mime::find_header_end(raw).min(raw.len())..];
    let meta = crate::mime::parse_meta(raw);
    let mut h = Sha256::new();
    h.update(meta.message_id.unwrap_or_default().as_bytes());
    h.update(meta.subject.as_bytes());
    h.update(body);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Inverse chi-square distribution: the probability that a chi-square
/// value with `df` (even) degrees of freedom is at least `chi`.
fn chi2_q(chi: f64, df: usize) -> f64 {
    let m = chi / 2.0;
    let mut term = (-m).exp();
    let mut sum = term;
    for i in 1..df / 2 {
        term *= m / i as f64;
        sum += term;
    }
    sum.min(1.0)
}

/// Spam probability (0 … 1) from the per-token probabilities.
fn combine(probs: &[f64]) -> f64 {
    if probs.is_empty() {
        return 0.5;
    }
    let n = probs.len();
    // Logs, not products: many small factors underflow.
    let ln_ham: f64 = probs.iter().map(|p| (1.0 - p).max(1e-200).ln()).sum();
    let ln_spam: f64 = probs.iter().map(|p| p.max(1e-200).ln()).sum();
    let s = 1.0 - chi2_q(-2.0 * ln_ham, 2 * n);
    let h = 1.0 - chi2_q(-2.0 * ln_spam, 2 * n);
    (1.0 + s - h) / 2.0
}

/// Robinson's probability of one token: its spam ratio, pulled towards 0.5
/// for tokens seen only a few times.
fn token_prob(spam: i64, ham: i64, n_spam: i64, n_ham: i64) -> f64 {
    let sr = spam as f64 / n_spam.max(1) as f64;
    let hr = ham as f64 / n_ham.max(1) as f64;
    let p = if sr + hr == 0.0 { 0.5 } else { sr / (sr + hr) };
    let n = (spam + ham) as f64;
    // Strength of the prior (s) and the assumed probability of an unknown token (x).
    let (s, x) = (0.45, 0.5);
    (s * x + n * p) / (s + n)
}

/// Writers whose moves are no judgement of a user.
const NOT_A_USER: &[&str] = &["rules", "retention", "smtp", "system", "import", "admin"];

impl Store {
    /// A message was moved (or copied) by a user: into Junk Email it is
    /// learned as spam, out of it (not into Deleted Items) as wanted mail.
    /// Failures are only logged: the move itself happened.
    pub fn learn_moved(&self, item_id: i64, from_folder: i64, to: &crate::store::Folder, writer: &str) {
        if NOT_A_USER.contains(&writer) {
            return;
        }
        let role = |f: Option<&str>| f.unwrap_or("").to_string();
        let from = self.folder(from_folder).ok().flatten().and_then(|f| f.role);
        let (from, to_role) = (role(from.as_deref()), role(to.role.as_deref()));
        let kind = match (from.as_str(), to_role.as_str()) {
            (f, "junkemail") if f != "junkemail" => Kind::Spam,
            ("junkemail", t) if t != "junkemail" && t != "deleteditems" => Kind::Ham,
            _ => return,
        };
        let raw = match self.mime(item_id) {
            Ok(Some(raw)) => raw,
            _ => return,
        };
        if let Err(e) = self.bayes_learn(&raw, kind) {
            tracing::warn!("spam filter: learning failed: {e:#}");
        }
    }

    /// How many messages were learned as spam and as wanted mail.
    pub fn bayes_counts(&self) -> Result<(i64, i64)> {
        let db = self.db();
        let get = |k: &str| -> Result<i64> { Ok(db.query_opt("SELECT value FROM meta WHERE key = ?1", params![k], |r| r.get::<_, String>(0))?.and_then(|v| v.parse().ok()).unwrap_or(0)) };
        Ok((get("bayes_spam")?, get("bayes_ham")?))
    }

    /// Forget everything the Bayesian filter has learned.
    pub fn bayes_reset(&self) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM spam_tokens", params![])?;
        tx.execute("DELETE FROM spam_learned", params![])?;
        tx.execute("DELETE FROM meta WHERE key IN ('bayes_spam', 'bayes_ham')", params![])?;
        tx.commit()?;
        Ok(())
    }

    /// Learn a message as spam or as wanted mail. A message learned before
    /// as the other kind is unlearned first; learned as the same kind, it is
    /// left alone.
    pub fn bayes_learn(&self, raw: &[u8], kind: Kind) -> Result<()> {
        let fp = fingerprint(raw);
        let tokens = tokens(raw);
        let mut db = self.db();
        let tx = db.transaction()?;
        let before: Option<i64> = tx.query_opt("SELECT spam FROM spam_learned WHERE hash = ?1", params![fp.clone()], |r| r.get(0))?;
        let is_spam = i64::from(kind == Kind::Spam);
        if before == Some(is_spam) {
            return Ok(());
        }
        let bump = |tx: &Tx<'_>, key: &str, by: i64| -> Result<()> {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = CAST(CAST(meta.value AS INTEGER) + ?3 AS TEXT)",
                params![key, by.max(0).to_string(), by],
            )?;
            Ok(())
        };
        if let Some(old) = before {
            // Unlearn the other kind.
            let col = if old == 1 { "spam" } else { "ham" };
            for chunk in tokens.chunks(200) {
                let list = (1..=chunk.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
                tx.execute(&format!("UPDATE spam_tokens SET {col} = CASE WHEN {col} > 0 THEN {col} - 1 ELSE 0 END WHERE token IN ({list})"), chunk.iter().map(|t| Val::Int(*t)).collect::<Vec<_>>())?;
            }
            bump(&tx, if old == 1 { "bayes_spam" } else { "bayes_ham" }, -1)?;
        }
        let (s, h) = if kind == Kind::Spam { (1, 0) } else { (0, 1) };
        // Many rows per statement: one round trip for up to 200 tokens.
        for chunk in tokens.chunks(200) {
            let rows = (0..chunk.len()).map(|i| format!("(?{}, {s}, {h})", i + 1)).collect::<Vec<_>>().join(", ");
            tx.execute(
                &format!("INSERT INTO spam_tokens (token, spam, ham) VALUES {rows} ON CONFLICT (token) DO UPDATE SET spam = spam_tokens.spam + {s}, ham = spam_tokens.ham + {h}"),
                chunk.iter().map(|t| Val::Int(*t)).collect::<Vec<_>>(),
            )?;
        }
        bump(&tx, if kind == Kind::Spam { "bayes_spam" } else { "bayes_ham" }, 1)?;
        tx.execute("INSERT INTO spam_learned (hash, spam) VALUES (?1, ?2) ON CONFLICT (hash) DO UPDATE SET spam = ?2", params![fp, is_spam])?;
        tx.commit()?;
        Ok(())
    }

    /// The spam probability of a message (0 … 1), or `None` while the filter
    /// has not learned enough mail of both kinds.
    pub fn bayes_score(&self, raw: &[u8]) -> Result<Option<f64>> {
        let (n_spam, n_ham) = self.bayes_counts()?;
        if n_spam < MIN_TRAINED || n_ham < MIN_TRAINED {
            return Ok(None);
        }
        let tokens = tokens(raw);
        let db = self.db();
        let mut probs: Vec<f64> = Vec::new();
        for chunk in tokens.chunks(200) {
            let list = (1..=chunk.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
            let counts = db.query_all(&format!("SELECT spam, ham FROM spam_tokens WHERE token IN ({list})"), chunk.iter().map(|t| Val::Int(*t)).collect::<Vec<_>>(), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            for (s, h) in counts {
                let p = token_prob(s, h, n_spam, n_ham);
                // Only tokens that say something.
                if (p - 0.5).abs() > 0.1 {
                    probs.push(p);
                }
            }
        }
        probs.sort_by(|a, b| (b - 0.5).abs().total_cmp(&(a - 0.5).abs()));
        probs.truncate(INTERESTING);
        Ok(Some(combine(&probs)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail(from: &str, subject: &str, body: &str) -> Vec<u8> {
        format!("From: {from}\r\nTo: you@example.com\r\nSubject: {subject}\r\nMessage-ID: <{}@x>\r\n\r\n{body}\r\n", hash(&format!("{subject}{body}"))).into_bytes()
    }

    #[test]
    fn combining() {
        assert!((combine(&[]) - 0.5).abs() < 1e-9);
        assert!(combine(&[0.99; 20]) > 0.99);
        assert!(combine(&[0.01; 20]) < 0.01);
        assert!((combine(&[0.99, 0.01]) - 0.5).abs() < 0.05);
    }

    #[test]
    fn learns_and_tells_apart() {
        let store = Store::open_memory().unwrap();
        let spam_words = ["cheap pills", "casino bonus", "crypto winnings", "viagra discount", "lottery winner"];
        let ham_words = ["project meeting", "invoice attached", "lunch tomorrow", "quarterly report", "holiday plans"];
        for i in 0..MIN_TRAINED {
            let w = spam_words[i as usize % 5];
            store.bayes_learn(&mail("promo@spam.example", &format!("{w} now {i}"), &format!("Click http://win.spam.example/{i} for {w} today, limited offer!")), Kind::Spam).unwrap();
            let w = ham_words[i as usize % 5];
            store.bayes_learn(&mail("anna@partner.example", &format!("{w} {i}"), &format!("Hi, about the {w}: see you on Monday. Regards, Anna")), Kind::Ham).unwrap();
        }
        assert_eq!(store.bayes_counts().unwrap(), (MIN_TRAINED, MIN_TRAINED));
        let spam = store.bayes_score(&mail("deals@spam.example", "casino bonus today", "Limited offer! Click http://win.spam.example/x for cheap pills")).unwrap().unwrap();
        let ham = store.bayes_score(&mail("anna@partner.example", "project meeting on Monday", "Hi, the quarterly report is attached. Regards, Anna")).unwrap().unwrap();
        assert!(spam > 0.9, "spam {spam}");
        assert!(ham < 0.1, "ham {ham}");

        // Learned twice as the same kind: counted once. Changed mind: moved over.
        let m = mail("anna@partner.example", "lunch tomorrow?", "Hi, lunch tomorrow? Anna");
        store.bayes_learn(&m, Kind::Ham).unwrap();
        store.bayes_learn(&m, Kind::Ham).unwrap();
        assert_eq!(store.bayes_counts().unwrap(), (MIN_TRAINED, MIN_TRAINED + 1));
        store.bayes_learn(&m, Kind::Spam).unwrap();
        assert_eq!(store.bayes_counts().unwrap(), (MIN_TRAINED + 1, MIN_TRAINED));
    }

    #[test]
    fn silent_until_trained() {
        let store = Store::open_memory().unwrap();
        assert_eq!(store.bayes_score(&mail("a@b.example", "hello", "world")).unwrap(), None);
    }
}
