//! Account settings: display name, signature, out-of-office, forwarding,
//! and self-service password change.

use axum::body::Bytes;
use serde::Deserialize;
use serde_json::json;

use super::{bad, internal, parse, ApiResult};
use crate::app::Shared;
use crate::auth;
use crate::store::User;

/// Longest time a sent message can be held for undo.
pub const MAX_UNDO_SEND: u32 = 30;

/// GET /settings
pub fn get(app: &Shared, user: &User) -> ApiResult {
    let s = app.store.settings(user.id).map_err(internal)?;
    Ok(json!({
        "name": user.name,
        "email": user.email,
        "signature": s.signature,
        "oof": {
            "state": s.oof.state,
            "internalReply": s.oof.internal_reply,
            "externalReply": s.oof.external_reply,
            "externalAudience": s.oof.external_audience,
            "start": s.oof.start,
            "end": s.oof.end,
        },
        "forwardTo": s.forward_to,
        "keepForwardedCopy": s.keep_forwarded_copy,
        "nextcloud": s.nextcloud,
        "focusedInbox": s.focused_inbox,
        "undoSend": s.undo_send,
        "signatureNewOnly": s.signature_new_only,
        "siteDigest": !s.no_site_digest,
        "quarantineNotice": !s.no_quarantine_notice,
        // Whether the server sends quarantine notices at all.
        "quarantineNotices": crate::quarantine::notice_hours(&app.spam()) > 0,
        "language": s.language,
        "readReceipts": s.read_receipts,
        "theme": s.theme,
        "accent": s.accent,
        "meet": s.meet,
        "meetBlocked": super::chat_api::blocked_people(app, user),
        // What "" (not chosen) stands for: the organization's default.
        "look": look_json(app),
        "signatures": app.store.signatures(user.id).map_err(internal)?,
        "cloudEnabled": crate::features::on(app, "files"),
        "host": app.cfg.hostname,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Oof {
    #[serde(default)]
    state: String,
    #[serde(default)]
    internal_reply: String,
    #[serde(default)]
    external_reply: String,
    #[serde(default)]
    external_audience: String,
    #[serde(default)]
    start: Option<i64>,
    #[serde(default)]
    end: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    oof: Option<Oof>,
    #[serde(default)]
    forward_to: Option<String>,
    #[serde(default)]
    keep_forwarded_copy: Option<bool>,
    #[serde(default)]
    nextcloud: Option<bool>,
    #[serde(default)]
    focused_inbox: Option<bool>,
    #[serde(default)]
    undo_send: Option<u32>,
    #[serde(default)]
    signature_new_only: Option<bool>,
    #[serde(default)]
    site_digest: Option<bool>,
    #[serde(default)]
    quarantine_notice: Option<bool>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    read_receipts: Option<String>,
    #[serde(default)]
    theme: Option<String>,
    accent: Option<String>,
    #[serde(default)]
    meet: Option<crate::store::MeetPrefs>,
}

/// POST /settings
pub fn save(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: SettingsBody = parse(body)?;
    if let Some(name) = &b.name {
        let name = name.trim();
        if !name.is_empty() {
            app.store.update_user(user.id, Some(name), None, None, None).map_err(internal)?;
        }
    }
    let mut s = app.store.settings(user.id).map_err(internal)?;
    if let Some(sig) = b.signature {
        s.signature = sig;
    }
    if let Some(secs) = b.undo_send {
        if secs > MAX_UNDO_SEND {
            return Err(bad("The undo time can be at most 30 seconds."));
        }
        s.undo_send = secs;
    }
    if let Some(v) = b.signature_new_only {
        s.signature_new_only = v;
    }
    if let Some(v) = b.site_digest {
        s.no_site_digest = !v;
    }
    if let Some(v) = b.quarantine_notice {
        s.no_quarantine_notice = !v;
    }
    if let Some(mut m) = b.meet {
        // Blocking goes through /chat/block.
        m.blocked = std::mem::take(&mut s.meet.blocked);
        s.meet = m;
    }
    if let Some(r) = b.read_receipts {
        if !["", "always", "never"].contains(&r.as_str()) {
            return Err(bad("unknown read receipt choice"));
        }
        s.read_receipts = r;
    }
    if let Some(v) = b.theme {
        if !["", "system", "light", "dark"].contains(&v.as_str()) {
            return Err(bad("unknown theme"));
        }
        s.theme = v;
    }
    if let Some(v) = b.accent {
        if v != "blue" && !crate::i18n::ACCENTS.contains(&v.as_str()) {
            return Err(bad("unknown accent colour"));
        }
        s.accent = v;
    }
    if let Some(l) = b.language {
        if !crate::i18n::LANGUAGES.iter().any(|(code, _)| *code == l) {
            return Err(bad("unknown language"));
        }
        s.language = Some(l);
    }
    if let Some(o) = b.oof {
        if !["Disabled", "Enabled", "Scheduled"].contains(&o.state.as_str()) {
            return Err(bad("invalid out-of-office state"));
        }
        if !["None", "Known", "All"].contains(&o.external_audience.as_str()) && !o.external_audience.is_empty() {
            return Err(bad("invalid audience"));
        }
        s.oof.state = o.state;
        s.oof.internal_reply = o.internal_reply;
        s.oof.external_reply = o.external_reply;
        s.oof.external_audience = if o.external_audience.is_empty() { "All".into() } else { o.external_audience };
        s.oof.start = o.start;
        s.oof.end = o.end;
    }
    if let Some(f) = b.forward_to {
        let f = f.trim();
        s.forward_to = if f.is_empty() { None } else { Some(f.to_string()) };
    }
    if let Some(k) = b.keep_forwarded_copy {
        s.keep_forwarded_copy = k;
    }
    if let Some(n) = b.nextcloud {
        s.nextcloud = n;
    }
    if let Some(f) = b.focused_inbox {
        s.focused_inbox = f;
    }
    app.store.set_settings(user.id, &s).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /password — verify the current password, then set a new one.
/// POST /password { current, new } — a new account password. The other
/// sign-ins of the account end with it (`keep`: the session asking), so
/// whoever knew the old password is out.
pub fn password(app: &Shared, user: &User, body: &Bytes, keep: &str) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PwBody {
        current: String,
        new: String,
    }
    let b: PwBody = parse(body)?;
    if crate::dirsync::has_password(&app.store, user.id) {
        return Err(bad("The password of this account is kept in your organization's directory. Change it there."));
    }
    match crate::blocking(|| auth::check_own_password(&app.store, user, &b.current)) {
        Ok(true) => {}
        Ok(false) => return Err((axum::http::StatusCode::FORBIDDEN, "The current password is incorrect.".into())),
        Err(e) => return Err(not_checked(e)),
    }
    let min = app.cfg.activesync.min_password_length.max(1) as usize;
    if b.new.chars().count() < min {
        return Err(bad(format!("The new password must be at least {min} characters.")));
    }
    app.store.set_password(user.id, &b.new).map_err(internal)?;
    let ended = app.store.end_other_sessions(user.id, keep).map_err(internal)?;
    app.store.audit(&user.email, "password.change", &format!("{ended} other sign-ins ended"));
    Ok(json!({ "ok": true, "ended": ended }))
}

// ------------------------------------------------------- two-step sign-in

#[derive(Deserialize)]
struct PasswordOnly {
    password: String,
}

#[derive(Deserialize)]
struct CodeOnly {
    code: String,
}

/// The password wasn't looked at: too many wrong ones before, or the
/// directory that checks it can't be reached.
fn not_checked(e: auth::LoginError) -> (axum::http::StatusCode, String) {
    match e {
        auth::LoginError::Internal(e) => {
            tracing::warn!("password not checked: {e:#}");
            (axum::http::StatusCode::SERVICE_UNAVAILABLE, "The password can't be checked right now. Try again later.".into())
        }
        _ => (axum::http::StatusCode::TOO_MANY_REQUESTS, "Too many wrong passwords. Try again later.".into()),
    }
}

pub(crate) fn check_password(app: &Shared, user: &User, password: &str) -> Result<(), (axum::http::StatusCode, String)> {
    match crate::blocking(|| auth::check_own_password(&app.store, user, password)) {
        Ok(true) => Ok(()),
        Ok(false) => Err((axum::http::StatusCode::FORBIDDEN, "The password is incorrect.".into())),
        Err(e) => Err(not_checked(e)),
    }
}

/// GET /security/2fa — whether two-step sign-in is on, and recovery codes left.
pub fn two_step_status(app: &Shared, user: &User) -> ApiResult {
    Ok(json!({
        "enabled": app.store.totp_enabled(user.id).map_err(internal)?,
        "recoveryLeft": app.store.totp_recovery_left(user.id).map_err(internal)?,
    }))
}

/// POST /security/2fa/begin { password } — a new secret for the authenticator
/// app, as text and as an `otpauth://` link (the page shows it as a QR code).
pub fn two_step_begin(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: PasswordOnly = parse(body)?;
    check_password(app, user, &b.password)?;
    let secret = app.store.totp_begin(user.id).map_err(|e| bad(e.to_string()))?;
    let issuer = format!("Ondura {}", app.cfg.hostname);
    let uri = crate::totp::otpauth_uri(&issuer, &user.email, &secret);
    Ok(json!({ "secret": secret, "qr": crate::qr::svg(&uri), "uri": uri }))
}

/// POST /security/2fa/enable { code } — turn it on with a code from the app;
/// returns the recovery codes (shown once).
pub fn two_step_enable(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: CodeOnly = parse(body)?;
    let codes = app.store.totp_enable(user.id, &b.code).map_err(|e| bad(e.to_string()))?;
    app.store.audit(&user.email, "2fa.enable", "");
    Ok(json!({ "recovery": codes }))
}

/// POST /security/2fa/disable { password } — turn it off.
pub fn two_step_disable(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let b: PasswordOnly = parse(body)?;
    check_password(app, user, &b.password)?;
    app.store.totp_disable(user.id).map_err(internal)?;
    app.store.audit(&user.email, "2fa.disable", "");
    Ok(json!({ "ok": true }))
}

// ----------------------------------------------------------- app passwords

/// GET /security/app-passwords — the account's app passwords (not the
/// passwords themselves) and whether mail apps may only use them.
/// `required` says that this isn't the person's choice: the account has
/// two-step sign-in or needs it, or (`byRule`) its sign-in rule asks for
/// app passwords.
pub fn app_passwords(app: &Shared, user: &User) -> ApiResult {
    let items = app.store.app_passwords(user.id).map_err(internal)?;
    let two_step = !matches!(app.store.password_step(user.id), crate::signin::PasswordStep::Enough);
    let by_rule = app.store.app_passwords_by_rule(user.id);
    let only = app.store.apps_need_app_password(user.id);
    Ok(json!({
        "items": items.iter().map(|(id, name, created, used)| json!({ "id": id, "name": name, "created": created, "lastUsed": used })).collect::<Vec<_>>(),
        "appPasswordsOnly": only,
        "required": two_step || by_rule,
        "byRule": by_rule && !two_step,
    }))
}

/// POST /security/app-password { name } — a new app password, shown once.
pub fn create_app_password(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        #[serde(default)]
        name: String,
    }
    let b: B = parse(body)?;
    let pw = app.store.create_mail_app_password(user.id, &b.name).map_err(internal)?;
    app.store.audit(&user.email, "app-password.create", b.name.trim());
    Ok(json!({ "password": pw }))
}

/// POST /security/app-password/delete { id }
pub fn delete_app_password(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: String,
    }
    let b: B = parse(body)?;
    if !app.store.delete_app_password(user.id, &b.id).map_err(internal)? {
        return Err(super::not_found());
    }
    crate::auth::forget(user.id);
    Ok(json!({ "ok": true }))
}

/// POST /security/app-passwords-only { on } — whether mail and sync apps may
/// sign in only with an app password.
pub fn set_app_passwords_only(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        on: bool,
    }
    let b: B = parse(body)?;
    let mut s = app.store.settings(user.id).map_err(internal)?;
    s.app_passwords_only = b.on;
    app.store.set_settings(user.id, &s).map_err(internal)?;
    crate::auth::forget(user.id);
    Ok(json!({ "ok": true }))
}

/// POST /profile — the caller's own directory details. The manager is
/// set by an administrator only (Admin Center, directory sync, SCIM): the
/// stored one is kept whatever the request says.
pub fn save_profile(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let p: crate::directory::Profile = parse(body)?;
    let current = app.store.profile(user.id).map_err(internal)?;
    let p = crate::directory::Profile { manager: current.manager, manager_id: current.manager_id, ..p.cleaned() };
    app.store.set_profile(user.id, &p).map_err(internal)?;
    Ok(json!(app.store.profile(user.id).map_err(internal)?))
}

/// GET /quick-steps
pub fn quick_steps(app: &Shared, user: &User) -> ApiResult {
    Ok(json!({ "steps": app.store.quick_steps(user.id).map_err(internal)? }))
}

/// POST /quick-step — `{ "id"?, "name", "actions": [...] }`.
pub fn save_quick_step(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: Option<i64>,
        name: String,
        actions: serde_json::Value,
    }
    let b: B = parse(body)?;
    let actions = crate::focused::parse_actions(&b.actions);
    // Folders must be the account's own.
    for a in &actions {
        if let crate::focused::Action::Move { folder } = a
            && app.store.folder(*folder).map_err(internal)?.is_none_or(|f| f.user_id != user.id)
        {
            return Err(bad("That folder isn't yours."));
        }
    }
    let id = app.store.save_quick_step(user.id, b.id, &b.name, &actions).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "id": id }))
}

