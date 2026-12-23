//! Provision, SendMail/SmartReply/SmartForward, MoveItems, ItemOperations,
//! GetAttachment, MeetingResponse, Settings, ResolveRecipients, Search and
//! ValidateCert.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::Bytes;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ondura_wbxml::Element;
use tracing::{info, warn};

use super::convert::{self, BodyPrefs};
use super::sync::render;
use super::{Ctx, class_name, empty, folder, item_id, server_id, status, wbxml};
use crate::calendar;
use crate::directory;
use crate::http::{Room, no_room};
use crate::mime;
use crate::model::{ItemKind, Response as Answer, flags};
use crate::smime::cert::{Cert, chain_path};
use crate::smime::{Revocation, Trust, Wanted, check_revocation, fetch_wanted};
use crate::smtp::submit;
use crate::store::{Item, OofSettings, now};

/// The most a request can name of each. Exchange has the same limits
/// (MS-ASCMD, section 3.1.5.10).
const MOST_OPERATIONS: usize = 100;
const MOST_MOVES: usize = 1000;
const MOST_ANSWERS: usize = 100;
const MOST_RECIPIENTS: usize = 100;
const MOST_RESULTS: usize = 100;
const MOST_CERTIFICATES: usize = 100;

/// How much one of these commands reads and is told. Mostly somebody waits
/// for what they opened, and it can be one large attachment, so there is
/// more than for a sync.
fn room() -> Room {
    if cfg!(test) { super::room() } else { Room::new(400 << 20, 64 << 20) }
}

/// The item of the user that a phone names.
fn own_item(ctx: &Ctx, id: &str) -> Result<Option<Item>> {
    Ok(match item_id(id) {
        Some(id) => ctx.app.store.item(id)?.filter(|i| i.user_id == ctx.user.id),
        None => None,
    })
}

// -------------------------------------------------------------- Provision

const POLICY_TYPE: &str = "MS-EAS-Provisioning-WBXML";

fn policy_doc(ctx: &Ctx) -> Element {
    let a = &ctx.app.cfg.activesync;
    let pw = ctx.app.activesync_require_password();
    let mut d = Element::new("Provision:EASProvisionDoc")
        .with_text("Provision:DevicePasswordEnabled", if pw { "1" } else { "0" })
        .with_text("Provision:AlphanumericDevicePasswordRequired", "0")
        .with_text("Provision:PasswordRecoveryEnabled", "0")
        .with_text("Provision:DeviceEncryptionEnabled", "0")
        .with_text("Provision:AttachmentsEnabled", "1");
    if pw {
        d.push_text("Provision:MinDevicePasswordLength", a.min_password_length.to_string());
        d.push_text("Provision:MaxInactivityTimeDeviceLock", "900");
        d.push_text("Provision:MaxDevicePasswordFailedAttempts", "10");
    }
    for (k, v) in [
        ("MaxAttachmentSize", ""),
        ("AllowSimpleDevicePassword", "1"),
        ("DevicePasswordExpiration", ""),
        ("DevicePasswordHistory", "0"),
        ("AllowStorageCard", "1"),
        ("AllowCamera", "1"),
        ("RequireDeviceEncryption", "0"),
        ("AllowUnsignedApplications", "1"),
        ("AllowUnsignedInstallationPackages", "1"),
        ("MinDevicePasswordComplexCharacters", "1"),
        ("AllowWiFi", "1"),
        ("AllowTextMessaging", "1"),
        ("AllowPOPIMAPEmail", "1"),
        ("AllowBluetooth", "2"),
        ("AllowIrDA", "1"),
        ("RequireManualSyncWhenRoaming", "0"),
        ("AllowDesktopSync", "1"),
        ("MaxCalendarAgeFilter", "0"),
        ("AllowHTMLEmail", "1"),
        ("MaxEmailAgeFilter", "0"),
        ("MaxEmailBodyTruncationSize", "-1"),
        ("MaxEmailHTMLBodyTruncationSize", "-1"),
        ("RequireSignedSMIMEMessages", "0"),
        ("RequireEncryptedSMIMEMessages", "0"),
        ("RequireSignedSMIMEAlgorithm", "0"),
        ("RequireEncryptionSMIMEAlgorithm", "0"),
        ("AllowSMIMEEncryptionAlgorithmNegotiation", "2"),
        ("AllowSMIMESoftCerts", "1"),
        ("AllowBrowser", "1"),
        ("AllowConsumerEmail", "1"),
        ("AllowRemoteDesktop", "1"),
        ("AllowInternetSharing", "1"),
    ] {
        d.push(Element::new(&format!("Provision:{k}")).text(v));
    }
    d.push(Element::new("Provision:UnapprovedInROMApplicationList"));
    d.push(Element::new("Provision:ApprovedApplicationList"));
    d
}

