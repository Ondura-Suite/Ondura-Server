//! Finding sensitive data in message text for transport rules: IBANs
//! (checked with their country's length and the ISO 7064 mod-97 check) and
//! payment card numbers (known issuer prefixes and the Luhn check).

/// IBAN lengths by country (ISO 13616 registry).
const IBAN_LENGTHS: &[(&str, usize)] = &[
    ("AD", 24), ("AE", 23), ("AL", 28), ("AT", 20), ("AZ", 28), ("BA", 20), ("BE", 16), ("BG", 22), ("BH", 22), ("BR", 29),
    ("CH", 21), ("CR", 22), ("CY", 28), ("CZ", 24), ("DE", 22), ("DK", 18), ("DO", 28), ("EE", 20), ("EG", 29), ("ES", 24),
    ("FI", 18), ("FO", 18), ("FR", 27), ("GB", 22), ("GE", 22), ("GI", 23), ("GL", 18), ("GR", 27), ("GT", 28), ("HR", 21),
    ("HU", 28), ("IE", 22), ("IL", 23), ("IS", 26), ("IT", 27), ("JO", 30), ("KW", 30), ("KZ", 20), ("LB", 28), ("LI", 21),
    ("LT", 20), ("LU", 20), ("LV", 21), ("MC", 27), ("MD", 24), ("ME", 22), ("MK", 19), ("MR", 27), ("MT", 31), ("MU", 30),
    ("NL", 18), ("NO", 15), ("PK", 24), ("PL", 28), ("PS", 29), ("PT", 25), ("QA", 29), ("RO", 24), ("RS", 22), ("SA", 24),
    ("SE", 24), ("SI", 19), ("SK", 24), ("SM", 27), ("TN", 24), ("TR", 26), ("UA", 29), ("VA", 22), ("VG", 24), ("XK", 20),
];

fn iban_valid(s: &[u8]) -> bool {
    // Move the first four characters to the end; letters count as 10..35.
    let mut rem: u32 = 0;
    for &c in s[4..].iter().chain(&s[..4]) {
        let v = match c {
            b'0'..=b'9' => (c - b'0') as u32,
            b'A'..=b'Z' => (c - b'A') as u32 + 10,
            _ => return false,
        };
        rem = if v >= 10 { (rem * 100 + v) % 97 } else { (rem * 10 + v) % 97 };
    }
    rem == 1
}