/// POST /quick-step/delete — `{ "id" }`.
pub fn delete_quick_step(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    app.store.delete_quick_step(user.id, b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /focused/move — `{ "ids": [...], "other": bool, "always": bool }`.
pub fn focused_move(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        ids: Vec<i64>,
        other: bool,
        #[serde(default)]
        always: bool,
    }
    let b: B = parse(body)?;
    if b.ids.len() > 1000 {
        return Err(bad("Too many messages at once."));
    }
    let n = app.store.move_to_view(user.id, &b.ids, b.other, b.always).map_err(internal)?;
    Ok(json!({ "ok": true, "alsoMoved": n }))
}

/// GET /focused/senders — the sender rules.
pub fn focused_senders(app: &Shared, user: &User) -> ApiResult {
    let list: Vec<_> = app.store.sender_rules(user.id).map_err(internal)?.into_iter().map(|(s, f)| json!({ "sender": s, "focused": f })).collect();
    Ok(json!({ "senders": list }))
}

/// POST /focused/sender — `{ "sender", "focused": true | false | null }`.
pub fn focused_sender(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        sender: String,
        focused: Option<bool>,
    }
    let b: B = parse(body)?;
    app.store.set_sender_rule(user.id, &b.sender, b.focused).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "ok": true }))
}