fn random_key() -> u32 {
    let mut b = [0u8; 4];
    rand::fill(&mut b);
    (u32::from_le_bytes(b) % 2_000_000_000) + 1
}

fn device_info(d: &Element) -> serde_json::Value {
    let set = d.find("Settings:Set").or_else(|| d.find("Settings:DeviceInformation"));
    let values = set.into_iter().flat_map(|s| s.elements()).take(30);
    serde_json::Value::Object(values.map(|e| (e.tag.to_string(), e.content().chars().take(300).collect::<String>().into())).collect())
}

pub fn provision(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let store = &ctx.app.store;
    let wipe = store.device(ctx.user.id, &ctx.device_id)?.is_some_and(|d| d.wipe == 1);
    let Some(d) = doc else { return Ok(wbxml(&Element::new("Provision:Provision").with_text("Provision:Status", "2"))) };
    // The phone wipes itself, or says so: it gets nothing any more (see
    // `handle`).
    if let Some(w) = d.child("Provision:RemoteWipe") {
        if wipe && w.text_of("Provision:Status").is_some_and(|s| s.trim() == "1") {
            store.set_wipe(ctx.user.id, &ctx.device_id, 2)?;
            store.audit(&ctx.user.email, "device.wiped", &ctx.device_id);
        }
        return Ok(wbxml(&Element::new("Provision:Provision").with_text("Provision:Status", "1")));
    }
    if wipe {
        info!(user = %ctx.user.email, device = %ctx.device_id, "sending remote wipe");
        return Ok(wbxml(&Element::new("Provision:Provision").with_text("Provision:Status", "1").with(Element::new("Provision:RemoteWipe"))));
    }
    let policy = d.path("Policies/Policy");
    let mut root = Element::new("Provision:Provision");
    if d.has("Settings:DeviceInformation") {
        store.set_device_info(ctx.user.id, &ctx.device_id, &device_info(d))?;
        root.push(Element::new("Settings:DeviceInformation").with_text("Settings:Status", "1"));
    }
    root.push_text("Provision:Status", "1");
    let policy_type = policy.and_then(|p| p.text_of("Provision:PolicyType")).unwrap_or_else(|| POLICY_TYPE.into());
    match policy.and_then(|p| p.text_of("Provision:PolicyKey")) {
        // Phase 2: the device acknowledges the policy.
        Some(key) => {
            let temp = store.device_state(ctx.user.id, &ctx.device_id, "temp_policy_key")?;
            let accepted = policy.and_then(|p| p.text_of("Provision:Status")).is_none_or(|s| s.trim() == "1" || s.trim() == "2");
            let p = if temp.as_deref() == Some(key.trim()) && accepted {
                let final_key = random_key();
                store.set_policy_key(ctx.user.id, &ctx.device_id, final_key as i64)?;
                Element::new("Provision:Policy").with_text("Provision:PolicyType", policy_type).with_text("Provision:Status", "1").with_text("Provision:PolicyKey", final_key.to_string())
            } else {
                Element::new("Provision:Policy").with_text("Provision:PolicyType", policy_type).with_text("Provision:Status", "5")
            };
            root.push(Element::new("Provision:Policies").with(p));
        }
        // Phase 1: send the policy with a temporary key.
        None => {
            let temp = random_key();
            store.set_device_state(ctx.user.id, &ctx.device_id, "temp_policy_key", &temp.to_string())?;
            let p = Element::new("Provision:Policy")
                .with_text("Provision:PolicyType", policy_type)
                .with_text("Provision:Status", "1")
                .with_text("Provision:PolicyKey", temp.to_string())
                .with(Element::new("Provision:Data").with(policy_doc(ctx)));
            root.push(Element::new("Provision:Policies").with(p));
        }
    }
    Ok(wbxml(&root))
}

// --------------------------------------------------------------- SendMail

fn compose_error(tag: &str, code: &str) -> Response {
    wbxml(&Element::new(&format!("ComposeMail:{tag}")).with_text("ComposeMail:Status", code))
}

fn mime_of(doc: Option<&Element>, body: &Bytes) -> Option<Vec<u8>> {
    match doc {
        Some(d) => d.child("ComposeMail:MIME").map(|m| m.bytes()),
        None => (!body.is_empty()).then(|| body.to_vec()),
    }
}

