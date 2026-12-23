//! Single sign-on for the web app with SAML 2.0 (Web Browser SSO profile).
//!
//! Ondura is the service provider: the sign-in starts here with an
//! `AuthnRequest` sent to the identity provider by the HTTP-Redirect
//! binding, and the provider answers with a `Response` posted to the
//! assertion consumer service (`/mail/api/saml/acs`, HTTP-POST binding).
//! People whose e-mail address belongs to an account here are signed in; no
//! accounts are created.
//!
//! The answer is checked by the server itself: the XML signature of the
//! response or of its assertion (exclusive canonicalisation, enveloped
//! signature, RSA with SHA-256/384/512 or ECDSA P-256 with SHA-256 and P-384
//! with SHA-384, against the provider's certificate set by the administrator), and
//! only what the signature covers is used. Then: status, destination,
//! issuer, the request it answers, the audience, the time limits, the bearer
//! confirmation and that the assertion hasn't been used before. Encrypted
//! assertions and sign-ins started at the provider aren't accepted.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use quick_xml::events::Event;
use serde::{Deserialize, Serialize};

use crate::app::Shared;
use crate::smime::cert::{Cert, Key};
use crate::tickets;
use crate::xml::escape as x;

const NS_DSIG: &str = "http://www.w3.org/2000/09/xmldsig#";
const NS_PROTOCOL: &str = "urn:oasis:names:tc:SAML:2.0:protocol";
const NS_ASSERTION: &str = "urn:oasis:names:tc:SAML:2.0:assertion";
const EXC_C14N: &str = "http://www.w3.org/2001/10/xml-exc-c14n#";
const ENVELOPED: &str = "http://www.w3.org/2000/09/xmldsig#enveloped-signature";
const SKEW: i64 = 180;
/// Seconds a person has to sign in at the provider.
const PENDING_FOR: i64 = 600;
const MAX_RESPONSE: usize = 512 * 1024;
/// Limits of an answer. It is read and brought into its canonical form before
/// its signature is known to be good, so anybody can send one, and the work
/// grows with the elements times the namespaces. Real answers stay far below
/// (each group of the person may be an element of its own).
const MAX_ELEMENTS: usize = 20_000;
/// Declared at one place in the tree.
const MAX_NAMESPACES: usize = 50;
const MAX_PREFIXES: usize = 20;
/// Of one element, which has five or six.
const MAX_ATTRIBUTES: usize = 100;

/// Settings kept in the server settings (Admin Center → Settings).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SamlSettings {
    pub enabled: bool,
    /// The provider's single sign-on address (HTTP-Redirect binding).
    pub sso_url: String,
    /// The provider's entity ID; when set, responses and assertions must name it as issuer.
    pub entity_id: String,
    /// The provider's signing certificate (PEM).
    pub certificate: String,
    /// The attribute holding the e-mail address; empty: the usual ones, then the NameID.
    pub email_attribute: String,
    /// Text on the sign-in button ("Sign in with …").
    pub label: String,
}

impl SamlSettings {
    pub fn ready(&self) -> bool {
        self.enabled && !self.sso_url.is_empty() && !self.certificate.is_empty()
    }

    /// Check settings entered in the Admin Center.
    pub fn validate(&mut self) -> Result<()> {
        self.sso_url = self.sso_url.trim().to_string();
        self.entity_id = self.entity_id.trim().to_string();
        self.email_attribute = self.email_attribute.trim().to_string();
        self.certificate = self.certificate.trim().to_string();
        self.label = self.label.trim().chars().take(40).collect();
        if !self.sso_url.is_empty() && !self.sso_url.to_ascii_lowercase().starts_with("https://") {
            bail!("The single sign-on address must be an https address.");
        }
        if self.sso_url.len() > 500 || self.entity_id.len() > 500 || self.email_attribute.len() > 300 || self.certificate.len() > 20_000 {
            bail!("A value is too long.");
        }
        if !self.certificate.is_empty() && cert_of(&self.certificate).is_none() {
            bail!("The certificate can't be read (PEM, -----BEGIN CERTIFICATE-----).");
        }
        if self.enabled && (self.sso_url.is_empty() || self.certificate.is_empty()) {
            bail!("SAML sign-in needs the single sign-on address and the certificate.");
        }
        Ok(())
    }
}

fn cert_of(pem: &str) -> Option<Cert> {
    let pem = if pem.contains("-----BEGIN") { pem.to_string() } else { format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----", pem.trim()) };
    Cert::all_from_pem(&pem).into_iter().next()
}

/// This server's entity ID (its metadata address).
pub fn entity_id_for(host: &str) -> String {
    format!("https://{host}/mail/api/saml/metadata")
}

/// Where the provider posts its answer.
pub fn acs_for(host: &str) -> String {
    format!("https://{host}/mail/api/saml/acs")
}

/// The service provider's metadata, for the provider.
pub fn metadata(host: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<md:EntityDescriptor xmlns:md=\"urn:oasis:names:tc:SAML:2.0:metadata\" entityID=\"{}\"><md:SPSSODescriptor AuthnRequestsSigned=\"false\" WantAssertionsSigned=\"true\" protocolSupportEnumeration=\"urn:oasis:names:tc:SAML:2.0:protocol\"><md:NameIDFormat>urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress</md:NameIDFormat><md:AssertionConsumerService Binding=\"urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST\" Location=\"{}\" index=\"0\" isDefault=\"true\"/></md:SPSSODescriptor></md:EntityDescriptor>",
        x(&entity_id_for(host)),
        x(&acs_for(host))
    )
}

/// The relay state of a sign-in is a ticket for this; the ID of its request
/// is worked out from it, so nothing is kept while the person is at the
/// provider.
const SIGN_IN: &str = "saml sign-in";

fn request_id_of(state: &str) -> String {
    format!("_{}", tickets::secret("saml request", state))
}