/// POST /signature { address, html } — the formatted signature for one
/// sending address (`""` for the default); an empty one removes it.
pub fn save_signature(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        #[serde(default)]
        address: String,
        #[serde(default)]
        html: String,
    }
    let b: B = parse(body)?;
    let address = b.address.trim().to_ascii_lowercase();
    if !address.is_empty() {
        let mut allowed = app.store.send_as_addresses(user.id).map_err(internal)?;
        allowed.extend(app.store.on_behalf_addresses(user.id).map_err(internal)?);
        if !allowed.iter().any(|a| a.eq_ignore_ascii_case(&address)) && !app.store.delivers_to(user.id, &address).map_err(internal)? {
            return Err(bad("You don't send from that address."));
        }
    }
    app.store.set_signature(user.id, &address, &b.html).map_err(|e| bad(e.to_string()))?;
    Ok(json!({ "ok": true, "signatures": app.store.signatures(user.id).map_err(internal)? }))
}

/// Shared mailboxes the account sends from (send as or on behalf).
fn signable_mailboxes(app: &Shared, user: &User) -> Result<Vec<User>, (axum::http::StatusCode, String)> {
    let mut ids: Vec<i64> = {
        let db = app.store.db();
        let st = db.prepare("SELECT owner_id FROM permissions WHERE grantee_id = ?1 AND send_as = 1 UNION SELECT owner_id FROM send_on_behalf WHERE grantee_id = ?1").map_err(internal)?;
        st.query_map([user.id], |r| r.get(0)).map_err(internal)?
    };
    ids.sort_unstable();
    ids.dedup();
    let mut out: Vec<User> = ids.into_iter().filter_map(|id| app.store.user(id).ok().flatten()).filter(|u| u.kind == "shared" && u.enabled).collect();
    out.sort_by_key(|u| u.name.to_lowercase());
    Ok(out)
}