pub async fn send_mail(ctx: &Ctx, doc: Option<&Element>, body: &Bytes) -> Result<Response> {
    let Some(raw) = mime_of(doc, body) else { return Ok(compose_error("SendMail", "102")) };
    let save = doc.map(|d| d.has("ComposeMail:SaveInSentItems")).unwrap_or(ctx.save_in_sent);
    match submit::send(&ctx.app, &ctx.user, raw, submit::Options { save_copy: save, ..Default::default() }).await {
        Ok(()) => Ok(empty()),
        Err(e) => {
            warn!(user = %ctx.user.email, "SendMail failed: {e:#}");
            Ok(compose_error("SendMail", "120"))
        }
    }
}

pub async fn smart(ctx: &Ctx, doc: Option<&Element>, body: &Bytes, forward: bool) -> Result<Response> {
    let tag = if forward { "SmartForward" } else { "SmartReply" };
    let Some(raw) = mime_of(doc, body) else { return Ok(compose_error(tag, "102")) };
    let save = doc.map(|d| d.has("ComposeMail:SaveInSentItems")).unwrap_or(ctx.save_in_sent);
    let source = doc.and_then(|d| d.child("ComposeMail:Source"));
    let original_id = source.and_then(|s| s.text_of("ComposeMail:ItemId").or_else(|| s.text_of("ComposeMail:LongId"))).or_else(|| ctx.param("ItemId").map(str::to_string));
    let original = own_item(ctx, &original_id.unwrap_or_default())?;
    let replace = doc.is_some_and(|d| d.has("ComposeMail:ReplaceMime"));
    let content = match &original {
        Some(o) if o.kind == ItemKind::Mail && !replace => ctx.app.store.mime(o.id)?,
        _ => None,
    };
    let message = match content {
        Some(content) => mime::combine_with_original(&raw, &content, forward),
        // Nothing to forward any more: the sender would think it went along.
        // (An answer goes out without what it answers.)
        None if forward && !replace && original.as_ref().is_none_or(|o| o.kind == ItemKind::Mail) => return Ok(compose_error(tag, "150")),
        None => raw,
    };
    match submit::send(&ctx.app, &ctx.user, message, submit::Options { save_copy: save, ..Default::default() }).await {
        Ok(()) => {
            if let Some(o) = original {
                let flag = if forward { flags::FORWARDED } else { flags::ANSWERED };
                let _ = ctx.app.store.update_flags(o.id, flag, 0, None, "eas:smart");
            }
            Ok(empty())
        }
        Err(e) => {
            warn!(user = %ctx.user.email, "{tag} failed: {e:#}");
            Ok(compose_error(tag, "120"))
        }
    }
}

// -------------------------------------------------------------- MoveItems

pub fn move_items(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let mut root = Element::new("Move:Moves");
    let Some(d) = doc else { return Ok(wbxml(&root)) };
    if d.elements().count() > MOST_MOVES {
        return Ok(wbxml(&root.with_text("Move:Status", "103")));
    }
    for m in d.children_named("Move:Move") {
        let src = m.text_of("Move:SrcMsgId").unwrap_or_default();
        let dst_folder = folder(ctx, &m.text_of("Move:DstFldId").unwrap_or_default())?;
        let mut r = Element::new("Move:Response").with_text("Move:SrcMsgId", src.clone());
        match (own_item(ctx, &src)?, dst_folder) {
            (None, _) => r.push_text("Move:Status", "1"),
            (_, None) => r.push_text("Move:Status", "2"),
            (Some(i), Some(f)) if i.folder_id == f.id => r.push_text("Move:Status", "4"),
            (Some(i), Some(f)) => match ctx.app.store.move_item(i.id, f.id, &ctx.writer) {
                Ok(()) => {
                    r.push_text("Move:Status", "3");
                    r.push_text("Move:DstMsgId", server_id(f.id, i.id));
                }
                Err(_) => r.push_text("Move:Status", "5"),
            },
        }
        root.push(r);
    }
    Ok(wbxml(&root))
}

// --------------------------------------------------------- ItemOperations

/// Why something isn't in the answer.
enum Missing {
    Gone,
    NoRoom,
}

fn attachment(ctx: &Ctx, room: &Room, reference: &str) -> Result<std::result::Result<(mime::AttachmentInfo, Vec<u8>), Missing>> {
    let Some((item, index)) = reference.rsplit_once(':').and_then(|(item, index)| Some((item, index.parse().ok()?))) else { return Ok(Err(Missing::Gone)) };
    let Some(item) = own_item(ctx, item)? else { return Ok(Err(Missing::Gone)) };
    let Some(found) = room.read(item.size, || Ok::<_, anyhow::Error>(ctx.app.store.mime(item.id)?.and_then(|raw| mime::attachment_data(&raw, index)))) else { return Ok(Err(Missing::NoRoom)) };
    Ok(found?.ok_or(Missing::Gone))
}