/// Assertions already used, until they expire: ID → expiry.
fn used() -> &'static Mutex<HashMap<String, i64>> {
    static U: std::sync::OnceLock<Mutex<HashMap<String, i64>>> = std::sync::OnceLock::new();
    U.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|c| match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (c as char).to_string(),
            _ => format!("%{c:02X}"),
        })
        .collect()
}

fn iso(t: i64) -> String {
    chrono::DateTime::from_timestamp(t, 0).map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string()).unwrap_or_default()
}

fn parse_time(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim()).ok().map(|d| d.timestamp())
}

/// The provider's sign-in address for a new attempt, and the state that also
/// goes into a cookie so the answer can only finish it in the same browser.
pub fn start(app: &Shared) -> Result<(String, String)> {
    let s = app.saml();
    if !s.ready() {
        bail!("SAML sign-in is not set up.");
    }
    let host = app.hostname();
    let state = tickets::issue(SIGN_IN, PENDING_FOR, "");
    let id = request_id_of(&state);
    let req = format!(
        "<samlp:AuthnRequest xmlns:samlp=\"{NS_PROTOCOL}\" xmlns:saml=\"{NS_ASSERTION}\" ID=\"{id}\" Version=\"2.0\" IssueInstant=\"{}\" Destination=\"{}\" AssertionConsumerServiceURL=\"{}\" ProtocolBinding=\"urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST\"><saml:Issuer>{}</saml:Issuer><samlp:NameIDPolicy Format=\"urn:oasis:names:tc:SAML:1.1:nameid-format:unspecified\" AllowCreate=\"false\"/></samlp:AuthnRequest>",
        iso(crate::store::now()),
        x(&s.sso_url),
        x(&acs_for(host)),
        x(&entity_id_for(host))
    );
    let packed = B64.encode(crate::zipread::deflate(req.as_bytes()));
    let sep = if s.sso_url.contains('?') { '&' } else { '?' };
    Ok((format!("{}{sep}SAMLRequest={}&RelayState={state}", s.sso_url, url_encode(&packed)), state))
}

/// Finish a sign-in from the posted form: the e-mail address the provider vouches for.
pub fn finish(app: &Shared, saml_response: &str, relay_state: &str, cookie_state: Option<&str>) -> Result<String> {
    if cookie_state != Some(relay_state) || relay_state.is_empty() {
        bail!("The sign-in was started in another browser or has expired.");
    }
    if tickets::open(SIGN_IN, relay_state).is_none() {
        bail!("The sign-in has expired; please start again.");
    }
    let s = app.saml();
    if !s.ready() {
        bail!("SAML sign-in is not set up.");
    }
    let cert = cert_of(&s.certificate).ok_or_else(|| anyhow!("the provider's certificate can't be read"))?;
    let raw: String = saml_response.chars().filter(|c| !c.is_whitespace()).collect();
    if raw.len() > MAX_RESPONSE * 4 / 3 + 4 {
        bail!("the answer is too large");
    }
    let xml = String::from_utf8(B64.decode(raw)?)?;
    let host = app.hostname();
    let checked = check_response(&xml, &Expect { cert: &cert, idp: &s.entity_id, sp: &entity_id_for(host), acs: &acs_for(host), request_id: &request_id_of(relay_state), email_attribute: &s.email_attribute }, crate::store::now())?;
    // Each sign-in and each assertion once.
    if !tickets::spend(SIGN_IN, relay_state) {
        bail!("the sign-in has been used before");
    }
    let mut u = used().lock().unwrap_or_else(|e| e.into_inner());
    let now = crate::store::now();
    u.retain(|_, exp| *exp > now - SKEW);
    if u.insert(checked.assertion_id.clone(), checked.expires).is_some() {
        bail!("this answer has been used before");
    }
    Ok(checked.email)
}

// ---------------------------------------------------------------- XML

/// An element with its namespace declarations kept, for canonicalisation.
#[derive(Debug, Default)]
struct XEl {
    /// Qualified name as written (`saml:Assertion`).
    name: String,
    /// Attributes (qualified names), without namespace declarations.
    attrs: Vec<(String, String)>,
    /// Namespace declarations on this element: prefix ("" for the default) → URI.
    ns: Vec<(String, String)>,
    kids: Vec<XKid>,
}

#[derive(Debug)]
enum XKid {
    El(XEl),
    Text(String),
}

impl XEl {
    fn prefix(&self) -> &str {
        self.name.split_once(':').map(|(p, _)| p).unwrap_or("")
    }
    fn local(&self) -> &str {
        self.name.rsplit_once(':').map(|(_, l)| l).unwrap_or(&self.name)
    }
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn els(&self) -> impl Iterator<Item = &XEl> {
        self.kids.iter().filter_map(|k| if let XKid::El(e) = k { Some(e) } else { None })
    }
    fn text(&self) -> String {
        let mut s = String::new();
        for k in &self.kids {
            match k {
                XKid::Text(t) => s.push_str(t),
                XKid::El(e) => s.push_str(&e.text()),
            }
        }
        s
    }
}

/// Namespace scope: prefix → URI, innermost last.
type Scope = Vec<(String, String)>;

fn lookup<'a>(scope: &'a Scope, prefix: &str) -> Option<&'a str> {
    scope.iter().rev().find(|(p, _)| p == prefix).map(|(_, u)| u.as_str())
}

fn with_decls(scope: &Scope, e: &XEl) -> Scope {
    scoped(scope, e).into_owned()
}

/// The same without a copy where the element declares nothing.
fn scoped<'a>(scope: &'a Scope, e: &XEl) -> Cow<'a, Scope> {
    if e.ns.is_empty() {
        return Cow::Borrowed(scope);
    }
    Cow::Owned(scope.iter().chain(&e.ns).cloned().collect())
}

/// The element's namespace URI in its scope (`scope` including its own declarations).
fn ns_of(scope: &Scope, e: &XEl) -> String {
    lookup(scope, e.prefix()).unwrap_or("").to_string()
}

