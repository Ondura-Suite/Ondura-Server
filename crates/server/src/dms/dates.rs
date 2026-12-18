//! The date a document was written, found in its text: the first date that
//! reads as one (31.12.2026, 31.12.26, 2026-12-31, 31/12/2026, 31. Dezember
//! 2026, December 31, 2026, 31 December 2026). Day before month, as in
//! German and most European letters; ISO dates are year first.

use chrono::{Datelike, NaiveDate};

const MONTHS: &[(&str, u32)] = &[
    ("januar", 1), ("january", 1), ("jan", 1), ("jänner", 1), ("februar", 2), ("february", 2), ("feb", 2), ("märz", 3), ("maerz", 3), ("march", 3), ("mär", 3), ("mar", 3),
    ("april", 4), ("apr", 4), ("mai", 5), ("may", 5), ("juni", 6), ("june", 6), ("jun", 6), ("juli", 7), ("july", 7), ("jul", 7), ("august", 8), ("aug", 8),
    ("september", 9), ("sept", 9), ("sep", 9), ("oktober", 10), ("october", 10), ("okt", 10), ("oct", 10), ("november", 11), ("nov", 11), ("dezember", 12),
    ("december", 12), ("dez", 12), ("dec", 12),
];

fn month(word: &str) -> Option<u32> {
    let w = word.trim_end_matches('.').to_lowercase();
    MONTHS.iter().find(|(n, _)| *n == w).map(|(_, m)| *m)
}

fn year(s: &str) -> Option<i32> {
    let y: i32 = s.parse().ok()?;
    match s.len() {
        4 => Some(y),
        // Two-digit years: up to ten years ahead count as this century.
        2 => {
            let now = chrono::Utc::now().year() % 100;
            Some(if y <= now + 10 { 2000 + y } else { 1900 + y })
        }
        _ => None,
    }
}

fn plausible(d: NaiveDate, today: NaiveDate) -> bool {
    d.year() >= 1900 && d <= today + chrono::Duration::days(365)
}

/// A token of the text: a word or number with where it starts.
fn tokens(text: &str) -> Vec<&str> {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')' || c == ';' || c == ':').filter(|t| !t.is_empty()).collect()
}

/// A date written as one token: 31.12.2026, 31.12.26, 2026-12-31, 31/12/2026, 31-12-2026.
fn numeric(t: &str) -> Option<NaiveDate> {
    let t = t.trim_end_matches(['.', ',']);
    for sep in ['.', '/', '-'] {
        let parts: Vec<&str> = t.split(sep).collect();
        if parts.len() != 3 || !parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
            continue;
        }
        if parts[0].len() == 4 {
            return NaiveDate::from_ymd_opt(parts[0].parse().ok()?, parts[1].parse().ok()?, parts[2].parse().ok()?);
        }
        if parts[0].len() <= 2 && parts[1].len() <= 2 {
            return NaiveDate::from_ymd_opt(year(parts[2])?, parts[1].parse().ok()?, parts[0].parse().ok()?);
        }
    }
    None
}

/// The first date in a text, as YYYY-MM-DD.
pub fn find(text: &str) -> Option<String> {
    let today = chrono::Utc::now().date_naive();
    let head: String = text.chars().take(20_000).collect();
    let t = tokens(&head);
    for i in 0..t.len() {
        if let Some(d) = numeric(t[i]).filter(|d| plausible(*d, today)) {
            return Some(d.format("%Y-%m-%d").to_string());
        }
        // 31. Dezember 2026 / 31 December 2026
        let day = t[i].trim_end_matches('.');
        if day.len() <= 2 && day.chars().all(|c| c.is_ascii_digit()) && i + 2 < t.len()
            && let (Some(m), Some(y)) = (month(t[i + 1]), year(t[i + 2].trim_end_matches('.')).filter(|_| t[i + 2].trim_end_matches('.').len() == 4))
            && let Some(d) = NaiveDate::from_ymd_opt(y, m, day.parse().ok()?).filter(|d| plausible(*d, today))
        {
            return Some(d.format("%Y-%m-%d").to_string());
        }
        // December 31, 2026
        if let Some(m) = month(t[i]) && i + 2 < t.len() {
            let day = t[i + 1].trim_end_matches(['.', ',']);
            let y = t[i + 2].trim_end_matches('.');
            if day.len() <= 2 && day.chars().all(|c| c.is_ascii_digit()) && y.len() == 4
                && let Some(y) = year(y)
                && let Some(d) = NaiveDate::from_ymd_opt(y, m, day.parse().ok()?).filter(|d| plausible(*d, today))
            {
                return Some(d.format("%Y-%m-%d").to_string());
            }
        }
    }
    None
}

/// A date as the person typed it (YYYY-MM-DD or DD.MM.YYYY), or empty.
pub fn clean(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() {
        return Some(String::new());
    }
    numeric(s).map(|d| d.format("%Y-%m-%d").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_in_letters() {
        assert_eq!(find("Stadtwerke\nRechnung vom 03.11.2025\nKundennummer 12345").as_deref(), Some("2025-11-03"));
        assert_eq!(find("München, 7. März 2024").as_deref(), Some("2024-03-07"));
        assert_eq!(find("Invoice date: December 4, 2023").as_deref(), Some("2023-12-04"));
        assert_eq!(find("Datum 2022-01-31 Seite 1").as_deref(), Some("2022-01-31"));
        assert_eq!(find("Termin 1.2.24 um 10 Uhr").as_deref(), Some("2024-02-01"));
        // Not dates: amounts, versions, impossible days.
        assert_eq!(find("Betrag 12.50 EUR, Version 1.2.3, 31.02.2024"), None);
        assert_eq!(clean("05.06.2021").as_deref(), Some("2021-06-05"));
        assert_eq!(clean("").as_deref(), Some(""));
        assert_eq!(clean("morgen"), None);
    }
}