/// What a phone gets for a `Fetch` of an attachment or a message.
fn fetch(ctx: &Ctx, op: &Element, room: &Room) -> Result<Element> {
    // The room for this answer is used up; asked for alone it fits.
    const TOO_LARGE: &str = "11";
    let f = Element::new("ItemOperations:Fetch");
    if let Some(reference) = op.text_of("AirSyncBase:FileReference") {
        return Ok(match attachment(ctx, room, &reference)? {
            Ok((info, data)) => {
                let data = B64.encode(&data);
                room.tell(data.len());
                f.with_text("ItemOperations:Status", "1")
                    .with_text("AirSyncBase:FileReference", reference)
                    .with(Element::new("ItemOperations:Properties").with_text("AirSyncBase:ContentType", info.content_type).with_text("ItemOperations:Data", data))
            }
            Err(why) => f.with_text("ItemOperations:Status", if matches!(why, Missing::NoRoom) { TOO_LARGE } else { "15" }).with_text("AirSyncBase:FileReference", reference),
        });
    }
    let sid = op.text_of("AirSync:ServerId").or_else(|| op.text_of("Search:LongId")).unwrap_or_default();
    let Some(item) = own_item(ctx, &sid)? else {
        return Ok(f.with_text("ItemOperations:Status", "6").with_text("AirSync:ServerId", sid));
    };
    let prefs = BodyPrefs::parse(op.child("ItemOperations:Options"));
    let Some(data) = room.read(item.size, || render(ctx, &item, &prefs, true)) else {
        return Ok(f.with_text("ItemOperations:Status", TOO_LARGE).with_text("AirSync:ServerId", sid));
    };
    let data = data?;
    room.tell(data.weight());
    let mut f = f.with_text("ItemOperations:Status", "1");
    if let Some(c) = op.text_of("AirSync:CollectionId") {
        f.push_text("AirSync:CollectionId", c);
    }
    f.push_text("AirSync:ServerId", sid);
    f.push_text("AirSync:Class", ctx.app.store.folder(item.folder_id)?.map(|x| class_name(x.class)).unwrap_or("Email"));
    let mut props = Element::new("ItemOperations:Properties");
    props.children = data.children;
    Ok(f.with(props))
}

pub fn item_operations(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let answer = |status: &str| Element::new("ItemOperations:ItemOperations").with_text("ItemOperations:Status", status);
    let Some(d) = doc else { return Ok(wbxml(&answer("2"))) };
    if d.elements().count() > MOST_OPERATIONS {
        return Ok(wbxml(&answer("11")));
    }
    let room = room();
    let mut response = Element::new("ItemOperations:Response");
    for op in d.elements() {
        match op.tag {
            "Fetch" => response.push(fetch(ctx, op, &room)?),
            "EmptyFolderContents" => {
                let id = op.text_of("AirSync:CollectionId").unwrap_or_default();
                let sub = op.path("Options/DeleteSubFolders").is_some();
                let mut r = Element::new("ItemOperations:EmptyFolderContents");
                match folder(ctx, &id)? {
                    Some(f) => {
                        ctx.app.store.empty_folder(f.id, sub, &ctx.writer)?;
                        r.push_text("ItemOperations:Status", "1");
                    }
                    None => r.push_text("ItemOperations:Status", "6"),
                }
                r.push_text("AirSync:CollectionId", id);
                response.push(r);
            }
            "Move" => {
                let mut r = Element::new("ItemOperations:Move").with_text("ItemOperations:Status", "2");
                if let Some(c) = op.text_of("ItemOperations:ConversationId") {
                    r.push_text("ItemOperations:ConversationId", c);
                }
                response.push(r);
            }
            _ => {}
        }
    }
    Ok(wbxml(&answer("1").with(response)))
}

pub fn get_attachment(ctx: &Ctx) -> Result<Response> {
    let Some(name) = ctx.param("AttachmentName") else { return Ok(status(StatusCode::BAD_REQUEST)) };
    Ok(match attachment(ctx, &room(), name)? {
        Ok((info, data)) => {
            let mut r = (StatusCode::OK, data).into_response();
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_str(&info.content_type).unwrap_or(HeaderValue::from_static("application/octet-stream")));
            r
        }
        Err(Missing::Gone) => status(StatusCode::NOT_FOUND),
        Err(Missing::NoRoom) => no_room(),
    })
}

// -------------------------------------------------------- MeetingResponse