/// Whether `n` is a name XML allows for elements and attributes (as far as
/// ASCII goes). The reader takes others too, with quotes or brackets in
/// them, and those could make one canonical form stand for two trees.
fn valid_name(n: &str) -> bool {
    let plain = |p: &str| p.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()) && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') || !c.is_ascii());
    match n.split_once(':') {
        Some((prefix, local)) => plain(prefix) && plain(local),
        None => plain(n),
    }
}

fn parse_xml(text: &str) -> Result<XEl> {
    // Line ends as an XML processor passes them on.
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut r = quick_xml::Reader::from_str(&text);
    let mut stack = vec![XEl { name: "#document".into(), ..Default::default() }];
    let mut elements = 0;
    let mut read = |e: &quick_xml::events::BytesStart<'_>, above: &[XEl]| -> Result<XEl> {
        let mut el = XEl { name: e.name().as_ref().to_string(), ..Default::default() };
        elements += 1;
        if elements > MAX_ELEMENTS {
            bail!("the answer has too many elements");
        }
        if !valid_name(&el.name) {
            bail!("a name in the answer isn't valid");
        }
        for (n, a) in e.attributes().enumerate() {
            let a = a?;
            let key = a.key.as_ref().to_string();
            if n >= MAX_ATTRIBUTES {
                bail!("the answer has too many attributes");
            }
            if !valid_name(&key) {
                bail!("a name in the answer isn't valid");
            }
            let value = a.normalized_value(quick_xml::XmlVersion::Implicit1_0)?.into_owned();
            if key == "xmlns" {
                el.ns.push((String::new(), value));
            } else if let Some(p) = key.strip_prefix("xmlns:") {
                el.ns.push((p.to_string(), value));
            } else {
                el.attrs.push((key, value));
            }
        }
        if !el.ns.is_empty() && el.ns.len() + above.iter().map(|e| e.ns.len()).sum::<usize>() > MAX_NAMESPACES {
            bail!("the answer has too many namespaces");
        }
        // Every prefix stands for a namespace. The canonical form writes
        // nothing for one that doesn't, so it would stand for two trees.
        let declared = |p: &str| p == "xml" || std::iter::once(&el).chain(above.iter().rev()).any(|e| e.ns.iter().any(|(n, _)| n == p));
        if el.ns.iter().any(|(p, uri)| !p.is_empty() && uri.is_empty()) || std::iter::once(&el.name).chain(el.attrs.iter().map(|(k, _)| k)).filter_map(|n| n.split_once(':')).any(|(p, _)| !declared(p)) {
            bail!("a prefix in the answer has no namespace");
        }
        Ok(el)
    };
    let push_text = |stack: &mut Vec<XEl>, t: &str| {
        if let Some(top) = stack.last_mut() {
            match top.kids.last_mut() {
                Some(XKid::Text(s)) => s.push_str(t),
                _ => top.kids.push(XKid::Text(t.to_string())),
            }
        }
    };
    loop {
        match r.read_event()? {
            Event::Start(e) => {
                // This runs before the signature is checked, so anyone can
                // send it: a tree nested without end overflows the stack.
                if stack.len() > crate::xml::MAX_DEPTH {
                    bail!("the answer is nested too deeply");
                }
                let el = read(&e, &stack)?;
                stack.push(el);
            }
            Event::Empty(e) => {
                let el = read(&e, &stack)?;
                stack.last_mut().ok_or_else(|| anyhow!("unbalanced XML"))?.kids.push(XKid::El(el));
            }
            Event::End(_) => {
                let el = stack.pop().ok_or_else(|| anyhow!("unbalanced XML"))?;
                if stack.is_empty() {
                    bail!("unbalanced XML");
                }
                stack.last_mut().expect("parent").kids.push(XKid::El(el));
            }
            Event::Text(t) => {
                let s = t.as_ref().to_string();
                push_text(&mut stack, &s);
            }
            Event::CData(t) => {
                let s = t.as_ref().to_string();
                push_text(&mut stack, &s);
            }
            Event::GeneralRef(g) => {
                let s = match g.resolve_char_ref()? {
                    Some(c) => c.to_string(),
                    None => match g.as_ref() {
                        "amp" => "&".into(),
                        "lt" => "<".into(),
                        "gt" => ">".into(),
                        "quot" => "\"".into(),
                        "apos" => "'".into(),
                        _ => bail!("unknown entity"),
                    },
                };
                push_text(&mut stack, &s);
            }
            Event::DocType(_) => bail!("document types aren't accepted"),
            Event::Eof => break,
            _ => {}
        }
    }
    if stack.len() != 1 {
        bail!("unexpected end of XML");
    }
    let mut doc = stack.pop().expect("document");
    let root = doc.kids.drain(..).find_map(|k| if let XKid::El(e) = k { Some(e) } else { None }).ok_or_else(|| anyhow!("empty XML"))?;
    Ok(root)
}

fn esc_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\r', "&#xD;")
}

fn esc_attr(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('"', "&quot;").replace('\t', "&#x9;").replace('\n', "&#xA;").replace('\r', "&#xD;")
}