/// GET /mailbox-signatures — the signatures of the shared mailboxes the
/// account sends from, which it may edit.
pub fn mailbox_signatures(app: &Shared, user: &User) -> ApiResult {
    let list: Vec<serde_json::Value> = signable_mailboxes(app, user)?
        .into_iter()
        .map(|m| {
            let html = app.store.signatures(m.id).ok().and_then(|s| s.get("").cloned()).unwrap_or_default();
            json!({ "id": m.id, "email": m.email, "name": m.name, "html": html })
        })
        .collect();
    Ok(json!({ "mailboxes": list }))
}

/// POST /mailbox-signature { id, html } — set the signature of a shared
/// mailbox the account sends from (empty removes it).
pub fn save_mailbox_signature(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
        #[serde(default)]
        html: String,
    }
    let b: B = parse(body)?;
    let Some(m) = signable_mailboxes(app, user)?.into_iter().find(|m| m.id == b.id) else {
        return Err((axum::http::StatusCode::FORBIDDEN, "You don't send from that mailbox.".into()));
    };
    app.store.set_signature(m.id, "", &b.html).map_err(|e| bad(e.to_string()))?;
    app.store.audit(&user.email, "mailbox.signature", &m.email);
    Ok(json!({ "html": app.store.signatures(m.id).map_err(internal)?.get("").cloned().unwrap_or_default() }))
}