/// The IBANs in a text, written together or in groups split by single
/// spaces (case-insensitive).
pub fn ibans(text: &str) -> Vec<String> {
    let up: Vec<u8> = text.bytes().map(|b| b.to_ascii_uppercase()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= up.len() {
        let start_ok = i == 0 || !up[i - 1].is_ascii_alphanumeric();
        let head = &up[i..i + 4];
        if !(start_ok && head[0].is_ascii_uppercase() && head[1].is_ascii_uppercase() && head[2].is_ascii_digit() && head[3].is_ascii_digit()) {
            i += 1;
            continue;
        }
        let country = std::str::from_utf8(&head[..2]).unwrap_or("");
        let Some(&(_, len)) = IBAN_LENGTHS.iter().find(|(c, _)| *c == country) else {
            i += 1;
            continue;
        };
        // Gather characters, allowing single spaces between groups.
        let mut chars = Vec::with_capacity(len);
        let mut j = i;
        while j < up.len() && chars.len() < len {
            let c = up[j];
            if c.is_ascii_alphanumeric() {
                chars.push(c);
            } else if c == b' ' && j + 1 < up.len() && up[j + 1].is_ascii_alphanumeric() && chars.len() % 4 == 0 {
                // A group separator.
            } else {
                break;
            }
            j += 1;
        }
        let ends = j >= up.len() || !up[j].is_ascii_alphanumeric();
        if chars.len() == len && ends && iban_valid(&chars) {
            out.push(String::from_utf8_lossy(&chars).into_owned());
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

fn luhn(d: &[u8]) -> bool {
    let mut sum = 0u32;
    for (k, &x) in d.iter().rev().enumerate() {
        let mut v = (x - b'0') as u32;
        if k % 2 == 1 {
            v *= 2;
            if v > 9 {
                v -= 9;
            }
        }
        sum += v;
    }
    sum.is_multiple_of(10)
}

/// Whether the number starts like a card of a known issuer with a fitting
/// length (Visa, Mastercard, American Express, Discover, Diners, JCB,
/// Maestro, UnionPay).
fn card_prefix(d: &[u8]) -> bool {
    let n = d.len();
    let p = |k: usize| std::str::from_utf8(&d[..k.min(n)]).ok().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    match d[0] {
        b'4' => n == 13 || n == 16 || n == 19,
        b'5' => (51..=55).contains(&p(2)) && n == 16 || matches!(p(2), 50 | 56..=58) && (12..=19).contains(&n),
        b'2' => (2221..=2720).contains(&p(4)) && n == 16,
        b'3' => matches!(p(2), 34 | 37) && n == 15 || (3528..=3589).contains(&p(4)) && (16..=19).contains(&n) || matches!(p(2), 36 | 38 | 39 | 30) && (14..=19).contains(&n),
        b'6' => (p(4) == 6011 || p(2) == 65 || (644..=649).contains(&p(3)) || p(2) == 62 || p(2) == 67) && (16..=19).contains(&n),
        _ => false,
    }
}

/// The payment card numbers in a text: 13 to 19 digits, written together or
/// in groups split by single spaces or hyphens.
pub fn cards(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() || (i > 0 && (b[i - 1].is_ascii_alphanumeric())) {
            i += 1;
            continue;
        }
        let mut digits = Vec::new();
        let mut j = i;
        let mut sep: Option<u8> = None;
        while j < b.len() && digits.len() <= 19 {
            let c = b[j];
            if c.is_ascii_digit() {
                digits.push(c);
            } else if (c == b' ' || c == b'-') && sep.is_none_or(|s| s == c) && j + 1 < b.len() && b[j + 1].is_ascii_digit() && !digits.is_empty() {
                sep = Some(c);
            } else {
                break;
            }
            j += 1;
        }
        let ends = j >= b.len() || !b[j].is_ascii_alphanumeric();
        if (13..=19).contains(&digits.len()) && ends && card_prefix(&digits) && luhn(&digits) {
            out.push(String::from_utf8_lossy(&digits).into_owned());
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// How many items of the given kinds (`iban`, `card`) a text holds.
pub fn count(text: &str, kinds: &[String]) -> usize {
    kinds
        .iter()
        .map(|k| match k.as_str() {
            "iban" => ibans(text).len(),
            "card" => cards(text).len(),
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_ibans() {
        // Well-known example IBANs.
        let t = "Bitte an DE89 3704 0044 0532 0130 00 überweisen, oder GB82WEST12345698765432; nicht DE89 3704 0044 0532 0130 01.";
        assert_eq!(ibans(t), ["DE89370400440532013000", "GB82WEST12345698765432"]);
        assert_eq!(ibans("at611904300234573201 und CH9300762011623852957"), ["AT611904300234573201", "CH9300762011623852957"]);
        // Too long, inside a word, or an unknown country.
        assert!(ibans("DE8937040044053201300012").is_empty());
        assert!(ibans("XDE89370400440532013000").is_empty());
        assert!(ibans("ZZ89370400440532013000").is_empty());
    }

    #[test]
    fn finds_card_numbers() {
        let t = "Visa 4111 1111 1111 1111, MC 5555-5555-5555-4444, Amex 378282246310005, Bestellnummer 4111111111111112, Telefon 0049 6894 1234567.";
        assert_eq!(cards(t), ["4111111111111111", "5555555555554444", "378282246310005"]);
        // Mixed separators are not one number; nor are digits in words.
        assert!(cards("4111 1111-1111 1111").is_empty());
        assert!(cards("ID4111111111111111").is_empty());
        assert_eq!(count("4111111111111111 DE89370400440532013000", &["iban".into(), "card".into()]), 2);
    }
}