pub async fn meeting_response(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let mut root = Element::new("MeetingResponse:MeetingResponse");
    let Some(d) = doc else { return Ok(wbxml(&root)) };
    if d.elements().count() > MOST_ANSWERS {
        return Ok(wbxml(&root.with_text("MeetingResponse:Status", "103")));
    }
    for req in d.children_named("MeetingResponse:Request") {
        let request_id = req.text_of("MeetingResponse:RequestId").or_else(|| req.text_of("Search:LongId")).unwrap_or_default();
        let mut result = Element::new("MeetingResponse:Result").with_text("MeetingResponse:RequestId", request_id.clone());
        let answer = match req.text_of("MeetingResponse:UserResponse").as_deref().map(str::trim) {
            Some("1") => Answer::Accepted,
            Some("2") => Answer::Tentative,
            Some("3") => Answer::Declined,
            _ => {
                root.push(result.with_text("MeetingResponse:Status", "2"));
                continue;
            }
        };
        let event = match own_item(ctx, &request_id)? {
            Some(i) if i.kind == ItemKind::Event => Some(i),
            Some(i) if i.kind == ItemKind::Mail => calendar::event_for_request(&ctx.app, &ctx.user, &i).ok(),
            _ => None,
        };
        let Some(event) = event else {
            root.push(result.with_text("MeetingResponse:Status", "2"));
            continue;
        };
        let occurrence = req.text_of("MeetingResponse:InstanceId").and_then(|v| convert::parse_date(&v));
        // ActiveSync clients send the reply mail themselves.
        match calendar::respond(&ctx.app, &ctx.user, event.id, answer, occurrence, false, "").await {
            Ok(()) => {
                result.push_text("MeetingResponse:Status", "1");
                if answer != Answer::Declined {
                    result.push_text("MeetingResponse:CalendarId", server_id(event.folder_id, event.id));
                }
            }
            Err(e) => {
                warn!("MeetingResponse: {e:#}");
                result.push_text("MeetingResponse:Status", "2");
            }
        }
        root.push(result);
    }
    Ok(wbxml(&root))
}

// --------------------------------------------------------------- Settings

fn oof_message(name: &str, enabled: bool, text: &str, body_type: &str) -> Element {
    let mut m = Element::new("Settings:OofMessage").with_empty(&format!("Settings:{name}")).with_text("Settings:Enabled", if enabled { "1" } else { "0" });
    if enabled || !text.is_empty() {
        let text = if body_type.eq_ignore_ascii_case("HTML") { mime::text_to_html(text) } else { mime::html_to_text(text) };
        m.push_text("Settings:ReplyMessage", text);
        m.push_text("Settings:BodyType", body_type.to_string());
    }
    m
}

