//! DNS records a domain needs for this server (shown by the CLI and the
//! Admin Center).

use serde::Serialize;

use crate::smtp::dkim;
use crate::store::Store;

#[derive(Debug, Clone, Serialize)]
pub struct Record {
    /// Stable key of the record's purpose (translated in the Admin Center).
    pub key: &'static str,
    pub kind: &'static str,
    pub name: String,
    pub value: String,
    pub purpose: &'static str,
    /// Not needed for mail to work (shown as optional).
    pub optional: bool,
}

/// The records for `domain`: `hostname` is the server's web name
/// (Autodiscover), `mail_host` the mail server's (MX, SPF, submission).
pub fn records(store: &Store, hostname: &str, mail_host: &str, domain: &str) -> Vec<Record> {
    let mut out = vec![
        Record { key: "mx", kind: "MX", name: format!("{domain}."), value: format!("10 {mail_host}."), purpose: "Mail for the domain is delivered to this server", optional: false },
        Record { key: "spf", kind: "TXT", name: format!("{domain}."), value: format!("v=spf1 mx a:{mail_host} ~all"), purpose: "SPF: this server may send mail for the domain", optional: false },
        Record {
            key: "dmarc",
            kind: "TXT",
            name: format!("_dmarc.{domain}."),
            value: format!("v=DMARC1; p=quarantine; rua=mailto:postmaster@{domain}"),
            purpose: "DMARC policy",
            optional: false,
        },
        Record { key: "autodiscover", kind: "CNAME", name: format!("autodiscover.{domain}."), value: format!("{hostname}."), purpose: "Autodiscover for Outlook, phones and Ondura", optional: false },
        Record {
            key: "autodiscoverSrv",
            kind: "SRV",
            name: format!("_autodiscover._tcp.{domain}."),
            value: format!("0 0 443 {hostname}."),
            purpose: "Autodiscover (alternative to the CNAME)",
            optional: false,
        },
        Record { key: "submission", kind: "SRV", name: format!("_submission._tcp.{domain}."), value: format!("0 1 587 {mail_host}."), purpose: "Mail submission for other clients", optional: false },
    ];
    if let Ok(Some(key)) = store.dkim(domain) {
        out.insert(2, Record { key: "dkim", kind: "TXT", name: format!("{}._domainkey.{domain}.", key.selector), value: dkim::dns_record(&key), purpose: "DKIM signature key", optional: false });
    }
    // The BIMI logo (Settings → Branding; the Ondura logo until one is set).
    out.push(Record {
        key: "bimi",
        kind: "TXT",
        name: format!("default._bimi.{domain}."),
        value: format!("v=BIMI1; l={}; a=", crate::bimi::url(hostname)),
        purpose: "BIMI: the logo mail programs show next to the domain's mails (needs DMARC p=quarantine or reject)",
        optional: true,
    });
    out
}

/// The mail server's host name needs an A/AAAA record and matching reverse
/// DNS; a separate web host name only the A/AAAA record.
pub fn host_hint(hostname: &str, mail_host: &str) -> String {
    let mail = format!("{mail_host} needs A/AAAA records pointing to this server, and the reverse DNS (PTR) of these addresses should be {mail_host}.");
    if hostname == mail_host { mail } else { format!("{mail} {hostname} needs A/AAAA records pointing to this server too.") }
}
