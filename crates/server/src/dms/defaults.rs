//! The starter set of a new archive: the inbox tag, common document types
//! and tags, each with a few start words. The labels are learned ("auto")
//! like any other; until the archive has learned one of them, its start
//! words assign it (see `classify`), so the first documents already get
//! something sensible.

use anyhow::Result;

use crate::store::Store;

/// (kind, German name, English name, start words, colour). Start words are
/// written like the "any" rule: one of them is enough, "quoted words" stay
/// together. Order matters where words overlap: the first label whose words
/// occur most often wins.
const STARTER: &[(&str, &str, &str, &str, &str)] = &[
    ("type", "Mahnung", "Payment reminder", "mahnung zahlungserinnerung mahngebühr \"payment reminder\" overdue", ""),
    ("type", "Rechnung", "Invoice", "rechnung rechnungsnummer rechnungsbetrag rechnungsdatum invoice", ""),
    ("type", "Angebot", "Quote", "angebot angebotsnummer kostenvoranschlag quotation quote", ""),
    ("type", "Vertrag", "Contract", "vertrag vertragsnummer vertragsbeginn vertragspartner contract agreement", ""),
    ("type", "Kündigung", "Termination", "kündigung kündigungsbestätigung kündigen termination cancellation", ""),
    ("type", "Bescheid", "Official notice", "bescheid rechtsbehelfsbelehrung widerspruch festsetzung", ""),
    ("type", "Kontoauszug", "Bank statement", "kontoauszug kontostand \"alter saldo\" \"neuer saldo\" \"bank statement\"", ""),
    ("type", "Lohnabrechnung", "Payslip", "lohnabrechnung gehaltsabrechnung entgeltabrechnung bruttolohn nettolohn payslip", ""),
    ("type", "Versicherungsschein", "Insurance policy", "versicherungsschein versicherungspolice nachtrag \"insurance policy\"", ""),
    ("type", "Quittung", "Receipt", "quittung kassenbon kassenbeleg bon receipt", ""),
    ("type", "Bescheinigung", "Certificate", "bescheinigung zeugnis zertifikat nachweis certificate", ""),
    ("type", "Brief", "Letter", "", ""),
    ("tag", "Steuer", "Tax", "steuer finanzamt steuernummer steuer-id einkommensteuer lohnsteuer umsatzsteuer tax", "#d64545"),
    ("tag", "Wichtig", "Important", "", "#e07a1f"),
    ("tag", "Haus & Wohnen", "Home", "miete mietvertrag nebenkosten vermieter hausverwaltung grundsteuer wohnung rent", "#3d8b5a"),
    ("tag", "Auto", "Car", "kfz fahrzeug kennzeichen werkstatt tüv hauptuntersuchung fahrzeugschein", "#5f6673"),
    ("tag", "Gesundheit", "Health", "arzt krankenkasse rezept praxis apotheke krankenversicherung diagnose health", "#c2417e"),
    ("tag", "Versicherung", "Insurance", "versicherung versicherungsnummer versicherungsschein insurance", "#7a5cc7"),
    ("tag", "Bank & Finanzen", "Finance", "bank konto iban kredit darlehen depot sparkasse volksbank", "#2f7fc1"),
    ("tag", "Arbeit", "Work", "arbeitgeber arbeitsvertrag gehalt lohn arbeitnehmer employer", "#8b5e34"),
    ("tag", "Energie", "Utilities", "strom gas fernwärme wasser stadtwerke kwh zählerstand abschlag", "#d4a017"),
    ("tag", "Telefon & Internet", "Phone & internet", "mobilfunk telefon internet dsl glasfaser rufnummer tarif", "#1f9aa8"),
    ("tag", "Garantie", "Warranty", "garantie gewährleistung garantieschein warranty", "#4a62d2"),
];

const INBOX: (&str, &str) = ("Posteingang", "Inbox");

fn pick<'a>(lang: &str, de: &'a str, en: &'a str) -> &'a str {
    if lang.starts_with("de") { de } else { en }
}

/// Adds what is missing of the starter set (by name, in either language)
/// and notes that the archive got it. Returns how many labels were added.
pub fn seed(store: &Store, owner: i64, lang: &str) -> Result<usize> {
    let have = store.dms_label_list(owner)?;
    let known = |de: &str, en: &str| have.iter().any(|l| l.name.eq_ignore_ascii_case(de) || l.name.eq_ignore_ascii_case(en));
    let mut added = 0;
    if !have.iter().any(|l| l.inbox) && !known(INBOX.0, INBOX.1) {
        store.dms_save_label(owner, 0, "tag", pick(lang, INBOX.0, INBOX.1), "#4a62d2", "", "none", true, true)?;
        added += 1;
    }
    for (kind, de, en, words, color) in STARTER {
        if known(de, en) {
            continue;
        }
        store.dms_save_label(owner, 0, kind, pick(lang, de, en), color, words, "auto", true, false)?;
        added += 1;
    }
    store.dms_mark_seeded(owner)?;
    Ok(added)
}

/// Seeds an archive once, the first time it is used.
pub fn ensure(store: &Store, owner: i64, lang: &str) -> Result<()> {
    if !store.dms_seeded(owner)? {
        seed(store, owner, lang)?;
    }
    Ok(())
}