pub fn settings(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let store = &ctx.app.store;
    let mut root = Element::new("Settings:Settings").with_text("Settings:Status", "1");
    let Some(d) = doc else { return Ok(wbxml(&root)) };
    // There are five kinds of them.
    for part in d.elements().take(20) {
        match part.tag {
            "Oof" => {
                let settings = store.settings(ctx.user.id)?;
                if let Some(get) = part.child("Settings:Get") {
                    let body_type = get.text_of("Settings:BodyType").unwrap_or_else(|| "Text".into());
                    let o = &settings.oof;
                    let state = match o.state.as_str() {
                        "Enabled" => "1",
                        "Scheduled" => "2",
                        _ => "0",
                    };
                    let mut g = Element::new("Settings:Get").with_text("Settings:OofState", state);
                    if let (Some(s), Some(e)) = (o.start, o.end) {
                        g.push_text("Settings:StartTime", convert::iso(s));
                        g.push_text("Settings:EndTime", convert::iso(e));
                    }
                    g.push(oof_message("AppliesToInternal", true, &o.internal_reply, &body_type));
                    g.push(oof_message("AppliesToExternalKnown", o.external_audience != "None", &o.external_reply, &body_type));
                    g.push(oof_message("AppliesToExternalUnknown", o.external_audience == "All", &o.external_reply, &body_type));
                    root.push(Element::new("Settings:Oof").with_text("Settings:Status", "1").with(g));
                } else if let Some(set) = part.child("Settings:Set") {
                    let mut o = OofSettings {
                        state: match set.text_of("Settings:OofState").as_deref().map(str::trim) {
                            Some("1") => "Enabled",
                            Some("2") => "Scheduled",
                            _ => "Disabled",
                        }
                        .into(),
                        start: set.text_of("Settings:StartTime").and_then(|v| convert::parse_date(&v)),
                        end: set.text_of("Settings:EndTime").and_then(|v| convert::parse_date(&v)),
                        external_audience: "None".into(),
                        ..settings.oof.clone()
                    };
                    let mut known = false;
                    let mut unknown = false;
                    for m in set.children_named("Settings:OofMessage") {
                        let enabled = m.text_of("Settings:Enabled").is_some_and(|v| v.trim() == "1");
                        let text = m.text_of("Settings:ReplyMessage").unwrap_or_default();
                        if m.has("Settings:AppliesToInternal") {
                            o.internal_reply = text;
                        } else if m.has("Settings:AppliesToExternalKnown") {
                            known = enabled;
                            if enabled {
                                o.external_reply = text;
                            }
                        } else if m.has("Settings:AppliesToExternalUnknown") {
                            unknown = enabled;
                            if enabled {
                                o.external_reply = text;
                            }
                        }
                    }
                    o.external_audience = if unknown { "All" } else if known { "Known" } else { "None" }.into();
                    // Invalid arguments: a text that is too long.
                    let Ok(o) = o.checked() else {
                        root.push(Element::new("Settings:Oof").with_text("Settings:Status", "5"));
                        continue;
                    };
                    store.change_settings(ctx.user.id, |s| {
                        s.set_oof(o);
                        Ok(())
                    })?;
                    root.push(Element::new("Settings:Oof").with_text("Settings:Status", "1"));
                }
            }
            "DeviceInformation" => {
                store.set_device_info(ctx.user.id, &ctx.device_id, &device_info(part))?;
                root.push(Element::new("Settings:DeviceInformation").with_text("Settings:Status", "1"));
            }
            "DevicePassword" => root.push(Element::new("Settings:DevicePassword").with_text("Settings:Status", "1")),
            "UserInformation" => {
                let addresses = ctx.me.clone();
                let mut emails = Element::new("Settings:EmailAddresses");
                if ctx.version >= 14.1 {
                    emails.push_text("Settings:PrimarySmtpAddress", ctx.user.email.clone());
                }
                for a in &addresses {
                    emails.push_text("Settings:SmtpAddress", a.clone());
                }
                let get = if ctx.version >= 14.1 {
                    Element::new("Settings:Get").with(
                        Element::new("Settings:Accounts").with(
                            Element::new("Settings:Account")
                                .with_text("Settings:UserDisplayName", if ctx.user.name.is_empty() { ctx.user.email.clone() } else { ctx.user.name.clone() })
                                .with(emails),
                        ),
                    )
                } else {
                    Element::new("Settings:Get").with(emails)
                };
                root.push(Element::new("Settings:UserInformation").with_text("Settings:Status", "1").with(get));
            }
            "RightsManagementInformation" => {
                root.push(Element::new("Settings:RightsManagementInformation").with_text("Settings:Status", "1").with(Element::new("Settings:Get")));
            }
            _ => {}
        }
    }
    Ok(wbxml(&root))
}

// ------------------------------------------------------ ResolveRecipients

pub fn resolve_recipients(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let answer = |status: &str| Element::new("ResolveRecipients:ResolveRecipients").with_text("ResolveRecipients:Status", status);
    let mut root = answer("1");
    let Some(d) = doc else { return Ok(wbxml(&root)) };
    if d.elements().count() > MOST_RECIPIENTS + 1 {
        return Ok(wbxml(&answer("5")));
    }
    let options = d.child("ResolveRecipients:Options");
    let max = options.and_then(|o| o.text_of("ResolveRecipients:MaxAmbiguousRecipients")).and_then(|v| v.trim().parse().ok()).unwrap_or(20usize).clamp(1, 100);
    let availability = options.and_then(|o| o.child("ResolveRecipients:Availability")).and_then(|a| {
        let s = convert::parse_date(&a.text_of("ResolveRecipients:StartTime")?)?;
        let e = convert::parse_date(&a.text_of("ResolveRecipients:EndTime")?)?;
        (s < e && e.saturating_sub(s) <= 62 * 86_400).then_some((s, e))
    });
    let mut asked = 0;
    let everybody = std::cell::LazyCell::new(|| directory::listed(&ctx.app));
    for to in d.children_named("ResolveRecipients:To") {
        let query = to.content();
        let users = match directory::resolve(&ctx.app, &query) {
            Some(u) => vec![u],
            None => directory::matching(&everybody, &query, max),
        };
        let mut r = Element::new("ResolveRecipients:Response").with_text("ResolveRecipients:To", query.clone());
        let status = match users.len() {
            0 => "4",
            1 => "1",
            _ => "2",
        };
        r.push_text("ResolveRecipients:Status", status);
        r.push_text("ResolveRecipients:RecipientCount", users.len().to_string());
        for u in &users {
            let mut rec = Element::new("ResolveRecipients:Recipient")
                .with_text("ResolveRecipients:Type", "1")
                .with_text("ResolveRecipients:DisplayName", if u.name.is_empty() { u.email.clone() } else { u.name.clone() })
                .with_text("ResolveRecipients:EmailAddress", u.email.clone());
            if let Some((s, e)) = availability {
                asked += 1;
                let answer = Element::new("ResolveRecipients:Availability");
                rec.push(if asked > 100 {
                    // More people than one request may ask about.
                    answer.with_text("ResolveRecipients:Status", "160")
                } else {
                    let busy = calendar::busy_times(&ctx.app, u.id, s, e).unwrap_or_default();
                    answer.with_text("ResolveRecipients:Status", "1").with_text("ResolveRecipients:MergedFreeBusy", calendar::merged_free_busy(&busy, s, e, 30))
                });
            }
            r.push(rec);
        }
        root.push(r);
    }
    Ok(wbxml(&root))
}