/// Exclusive XML canonicalisation (without comments) of `e`, whose scope
/// (with its own declarations) is `scope`; `rendered` holds the namespace
/// declarations already written by output ancestors; `skip` is left out
/// (the enveloped signature).
fn c14n(e: &XEl, scope: &Scope, rendered: &Scope, inclusive: &[String], skip: Option<*const XEl>, out: &mut String) {
    // Namespaces this element visibly uses, and those named to keep.
    let mut prefixes: Vec<String> = vec![e.prefix().to_string()];
    for (k, _) in &e.attrs {
        if let Some((p, _)) = k.split_once(':')
            && p != "xml"
        {
            prefixes.push(p.to_string());
        }
    }
    for p in inclusive {
        let p = if p == "#default" { String::new() } else { p.clone() };
        if lookup(scope, &p).is_some() {
            prefixes.push(p);
        }
    }
    prefixes.sort();
    prefixes.dedup();
    let mut now = Cow::Borrowed(rendered);
    let mut decls = String::new();
    for p in &prefixes {
        let uri = lookup(scope, p).unwrap_or("");
        let before = lookup(rendered, p);
        if p.is_empty() {
            if (uri.is_empty() && before.is_some_and(|b| !b.is_empty())) || (!uri.is_empty() && before != Some(uri)) {
                decls.push_str(&format!(" xmlns=\"{}\"", esc_attr(uri)));
                now.to_mut().push((String::new(), uri.to_string()));
            }
        } else if before != Some(uri) && !uri.is_empty() {
            decls.push_str(&format!(" xmlns:{p}=\"{}\"", esc_attr(uri)));
            now.to_mut().push((p.clone(), uri.to_string()));
        }
    }
    let mut attrs: Vec<(String, String, &str, &str)> = e
        .attrs
        .iter()
        .map(|(k, v)| {
            let (uri, local) = match k.split_once(':') {
                Some(("xml", l)) => ("http://www.w3.org/XML/1998/namespace".to_string(), l.to_string()),
                Some((p, l)) => (lookup(scope, p).unwrap_or("").to_string(), l.to_string()),
                None => (String::new(), k.clone()),
            };
            (uri, local, k.as_str(), v.as_str())
        })
        .collect();
    attrs.sort_by(|a, b| (a.0.as_str(), a.1.as_str()).cmp(&(b.0.as_str(), b.1.as_str())));
    out.push('<');
    out.push_str(&e.name);
    out.push_str(&decls);
    for (_, _, k, v) in &attrs {
        out.push_str(&format!(" {k}=\"{}\"", esc_attr(v)));
    }
    out.push('>');
    for k in &e.kids {
        match k {
            XKid::Text(t) => out.push_str(&esc_text(t)),
            XKid::El(c) => {
                if skip == Some(c as *const XEl) {
                    continue;
                }
                c14n(c, &scoped(scope, c), &now, inclusive, skip, out);
            }
        }
    }
    out.push_str(&format!("</{}>", e.name));
}

fn inclusive_prefixes(scope: &Scope, method: &XEl) -> Result<Vec<String>> {
    let s2 = with_decls(scope, method);
    let list: Vec<String> = method
        .els()
        .find(|i| i.local() == "InclusiveNamespaces" && ns_of(&with_decls(&s2, i), i) == EXC_C14N)
        .and_then(|i| i.attr("PrefixList"))
        .map(|l| l.split_whitespace().take(MAX_PREFIXES + 1).map(str::to_string).collect())
        .unwrap_or_default();
    if list.len() > MAX_PREFIXES {
        bail!("the signature names too many prefixes");
    }
    Ok(list)
}

fn digest(uri: &str, data: &[u8]) -> Result<Vec<u8>> {
    let alg = match uri {
        "http://www.w3.org/2001/04/xmlenc#sha256" => &ring::digest::SHA256,
        "http://www.w3.org/2001/04/xmldsig-more#sha384" => &ring::digest::SHA384,
        "http://www.w3.org/2001/04/xmlenc#sha512" => &ring::digest::SHA512,
        // SHA-1 is not taken: colliding documents can be made for it.
        "http://www.w3.org/2000/09/xmldsig#sha1" => bail!("the provider signs with SHA-1, which is not accepted: set its signature algorithm to SHA-256"),
        other => bail!("unsupported digest {other}"),
    };
    Ok(ring::digest::digest(alg, data).as_ref().to_vec())
}

fn check_signature_value(key: &Key, method: &str, data: &[u8], sig: &[u8]) -> bool {
    use crate::smime::oids;
    match key {
        Key::Rsa(_) => {
            let alg = match method {
                "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256" => oids::SHA256_RSA,
                "http://www.w3.org/2001/04/xmldsig-more#rsa-sha384" => oids::SHA384_RSA,
                "http://www.w3.org/2001/04/xmldsig-more#rsa-sha512" => oids::SHA512_RSA,
                _ => return false,
            };
            crate::smime::cert::verify_with(key, alg, None, data, sig)
        }
        Key::Ec(curve, point) => {
            use ring::signature::{ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_FIXED, UnparsedPublicKey};
            let alg = match (curve.as_str(), method) {
                (oids::P256, "http://www.w3.org/2001/04/xmldsig-more#ecdsa-sha256") => &ECDSA_P256_SHA256_FIXED,
                (oids::P384, "http://www.w3.org/2001/04/xmldsig-more#ecdsa-sha384") => &ECDSA_P384_SHA384_FIXED,
                _ => return false,
            };
            UnparsedPublicKey::new(alg, point).verify(data, sig).is_ok()
        }
        Key::Other(_) => false,
    }
}