/// POST /push/subscribe { endpoint, keys: { p256dh, auth }, lang } — this
/// browser wants Web Push notifications.
pub fn push_subscribe(app: &Shared, user: &User, body: &Bytes, session: &str) -> ApiResult {
    #[derive(Deserialize)]
    struct Keys {
        p256dh: String,
        auth: String,
    }
    #[derive(Deserialize)]
    struct B {
        endpoint: String,
        keys: Keys,
        #[serde(default)]
        lang: String,
    }
    let b: B = parse(body)?;
    let ok_key = |k: &str, len: usize| k.len() <= len && !k.is_empty() && k.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_=".contains(&c));
    if !b.endpoint.starts_with("https://") || b.endpoint.len() > 1000 || b.endpoint.contains(char::is_whitespace) || !ok_key(&b.keys.p256dh, 120) || !ok_key(&b.keys.auth, 40) {
        return Err(bad("Invalid push subscription."));
    }
    let lang: String = b.lang.chars().filter(|c| c.is_ascii_alphabetic()).take(5).collect();
    let sub = crate::webpush::Subscription { endpoint: b.endpoint, p256dh: b.keys.p256dh, auth: b.keys.auth, lang };
    app.store.add_push_subscription(user.id, &sub, session).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// POST /push/unsubscribe { endpoint }
pub fn push_unsubscribe(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        endpoint: String,
    }
    let b: B = parse(body)?;
    app.store.remove_push_subscription(user.id, &b.endpoint).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// GET /look — the account's colours and accent colour, what the web app
/// and the desktop apps poll to follow a change made in the other one.
/// `""` stands for the organization's default (`look`). Changed with
/// `POST /settings { theme?, accent? }`.
pub fn look(app: &Shared, user: &User) -> ApiResult {
    let s = app.store.settings(user.id).map_err(internal)?;
    Ok(json!({ "theme": s.theme, "accent": s.accent, "look": look_json(app) }))
}

/// The organization's default look (see [`crate::branding::look`]).
pub fn look_json(app: &crate::app::App) -> serde_json::Value {
    let (theme, accent) = crate::branding::look(app);
    serde_json::json!({ "theme": theme, "accent": accent })
}