// ----------------------------------------------------------------- Search

fn parse_range(r: Option<String>) -> (usize, usize) {
    r.and_then(|r| {
        let (a, b) = r.split_once('-')?;
        Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
    })
    .unwrap_or((0, 99))
}

fn free_text(q: &Element) -> String {
    let mut out = Vec::new();
    fn walk(e: &Element, out: &mut Vec<String>) {
        if e.tag == "FreeText" {
            out.push(e.content());
        }
        for c in e.elements() {
            walk(c, out);
        }
    }
    walk(q, &mut out);
    if out.is_empty() { q.content() } else { out.join(" ") }
}

pub fn search(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let Some(store_el) = doc.and_then(|d| d.child("Search:Store")) else {
        return Ok(wbxml(&Element::new("Search:Search").with_text("Search:Status", "2")));
    };
    let name = store_el.text_of("Search:Name").unwrap_or_default();
    let query = store_el.child("Search:Query");
    let options = store_el.child("Search:Options");
    // The phone asks for the others with the next range.
    let (from, to) = parse_range(options.and_then(|o| o.text_of("Search:Range")));
    let most = to.saturating_sub(from).saturating_add(1).min(MOST_RESULTS);
    let mut result_store = Element::new("Search:Store").with_text("Search:Status", "1");
    let total;
    let mut told = 0;
    if name.eq_ignore_ascii_case("GAL") {
        let q = query.map(|q| q.content()).unwrap_or_default();
        let users = directory::search(&ctx.app, &q, 1000);
        total = users.len();
        for u in users.iter().skip(from).take(most) {
            told += 1;
            let (first, last) = directory::split_name(&u.name);
            let props = Element::new("Search:Properties")
                .with_text("GAL:DisplayName", if u.name.is_empty() { u.email.clone() } else { u.name.clone() })
                .with_text("GAL:EmailAddress", u.email.clone())
                .with_text("GAL:FirstName", first)
                .with_text("GAL:LastName", last)
                .with_text("GAL:Alias", u.email.split('@').next().unwrap_or_default().to_string());
            result_store.push(Element::new("Search:Result").with(props));
        }
    } else if name.eq_ignore_ascii_case("Mailbox") {
        let q = query.map(free_text).unwrap_or_default();
        let collection = query.and_then(|q| q.find("AirSync:CollectionId")).map(|c| c.content());
        let deep = options.is_some_and(|o| o.has("Search:DeepTraversal"));
        let mut folders: Vec<i64> = Vec::new();
        if let Some(c) = folder(ctx, &collection.unwrap_or_default())? {
            folders.push(c.id);
            if deep {
                let mut inside: HashMap<i64, Vec<i64>> = HashMap::new();
                for f in ctx.app.store.folders(ctx.user.id)? {
                    inside.entry(f.parent_id.unwrap_or(0)).or_default().push(f.id);
                }
                let mut i = 0;
                while i < folders.len() {
                    folders.extend(inside.remove(&folders[i]).unwrap_or_default());
                    i += 1;
                }
            }
        }
        let prefs = BodyPrefs::parse(options);
        let found = ctx.app.store.search_numbers(ctx.user.id, &folders, Some(ItemKind::Mail), &q, 1000)?;
        total = found.len();
        let room = room();
        for item in ctx.app.store.items_by_number(found.into_iter().skip(from).take(most).collect()) {
            let item = item?;
            let Some(data) = room.read(item.size, || render(ctx, &item, &prefs, true)) else { break };
            let data = data?;
            room.tell(data.weight());
            told += 1;
            let mut props = Element::new("Search:Properties");
            props.children = data.children;
            result_store.push(
                Element::new("Search:Result")
                    .with_text("AirSync:Class", "Email")
                    .with_text("Search:LongId", server_id(item.folder_id, item.id))
                    .with_text("AirSync:CollectionId", item.folder_id.to_string())
                    .with(props),
            );
        }
    } else {
        return Ok(wbxml(&Element::new("Search:Search").with_text("Search:Status", "1").with(Element::new("Search:Response").with(Element::new("Search:Store").with_text("Search:Status", "3")))));
    }
    if told > 0 {
        result_store.push_text("Search:Range", format!("{from}-{}", from + told - 1));
    } else if from < total {
        // There are some, but no memory for them at the moment.
        return Ok(no_room());
    } else {
        // An empty result still needs one empty Result element.
        result_store.push(Element::new("Search:Result"));
    }
    result_store.push_text("Search:Total", total.to_string());
    Ok(wbxml(&Element::new("Search:Search").with_text("Search:Status", "1").with(Element::new("Search:Response").with(result_store))))
}