/// Whether `e` (in `scope`, its own declarations included) carries an
/// enveloped signature over itself that `key` made. `Ok(false)`: unsigned;
/// an error: signed, but the signature doesn't hold.
fn verify_signed(e: &XEl, scope: &Scope, key: &Key) -> Result<bool> {
    let sigs: Vec<&XEl> = e.els().filter(|c| c.local() == "Signature" && ns_of(&with_decls(scope, c), c) == NS_DSIG).collect();
    let sig = match sigs.as_slice() {
        [] => return Ok(false),
        [s] => *s,
        _ => bail!("more than one signature"),
    };
    let id = e.attr("ID").ok_or_else(|| anyhow!("the signed element has no ID"))?;
    let sscope = with_decls(scope, sig);
    fn child<'a>(p: &'a XEl, n: &str) -> Result<&'a XEl> {
        p.els().find(|c| c.local() == n).ok_or_else(|| anyhow!("signature without {n}"))
    }
    let info = child(sig, "SignedInfo")?;
    let iscope = with_decls(&sscope, info);
    let canon = child(info, "CanonicalizationMethod")?;
    let canon_alg = canon.attr("Algorithm").unwrap_or("");
    if canon_alg != EXC_C14N && canon_alg != "http://www.w3.org/2001/10/xml-exc-c14n#WithComments" {
        bail!("unsupported canonicalisation {canon_alg}");
    }
    let method = child(info, "SignatureMethod")?.attr("Algorithm").unwrap_or("").to_string();
    let refs: Vec<&XEl> = info.els().filter(|c| c.local() == "Reference").collect();
    let [reference] = refs.as_slice() else { bail!("the signature must have one reference") };
    if reference.attr("URI") != Some(&format!("#{id}")) {
        bail!("the signature covers another element");
    }
    let rscope = with_decls(&iscope, reference);
    let mut inclusive = Vec::new();
    if let Some(ts) = reference.els().find(|c| c.local() == "Transforms") {
        let tscope = with_decls(&rscope, ts);
        let mut enveloped = false;
        for t in ts.els() {
            match t.attr("Algorithm").unwrap_or("") {
                ENVELOPED => enveloped = true,
                EXC_C14N | "http://www.w3.org/2001/10/xml-exc-c14n#WithComments" => inclusive = inclusive_prefixes(&tscope, t)?,
                other => bail!("unsupported transform {other}"),
            }
        }
        if !enveloped {
            bail!("the signature isn't an enveloped one");
        }
    } else {
        bail!("the signature has no transforms");
    }
    let digest_method = child(reference, "DigestMethod")?.attr("Algorithm").unwrap_or("").to_string();
    let want = B64.decode(child(reference, "DigestValue")?.text().split_whitespace().collect::<String>())?;
    let mut body = String::new();
    c14n(e, scope, &Vec::new(), &inclusive, Some(sig as *const XEl), &mut body);
    if digest(&digest_method, body.as_bytes())? != want {
        bail!("the signed content was changed");
    }
    let mut signed = String::new();
    c14n(info, &iscope, &Vec::new(), &inclusive_prefixes(&iscope, canon)?, None, &mut signed);
    let value = B64.decode(child(sig, "SignatureValue")?.text().split_whitespace().collect::<String>())?;
    if !check_signature_value(key, &method, signed.as_bytes(), &value) {
        bail!("the signature doesn't match the provider's certificate");
    }
    Ok(true)
}

// ---------------------------------------------------------------- the response

struct Expect<'a> {
    cert: &'a Cert,
    idp: &'a str,
    sp: &'a str,
    acs: &'a str,
    request_id: &'a str,
    email_attribute: &'a str,
}

#[derive(Debug)]
struct Checked {
    email: String,
    assertion_id: String,
    expires: i64,
}

const EMAIL_ATTRS: [&str; 5] = ["email", "mail", "emailaddress", "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/emailaddress", "urn:oid:0.9.2342.19200300.100.1.3"];

fn check_response(xml: &str, ex: &Expect, now: i64) -> Result<Checked> {
    let root = parse_xml(xml)?;
    let scope = with_decls(&Vec::new(), &root);
    if root.local() != "Response" || ns_of(&scope, &root) != NS_PROTOCOL {
        bail!("not a SAML response");
    }
    let status = root
        .els()
        .find(|c| c.local() == "Status")
        .and_then(|s| s.els().find(|c| c.local() == "StatusCode"))
        .and_then(|c| c.attr("Value"))
        .unwrap_or("");
    if status != "urn:oasis:names:tc:SAML:2.0:status:Success" {
        bail!("the provider didn't sign the person in ({status})");
    }
    if root.attr("Destination").is_some_and(|d| d != ex.acs) {
        bail!("the answer is meant for another address");
    }
    if root.attr("InResponseTo") != Some(ex.request_id) {
        bail!("the answer belongs to another sign-in");
    }
    let issuer_ok = |el: &XEl| match el.els().find(|c| c.local() == "Issuer") {
        Some(i) => ex.idp.is_empty() || i.text().trim() == ex.idp,
        None => true,
    };
    if !issuer_ok(&root) {
        bail!("the answer comes from another provider");
    }
    if root.els().any(|c| c.local() == "EncryptedAssertion") {
        bail!("encrypted assertions aren't supported");
    }
    let assertions: Vec<&XEl> = root.els().filter(|c| c.local() == "Assertion").collect();
    let [assertion] = assertions.as_slice() else { bail!("the answer must hold one assertion") };
    let ascope = with_decls(&scope, assertion);
    if ns_of(&ascope, assertion) != NS_ASSERTION {
        bail!("not a SAML assertion");
    }
    // Only signed content counts: the response (holding the assertion) or the assertion itself.
    let response_signed = verify_signed(&root, &scope, &ex.cert.key)?;
    let assertion_signed = verify_signed(assertion, &ascope, &ex.cert.key)?;
    if !response_signed && !assertion_signed {
        bail!("the answer isn't signed");
    }
    let a = *assertion;
    let issuer = a.els().find(|c| c.local() == "Issuer").map(|i| i.text().trim().to_string()).unwrap_or_default();
    if !ex.idp.is_empty() && issuer != ex.idp {
        bail!("the assertion comes from another provider");
    }
    let assertion_id = a.attr("ID").ok_or_else(|| anyhow!("the assertion has no ID"))?.to_string();
    // Conditions: time and audience.
    let mut expires = now + 300;
    if let Some(c) = a.els().find(|c| c.local() == "Conditions") {
        if c.attr("NotBefore").and_then(parse_time).is_some_and(|t| t > now + SKEW) {
            bail!("the assertion isn't valid yet");
        }
        if let Some(t) = c.attr("NotOnOrAfter").and_then(parse_time) {
            if t + SKEW <= now {
                bail!("the assertion has expired");
            }
            expires = t;
        }
        for r in c.els().filter(|r| r.local() == "AudienceRestriction") {
            if !r.els().any(|au| au.local() == "Audience" && au.text().trim() == ex.sp) {
                bail!("the assertion is meant for another service");
            }
        }
    }
    // The subject: a bearer confirmation for this sign-in, at this address.
    // Where only the assertion is signed it has to name the request itself:
    // the response around it, which names it too, could be anybody's.
    let subject = a.els().find(|c| c.local() == "Subject").ok_or_else(|| anyhow!("the assertion has no subject"))?;
    let confirmed = subject
        .els()
        .filter(|c| c.local() == "SubjectConfirmation" && c.attr("Method") == Some("urn:oasis:names:tc:SAML:2.0:cm:bearer"))
        .filter_map(|sc| sc.els().find(|c| c.local() == "SubjectConfirmationData"))
        .filter(|d| d.attr("Recipient") == Some(ex.acs) && d.attr("InResponseTo").map_or(response_signed, |r| r == ex.request_id))
        .filter_map(|d| d.attr("NotOnOrAfter").and_then(parse_time))
        .filter(|t| t + SKEW > now)
        .max()
        .ok_or_else(|| anyhow!("the assertion's subject isn't confirmed for this sign-in"))?;
    // Remembered as used for as long as it would be accepted.
    let expires = expires.max(confirmed);
    // The e-mail address: the attribute named, the usual ones, then the NameID.
    let mut values: Vec<(String, String)> = Vec::new();
    for st in a.els().filter(|c| c.local() == "AttributeStatement") {
        for at in st.els().filter(|c| c.local() == "Attribute") {
            let name = at.attr("Name").unwrap_or("").to_string();
            for v in at.els().filter(|c| c.local() == "AttributeValue") {
                values.push((name.clone(), v.text().trim().to_string()));
            }
        }
    }
    let pick = |n: &str| values.iter().find(|(k, v)| k.eq_ignore_ascii_case(n) && v.contains('@')).map(|(_, v)| v.clone());
    let email = if !ex.email_attribute.is_empty() {
        pick(ex.email_attribute)
    } else {
        EMAIL_ATTRS.iter().find_map(|n| pick(n)).or_else(|| subject.els().find(|c| c.local() == "NameID").map(|n| n.text().trim().to_string()).filter(|v| v.contains('@')))
    };
    let email = email.ok_or_else(|| anyhow!("The provider sent no e-mail address."))?.to_ascii_lowercase();
    Ok(Checked { email, assertion_id, expires })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::smime::rsa::{PrivateKey, digest_info};

    const SP: &str = "https://mail.example.com/mail/api/saml/metadata";
    const ACS: &str = "https://mail.example.com/mail/api/saml/acs";
    const IDP: &str = "https://idp.example.com/realms/ondura";

    fn assertion(now: i64, email: &str) -> String {
        format!(
            "<saml:Assertion xmlns:saml=\"{NS_ASSERTION}\" xmlns:xs=\"http://www.w3.org/2001/XMLSchema\" ID=\"_a1\" Version=\"2.0\" IssueInstant=\"{t}\"><saml:Issuer>{IDP}</saml:Issuer><saml:Subject><saml:NameID Format=\"urn:oasis:names:tc:SAML:2.0:nameid-format:persistent\">u-17</saml:NameID><saml:SubjectConfirmation Method=\"urn:oasis:names:tc:SAML:2.0:cm:bearer\"><saml:SubjectConfirmationData InResponseTo=\"_r1\" NotOnOrAfter=\"{exp}\" Recipient=\"{ACS}\"/></saml:SubjectConfirmation></saml:Subject><saml:Conditions NotBefore=\"{t}\" NotOnOrAfter=\"{exp}\"><saml:AudienceRestriction><saml:Audience>{SP}</saml:Audience></saml:AudienceRestriction></saml:Conditions><saml:AttributeStatement><saml:Attribute Name=\"email\"><saml:AttributeValue xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"xs:string\">{email}</saml:AttributeValue></saml:Attribute></saml:AttributeStatement></saml:Assertion>",
            t = iso(now),
            exp = iso(now + 300)
        )
    }

    fn response(inner: &str) -> String {
        format!("<samlp:Response xmlns:samlp=\"{NS_PROTOCOL}\" xmlns:saml=\"{NS_ASSERTION}\" ID=\"_resp\" Version=\"2.0\" Destination=\"{ACS}\" InResponseTo=\"_r1\"><saml:Issuer>{IDP}</saml:Issuer><samlp:Status><samlp:StatusCode Value=\"urn:oasis:names:tc:SAML:2.0:status:Success\"/></samlp:Status>{inner}</samlp:Response>")
    }

    /// Sign the element with the ID in `xml` as a provider would: the
    /// signature goes in after its Issuer.
    fn sign(xml: &str, id: &str) -> String {
        let key = PrivateKey::from_der(&crate::smime::testdata::key_der()).unwrap();
        let root = parse_xml(xml).unwrap();
        // Find the element and its scope.
        fn find<'a>(e: &'a XEl, scope: &Scope, id: &str) -> Option<(&'a XEl, Scope)> {
            let s = with_decls(scope, e);
            if e.attr("ID") == Some(id) {
                return Some((e, s));
            }
            e.els().find_map(|c| find(c, &s, id))
        }
        let (el, scope) = find(&root, &Vec::new(), id).unwrap();
        let mut body = String::new();
        c14n(el, &scope, &Vec::new(), &[], None, &mut body);
        let d = B64.encode(ring::digest::digest(&ring::digest::SHA256, body.as_bytes()));
        let info = format!("<ds:SignedInfo xmlns:ds=\"{NS_DSIG}\"><ds:CanonicalizationMethod Algorithm=\"{EXC_C14N}\"/><ds:SignatureMethod Algorithm=\"http://www.w3.org/2001/04/xmldsig-more#rsa-sha256\"/><ds:Reference URI=\"#{id}\"><ds:Transforms><ds:Transform Algorithm=\"{ENVELOPED}\"/><ds:Transform Algorithm=\"{EXC_C14N}\"/></ds:Transforms><ds:DigestMethod Algorithm=\"http://www.w3.org/2001/04/xmlenc#sha256\"/><ds:DigestValue>{d}</ds:DigestValue></ds:Reference></ds:SignedInfo>");
        let parsed = parse_xml(&info).unwrap();
        let mut canon = String::new();
        c14n(&parsed, &with_decls(&Vec::new(), &parsed), &Vec::new(), &[], None, &mut canon);
        let hash = ring::digest::digest(&ring::digest::SHA256, canon.as_bytes());
        let sig = key.sign(&digest_info(crate::smime::oids::SHA256, hash.as_ref())).unwrap();
        let signature = format!("<ds:Signature xmlns:ds=\"{NS_DSIG}\">{info}<ds:SignatureValue>{}</ds:SignatureValue></ds:Signature>", B64.encode(sig));
        // After the Issuer of that element.
        let start = xml.find(&format!("ID=\"{id}\"")).unwrap();
        let issuer_end = xml[start..].find("</saml:Issuer>").unwrap() + start + "</saml:Issuer>".len();
        format!("{}{signature}{}", &xml[..issuer_end], &xml[issuer_end..])
    }

    /// A response as a provider signs it (assertion signed), for other tests.
    pub(crate) fn signed_response(sp: &str, acs: &str, request_id: &str, email: &str, now: i64) -> String {
        let a = assertion(now, email).replace(SP, sp).replace(ACS, acs).replace("_r1", request_id);
        response(&sign(&a, "_a1")).replace(ACS, acs).replace("InResponseTo=\"_r1\"", &format!("InResponseTo=\"{request_id}\""))
    }

    fn expect(cert: &Cert) -> Expect<'_> {
        Expect { cert, idp: IDP, sp: SP, acs: ACS, request_id: "_r1", email_attribute: "" }
    }

    #[test]
    fn signed_assertions_are_accepted() {
        let cert = Cert::parse(&crate::smime::testdata::cert_der()).unwrap();
        let now = 2_000_000_000;
        let ok = response(&sign(&assertion(now, "Niklas@Example.com"), "_a1"));
        let c = check_response(&ok, &expect(&cert), now).unwrap();
        assert_eq!(c.email, "niklas@example.com");
        assert_eq!(c.assertion_id, "_a1");
        // The whole response signed instead.
        let whole = sign(&response(&assertion(now, "anna@example.com")), "_resp");
        assert_eq!(check_response(&whole, &expect(&cert), now).unwrap().email, "anna@example.com");
        // Line breaks outside the signed part are fine; inside it any change breaks it.
        assert!(check_response(&ok.replace("<samlp:Status>", "\r\n  <samlp:Status>"), &expect(&cert), now).is_ok());
        assert!(check_response(&ok.replace("><saml:Subject>", ">\r\n  <saml:Subject>"), &expect(&cert), now).is_err());
    }

    #[test]
    fn forged_and_misdirected_answers_are_refused() {
        let cert = Cert::parse(&crate::smime::testdata::cert_der()).unwrap();
        let other = Cert::parse(&crate::smime::testdata::cert2_der()).unwrap();
        let now = 2_000_000_000;
        let signed = sign(&assertion(now, "niklas@example.com"), "_a1");
        let ok = response(&signed);
        // Unsigned, changed, another key.
        assert!(check_response(&response(&assertion(now, "niklas@example.com")), &expect(&cert), now).is_err());
        assert!(check_response(&ok.replace("niklas@example.com", "chef@example.com"), &expect(&cert), now).is_err());
        assert!(check_response(&ok, &expect(&other), now).is_err());
        // Wrapping: a second, unsigned assertion next to the signed one.
        let wrapped = response(&format!("{}{signed}", assertion(now, "chef@example.com").replace("_a1", "_a2")));
        assert!(check_response(&wrapped, &expect(&cert), now).is_err());
        // Expired, another request, another audience, another recipient.
        assert!(check_response(&ok, &expect(&cert), now + 3600).is_err());
        assert!(check_response(&ok, &Expect { request_id: "_r2", ..expect(&cert) }, now).is_err());
        assert!(check_response(&ok, &Expect { sp: "https://other.example.com", ..expect(&cert) }, now).is_err());
        assert!(check_response(&ok, &Expect { acs: "https://other.example.com/acs", ..expect(&cert) }, now).is_err());
        assert!(check_response(&ok, &Expect { idp: "https://evil.example.com", ..expect(&cert) }, now).is_err());
        // Failed status, document types.
        assert!(check_response(&ok.replace("status:Success", "status:Responder"), &expect(&cert), now).is_err());
        assert!(check_response(&format!("<!DOCTYPE x [<!ENTITY a \"b\">]>{ok}"), &expect(&cert), now).is_err());
    }

    #[test]
    fn a_signed_assertion_names_its_request() {
        let cert = Cert::parse(&crate::smime::testdata::cert_der()).unwrap();
        let now = 2_000_000_000;
        // From a sign-in started at the provider (it names no request), put
        // into a response for a request of somebody else's.
        let loose = assertion(now, "chef@example.com").replace(" InResponseTo=\"_r1\"", "");
        assert!(!loose.contains("InResponseTo"));
        assert!(check_response(&response(&sign(&loose, "_a1")), &expect(&cert), now).is_err());
        // Signed as a whole the response says so itself.
        assert!(check_response(&sign(&response(&loose), "_resp"), &expect(&cert), now).is_ok());
        // Remembered as used until nothing would take it any more.
        let long = assertion(now, "chef@example.com").replacen(&iso(now + 300), &iso(now + 3000), 1);
        assert_eq!(check_response(&response(&sign(&long, "_a1")), &expect(&cert), now).unwrap().expires, now + 3000);
    }

    #[test]
    fn answers_that_only_cost_time_are_refused() {
        for name in ["saml:Assertion", "_a", "a-b.c1", "xml:lang", "Größe", "xmlns", "xmlns:ds"] {
            assert!(valid_name(name), "{name}");
        }
        for name in ["", ":", "a:", ":a", "a:b:c", "1a", "-a", "a\"b", "a>b", "a=b", "a'b", "a/b", "a<b"] {
            assert!(!valid_name(name), "{name}");
        }
        assert!(parse_xml("<a b\"c=\"1\"/>").is_err());
        assert!(parse_xml("<a xmlns:b=\"urn:b\"><b:c xml:lang=\"de\" b:d=\"1\"/></a>").is_ok());
        for bad in ["<b:a/>", "<a b:c=\"1\"/>", "<a xmlns:b=\"urn:b\"><b:c xmlns:b=\"\"/></a>", "<a><c xmlns:b=\"urn:b\"/><b:d/></a>"] {
            assert!(parse_xml(bad).is_err(), "{bad}");
        }
        let decls = |n: usize| (0..n).map(|i| format!(" xmlns:n{i}=\"urn:{i}\"")).collect::<String>();
        // At one place in the tree; every value may declare its own (Keycloak does).
        assert!(parse_xml(&format!("<a{}><b{}/></a>", decls(MAX_NAMESPACES), decls(0))).is_ok());
        assert!(parse_xml(&format!("<a{}><b{}/></a>", decls(MAX_NAMESPACES), decls(1))).is_err());
        assert!(parse_xml(&format!("<a>{}</a>", format!("<b{}/>", decls(2)).repeat(1000))).is_ok());
        assert!(parse_xml(&format!("<a>{}</a>", "<b/>".repeat(MAX_ELEMENTS))).is_err());
        let attrs = |n: usize| (0..n).map(|i| format!(" a{i}=\"\"")).collect::<String>();
        assert!(parse_xml(&format!("<a{}/>", attrs(MAX_ATTRIBUTES))).is_ok());
        assert!(parse_xml(&format!("<a{}/>", attrs(MAX_ATTRIBUTES + 1))).is_err());
        let list = |n: usize| parse_xml(&format!("<m><e:InclusiveNamespaces xmlns:e=\"{EXC_C14N}\" PrefixList=\"{}\"/></m>", "xs ".repeat(n))).unwrap();
        assert_eq!(inclusive_prefixes(&Vec::new(), &list(MAX_PREFIXES)).unwrap().len(), MAX_PREFIXES);
        assert!(inclusive_prefixes(&Vec::new(), &list(MAX_PREFIXES + 1)).is_err());
    }

    #[test]
    fn canonical_form() {
        // Namespaces declared where used, attributes sorted, empty elements opened and closed.
        let doc = parse_xml("<a:root xmlns:a=\"urn:a\" xmlns:b=\"urn:b\" xmlns=\"urn:d\"><a:x z=\"1\" b:y=\"2\" a=\"&quot;\"/><c>t&amp;&lt;</c></a:root>").unwrap();
        let mut out = String::new();
        c14n(&doc, &with_decls(&Vec::new(), &doc), &Vec::new(), &[], None, &mut out);
        assert_eq!(out, "<a:root xmlns:a=\"urn:a\"><a:x xmlns:b=\"urn:b\" a=\"&quot;\" z=\"1\" b:y=\"2\"></a:x><c xmlns=\"urn:d\">t&amp;&lt;</c></a:root>");
    }

    #[test]
    fn canonical_form_as_lxml_makes_it() {
        let doc = "<samlp:Response xmlns:samlp=\"urn:oasis:names:tc:SAML:2.0:protocol\" xmlns=\"urn:def\" ID=\"r\">\n  <saml:Assertion xmlns:saml=\"urn:oasis:names:tc:SAML:2.0:assertion\" xmlns:xs=\"http://www.w3.org/2001/XMLSchema\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" ID=\"a\" b=\"x&#9;y\">\n    <saml:Issuer>idp &amp; co</saml:Issuer>\n    <plain attr='q\"&lt;'>t&gt;</plain>\n    <saml:AttributeValue xsi:type=\"xs:string\" xml:lang=\"de\">v</saml:AttributeValue>\n    <inner xmlns=\"\">x</inner>\n  </saml:Assertion>\n</samlp:Response>";
        let root = parse_xml(doc).unwrap();
        let a = root.els().next().unwrap();
        let scope = with_decls(&with_decls(&Vec::new(), &root), a);
        let body = "\n    <saml:Issuer>idp &amp; co</saml:Issuer>\n    <plain xmlns=\"urn:def\" attr=\"q&quot;&lt;\">t&gt;</plain>\n    <saml:AttributeValue xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:type=\"xs:string\" xml:lang=\"de\">v</saml:AttributeValue>\n    <inner>x</inner>\n  </saml:Assertion>";
        let mut out = String::new();
        c14n(a, &scope, &Vec::new(), &[], None, &mut out);
        assert_eq!(out, format!("<saml:Assertion xmlns:saml=\"urn:oasis:names:tc:SAML:2.0:assertion\" ID=\"a\" b=\"x&#x9;y\">{body}"));
        let mut out = String::new();
        c14n(a, &scope, &Vec::new(), &["xs".to_string()], None, &mut out);
        assert_eq!(out, format!("<saml:Assertion xmlns:saml=\"urn:oasis:names:tc:SAML:2.0:assertion\" xmlns:xs=\"http://www.w3.org/2001/XMLSchema\" ID=\"a\" b=\"x&#x9;y\">{body}"));
    }

    #[test]
    fn settings_and_requests() {
        let pem = crate::smime::cert::to_pem(&crate::smime::testdata::cert_der());
        let mut s = SamlSettings { enabled: true, sso_url: "http://idp.example.com/sso".into(), certificate: pem.clone(), ..Default::default() };
        assert!(s.validate().is_err());
        s.sso_url = "https://idp.example.com/sso".into();
        s.validate().unwrap();
        assert!(s.ready());
        assert!(SamlSettings { enabled: true, sso_url: "https://idp.example.com/sso".into(), certificate: "nope".into(), ..Default::default() }.validate().is_err());
        assert!(metadata("mail.example.com").contains(ACS));
    }
}