// ----------------------------------------------------------- ValidateCert

/// The certificates in a list of the request; `None` for one that can't be
/// read.
fn certificates(doc: &Element, list: &str) -> Vec<Option<Cert>> {
    let read = |c: &Element| Cert::parse(&B64.decode(c.content().split_whitespace().collect::<String>()).ok()?).ok();
    doc.child(list).map(|l| l.children_named("ValidateCert:Certificate").take(MOST_CERTIFICATES + 1).map(read).collect()).unwrap_or_default()
}

/// What the server thinks of a certificate a mail was signed with, as when
/// the web app shows the mail (MS-ASCMD 2.2.3.177.18). `strict`: not knowing
/// whether it was revoked counts as well.
fn verdict(cert: &Cert, chain: &[Cert], trust: &Trust, strict: bool, wanted: &mut Wanted) -> &'static str {
    if !cert.valid_at(trust.now) {
        return "7";
    }
    if !cert.for_email() || !cert.may_sign() {
        return "6";
    }
    // From an issuer the administrator doesn't trust.
    let Some(path) = chain_path(cert, chain, trust.roots, trust.now) else { return "4" };
    let own = check_revocation(&path[..path.len().min(2)], trust, wanted).0;
    let issuers = check_revocation(&path[1..], trust, wanted).0;
    if own == Revocation::Revoked {
        "13"
    } else if issuers == Revocation::Revoked {
        "15"
    } else if strict && (path.len() > 1 && own != Revocation::Good || issuers == Revocation::Pending) {
        "16"
    } else {
        "1"
    }
}

/// Phones ask the server whether the certificate of a signed mail can be
/// trusted, and show the mail accordingly.
pub fn validate_cert(ctx: &Ctx, doc: Option<&Element>) -> Result<Response> {
    let answer = |status: &str| Element::new("ValidateCert:ValidateCert").with_text("ValidateCert:Status", status);
    let certs = doc.map(|d| certificates(d, "ValidateCert:Certificates")).unwrap_or_default();
    if certs.is_empty() || certs.len() > MOST_CERTIFICATES {
        return Ok(wbxml(&answer("2")));
    }
    let chain: Vec<Cert> = doc.map(|d| certificates(d, "ValidateCert:CertificateChain")).unwrap_or_default().into_iter().flatten().collect();
    let strict = doc.and_then(|d| d.text_of("ValidateCert:CheckCRL")).is_some_and(|v| v.trim() == "1");
    let store = &ctx.app.store;
    let room = room();
    // The lists are up to 20 MB long, and gone through for each certificate.
    let stored = |list: Option<Vec<u8>>| {
        room.spend(list.as_ref().map_or(0, Vec::len) as i64);
        list
    };
    let crl = |url: &str| if room.is_left() { stored(store.smime_crl(url)) } else { None };
    let ocsp = |url: &str| if room.is_left() { stored(store.smime_ocsp(url)) } else { None };
    let trust = Trust { roots: &store.smime_root_certs(), crl: &crl, ocsp: &ocsp, now: now() };
    let mut wanted = Wanted::default();
    let until = Instant::now() + Duration::from_secs(10);
    let mut root = answer("1");
    for c in certs {
        let status = match c {
            None => "10",
            // Not looked at.
            Some(_) if Instant::now() > until => "17",
            Some(c) => verdict(&c, &chain, &trust, strict, &mut wanted),
        };
        root.push(Element::new("ValidateCert:Certificate").with_text("ValidateCert:Status", status));
    }
    fetch_wanted(&ctx.app, &wanted);
    Ok(wbxml(&root))
}
