//! Webmail API tests, driving the handler functions directly against an
//! in-memory store (no network, no SMTP submission).

use axum::body::Bytes;
use axum::http::StatusCode;

use super::{calendar_api, contacts_api, drive_api, mail_api, me, me_opened, office_api, pim_api, plan_api, settings_api};
use crate::app::App;
use crate::store::User;

fn body(v: serde_json::Value) -> Bytes {
    Bytes::from(serde_json::to_vec(&v).unwrap())
}

#[test]
fn me_lists_folders() {
    let (app, user) = App::test();
    let r = me(&app, &user).unwrap();
    let folders = r["folders"].as_array().unwrap();
    assert!(folders.iter().any(|f| f["role"] == "inbox"));
    assert!(folders.iter().any(|f| f["role"] == "calendar"));
    assert!(folders.iter().any(|f| f["role"] == "contacts"));
}

#[test]
fn draft_keeps_rich_text_html() {
    // The rich-text composer sends both text and html; the html must survive
    // the round-trip (multipart/alternative) so the editor reloads formatting.
    let (app, user) = App::test();
    let saved = mail_api::draft(&app, &user, &body(serde_json::json!({
        "to": "a@example.com", "subject": "Rich", "text": "Hello bold world", "html": "<p>Hello <b>bold</b> world</p>"
    }))).unwrap();
    let id = saved["id"].as_i64().unwrap();
    let full = mail_api::message(&app, &user, &id.to_string(), true).unwrap();
    assert!(full["html"].as_str().unwrap().contains("<b>bold</b>"));
    assert!(full["text"].as_str().unwrap().contains("bold"));
}

#[test]
fn draft_keeps_bcc() {
    // Bcc is stored as a header on the draft and re-exposed on read, so the
    // composer can restore the hidden recipients when the draft is reopened.
    let (app, user) = App::test();
    let saved = mail_api::draft(&app, &user, &body(serde_json::json!({
        "to": "a@example.com", "bcc": "secret@example.com", "subject": "Hidden", "text": "hi"
    }))).unwrap();
    let id = saved["id"].as_i64().unwrap();
    let full = mail_api::message(&app, &user, &id.to_string(), true).unwrap();
    let bcc = full["bcc"].as_array().unwrap();
    assert_eq!(bcc.len(), 1);
    assert_eq!(bcc[0]["email"], "secret@example.com");
}

#[test]
fn categories_assign_rename_and_delete() {
    let (app, user) = App::test();
    // Create a draft to carry a category.
    let saved = mail_api::draft(&app, &user, &body(serde_json::json!({ "to": "a@example.com", "subject": "Tagged", "text": "x" }))).unwrap();
    let id = saved["id"].as_i64().unwrap();
    // Register a colour category.
    let cat = mail_api::save_category(&app, &user, &body(serde_json::json!({ "name": "Work", "color": "red" }))).unwrap();
    assert!(cat["id"].as_i64().unwrap() > 0);
    // Assign it to the message.
    mail_api::categorize(&app, &user, &body(serde_json::json!({ "id": id, "categories": ["Work"] }))).unwrap();
    let full = mail_api::message(&app, &user, &id.to_string(), true).unwrap();
    assert_eq!(full["categories"].as_array().unwrap(), &vec![serde_json::json!("Work")]);
    // Rename the category — the item's chip name must follow.
    let cid = cat["id"].as_i64().unwrap();
    mail_api::save_category(&app, &user, &body(serde_json::json!({ "id": cid, "name": "Office", "color": "blue" }))).unwrap();
    let full = mail_api::message(&app, &user, &id.to_string(), true).unwrap();
    assert_eq!(full["categories"].as_array().unwrap(), &vec![serde_json::json!("Office")]);
    // Delete the category — it is stripped from the item.
    mail_api::delete_category(&app, &user, &body(serde_json::json!({ "id": cid }))).unwrap();
    let full = mail_api::message(&app, &user, &id.to_string(), true).unwrap();
    assert!(full["categories"].as_array().unwrap().is_empty());
    assert!(mail_api::categories(&app, &user).unwrap()["categories"].as_array().unwrap().is_empty());
}

/// What every delivery has to read stays small, and the person hears why
/// something isn't saved.
#[test]
fn rules_categories_and_replies_have_limits() {
    let (app, user) = App::test();
    let refused = |r: Result<serde_json::Value, (StatusCode, String)>, what: &str| {
        let (status, text) = r.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {text}");
        assert!(!text.is_empty());
    };
    let rule = |words: usize| {
        let conditions = vec![serde_json::json!({ "field": "subject", "value": "Rechnung" }); words];
        body(serde_json::json!({ "name": "Viele", "conditions": conditions, "actions": [{ "type": "markRead" }] }))
    };
    refused(mail_api::save_rule(&app, &user, &rule(101)), "rule");
    mail_api::save_rule(&app, &user, &rule(100)).unwrap();
    let category = |name: String| body(serde_json::json!({ "name": name, "color": "red" }));
    refused(mail_api::save_category(&app, &user, &category("x".repeat(300))), "category");
    mail_api::save_category(&app, &user, &category("x".repeat(200))).unwrap();
    let reply = |text: String| body(serde_json::json!({ "oof": { "state": "Enabled", "externalAudience": "All", "internalReply": text, "externalReply": "" } }));
    refused(settings_api::save(&app, &user, &reply("x".repeat(200_000))), "reply");
    settings_api::save(&app, &user, &reply("x".repeat(100_000))).unwrap();
    assert_eq!(app.store.settings(user.id).unwrap().oof.internal_reply.len(), 100_000);
}

#[test]
fn draft_then_list_and_read() {
    let (app, user) = App::test();
    let saved = mail_api::draft(&app, &user, &body(serde_json::json!({
        "to": "a@example.com", "subject": "Hello", "text": "Draft body"
    }))).unwrap();
    let id = saved["id"].as_i64().unwrap();

    let drafts = app.store.folder_by_role(user.id, "drafts").unwrap().unwrap();
    let list = mail_api::messages(&app, &user, &format!("folder={}", drafts.id)).unwrap();
    let msgs = list["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["subject"], "Hello");

    let full = mail_api::message(&app, &user, &id.to_string(), true).unwrap();
    assert_eq!(full["subject"], "Hello");
    assert!(full["text"].as_str().unwrap().contains("Draft body"));
    assert!(full["flags"]["draft"].as_bool().unwrap());
}

#[test]
fn flag_read_and_flagged() {
    let (app, user) = App::test();
    let saved = mail_api::draft(&app, &user, &body(serde_json::json!({ "subject": "x", "text": "y" }))).unwrap();
    let id = saved["id"].as_i64().unwrap();
    mail_api::flag(&app, &user, &body(serde_json::json!({ "id": id, "flagged": true }))).unwrap();
    let full = mail_api::message(&app, &user, &id.to_string(), true).unwrap();
    assert!(full["flags"]["flagged"].as_bool().unwrap());
}

#[test]
fn foreign_item_is_not_found() {
    let (app, user) = App::test();
    // A high id that does not belong to the user must 404, not leak.
    let err = mail_api::message(&app, &user, "999999", true).unwrap_err();
    assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
}

#[test]
fn empty_folder_removes_all() {
    let (app, user) = App::test();
    // Put two drafts into Deleted Items, then empty it.
    let trash = app.store.ensure_folder(user.id, "deleteditems").unwrap();
    for n in ["a", "b"] {
        let saved = mail_api::draft(&app, &user, &body(serde_json::json!({ "subject": n, "text": n }))).unwrap();
        let id = saved["id"].as_i64().unwrap();
        mail_api::move_message(&app, &user, &body(serde_json::json!({ "id": id, "folder": trash.id }))).unwrap();
    }
    assert_eq!(mail_api::messages(&app, &user, &format!("folder={}", trash.id)).unwrap()["messages"].as_array().unwrap().len(), 2);
    mail_api::empty(&app, &user, &body(serde_json::json!({ "folder": trash.id }))).unwrap();
    assert_eq!(mail_api::messages(&app, &user, &format!("folder={}", trash.id)).unwrap()["messages"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn calendar_save_and_list() {
    let (app, user) = App::test();
    let start = crate::store::now() + 3600;
    let saved = calendar_api::save(&app, &user, &body(serde_json::json!({
        "event": { "uid": "", "subject": "Dentist", "location": "Clinic", "start": start, "end": start + 1800, "tz": "Europe/Berlin" }
    }))).await.unwrap();
    assert!(saved["id"].as_i64().unwrap() > 0);

    let from = crate::store::now();
    let list = calendar_api::list(&app, &user, &format!("from={}&to={}", from, from + 86400)).unwrap();
    let events = list["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["subject"], "Dentist");
    assert_eq!(events[0]["location"], "Clinic");
}

#[tokio::test]
async fn send_as_rejects_foreign_address() {
    let (app, user) = App::test();
    // No alias set up, so only the primary address is allowed.
    let err = mail_api::send(&app, &user, &body(serde_json::json!({
        "from": "foreign@example.com", "to": "x@example.com", "subject": "s", "text": "t"
    }))).await.unwrap_err();
    assert_eq!(err.0, axum::http::StatusCode::FORBIDDEN);
}

#[test]
fn send_as_lists_primary_and_aliases() {
    let (app, user) = App::test();
    app.store.add_alias("sales@example.com", user.id).unwrap();
    let addrs = app.store.send_as_addresses(user.id).unwrap();
    assert!(addrs.contains(&user.email));
    assert!(addrs.iter().any(|a| a == "sales@example.com"));
}

#[test]
fn tasks_crud_and_complete() {
    let (app, user) = App::test();
    let saved = pim_api::save_task(&app, &user, &body(serde_json::json!({
        "task": { "subject": "Pay invoice", "body": "", "complete": false, "percent_complete": 0 }
    }))).unwrap();
    let id = saved["id"].as_i64().unwrap();
    let list = pim_api::tasks(&app, &user).unwrap();
    assert_eq!(list["tasks"][0]["subject"], "Pay invoice");
    assert_eq!(list["tasks"][0]["complete"], false);

    pim_api::save_task(&app, &user, &body(serde_json::json!({
        "id": id, "task": { "subject": "Pay invoice", "body": "", "complete": true, "percent_complete": 100 }
    }))).unwrap();
    assert_eq!(pim_api::tasks(&app, &user).unwrap()["tasks"][0]["complete"], true);

    pim_api::delete_task(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    assert_eq!(pim_api::tasks(&app, &user).unwrap()["tasks"].as_array().unwrap().len(), 0);
}

#[test]
fn notes_crud() {
    let (app, user) = App::test();
    let saved = pim_api::save_note(&app, &user, &body(serde_json::json!({ "note": { "subject": "Idea", "body": "Great", "categories": [] } }))).unwrap();
    let id = saved["id"].as_i64().unwrap();
    assert_eq!(pim_api::notes(&app, &user).unwrap()["notes"][0]["subject"], "Idea");
    pim_api::delete_note(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    assert_eq!(pim_api::notes(&app, &user).unwrap()["notes"].as_array().unwrap().len(), 0);
}

#[test]
fn settings_and_signature() {
    let (app, user) = App::test();
    settings_api::save(&app, &user, &body(serde_json::json!({
        "signature": "Regards", "oof": { "state": "Enabled", "internalReply": "Away", "externalReply": "Away", "externalAudience": "All" }
    }))).unwrap();
    let s = settings_api::get(&app, &user).unwrap();
    assert_eq!(s["signature"], "Regards");
    assert_eq!(s["oof"]["state"], "Enabled");
    // Signature surfaces in /me.
    assert_eq!(me(&app, &user).unwrap()["signature"], "Regards");
    // The theme: the organization's default until chosen (as the system
    // unless an admin set one), then light or dark everywhere.
    assert_eq!(me(&app, &user).unwrap()["theme"], "");
    assert_eq!(me(&app, &user).unwrap()["look"], serde_json::json!({ "theme": "", "accent": "" }));
    app.update_settings(&crate::app::SettingsOverrides { default_theme: Some("light".into()), default_accent: Some("green".into()), ..Default::default() }).unwrap();
    assert_eq!(me(&app, &user).unwrap()["look"], serde_json::json!({ "theme": "light", "accent": "green" }));
    assert_eq!(settings_api::get(&app, &user).unwrap()["look"]["accent"], "green");
    // "system" and "blue" are one's own choice, not the default.
    settings_api::save(&app, &user, &body(serde_json::json!({ "theme": "system", "accent": "blue" }))).unwrap();
    assert_eq!(me(&app, &user).unwrap()["theme"], "system");
    assert_eq!(me(&app, &user).unwrap()["accent"], "blue");
    settings_api::save(&app, &user, &body(serde_json::json!({ "theme": "dark" }))).unwrap();
    assert_eq!(settings_api::get(&app, &user).unwrap()["theme"], "dark");
    assert_eq!(me(&app, &user).unwrap()["theme"], "dark");
    // The short form the desktop apps and other tabs poll.
    let look = settings_api::look(&app, &user).unwrap();
    assert_eq!((look["theme"].as_str(), look["accent"].as_str()), (Some("dark"), Some("blue")));
    assert_eq!(look["look"]["accent"], "green");
    assert!(settings_api::save(&app, &user, &body(serde_json::json!({ "theme": "pink" }))).is_err());
    // Settings stored before there was a theme still load.
    assert_eq!(serde_json::from_str::<crate::store::UserSettings>(r#"{"signature":"x"}"#).unwrap().theme, "");
}

#[test]
fn password_change_requires_current() {
    let (app, user) = App::test();
    // Wrong current password is refused.
    let err = settings_api::password(&app, &user, &body(serde_json::json!({ "current": "wrong", "new": "longenough1" })), "").unwrap_err();
    assert_eq!(err.0, axum::http::StatusCode::FORBIDDEN);
}

#[test]
fn custom_folder_lifecycle() {
    let (app, user) = App::test();
    let created = pim_api::create_folder(&app, &user, &body(serde_json::json!({ "name": "Projects" }))).unwrap();
    let fid = created["id"].as_i64().unwrap();
    pim_api::rename_folder(&app, &user, &body(serde_json::json!({ "id": fid, "name": "Work" }))).unwrap();
    assert_eq!(app.store.folder(fid).unwrap().unwrap().name, "Work");
    pim_api::delete_folder(&app, &user, &body(serde_json::json!({ "id": fid }))).unwrap();
    assert!(app.store.folder(fid).unwrap().is_none());
}

#[test]
fn system_folder_cannot_be_deleted() {
    let (app, user) = App::test();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let err = pim_api::delete_folder(&app, &user, &body(serde_json::json!({ "id": inbox.id }))).unwrap_err();
    assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
}

#[test]
fn stores_and_exposes_threading_headers() {
    use crate::store::{NewMail, now};
    let (app, user) = App::test();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let raw = b"From: a@example.com\r\nSubject: Re: Hi\r\nMessage-ID: <child@x>\r\nIn-Reply-To: <parent@x>\r\nReferences: <root@x> <parent@x>\r\n\r\nbody";
    app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw, flags: 0, received: now(), writer: "smtp" }).unwrap();
    let list = mail_api::messages(&app, &user, &format!("folder={}", inbox.id)).unwrap();
    let m = &list["messages"].as_array().unwrap()[0];
    assert_eq!(m["messageId"], "<child@x>");
    assert_eq!(m["inReplyTo"], "<parent@x>");
    assert_eq!(m["references"], "<root@x> <parent@x>");
}

#[test]
fn rule_moves_matching_mail() {
    use crate::store::{NewMail, RuleAction, RuleCondition, now};
    let (app, user) = App::test();
    let archive = app.store.ensure_folder(user.id, "archive").unwrap();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let raw = b"From: Boss <boss@corp.example>\r\nTo: me@example.com\r\nSubject: Weekly report\r\n\r\nhi";
    let id = app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw, flags: 0, received: now(), writer: "smtp" }).unwrap();
    app.store
        .save_rule(
            user.id,
            None,
            "boss to archive",
            true,
            true,
            false,
            &[RuleCondition { field: "from".into(), value: "boss@corp".into() }],
            &[RuleAction { kind: "move".into(), folder: Some(archive.id), category: None }, RuleAction { kind: "markRead".into(), folder: None, category: None }],
        )
        .unwrap();
    app.store.apply_rules(user.id, id).unwrap();
    let item = app.store.item(id).unwrap().unwrap();
    assert_eq!(item.folder_id, archive.id);
    assert!(item.flags & crate::model::flags::READ != 0);
}

#[test]
fn rule_skips_non_matching_mail() {
    use crate::store::{NewMail, RuleAction, RuleCondition, now};
    let (app, user) = App::test();
    let archive = app.store.ensure_folder(user.id, "archive").unwrap();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let raw = b"From: Friend <friend@example.com>\r\nSubject: Lunch\r\n\r\nhi";
    let id = app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw, flags: 0, received: now(), writer: "smtp" }).unwrap();
    app.store
        .save_rule(user.id, None, "boss", true, true, false, &[RuleCondition { field: "from".into(), value: "boss@corp".into() }], &[RuleAction { kind: "move".into(), folder: Some(archive.id), category: None }])
        .unwrap();
    app.store.apply_rules(user.id, id).unwrap();
    assert_eq!(app.store.item(id).unwrap().unwrap().folder_id, inbox.id);
}

#[test]
fn sweep_keeps_latest_from_sender() {
    use crate::store::{NewMail, now};
    let (app, user) = App::test();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let trash = app.store.folder_by_role(user.id, "deleteditems").unwrap().unwrap();
    for n in 0..3 {
        let raw = format!("From: Spammer <spam@ads.example>\r\nSubject: Deal {n}\r\n\r\nbuy");
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw.as_bytes(), flags: 0, received: now() + n, writer: "smtp" }).unwrap();
    }
    let r = mail_api::sweep(&app, &user, &body(serde_json::json!({ "from": "spam@ads.example", "folder": inbox.id, "action": "keepLatest" }))).unwrap();
    assert_eq!(r["count"].as_i64().unwrap(), 2);
    assert_eq!(mail_api::messages(&app, &user, &format!("folder={}", inbox.id)).unwrap()["messages"].as_array().unwrap().len(), 1);
    assert_eq!(mail_api::messages(&app, &user, &format!("folder={}", trash.id)).unwrap()["messages"].as_array().unwrap().len(), 2);
}

/// Without a recycle bin nothing is deleted for good: there is a new one.
#[test]
fn tidying_up_makes_the_missing_trash() {
    use crate::store::{NewMail, now};
    let (app, user) = App::test();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let add = |n: i64| {
        let raw = format!("From: Spammer <Spam@ads.example>\r\nSubject: Deal {n}\r\n\r\nbuy");
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: raw.as_bytes(), flags: 0, received: now() + n, writer: "smtp" }).unwrap()
    };
    let no_trash = || app.store.db().execute("DELETE FROM folders WHERE user_id = ?1 AND role = 'deleteditems'", [user.id]).unwrap();
    let in_trash = || app.store.folder_by_role(user.id, "deleteditems").unwrap().map(|f| app.store.items(f.id, 0, 10).unwrap().len());
    let ids: Vec<i64> = (0..3).map(add).collect();
    no_trash();
    mail_api::sweep(&app, &user, &body(serde_json::json!({ "from": "spam@ads.example", "folder": inbox.id, "action": "keepLatest" }))).unwrap();
    assert_eq!(in_trash(), Some(2));
    no_trash();
    pim_api::bulk(&app, &user, &body(serde_json::json!({ "ids": [ids[2]], "action": "delete" }))).unwrap();
    assert_eq!(in_trash(), Some(1));
    // What is in the bin already goes for good.
    pim_api::bulk(&app, &user, &body(serde_json::json!({ "ids": [ids[2]], "action": "delete" }))).unwrap();
    assert_eq!(in_trash(), Some(0));
}

#[test]
fn bulk_mark_read_and_move() {
    let (app, user) = App::test();
    let archive = app.store.ensure_folder(user.id, "archive").unwrap();
    let mut ids = Vec::new();
    for n in ["a", "b", "c"] {
        ids.push(mail_api::draft(&app, &user, &body(serde_json::json!({ "subject": n, "text": n }))).unwrap()["id"].as_i64().unwrap());
    }
    pim_api::bulk(&app, &user, &body(serde_json::json!({ "ids": ids, "action": "move", "folder": archive.id }))).unwrap();
    assert_eq!(mail_api::messages(&app, &user, &format!("folder={}", archive.id)).unwrap()["messages"].as_array().unwrap().len(), 3);
}

#[test]
fn whole_mailbox_marked_read() {
    use crate::store::{NewMail, now};
    let (app, user) = App::test();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let archive = app.store.ensure_folder(user.id, "archive").unwrap();
    let raw = b"From: a@example.com\r\nSubject: hi\r\n\r\nhello\r\n";
    for f in [inbox.id, inbox.id, archive.id] {
        app.store.insert_mail(NewMail { user_id: user.id, folder_id: f, mime: raw, flags: 0, received: now(), writer: "smtp" }).unwrap();
    }
    let r = pim_api::mark_mailbox_read(&app, &user).unwrap();
    assert_eq!(r["count"].as_i64().unwrap(), 3);
    assert_eq!(app.store.unread_count(inbox.id).unwrap().1, 0);
    assert_eq!(app.store.unread_count(archive.id).unwrap().1, 0);
    assert_eq!(pim_api::mark_mailbox_read(&app, &user).unwrap()["count"].as_i64().unwrap(), 0);
}

#[test]
fn contacts_save_list_delete() {
    let (app, user) = App::test();
    let saved = contacts_api::save(&app, &user, &body(serde_json::json!({
        "contact": { "first_name": "Max", "last_name": "Mustermann", "emails": ["max@example.com"], "company": "ACME" }
    }))).unwrap();
    let id = saved["id"].as_i64().unwrap();

    let list = contacts_api::list(&app, &user).unwrap();
    let contacts = list["contacts"].as_array().unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0]["displayName"], "Max Mustermann");
    assert_eq!(contacts[0]["emails"][0], "max@example.com");

    contacts_api::delete(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    let list = contacts_api::list(&app, &user).unwrap();
    assert_eq!(list["contacts"].as_array().unwrap().len(), 0);
}

#[test]
fn search_matches_body_and_attachment_name() {
    use crate::store::{NewMail, now};
    let (app, user) = App::test();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    // Distinctive word only in the body.
    let body = b"From: a@example.com\r\nSubject: Hallo\r\nContent-Type: text/plain\r\n\r\nDies enthaelt das Zauberwort Flux im Text.";
    app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: body, flags: 0, received: now(), writer: "smtp" }).unwrap();
    // Distinctive word only in an attachment filename.
    let att = concat!(
        "From: b@example.com\r\nSubject: Rechnung\r\n",
        "Content-Type: multipart/mixed; boundary=bd\r\n\r\n",
        "--bd\r\nContent-Type: text/plain\r\n\r\nsiehe Anhang\r\n",
        "--bd\r\nContent-Type: application/pdf; name=\"Quartalsbericht.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"Quartalsbericht.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\nSGVsbG8=\r\n--bd--\r\n"
    );
    app.store.insert_mail(NewMail { user_id: user.id, folder_id: inbox.id, mime: att.as_bytes(), flags: 0, received: now(), writer: "smtp" }).unwrap();

    assert_eq!(app.store.search(user.id, &[inbox.id], "Flux", 20).unwrap().len(), 1);
    assert_eq!(app.store.search(user.id, &[inbox.id], "Quartalsbericht", 20).unwrap().len(), 1);
    assert!(app.store.search(user.id, &[inbox.id], "Nichtvorhandenes", 20).unwrap().is_empty());
}

#[tokio::test]
async fn meeting_save_sends_request_and_cancel() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let event = serde_json::json!({
        "uid": "mtg-1",
        "subject": "Planning",
        "start": 1_800_000_000i64,
        "end": 1_800_003_600i64,
        "tz": "Europe/Berlin",
        "attendees": [
            { "email": "anna@example.com", "name": "Anna" },
            { "email": "max@other.org", "name": "Max" }
        ]
    });
    let r = calendar_api::save(&app, &user, &body(serde_json::json!({ "event": event }))).await.unwrap();
    let id = r["id"].as_i64().unwrap();

    // The local attendee received the invitation.
    let anna_inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    assert_eq!(app.store.items(anna_inbox.id, 0, 10).unwrap().len(), 1);
    // The remote attendee was queued for outbound delivery.
    assert!(app.store.queue().unwrap().iter().any(|q| q.recipients.iter().any(|a| a == "max@other.org")));
    // The organizer kept a Sent copy.
    let sent = app.store.folder_by_role(user.id, "sentitems").unwrap().unwrap();
    assert_eq!(app.store.items(sent.id, 0, 10).unwrap().len(), 1);

    // Deleting the meeting cancels it for the attendees.
    calendar_api::delete(&app, &user, &body(serde_json::json!({ "id": id }))).await.unwrap();
    assert_eq!(app.store.items(anna_inbox.id, 0, 10).unwrap().len(), 2);
}

#[tokio::test]
async fn editing_an_event_keeps_its_identity_and_series() {
    let (app, user) = App::test();
    let event = serde_json::json!({
        "uid": "weekly-1", "subject": "Standup", "body": "Daily notes",
        "start": 1_800_000_000i64, "end": 1_800_001_800i64, "tz": "Europe/Berlin",
        "reminder": 15,
        "recurrence": { "freq": "weekly", "interval": 1, "days": 2 }
    });
    let id = calendar_api::save(&app, &user, &body(serde_json::json!({ "event": event }))).await.unwrap()["id"].as_i64().unwrap();
    let full = calendar_api::get(&app, &user, &format!("id={id}")).unwrap();
    assert_eq!(full["event"]["body"], "Daily notes");

    // Saving the edited full event (empty uid, as a careless client might send)
    // keeps the UID and does not touch the pattern.
    let mut ev = full["event"].clone();
    ev["subject"] = "Standup (team)".into();
    ev["uid"] = "".into();
    calendar_api::save(&app, &user, &body(serde_json::json!({ "id": id, "event": ev }))).await.unwrap();
    let after = calendar_api::get(&app, &user, &format!("id={id}")).unwrap();
    assert_eq!(after["event"]["uid"], "weekly-1");
    assert_eq!(after["event"]["subject"], "Standup (team)");
    assert_eq!(after["event"]["reminder"], 15);
    assert!(after["event"]["recurrence"].is_object());
}

#[tokio::test]
async fn single_occurrence_can_be_changed_and_deleted() {
    let (app, user) = App::test();
    let start = 1_800_000_000i64;
    let event = serde_json::json!({
        "uid": "daily-1", "subject": "Sync", "start": start, "end": start + 1800, "tz": "UTC",
        "recurrence": { "freq": "daily", "interval": 1, "count": 5 }
    });
    let id = calendar_api::save(&app, &user, &body(serde_json::json!({ "event": event }))).await.unwrap()["id"].as_i64().unwrap();
    let day = 86_400;
    let range = format!("from={}&to={}", start - 1, start + 6 * day);
    assert_eq!(calendar_api::list(&app, &user, &range).unwrap()["events"].as_array().unwrap().len(), 5);

    // Move the second occurrence by an hour and rename it.
    calendar_api::occurrence(&app, &user, &body(serde_json::json!({
        "id": id, "occurrence": start + day, "subject": "Sync (moved)", "start": start + day + 3600, "end": start + day + 5400
    }))).await.unwrap();
    // Delete the third.
    calendar_api::occurrence(&app, &user, &body(serde_json::json!({ "id": id, "occurrence": start + 2 * day, "delete": true }))).await.unwrap();

    let events = calendar_api::list(&app, &user, &range).unwrap()["events"].as_array().unwrap().clone();
    assert_eq!(events.len(), 4);
    let moved = events.iter().find(|e| e["occurrenceStart"] == start + day).unwrap();
    assert_eq!(moved["subject"], "Sync (moved)");
    assert_eq!(moved["start"], start + day + 3600);
    assert!(!events.iter().any(|e| e["occurrenceStart"] == start + 2 * day));
    // Other occurrences are untouched.
    assert!(events.iter().any(|e| e["occurrenceStart"] == start && e["subject"] == "Sync"));

    // An occurrence the pattern does not produce is refused.
    assert!(calendar_api::occurrence(&app, &user, &body(serde_json::json!({ "id": id, "occurrence": start + 7, "delete": true }))).await.is_err());
}

#[tokio::test]
async fn removing_an_attendee_sends_them_a_cancellation() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let bert = app.store.create_user("bert@example.com", "Bert", "pw", "user").unwrap();
    let event = serde_json::json!({
        "uid": "mtg-2", "subject": "Review", "start": 1_800_000_000i64, "end": 1_800_003_600i64, "tz": "UTC",
        "attendees": [ { "email": "anna@example.com" }, { "email": "bert@example.com" } ]
    });
    let id = calendar_api::save(&app, &user, &body(serde_json::json!({ "event": event }))).await.unwrap()["id"].as_i64().unwrap();
    let full = calendar_api::get(&app, &user, &format!("id={id}")).unwrap();
    let seq = full["event"]["sequence"].as_u64().unwrap_or(0);

    let mut ev = full["event"].clone();
    ev["attendees"] = serde_json::json!([ { "email": "anna@example.com" } ]);
    calendar_api::save(&app, &user, &body(serde_json::json!({ "id": id, "event": ev }))).await.unwrap();

    // Bert got the invitation and then a cancellation; Anna got two requests.
    let inbox = |id| app.store.folder_by_role(id, "inbox").unwrap().unwrap().id;
    let bert_mail = app.store.items(inbox(bert.id), 0, 10).unwrap();
    assert_eq!(bert_mail.len(), 2);
    assert!(bert_mail.iter().any(|m| m.subject.starts_with("Canceled:")));
    assert_eq!(app.store.items(inbox(anna.id), 0, 10).unwrap().len(), 2);
    // The update raised the meeting sequence.
    let after = calendar_api::get(&app, &user, &format!("id={id}")).unwrap();
    assert!(after["event"]["sequence"].as_u64().unwrap() > seq);
}

#[tokio::test]
async fn freebusy_shows_times_and_details_only_when_shared() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let start = 1_800_000_000i64;
    let event = serde_json::json!({ "uid": "a1", "subject": "Dentist", "start": start, "end": start + 3600, "tz": "UTC" });
    calendar_api::save(&app, &anna, &body(serde_json::json!({ "event": event }))).await.unwrap();

    let q = format!("from={}&to={}&emails=anna%40example.com,nobody%40else.org", start - 3600, start + 7200);
    let r = calendar_api::freebusy(&app, &user, &q).await.unwrap();
    let people = r["people"].as_array().unwrap();
    let a = &people[0];
    assert_eq!(a["known"], true);
    assert_eq!(a["busy"][0]["start"], start);
    // Free/busy only: no subject.
    assert!(a["busy"][0]["subject"].is_null());
    assert_eq!(people[1]["known"], false);

    // Once Anna shares her calendar for reading, the subject shows.
    app.store.set_calendar_share(anna.id, user.id, Some("read")).unwrap();
    let r = calendar_api::freebusy(&app, &user, &q).await.unwrap();
    assert_eq!(r["people"][0]["busy"][0]["subject"], "Dentist");
}

#[tokio::test]
async fn shared_calendar_levels_control_what_is_seen_and_changed() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let start = 1_800_000_000i64;
    let ev = |uid: &str, subject: &str, extra: serde_json::Value| {
        let mut e = serde_json::json!({ "uid": uid, "subject": subject, "start": start, "end": start + 3600, "tz": "UTC" });
        e.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        e
    };
    let plain = calendar_api::save(&app, &anna, &body(serde_json::json!({ "event": ev("p", "Lunch", serde_json::json!({})) }))).await.unwrap()["id"].as_i64().unwrap();
    calendar_api::save(&app, &anna, &body(serde_json::json!({ "event": ev("s", "Therapy", serde_json::json!({ "sensitivity": "private" })) }))).await.unwrap();
    let range = format!("from={}&to={}&owner={}", start - 1, start + 7200, anna.id);

    // Without a share: blocks only, nothing to open or change.
    let r = calendar_api::list(&app, &user, &range).unwrap();
    assert_eq!(r["access"], "freebusy");
    assert!(r["events"].as_array().unwrap().iter().all(|e| e["subject"].is_null() && e["id"].is_null()));
    assert!(calendar_api::get(&app, &user, &format!("id={plain}")).is_err());

    // Read: details show, except the private event; still not changeable.
    calendar_api::share(&app, &anna, &body(serde_json::json!({ "email": "niklas@example.com", "level": "read" }))).unwrap();
    let r = calendar_api::list(&app, &user, &range).unwrap();
    let evs = r["events"].as_array().unwrap();
    assert!(evs.iter().any(|e| e["subject"] == "Lunch"));
    assert!(!evs.iter().any(|e| e["subject"] == "Therapy"));
    assert_eq!(calendar_api::get(&app, &user, &format!("id={plain}")).unwrap()["canEdit"], false);
    let mut changed = calendar_api::get(&app, &user, &format!("id={plain}")).unwrap()["event"].clone();
    changed["subject"] = "Hacked".into();
    assert!(calendar_api::save(&app, &user, &body(serde_json::json!({ "id": plain, "event": changed.clone() }))).await.is_err());

    // Write: the event can be changed, and a new one added to Anna's calendar.
    calendar_api::share(&app, &anna, &body(serde_json::json!({ "email": "niklas@example.com", "level": "write" }))).unwrap();
    calendar_api::save(&app, &user, &body(serde_json::json!({ "id": plain, "event": changed }))).await.unwrap();
    assert_eq!(calendar_api::get(&app, &anna, &format!("id={plain}")).unwrap()["event"]["subject"], "Hacked");
    let added = calendar_api::save(&app, &user, &body(serde_json::json!({ "owner": anna.id, "event": ev("n", "Added", serde_json::json!({})) }))).await.unwrap()["id"].as_i64().unwrap();
    assert_eq!(app.store.item(added).unwrap().unwrap().user_id, anna.id);
    // But not a meeting in Anna's name.
    let mtg = ev("m", "Mtg", serde_json::json!({ "attendees": [ { "email": "x@other.org" } ] }));
    assert!(calendar_api::save(&app, &user, &body(serde_json::json!({ "owner": anna.id, "event": mtg }))).await.is_err());

    // The share shows up on both sides, and can be withdrawn.
    assert_eq!(calendar_api::shares(&app, &anna).unwrap()["given"][0]["level"], "write");
    assert_eq!(calendar_api::shares(&app, &user).unwrap()["received"][0]["access"], "write");
    calendar_api::share(&app, &anna, &body(serde_json::json!({ "email": "niklas@example.com", "level": "none" }))).unwrap();
    assert!(calendar_api::shares(&app, &user).unwrap()["received"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn calendar_export_and_import_round_trip() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let start = 1_800_000_000i64;
    let series = serde_json::json!({
        "uid": "ser-1", "subject": "Weekly", "start": start, "end": start + 3600, "tz": "Europe/Berlin",
        // 1_800_000_000 falls on a Friday (day mask 32).
        "recurrence": { "freq": "weekly", "interval": 1, "days": 32, "count": 4 }
    });
    let id = calendar_api::save(&app, &user, &body(serde_json::json!({ "event": series }))).await.unwrap()["id"].as_i64().unwrap();
    calendar_api::occurrence(&app, &user, &body(serde_json::json!({ "id": id, "occurrence": start + 7 * 86_400, "subject": "Weekly (moved)", "start": start + 7 * 86_400 + 7200, "end": start + 7 * 86_400 + 10_800 }))).await.unwrap();
    calendar_api::save(&app, &user, &body(serde_json::json!({ "event": { "uid": "one-1", "subject": "Once", "start": start + 3600, "end": start + 5400, "tz": "UTC" } }))).await.unwrap();

    let r = calendar_api::export(&app, &user, "");
    let bytes = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
    let ics = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(ics.starts_with("BEGIN:VCALENDAR") && ics.contains("METHOD:PUBLISH"));
    // Each time zone definition is included once, however many events use it.
    let zones: Vec<&str> = ics.split("BEGIN:VTIMEZONE").skip(1).map(|b| b.split("END:VTIMEZONE").next().unwrap()).collect();
    assert!(!zones.is_empty());
    assert!(zones.iter().enumerate().all(|(i, z)| !zones[..i].contains(z)));

    let r = calendar_api::import(&app, &anna, &Bytes::from(ics.clone())).unwrap();
    assert_eq!(r["added"], 2);
    let range = format!("from={}&to={}", start - 1, start + 30 * 86_400);
    let events = calendar_api::list(&app, &anna, &range).unwrap()["events"].as_array().unwrap().clone();
    // Four weekly occurrences plus the single event, with the moved one intact.
    assert_eq!(events.len(), 5);
    assert!(events.iter().any(|e| e["subject"] == "Weekly (moved)" && e["start"] == start + 7 * 86_400 + 7200));

    // Importing the same file again replaces rather than duplicates.
    let r = calendar_api::import(&app, &anna, &Bytes::from(ics)).unwrap();
    assert_eq!(r["added"], 0);
    assert_eq!(r["updated"], 2);
    assert_eq!(calendar_api::list(&app, &anna, &range).unwrap()["events"].as_array().unwrap().len(), 5);
    assert!(calendar_api::import(&app, &anna, &Bytes::from_static(b"hello")).is_err());
}

#[test]
fn library_folder_permissions_checkout_and_columns() {
    let (app, owner) = App::test();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let eve = app.store.create_user("eve@example.com", "Eve", "pw", "user").unwrap();
    let lib = app.store.create_library(owner.id, "Team").unwrap();
    app.store.set_drive_member(lib, bob.id, crate::cloud::Role::Editor).unwrap();
    let hr = app.store.create_drive_folder(lib, None, "HR", owner.id).unwrap();
    let open = app.store.create_drive_folder(lib, None, "Open", owner.id).unwrap();
    let file = app.store.create_drive_file(lib, Some(open), "spec.txt", 1, "text/plain", owner.id).unwrap();

    // Restrict HR to the owner and Eve (who isn't a library member).
    drive_api::set_restricted(&app, &owner, &body(serde_json::json!({ "item": hr, "restricted": true }))).unwrap();
    // Bob may not manage it.
    assert!(drive_api::set_permission(&app, &bob, &body(serde_json::json!({ "item": hr, "email": "bob@example.com", "role": "owner" }))).is_err());
    drive_api::remove_permission(&app, &owner, &body(serde_json::json!({ "item": hr, "user": bob.id }))).unwrap();
    drive_api::set_permission(&app, &owner, &body(serde_json::json!({ "item": hr, "email": "eve@example.com", "role": "editor" }))).unwrap();
    let p = drive_api::permissions(&app, &owner, &format!("item={hr}")).unwrap();
    assert_eq!(p["restricted"], true);
    assert_eq!(p["entries"].as_array().unwrap().len(), 1);

    let names = |v: &serde_json::Value| v["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let root = drive_api::items(&app, &bob, &format!("drive={lib}")).unwrap();
    assert_eq!(names(&root), ["Open"]);
    assert!(drive_api::items(&app, &bob, &format!("drive={lib}&parent={hr}")).is_err());
    assert!(drive_api::create_folder(&app, &bob, &body(serde_json::json!({ "drive": lib, "parent": hr, "name": "x" }))).is_err());

    // Eve reaches HR from "Shared with me", can work in it, but not elsewhere.
    let shared = drive_api::shared_with_me(&app, &eve).unwrap();
    assert!(shared["items"].as_array().unwrap().iter().any(|i| i["kind"] == "folder" && i["item"] == hr));
    let inside = drive_api::items(&app, &eve, &format!("drive={lib}&parent={hr}")).unwrap();
    assert_eq!(inside["canWrite"], true);
    assert_eq!(inside["path"].as_array().unwrap().len(), 1);
    drive_api::create_folder(&app, &eve, &body(serde_json::json!({ "drive": lib, "parent": hr, "name": "2026" }))).unwrap();
    assert!(drive_api::items(&app, &eve, &format!("drive={lib}")).is_err());
    assert!(drive_api::items(&app, &eve, &format!("drive={lib}&parent={open}")).is_err());

    // Check-out: Bob holds the file; the owner can't rename it until it's back.
    drive_api::check_out(&app, &bob, &body(serde_json::json!({ "item": file }))).unwrap();
    let listing = drive_api::items(&app, &owner, &format!("drive={lib}&parent={open}")).unwrap();
    assert_eq!(listing["items"][0]["checkedOut"]["name"], "Bob");
    let err = drive_api::rename_item(&app, &owner, &body(serde_json::json!({ "item": file, "name": "x.txt" }))).unwrap_err();
    assert_eq!(err.0, axum::http::StatusCode::LOCKED);
    // The library owner can discard the check-out.
    drive_api::check_in(&app, &owner, &body(serde_json::json!({ "item": file }))).unwrap();
    drive_api::rename_item(&app, &owner, &body(serde_json::json!({ "item": file, "name": "x.txt" }))).unwrap();

    // Columns: owners define them, editors fill them in.
    assert!(drive_api::add_column(&app, &bob, &body(serde_json::json!({ "drive": lib, "name": "Status", "kind": "text" }))).is_err());
    let col = drive_api::add_column(&app, &owner, &body(serde_json::json!({ "drive": lib, "name": "Status", "kind": "choice", "choices": ["Draft", "Final"] }))).unwrap()["id"].as_i64().unwrap();
    drive_api::set_field(&app, &bob, &body(serde_json::json!({ "item": file, "column": col, "value": "Final" }))).unwrap();
    assert!(drive_api::set_field(&app, &bob, &body(serde_json::json!({ "item": file, "column": col, "value": "Nope" }))).is_err());
    let listing = drive_api::items(&app, &bob, &format!("drive={lib}&parent={open}")).unwrap();
    assert_eq!(listing["columns"][0]["name"], "Status");
    assert_eq!(listing["items"][0]["fields"][col.to_string()], "Final");
}

#[test]
fn library_link_lets_guests_in_but_not_into_restricted_folders() {
    let (app, owner) = App::test();
    let lib = app.store.create_library(owner.id, "Team").unwrap();
    let hr = app.store.create_drive_folder(lib, None, "HR", owner.id).unwrap();
    let docs = app.store.create_drive_folder(lib, None, "Docs", owner.id).unwrap();
    let secret = app.store.create_drive_file(lib, Some(hr), "s.txt", 1, "text/plain", owner.id).unwrap();
    app.store.set_restricted(hr, true).unwrap();
    let token = drive_api::create_library_link(&app, &owner, &body(serde_json::json!({ "drive": lib, "write": true }))).unwrap()["token"].as_str().unwrap().to_string();

    let meta = drive_api::shared_meta(&app, &token).unwrap();
    assert_eq!(meta["kind"], "folder");
    assert_eq!(meta["library"], true);
    assert_eq!(meta["name"], "Team");
    let root = drive_api::shared_items(&app, &token, "").unwrap();
    let names: Vec<_> = root["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Docs"]);
    assert!(drive_api::shared_items(&app, &token, &format!("parent={hr}")).is_err());
    assert!(drive_api::shared_items(&app, &token, &format!("parent={docs}")).is_ok());
    let r = drive_api::shared_download(&app, &token, &format!("item={secret}"));
    assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND);

    // Uploading doesn't replace a file the link doesn't show.
    let kept = app.store.create_drive_file(lib, Some(docs), "plan.txt", 1, "text/plain", owner.id).unwrap();
    let intern = app.store.save_label(&crate::labels::Label { name: "Intern".into(), internal_only: true, ..Default::default() }).unwrap();
    app.store.set_item_label(kept, Some(intern), owner.id).unwrap();
    let up = drive_api::shared_upload(&app, &token, &format!("parent={docs}&name=plan.txt"), &axum::http::HeaderMap::new(), &Bytes::from_static(b"neu"));
    assert_eq!(up.status(), StatusCode::OK);
    assert_eq!(app.store.drive_item(kept).unwrap().unwrap().size, 1);
    let mut names: Vec<_> = app.store.drive_items(lib, Some(docs)).unwrap().into_iter().map(|i| i.name).collect();
    names.sort();
    assert_eq!(names, ["plan (2).txt", "plan.txt"]);

    // The link is listed for the owner and can be revoked like an item link.
    let links = drive_api::library_links(&app, &owner, &format!("drive={lib}")).unwrap();
    assert_eq!(links["links"].as_array().unwrap().len(), 1);
    drive_api::revoke_item_link(&app, &owner, &body(serde_json::json!({ "token": token }))).unwrap();
    assert!(drive_api::shared_meta(&app, &token).is_err());
}

#[test]
fn approval_hides_waiting_files_from_viewers_and_notifies() {
    let (app, owner) = App::test();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let vic = app.store.create_user("vic@example.com", "Vic", "pw", "user").unwrap();
    let lib = app.store.create_library(owner.id, "Team").unwrap();
    drive_api::set_member(&app, &owner, &body(serde_json::json!({ "drive": lib, "email": "bob@example.com", "role": "editor" }))).unwrap();
    drive_api::set_member(&app, &owner, &body(serde_json::json!({ "drive": lib, "email": "vic@example.com", "role": "viewer" }))).unwrap();
    // Membership is announced.
    assert_eq!(app.store.activities(bob.id, 10).unwrap()[0].kind, "library_member");
    assert!(drive_api::library_settings(&app, &bob, &body(serde_json::json!({ "drive": lib, "require_approval": true }))).is_err());
    drive_api::library_settings(&app, &owner, &body(serde_json::json!({ "drive": lib, "require_approval": true }))).unwrap();

    // Bob's new file waits; the owner is asked, the viewer doesn't see it.
    let file = drive_api::store_new_file(&app, &bob, lib, None, "draft.txt", "text/plain", b"1").unwrap();
    assert_eq!(app.store.activities(owner.id, 10).unwrap()[0].kind, "approval_requested");
    let names = |u: &crate::store::User| drive_api::items(&app, u, &format!("drive={lib}")).unwrap()["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(names(&vic), Vec::<String>::new());
    assert_eq!(names(&bob), ["draft.txt"]);
    let listing = drive_api::items(&app, &bob, &format!("drive={lib}")).unwrap();
    assert_eq!(listing["items"][0]["approval"]["status"], "pending");
    let r = drive_api::download(&app, &vic, &file.to_string());
    assert_eq!(r.status(), axum::http::StatusCode::NOT_FOUND);

    // Only owners decide; Bob hears the outcome.
    assert!(drive_api::review(&app, &bob, &body(serde_json::json!({ "item": file, "approve": true }))).is_err());
    drive_api::review(&app, &owner, &body(serde_json::json!({ "item": file, "approve": false, "note": "needs numbers" }))).unwrap();
    let n = &app.store.activities(bob.id, 10).unwrap()[0];
    assert_eq!((n.kind.as_str(), n.detail.as_str()), ("rejected", "needs numbers"));
    assert!(names(&vic).is_empty());
    drive_api::review(&app, &owner, &body(serde_json::json!({ "item": file, "approve": true }))).unwrap();
    assert_eq!(names(&vic), ["draft.txt"]);

    // A change by Bob puts it back in the queue; the owner's own changes don't.
    let asked = || app.store.activities(owner.id, 100).unwrap().iter().filter(|a| a.kind == "approval_requested").count();
    let headers = axum::http::HeaderMap::new();
    let upload = |who: &crate::store::User, query: &str| {
        let r = drive_api::upload(&app, who, &format!("drive={lib}&{query}"), &headers, &Bytes::from_static(b"22"));
        assert_eq!(r.status(), axum::http::StatusCode::OK);
    };
    upload(&bob, "name=draft.txt");
    assert!(names(&vic).is_empty());
    upload(&owner, "name=draft.txt");
    assert_eq!(names(&vic), ["draft.txt"]);
    // So does adding to it. The owner is asked once for as many pieces as come.
    let before = asked();
    for _ in 0..3 {
        upload(&bob, &format!("append={file}"));
    }
    assert!(names(&vic).is_empty());
    assert_eq!(asked(), before + 1);
    // What a guest sends waits also when it was the owner who made the link.
    let link = serde_json::json!({ "item": file, "write": true });
    let token = drive_api::create_item_link(&app, &owner, &body(link)).unwrap()["token"].as_str().unwrap().to_string();
    upload(&owner, "name=draft.txt");
    assert_eq!(names(&vic), ["draft.txt"]);
    let r = drive_api::shared_upload(&app, &token, "", &headers, &Bytes::from_static(b"333"));
    assert_eq!(r.status(), axum::http::StatusCode::OK);
    assert!(names(&vic).is_empty());
    assert_eq!(asked(), before + 2);
}

#[test]
fn only_what_is_in_the_recycle_bin_is_deleted_for_good() {
    let (app, owner) = App::test();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let lib = app.store.create_library(owner.id, "Team").unwrap();
    app.store.set_drive_member(lib, bob.id, crate::cloud::Role::Editor).unwrap();
    let file = drive_api::store_new_file(&app, &owner, lib, None, "plan.txt", "text/plain", b"plan").unwrap();
    let item = body(serde_json::json!({ "item": file }));
    // The owner works on it: Bob can neither throw it away nor go past the bin.
    drive_api::check_out(&app, &owner, &item).unwrap();
    assert_eq!(drive_api::delete_item(&app, &bob, &item).unwrap_err().0, axum::http::StatusCode::LOCKED);
    assert_eq!(drive_api::trash_delete(&app, &bob, &item).unwrap_err().0, axum::http::StatusCode::CONFLICT);
    assert!(drive_api::file_path(&app, lib, file).exists());
    drive_api::delete_item(&app, &owner, &item).unwrap();
    // Eva only reads: she sees what is there, and that it isn't hers to change.
    let eva = app.store.create_user("eva@example.com", "Eva", "pw", "user").unwrap();
    app.store.set_drive_member(lib, eva.id, crate::cloud::Role::Viewer).unwrap();
    for (who, may) in [(&bob, true), (&eva, false)] {
        let bin = drive_api::trash(&app, who, &format!("drive={lib}")).unwrap();
        assert_eq!((bin["items"][0]["id"].as_i64(), &bin["items"][0]["canWrite"], &bin["canWrite"]), (Some(file), &may.into(), &may.into()));
    }
    for refused in [drive_api::restore_item, drive_api::trash_delete] {
        assert_eq!(refused(&app, &eva, &item).unwrap_err().0, axum::http::StatusCode::FORBIDDEN);
    }
    drive_api::trash_delete(&app, &bob, &item).unwrap();
    assert!(app.store.drive_item(file).unwrap().is_none());
    assert!(!drive_api::file_path(&app, lib, file).exists());
}

#[test]
fn activity_endpoint_lists_and_marks_read() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    calendar_api::share(&app, &anna, &body(serde_json::json!({ "email": user.email, "level": "read" }))).unwrap();
    // Sharing again at the same level doesn't repeat the notice.
    calendar_api::share(&app, &anna, &body(serde_json::json!({ "email": user.email, "level": "read" }))).unwrap();
    let r = super::activity_list(&app, &user).unwrap();
    assert_eq!(r["unread"], 1);
    assert_eq!(r["items"][0]["kind"], "calendar_shared");
    assert_eq!(r["items"][0]["actor"], "Anna");
    super::activity_read(&app, &user, &Bytes::new()).unwrap();
    assert_eq!(super::activity_list(&app, &user).unwrap()["unread"], 0);
}

#[tokio::test]
async fn sign_in_asks_for_a_code_when_two_step_is_on() {
    use axum::http::{HeaderMap, StatusCode};
    let (app, user) = App::test();
    let ip: std::net::IpAddr = "192.0.2.7".parse().unwrap();
    let login = |code: Option<String>| {
        let mut b = serde_json::json!({ "email": user.email, "password": "secret" });
        if let Some(c) = code {
            b["code"] = c.into();
        }
        body(b)
    };
    let r = super::login(&app, &login(None), ip, &HeaderMap::new()).await;
    assert_eq!(r.status(), StatusCode::OK);

    // Setting up needs the password, then a code from the app.
    assert!(super::settings_api::two_step_begin(&app, &user, &body(serde_json::json!({ "password": "wrong" }))).is_err());
    let r = super::settings_api::two_step_begin(&app, &user, &body(serde_json::json!({ "password": "secret" }))).unwrap();
    let key = crate::totp::base32_decode(r["secret"].as_str().unwrap()).unwrap();
    assert!(r["uri"].as_str().unwrap().starts_with("otpauth://totp/"));
    let step = crate::store::now() / 30;
    let code = |s: i64| format!("{:06}", crate::totp::code_at(&key, s));
    let rec = super::settings_api::two_step_enable(&app, &user, &body(serde_json::json!({ "code": code(step) }))).unwrap();
    assert_eq!(rec["recovery"].as_array().unwrap().len(), 10);

    // The password alone is no longer enough; the page is asked for a code.
    let r = super::login(&app, &login(None), ip, &HeaderMap::new()).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let v: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 10_000).await.unwrap()).unwrap();
    assert_eq!(v["mfa"], true);
    let r = super::login(&app, &login(Some("000000".into())), ip, &HeaderMap::new()).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = super::login(&app, &login(Some(code(step + 1))), ip, &HeaderMap::new()).await;
    assert_eq!(r.status(), StatusCode::OK);
    // The same code once more (another browser, the Admin Center right
    // after the web app) is told apart from a wrong one and locks nothing.
    for _ in 0..6 {
        let r = super::login(&app, &login(Some(code(step + 1))), ip, &HeaderMap::new()).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let v: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 10_000).await.unwrap()).unwrap();
        assert_eq!(v["code"], "codeUsed");
    }
    let r = super::login(&app, &login(Some(code(step + 2))), ip, &HeaderMap::new()).await;
    assert_eq!(r.status(), StatusCode::OK);
    // A recovery code works too.
    let r = super::login(&app, &login(Some(rec["recovery"][0].as_str().unwrap().into())), ip, &HeaderMap::new()).await;
    assert_eq!(r.status(), StatusCode::OK);

    super::settings_api::two_step_disable(&app, &user, &body(serde_json::json!({ "password": "secret" }))).unwrap();
    let r = super::login(&app, &login(None), ip, &HeaderMap::new()).await;
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn contacts_export_and_import_vcards() {
    let (app, user) = App::test();
    contacts_api::save(&app, &user, &body(serde_json::json!({ "contact": { "first_name": "Anna", "last_name": "Becker", "display_name": "Anna Becker", "emails": ["anna@example.com"] } }))).unwrap();
    let r = contacts_api::export(&app, &user);
    let text = String::from_utf8(axum::body::to_bytes(r.into_body(), 100_000).await.unwrap().to_vec()).unwrap();
    assert!(text.contains("FN:Anna Becker") && text.contains("EMAIL;TYPE=INTERNET:anna@example.com"));
    // Importing it again adds nothing; a new card is added.
    let more = format!("{text}BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Bob Kraus\r\nEMAIL:bob@example.com\r\nEND:VCARD\r\n");
    let r = contacts_api::import(&app, &user, &body(serde_json::json!({ "vcf": more }))).unwrap();
    assert_eq!((r["added"].as_i64(), r["skipped"].as_i64()), (Some(1), Some(1)));
    let list = contacts_api::list(&app, &user).unwrap();
    assert_eq!(list["contacts"].as_array().unwrap().len(), 2);
    assert!(contacts_api::import(&app, &user, &body(serde_json::json!({ "vcf": "nothing" }))).is_err());
}

#[test]
fn repeating_task_starts_the_next_one_when_completed() {
    let (app, user) = App::test();
    let due = 1_800_000_000i64; // a Friday
    let rec = serde_json::json!({ "freq": "weekly", "interval": 1, "days": 32, "count": 2 });
    let saved = pim_api::save_task(&app, &user, &body(serde_json::json!({ "task": {
        "subject": "Report", "due": due, "reminder": due - 3600, "recurrence": rec, "my_day": "2027-01-15",
        "steps": [{ "text": "Collect numbers", "done": true }, { "text": "Send", "done": false }] } }))).unwrap();
    let id = saved["id"].as_i64().unwrap();
    let task = |v: &serde_json::Value| v["task"].clone();
    let mut t = task(&pim_api::tasks(&app, &user).unwrap()["tasks"][0]);
    t["complete"] = true.into();
    pim_api::save_task(&app, &user, &body(serde_json::json!({ "id": id, "task": t }))).unwrap();
    let list = pim_api::tasks(&app, &user).unwrap()["tasks"].as_array().unwrap().clone();
    assert_eq!(list.len(), 2);
    let open = list.iter().find(|x| x["complete"] == false).unwrap();
    assert_eq!(open["due"], due + 7 * 86_400);
    assert_eq!(open["reminder"], due + 7 * 86_400 - 3600);
    assert_eq!(task(open)["steps"][0]["done"], false);
    assert_eq!(task(open)["recurrence"]["count"], 1);
    // The finished one stays on My Day; the next one isn't put there.
    assert!(task(open).get("my_day").is_none());
    assert_eq!(task(list.iter().find(|x| x["complete"] == true).unwrap())["my_day"], "2027-01-15");
    // The last one of the series doesn't start another.
    let mut t2 = task(open);
    t2["complete"] = true.into();
    pim_api::save_task(&app, &user, &body(serde_json::json!({ "id": open["id"], "task": t2 }))).unwrap();
    assert_eq!(pim_api::tasks(&app, &user).unwrap()["tasks"].as_array().unwrap().len(), 2);
}

#[test]
fn assigned_tasks_are_copied_and_report_back() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    assert!(pim_api::save_task(&app, &user, &body(serde_json::json!({ "task": { "subject": "X", "assigned_to": "nobody@else.org" } }))).is_err());
    let saved = pim_api::save_task(&app, &user, &body(serde_json::json!({ "task": { "subject": "Prepare slides", "assigned_to": "anna@example.com", "steps": [{ "text": "Outline" }] } }))).unwrap();
    let id = saved["id"].as_i64().unwrap();
    let theirs = pim_api::tasks(&app, &anna).unwrap()["tasks"][0].clone();
    assert_eq!(theirs["subject"], "Prepare slides");
    assert_eq!(theirs["task"]["assigned_by"], user.email.as_str());
    assert_eq!(app.store.activities(anna.id, 5).unwrap()[0].kind, "task_assigned");

    // The assigner renames it; the copy follows.
    let mine = pim_api::tasks(&app, &user).unwrap()["tasks"][0]["task"].clone();
    let mut m = mine.clone();
    m["subject"] = "Prepare slides v2".into();
    pim_api::save_task(&app, &user, &body(serde_json::json!({ "id": id, "task": m }))).unwrap();
    let theirs = pim_api::tasks(&app, &anna).unwrap()["tasks"][0].clone();
    assert_eq!(theirs["subject"], "Prepare slides v2");

    // Anna finishes it: the original is marked complete and the assigner is told.
    let mut t = theirs["task"].clone();
    t["complete"] = true.into();
    t["steps"][0]["done"] = true.into();
    pim_api::save_task(&app, &anna, &body(serde_json::json!({ "id": theirs["id"], "task": t }))).unwrap();
    let mine = pim_api::tasks(&app, &user).unwrap()["tasks"][0].clone();
    assert_eq!(mine["complete"], true);
    assert_eq!(mine["task"]["steps"][0]["done"], true);
    assert_eq!(app.store.activities(user.id, 5).unwrap()[0].kind, "task_completed");

    // Deleting the original removes Anna's copy.
    pim_api::delete_task(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    assert!(pim_api::tasks(&app, &anna).unwrap()["tasks"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn rooms_show_whether_they_are_free() {
    let (app, user) = App::test();
    app.store.create_user("saar@example.com", "Raum Saar", "pw", "room").unwrap();
    app.store.create_user("blies@example.com", "Raum Blies", "pw", "room").unwrap();
    let (s, e) = (1_800_000_000i64, 1_800_003_600i64);
    let q = format!("from={s}&to={e}");
    let r = calendar_api::rooms(&app, &user, &q).unwrap();
    assert_eq!(r["rooms"].as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect::<Vec<_>>(), ["Raum Blies", "Raum Saar"]);
    assert!(r["rooms"].as_array().unwrap().iter().all(|x| x["free"] == true));
    // Book the Saar room: it accepts and is no longer free, except for the
    // meeting that holds it.
    let event = serde_json::json!({ "uid": "m-1", "subject": "Planning", "start": s, "end": e, "tz": "Europe/Berlin",
        "attendees": [{ "email": "saar@example.com", "kind": "resource" }] });
    calendar_api::save(&app, &user, &body(serde_json::json!({ "event": event }))).await.unwrap();
    let r = calendar_api::rooms(&app, &user, &q).unwrap();
    let saar = r["rooms"].as_array().unwrap().iter().find(|x| x["name"] == "Raum Saar").unwrap().clone();
    assert_eq!(saar["free"], false);
    let r = calendar_api::rooms(&app, &user, &format!("{q}&uid=m-1")).unwrap();
    assert!(r["rooms"].as_array().unwrap().iter().all(|x| x["free"] == true));

    // Room details narrow the list.
    let saar = app.store.user_by_email("saar@example.com").unwrap().unwrap();
    app.store.set_room_info(saar.id, &crate::rooms::RoomInfo { building: "Haus A".into(), floor: "1".into(), capacity: 12, equipment: vec!["Beamer".into()], ..Default::default() }).unwrap();
    let names = |extra: &str| calendar_api::rooms(&app, &user, &format!("{q}{extra}")).unwrap()["rooms"].as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(names("&seats=10&needs=beamer"), ["Raum Saar"]);
    assert_eq!(names("&building=Haus%20A"), ["Raum Saar"]);
    assert_eq!(names("&seats=20"), ["Raum Blies"]);
    let r = calendar_api::rooms(&app, &user, &q).unwrap();
    assert_eq!((r["buildings"][0].as_str(), r["equipment"][0].as_str()), (Some("Haus A"), Some("Beamer")));
    assert_eq!(r["rooms"][1]["capacity"], 12);
    // A room only some people may book says so.
    app.store.set_room_info(saar.id, &crate::rooms::RoomInfo { bookers: vec!["chef@example.com".into()], ..Default::default() }).unwrap();
    let r = calendar_api::rooms(&app, &user, &q).unwrap();
    let saar = r["rooms"].as_array().unwrap().iter().find(|x| x["name"] == "Raum Saar").unwrap().clone();
    assert_eq!(saar["bookable"], false);
    assert!(saar["refusal"].as_str().unwrap().contains("not allowed"));
}

#[test]
fn app_passwords_for_mail_apps() {
    use super::settings_api as st;
    let (app, user) = App::test();
    let login = |pw: &str| crate::auth::login_app(&app.store, &user.email, pw, None).is_ok();
    let pw = st::create_app_password(&app, &user, &body(serde_json::json!({ "name": "iPhone" }))).unwrap()["password"].as_str().unwrap().to_string();
    assert_eq!(pw.len(), 19);
    assert!(login(&pw) && login(&pw.replace(' ', "")) && login(&pw.to_uppercase().replace(' ', "-")));
    assert!(login("secret"));
    // The browser sign-in doesn't take app passwords.
    assert!(crate::auth::login(&app.store, &user.email, &pw, None).is_err());

    st::set_app_passwords_only(&app, &user, &body(serde_json::json!({ "on": true }))).unwrap();
    assert!(!login("secret"));
    assert!(login(&pw));
    let list = st::app_passwords(&app, &user).unwrap();
    assert_eq!((&list["appPasswordsOnly"], &list["required"]), (&serde_json::json!(true), &serde_json::json!(false)));
    assert_eq!(list["items"][0]["name"], "iPhone");
    assert!(list["items"][0]["lastUsed"].as_i64().unwrap() > 0);
    let id = list["items"][0]["id"].as_str().unwrap().to_string();
    // Another account can't use or remove it.
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    assert!(crate::auth::login_app(&app.store, &anna.email, &pw, None).is_err());
    assert!(st::delete_app_password(&app, &anna, &body(serde_json::json!({ "id": id }))).is_err());
    st::delete_app_password(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    assert!(!login(&pw));

    // Asked for by the administrator's rule: no longer the person's choice.
    st::set_app_passwords_only(&app, &user, &body(serde_json::json!({ "on": false }))).unwrap();
    assert!(login("secret"));
    app.store.set_signin_rule(0, Some(&crate::signin::Rule { app_passwords: true, ..Default::default() })).unwrap();
    assert!(!login("secret"));
    let list = st::app_passwords(&app, &user).unwrap();
    assert_eq!((&list["appPasswordsOnly"], &list["required"], &list["byRule"]), (&serde_json::json!(true), &serde_json::json!(true), &serde_json::json!(true)));
}

#[tokio::test]
async fn send_later_waits_can_be_cancelled_and_goes_out_when_due() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let later = crate::store::now() + 3600;
    let mail = |subject: &str| body(serde_json::json!({ "to": "anna@example.com", "subject": subject, "text": "Hallo", "sendAt": later }));
    let r = mail_api::send(&app, &user, &mail("Later")).await.unwrap();
    let id = r["scheduled"].as_i64().unwrap();
    assert!(mail_api::send(&app, &user, &body(serde_json::json!({ "subject": "no one", "sendAt": later }))).await.is_err());
    let list = mail_api::scheduled(&app, &user).unwrap();
    assert_eq!(list["items"][0]["to"], "anna@example.com");
    // Someone else can't cancel it; cancelling makes it a draft.
    assert!(mail_api::cancel_scheduled(&app, &anna, &body(serde_json::json!({ "id": id }))).is_err());
    let c = mail_api::cancel_scheduled(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    assert!(c["draft"].as_i64().is_some());
    assert!(mail_api::scheduled(&app, &user).unwrap()["items"].as_array().unwrap().is_empty());

    // Due ones are sent by the background job.
    mail_api::send(&app, &user, &mail("Due")).await.unwrap();
    app.store.db().execute("UPDATE scheduled_mail SET send_at = 0", crate::db::params![]).unwrap();
    mail_api::send_due(&app).await;
    assert!(mail_api::scheduled(&app, &user).unwrap()["items"].as_array().unwrap().is_empty());
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    let mut got = false;
    for _ in 0..50 {
        got = app.store.items(inbox.id, 0, 10).unwrap().iter().any(|i| i.subject == "Due");
        if got {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(got);
}

/// A message on its way when the server stopped, or the database went away,
/// isn't lost: it is filed in Drafts with its files, and the sender is told.
#[tokio::test]
async fn an_interrupted_message_goes_back_to_drafts() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let drafts = app.store.folder_by_role(user.id, "drafts").unwrap().unwrap().id;
    let subjects = |folder: i64| app.store.items(folder, 0, 50).unwrap().into_iter().map(|i| i.subject).collect::<Vec<_>>();
    let waiting = || app.store.db().query_row("SELECT COUNT(*) FROM scheduled_mail", crate::db::params![], |r| r.get::<_, i64>(0)).unwrap();
    let mail = |subject: &str| {
        body(serde_json::json!({ "to": "anna@example.com", "subject": subject, "text": "Hallo", "sendAt": crate::store::now() + 3600, "attachments": [{ "name": "plan.txt", "contentType": "text/plain", "data": "R2VoZWltcGxhbg==" }] }))
    };
    let schedule = |subject: &'static str| {
        let (app, user, mail) = (app.clone(), user.clone(), mail(subject));
        async move { mail_api::send(&app, &user, &mail).await.unwrap()["scheduled"].as_i64().unwrap() }
    };
    let due = || app.store.db().execute("UPDATE scheduled_mail SET send_at = 0 WHERE started = 0", crate::db::params![]).unwrap();
    let notices = || app.store.db().query_row("SELECT COUNT(*) FROM activity WHERE kind = 'send_failed' AND user_id = ?1", [user.id], |r| r.get::<_, i64>(0)).unwrap();

    // It is claimed, and then nothing more happens.
    let id = schedule("Unterwegs").await;
    assert!(app.store.claim_scheduled_mail(user.id, id, true).unwrap().is_some());
    assert!(app.store.claim_scheduled_mail(user.id, id, true).unwrap().is_none());
    assert!(mail_api::cancel_scheduled(&app, &user, &body(serde_json::json!({ "id": id }))).is_err());
    mail_api::send_due(&app).await;
    assert_eq!((waiting(), subjects(drafts).len()), (1, 0));
    // Half an hour later it is filed, not sent.
    app.store.db().execute("UPDATE scheduled_mail SET started = started - 3600", crate::db::params![]).unwrap();
    mail_api::send_due(&app).await;
    assert_eq!((waiting(), subjects(drafts), notices()), (0, vec!["Unterwegs".to_string()], 1));
    let draft = app.store.items(drafts, 0, 1).unwrap().remove(0);
    assert!(String::from_utf8_lossy(&app.store.mime(draft.id).unwrap().unwrap()).contains("R2VoZWltcGxhbg"), "its file is gone");
    assert!(subjects(app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap().id).is_empty());

    // Taking one back breaks off: it stays, and is filed later on.
    let id = schedule("Zurueck").await;
    let away = app.store.take_away("folders");
    assert!(mail_api::cancel_scheduled(&app, &user, &body(serde_json::json!({ "id": id }))).is_err());
    drop(away);
    assert_eq!(waiting(), 1);
    app.store.db().execute("UPDATE scheduled_mail SET started = started + 3600", crate::db::params![]).unwrap();
    mail_api::send_due(&app).await;
    assert_eq!((waiting(), subjects(drafts).len(), notices()), (0, 2, 1));

    // Whose it is can't be looked up: it waits for the next run.
    schedule("Wartet").await;
    due();
    for table in ["users", "domains"] {
        let away = app.store.take_away(table);
        mail_api::send_due(&app).await;
        drop(away);
        if table == "users" {
            assert_eq!((waiting(), subjects(drafts).len()), (1, 2));
        }
    }
    assert_eq!(waiting(), 0, "neither sent nor filed");
}

/// A chat message that waits is posted once, whatever happens on the way.
#[tokio::test]
async fn a_waiting_chat_message_is_posted_once() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let c = chat::open(&app, &user, &body(serde_json::json!({ "emails": ["anna@example.com"] }))).await.unwrap()["id"].as_i64().unwrap();
    chat::schedule(&app, &user, &body(serde_json::json!({ "chat": c, "body": "bald", "at": crate::store::now() + 3600 }))).unwrap();
    app.store.db().execute("UPDATE chat_scheduled SET at = 1", crate::db::params![]).unwrap();
    let state = || (app.store.scheduled_chat(user.id, 0).unwrap().len(), chat::get(&app, &user, &format!("id={c}")).unwrap()["messages"].as_array().unwrap().len());
    for table in ["chat_messages", "users"] {
        let away = app.store.take_away(table);
        chat::send_scheduled(&app);
        drop(away);
        assert_eq!(state(), (1, 0), "{table}");
    }
    let due = app.store.due_scheduled(crate::store::now()).unwrap().remove(0);
    chat::send_scheduled(&app);
    chat::send_scheduled(&app);
    assert_eq!(state(), (0, 1));
    // Another run that had read the queue before.
    let again = crate::chat::SendOpts { waiting: Some(due.id), ..Default::default() };
    assert!(app.store.post_chat(c, user.id, "bald", again).is_err());
    assert_eq!(state(), (0, 1));
}

/// The database can't answer: nobody is signed out because of it, and nobody
/// gets in.
#[tokio::test]
async fn nobody_is_signed_out_while_the_database_is_away() {
    use axum::http::{HeaderMap, Request, StatusCode};
    use tower::ServiceExt;
    let (app, user) = App::test();
    let token = app.store.create_session(user.id, 3600).unwrap();
    let ask = |path: &'static str| {
        let req = Request::get(path).header("Cookie", format!("{}={token}", super::COOKIE)).body(axum::body::Body::empty()).unwrap();
        let app = app.clone();
        async move { crate::http::router(app).oneshot(req).await.unwrap().status() }
    };
    assert_eq!(ask("/mail/api/me").await, StatusCode::OK);
    for table in ["sessions", "users"] {
        let away = app.store.take_away(table);
        for path in ["/mail/api/me", "/mail/api/cloud/drives", "/mail/api/chats"] {
            assert!(ask(path).await.is_server_error(), "{table} {path}");
        }
        drop(away);
    }
    assert_eq!(ask("/mail/api/me").await, StatusCode::OK);
    // The sign-in: a passkey is asked for, and can't be looked up.
    app.store.set_signin_rule(user.id, Some(&crate::signin::Rule { two_step: true, ..Default::default() })).unwrap();
    app.store.db().execute("INSERT INTO passkeys (user_id, cred_id, rp_id, cose, sign_count, name, created, last_used) VALUES (?1, 'a', 'example.com', '', 0, 'Key', 0, 0)", [user.id]).unwrap();
    let ip = "192.0.2.8".parse().unwrap();
    let (entered, headers) = (body(serde_json::json!({ "email": user.email, "password": "secret" })), HeaderMap::new());
    let login = || super::login(&app, &entered, ip, &headers);
    for table in ["passkeys", "totp", "signin_rules", "users"] {
        let away = app.store.take_away(table);
        let r = login().await;
        drop(away);
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "{table}");
        assert!(r.headers().get("set-cookie").is_none());
    }
    assert_eq!(login().await.status(), StatusCode::FORBIDDEN);
}

/// Whether the document of a file is still there can't be told: that is no
/// reason to start another one and to throw away what isn't in the file yet.
#[test]
fn an_open_file_keeps_its_document() {
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let item = drive_api::store_new_file(&app, &user, drive, None, "Liste.csv", "text/csv", b"Name;Wert\nA;1,5\n").unwrap();
    let open = || office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item })));
    let doc = open().unwrap()["doc"].as_i64().unwrap();
    let end = app.store.doc(doc).unwrap().unwrap().content.encode_utf16().count();
    app.store.apply_op(doc, user.id, 0, &serde_json::json!([end, "C\t1\tA3\tB\t\n"])).unwrap();
    let away = app.store.take_away("collab_docs");
    assert!(open().is_err());
    drop(away);
    let again = open().unwrap();
    assert_eq!((again["doc"].as_i64(), again["unsaved"].as_bool()), (Some(doc), Some(true)));
}

#[test]
fn notes_keep_notebooks_and_turn_into_documents() {
    let (app, user) = App::test();
    let r = pim_api::save_note(&app, &user, &body(serde_json::json!({ "note": { "subject": "Ideen", "body": "- Messe\n- Newsletter", "notebook": "Marketing", "pinned": true } }))).unwrap();
    let id = r["id"].as_i64().unwrap();
    let list = pim_api::notes(&app, &user).unwrap();
    assert_eq!((list["notes"][0]["notebook"].as_str(), list["notes"][0]["pinned"].as_bool()), (Some("Marketing"), Some(true)));
    let d = pim_api::note_to_document(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    let doc = app.store.doc(d["doc"].as_i64().unwrap()).unwrap().unwrap();
    assert_eq!((doc.name.as_str(), doc.content.as_str()), ("Ideen", "- Messe\n- Newsletter"));
    assert!(pim_api::notes(&app, &user).unwrap()["notes"].as_array().unwrap().is_empty());
}

#[test]
fn snoozed_mail_comes_back_unread() {
    let (app, user) = App::test();
    // A message in a custom folder, read.
    let id = mail_api::draft(&app, &user, &body(serde_json::json!({ "to": "a@example.com", "subject": "Later", "text": "x" }))).unwrap()["id"].as_i64().unwrap();
    let projects = app.store.create_folder(user.id, None, "Projekte", crate::model::FolderClass::Mail, "t").unwrap();
    app.store.move_item(id, projects.id, "t").unwrap();
    app.store.update_flags(id, crate::model::flags::READ, 0, None, "t").unwrap();
    assert!(mail_api::snooze(&app, &user, &body(serde_json::json!({ "id": id, "until": 10 }))).is_err());
    mail_api::snooze(&app, &user, &body(serde_json::json!({ "id": id, "until": crate::store::now() + 3600 }))).unwrap();
    let snoozed = app.store.folder_by_role(user.id, "snoozed").unwrap().unwrap();
    assert_eq!(app.store.item(id).unwrap().unwrap().folder_id, snoozed.id);
    assert!(mail_api::snoozed(&app, &user).unwrap()[id.to_string()].as_i64().is_some());
    // Snoozing again keeps the original folder.
    mail_api::snooze(&app, &user, &body(serde_json::json!({ "id": id, "until": crate::store::now() + 7200 }))).unwrap();
    app.store.db().execute("UPDATE snoozed_mail SET until = ?1", [crate::store::now() - 60]).unwrap();
    // Nothing is given up while the database can't answer.
    for table in ["items", "folders"] {
        let away = app.store.take_away(table);
        mail_api::wake_snoozed(&app);
        drop(away);
        assert_eq!(app.store.item(id).unwrap().unwrap().folder_id, snoozed.id, "{table}");
    }
    mail_api::wake_snoozed(&app);
    let it = app.store.item(id).unwrap().unwrap();
    assert_eq!(it.folder_id, projects.id);
    assert_eq!(it.flags & crate::model::flags::READ, 0);
    assert!(mail_api::snoozed(&app, &user).unwrap().as_object().unwrap().is_empty());
}

#[test]
fn mail_templates_belong_to_their_owner() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let id = mail_api::save_template(&app, &user, &body(serde_json::json!({ "name": "Angebot", "subject": "Ihr Angebot", "html": "<p>Hallo,</p>" }))).unwrap()["id"].as_i64().unwrap();
    assert!(mail_api::save_template(&app, &user, &body(serde_json::json!({ "name": " " }))).is_err());
    assert!(mail_api::save_template(&app, &anna, &body(serde_json::json!({ "id": id, "name": "x" }))).is_err());
    assert!(mail_api::templates(&app, &anna).unwrap()["templates"].as_array().unwrap().is_empty());
    assert_eq!(mail_api::templates(&app, &user).unwrap()["templates"][0]["subject"], "Ihr Angebot");
    mail_api::delete_template(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    assert!(mail_api::templates(&app, &user).unwrap()["templates"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn calendar_subscriptions_show_their_events() {
    let (app, user) = App::test();
    // Internal addresses are refused.
    assert!(calendar_api::subscribe(&app, &user, &body(serde_json::json!({ "url": "http://127.0.0.1/cal.ics" }))).await.is_err());
    let ics = "BEGIN:VCALENDAR\r\nX-WR-CALNAME:Feiertage\r\nBEGIN:VEVENT\r\nUID:a\r\nSUMMARY:Weihnachten\r\nDTSTART;VALUE=DATE:20261225\r\nDTEND;VALUE=DATE:20261226\r\nRRULE:FREQ=YEARLY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let id = app.store.add_subscription(user.id, "Feiertage", "https://example.org/f.ics", ics).unwrap();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let from = 1_798_000_000i64; // Dec 2026
    let q = format!("id={id}&from={from}&to={}", from + 40 * 86_400);
    let r = calendar_api::subscription_events(&app, &user, &q).unwrap();
    assert_eq!(r["events"][0]["subject"], "Weihnachten");
    assert_eq!(r["events"][0]["allDay"], true);
    assert!(calendar_api::subscription_events(&app, &anna, &q).is_err());
    assert_eq!(calendar_api::subscriptions(&app, &user).unwrap()["subscriptions"][0]["name"], "Feiertage");
    // Thousands of daily events with long texts: a feed's owner decides what
    // is in it, not how much of the server's memory a view takes.
    let event = |n: usize| format!("BEGIN:VEVENT\r\nUID:{n}\r\nDTSTART:20261201T080000Z\r\nRRULE:FREQ=DAILY\r\n{}END:VEVENT\r\n", if n < 60 { format!("DESCRIPTION:{}\r\n", "x".repeat(20_000)) } else { String::new() });
    let heavy = format!("BEGIN:VCALENDAR\r\n{}END:VCALENDAR\r\n", (0..3000).map(event).collect::<String>());
    let big = app.store.add_subscription(user.id, "Viel", "https://example.org/v.ics", &heavy).unwrap();
    let r = calendar_api::subscription_events(&app, &user, &q.replace(&format!("id={id}"), &format!("id={big}"))).unwrap();
    let events = r["events"].as_array().unwrap();
    assert!((20_000..20_100).contains(&events.len()), "{}", events.len());
    let text: usize = events.iter().map(|e| e["description"].as_str().unwrap().len()).sum();
    assert!((4_000_000..=5_000_000).contains(&text), "{text}");
    for id in [big, id] {
        calendar_api::unsubscribe(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    }
    assert!(calendar_api::subscriptions(&app, &user).unwrap()["subscriptions"].as_array().unwrap().is_empty());
}

#[test]
fn password_protected_links_and_favorites() {
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let folder = app.store.create_drive_folder(drive, None, "Angebote", user.id).unwrap();
    let r = drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder, "password": "geheim123" }))).unwrap();
    let token = r["token"].as_str().unwrap().to_string();
    let links = drive_api::item_links(&app, &user, &format!("item={folder}")).unwrap();
    assert_eq!(links["links"][0]["hasPassword"], true);
    assert!(!drive_api::link_unlocked(&app, &token, &HeaderMap::new()));
    assert_eq!(drive_api::unlock_link(&app, &token, &body(serde_json::json!({ "password": "falsch" })), false).status(), StatusCode::FORBIDDEN);
    let ok = drive_api::unlock_link(&app, &token, &body(serde_json::json!({ "password": "geheim123" })), false);
    assert_eq!(ok.status(), StatusCode::OK);
    // One cookie for the link's own calls, one for the editors' connection.
    let paths: Vec<_> = ok.headers().get_all("set-cookie").iter().map(|v| v.to_str().unwrap().split("Path=").nth(1).unwrap().split(';').next().unwrap().to_string()).collect();
    assert_eq!(paths, [format!("/mail/api/cloud/shared/{token}"), "/collab/ws".to_string()]);
    let set = ok.headers().get("set-cookie").unwrap().to_str().unwrap().split(';').next().unwrap().to_string();
    let mut h = HeaderMap::new();
    h.insert("cookie", HeaderValue::from_str(&format!("other=1; {set}")).unwrap());
    assert!(drive_api::link_unlocked(&app, &token, &h));
    // A new password makes the old cookie useless; an empty one removes it.
    drive_api::update_item_link(&app, &user, &body(serde_json::json!({ "token": token, "password": "anders456" }))).unwrap();
    assert!(!drive_api::link_unlocked(&app, &token, &h));
    drive_api::update_item_link(&app, &user, &body(serde_json::json!({ "token": token, "password": "" }))).unwrap();
    assert!(drive_api::link_unlocked(&app, &token, &HeaderMap::new()));

    // Favorites.
    drive_api::set_favorite(&app, &user, &body(serde_json::json!({ "item": folder, "on": true }))).unwrap();
    let favs = drive_api::favorites(&app, &user).unwrap();
    assert_eq!(favs["items"][0]["name"], "Angebote");
    assert_eq!(drive_api::items(&app, &user, &format!("drive={drive}")).unwrap()["items"][0]["favorite"], true);
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    assert!(drive_api::set_favorite(&app, &anna, &body(serde_json::json!({ "item": folder, "on": true }))).is_err());
    drive_api::set_favorite(&app, &user, &body(serde_json::json!({ "item": folder, "on": false }))).unwrap();
    assert!(drive_api::favorites(&app, &user).unwrap()["items"].as_array().unwrap().is_empty());
}

#[test]
fn directory_profile_and_storage() {
    let (app, user) = App::test();
    // The manager is set by an administrator; a user's own save keeps it.
    let boss = app.store.create_user("boss@example.com", "Boss", "pw", "user").unwrap();
    app.store.set_profile(user.id, &crate::directory::Profile { manager_id: boss.id, ..Default::default() }).unwrap();
    let p = settings_api::save_profile(&app, &user, &body(serde_json::json!({ "title": " CTO ", "department": "IT", "manager": "", "managerId": 0 }))).unwrap();
    assert_eq!(p["title"], "CTO");
    assert_eq!((p["manager"].as_str(), p["managerId"].as_i64()), (Some("boss@example.com"), Some(boss.id)));
    let p = settings_api::save_profile(&app, &user, &body(serde_json::json!({ "title": "CTO", "manager": user.email }))).unwrap();
    assert_eq!(p["managerId"], boss.id);
    let list = crate::directory::listing(&app, user.id);
    assert_eq!(list.iter().find(|v| v["id"] == user.id).unwrap()["title"], "CTO");
    let usage = app.store.storage_usage(user.id, user.quota).unwrap();
    assert_eq!(usage.files, 0);
}

#[test]
fn shared_mailbox_is_opened_with_full_access_only() {
    use axum::http::{HeaderMap, Method};
    let (app, user) = App::test();
    let team = app.store.create_user("team@example.com", "Team", "pw", "shared").unwrap();
    let mut h = HeaderMap::new();
    h.insert("X-Ondura-Mailbox", team.id.to_string().parse().unwrap());
    // No access yet.
    assert!(super::delegated_mailbox(&app, &user, &h, "", &Method::GET, "/messages").is_err());
    app.store.grant(team.id, user.id, true, false).unwrap();
    let owner = super::delegated_mailbox(&app, &user, &h, "", &Method::GET, "/messages").unwrap().unwrap();
    assert_eq!(owner.id, team.id);
    // A plain link names it in the query.
    let none = HeaderMap::new();
    assert_eq!(super::delegated_mailbox(&app, &user, &none, &format!("mailbox={}", team.id), &Method::GET, "/message/5/attachment/0").unwrap().unwrap().id, team.id);
    // Calls outside mail stay with the signed-in account.
    assert!(super::delegated_mailbox(&app, &user, &h, "", &Method::GET, "/settings").unwrap().is_none());
    // Sending needs send-as.
    assert!(super::delegated_mailbox(&app, &user, &h, "", &Method::POST, "/send").is_err());
    app.store.grant(team.id, user.id, true, true).unwrap();
    assert!(super::delegated_mailbox(&app, &user, &h, "", &Method::POST, "/send").unwrap().is_some());
    // The account's own data lists the mailbox; the shared one's folders are its own.
    let mine = me(&app, &user).unwrap();
    assert_eq!(mine["mailboxes"][0]["email"], "team@example.com");
    assert_eq!(mine["mailboxes"][0]["sendAs"], true);
    let theirs = me(&app, &owner).unwrap();
    assert!(theirs["folders"].as_array().unwrap().iter().all(|f| f["id"] != mine["folders"][0]["id"]));
    // Deleting in it is audited under the person who did it.
    assert!(super::delegated_mailbox(&app, &user, &h, "", &Method::POST, "/delete").unwrap().is_some());
    let log = app.store.audit_search(&crate::audit::Filter { action: "delegate.delete".into(), ..Default::default() }).unwrap();
    assert_eq!((log[0].actor.as_str(), log[0].detail.as_str()), (user.email.as_str(), "team@example.com"));
}

/// Full access and send-as to a mailbox: its addresses, not those its owner
/// may write from in turn, and never the owner's own S/MIME key.
#[tokio::test]
async fn an_opened_mailbox_lends_only_itself() {
    use base64::Engine;
    let dir = std::env::temp_dir().join(format!("ondura-opened-{}", uuid::Uuid::new_v4().simple()));
    let (app, boss) = App::test_in(dir.clone());
    let mia = app.store.create_user("mia@example.com", "Mia", "pw", "user").unwrap();
    let board = app.store.create_user("board@example.com", "Board", "pw", "shared").unwrap();
    app.store.add_alias("chef@example.com", boss.id).unwrap();
    // Mia opens the boss's mailbox; the boss writes as the board.
    app.store.grant(boss.id, mia.id, true, true).unwrap();
    app.store.grant(board.id, boss.id, true, true).unwrap();
    let b64 = |d: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(d);
    super::smime_api::import(&app, &boss, &body(serde_json::json!({ "data": b64(crate::smime::testdata::p12_legacy()), "password": "geheim" }))).unwrap();
    let to = |from: &str, more: serde_json::Value| {
        let mut v = serde_json::json!({ "to": "mia@example.com", "subject": "x", "text": "y", "from": from });
        v.as_object_mut().unwrap().extend(more.as_object().cloned().unwrap());
        body(v)
    };
    let none = || serde_json::json!({});
    let mine = me_opened(&app, &boss, &mia).unwrap();
    assert_eq!(mine["addresses"], serde_json::json!(["niklas@example.com", "chef@example.com"]));
    assert_eq!((mine["mailboxes"].as_array().unwrap().len(), mine["smime"]["sign"].as_bool()), (0, Some(false)));
    assert!(mail_api::send_opened(&app, &boss, &mia, &to("board@example.com", none())).await.is_err());
    mail_api::send_opened(&app, &boss, &mia, &to("chef@example.com", none())).await.unwrap();
    mail_api::send_opened(&app, &boss, &mia, &to("", none())).await.unwrap();
    assert!(mail_api::send_opened(&app, &boss, &mia, &to("", serde_json::json!({ "sign": true }))).await.is_err());
    mail_api::send(&app, &boss, &to("", serde_json::json!({ "sign": true }))).await.unwrap();
    // A finished message can't be slipped into one that is sent later.
    let raw = b64(b"From: board@example.com\r\nTo: mia@example.com\r\nSubject: slipped\r\n\r\nx".to_vec());
    let r = mail_api::send_opened(&app, &boss, &mia, &to("", serde_json::json!({ "sendAt": crate::store::now() + 3600, "native": { "mime": raw } }))).await.unwrap();
    let kept = app.store.claim_scheduled_mail(boss.id, r["scheduled"].as_i64().unwrap(), false).unwrap().unwrap();
    assert!(!kept.contains("native") && kept.contains("mia@example.com"), "{kept}");
    // Saving a draft doesn't write over a message.
    let inbox = app.store.folder_by_role(mia.id, "inbox").unwrap().unwrap();
    let got = app.store.items(inbox.id, 0, 1).unwrap()[0].clone();
    let before = app.store.mime(got.id).unwrap();
    let d = mail_api::draft(&app, &mia, &body(serde_json::json!({ "id": got.id, "to": "", "subject": "gone", "text": "" }))).unwrap()["id"].as_i64().unwrap();
    assert!(d != got.id && app.store.mime(got.id).unwrap() == before);
    assert_eq!(mail_api::draft(&app, &mia, &body(serde_json::json!({ "id": d, "to": "", "subject": "again", "text": "" }))).unwrap()["id"], d);
    // Nothing planned goes out for an account that was disabled.
    let count = || app.store.items(inbox.id, 0, 50).unwrap().len();
    let n = count();
    mail_api::send(&app, &boss, &to("", serde_json::json!({ "sendAt": crate::store::now() + 3600 }))).await.unwrap();
    app.store.db().execute("UPDATE scheduled_mail SET send_at = 1", crate::db::params![]).unwrap();
    app.store.update_user(boss.id, None, None, None, Some(false)).unwrap();
    mail_api::send_due(&app).await;
    assert_eq!((count(), app.store.scheduled_mail(boss.id).unwrap().len()), (n, 0));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn plans_follow_library_roles() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let eva = app.store.create_user("eva@example.com", "Eva", "pw", "user").unwrap();
    let lib = app.store.create_library(user.id, "Team").unwrap();
    let mine = app.store.ensure_personal_drive(user.id).unwrap();
    app.store.set_drive_member(lib, anna.id, crate::cloud::Role::Viewer).unwrap();
    let id = plan_api::create(&app, &user, &body(serde_json::json!({ "drive": lib, "name": "Launch", "bucket": "To do" }))).unwrap()["id"].as_i64().unwrap();
    let board = plan_api::get(&app, &user, &format!("id={id}")).unwrap();
    let bucket = board["buckets"][0]["id"].as_i64().unwrap();
    let card = |assignees: Vec<i64>| body(serde_json::json!({ "card": { "planId": id, "bucketId": bucket, "title": "Write post", "assignees": assignees } }));
    // Only members can be assigned; a new assignee gets a notice.
    assert!(plan_api::save_card(&app, &user, &card(vec![eva.id])).is_err());
    // Whoever left the library drops out when the card is saved again.
    app.store.set_drive_member(lib, eva.id, crate::cloud::Role::Editor).unwrap();
    let mut left = plan_api::save_card(&app, &user, &card(vec![eva.id, user.id])).unwrap()["card"].clone();
    app.store.remove_drive_member(lib, eva.id).unwrap();
    left["title"] = "Post".into();
    let left = plan_api::save_card(&app, &user, &body(serde_json::json!({ "card": left }))).unwrap()["card"].clone();
    assert_eq!(left["assignees"], serde_json::json!([user.id]));
    plan_api::delete_card(&app, &user, &body(serde_json::json!({ "id": left["id"] }))).unwrap();
    let saved = plan_api::save_card(&app, &user, &card(vec![anna.id])).unwrap();
    assert_eq!(app.store.activities(anna.id, 5).unwrap()[0].kind, "plan_assigned");
    // Viewers read but can't change; outsiders see nothing.
    let theirs = plan_api::get(&app, &anna, &format!("id={id}")).unwrap();
    assert_eq!(theirs["canWrite"], false);
    assert_eq!(plan_api::list(&app, &anna).unwrap()["assigned"][0]["plan"], "Launch");
    assert!(plan_api::save_card(&app, &anna, &card(vec![])).is_err());
    assert!(plan_api::delete(&app, &anna, &body(serde_json::json!({ "id": id }))).is_err());
    assert!(plan_api::get(&app, &eva, &format!("id={id}")).is_err());
    // Personal drives have no plans.
    assert!(plan_api::create(&app, &user, &body(serde_json::json!({ "drive": mine, "name": "X" }))).is_err());
    let cid = saved["card"]["id"].as_i64().unwrap();
    // Viewers comment (the assignee is the commenter here, so the creator is told);
    // only editors attach, and only files of the plan's library.
    let c = plan_api::add_comment(&app, &anna, &body(serde_json::json!({ "id": cid, "body": "Draft is ready" }))).unwrap()["id"].as_i64().unwrap();
    assert_eq!(app.store.activities(user.id, 5).unwrap()[0].kind, "plan_comment");
    assert!(plan_api::delete_comment(&app, &eva, &body(serde_json::json!({ "id": c }))).is_err());
    let file = app.store.create_drive_file(lib, None, "brief.pdf", 3, "application/pdf", user.id).unwrap();
    let elsewhere = app.store.create_drive_file(mine, None, "private.pdf", 3, "application/pdf", user.id).unwrap();
    assert!(plan_api::attach(&app, &anna, &body(serde_json::json!({ "id": cid, "item": file }))).is_err());
    assert!(plan_api::attach(&app, &user, &body(serde_json::json!({ "id": cid, "item": elsewhere }))).is_err());
    assert!(plan_api::attach(&app, &user, &body(serde_json::json!({ "id": cid, "url": "javascript:alert(1)" }))).is_err());
    plan_api::attach(&app, &user, &body(serde_json::json!({ "id": cid, "item": file }))).unwrap();
    plan_api::attach(&app, &user, &body(serde_json::json!({ "id": cid, "url": "https://example.com/spec", "name": "Spec" }))).unwrap();
    let d = plan_api::card_detail(&app, &anna, &format!("id={cid}")).unwrap();
    assert_eq!((d["comments"].as_array().unwrap().len(), d["attachments"].as_array().unwrap().len()), (1, 2));
    assert_eq!(plan_api::get(&app, &user, &format!("id={id}")).unwrap()["counts"][cid.to_string()]["attachments"], 2);
    plan_api::delete_comment(&app, &anna, &body(serde_json::json!({ "id": c }))).unwrap();
    plan_api::move_card(&app, &user, &body(serde_json::json!({ "id": cid, "bucket": bucket, "index": 0 }))).unwrap();
    plan_api::delete(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    assert!(plan_api::list(&app, &user).unwrap()["plans"].as_array().unwrap().is_empty());
}

#[test]
fn focused_view_and_quick_step_folders() {
    let (app, user) = App::test();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let raw = b"From: news@shop.de\r\nList-Id: <n.shop.de>\r\nSubject: Sale\r\n\r\nx\r\n";
    let id = app.store.insert_mail(crate::store::NewMail { user_id: user.id, folder_id: inbox.id, mime: raw, flags: 0, received: 1, writer: "t" }).unwrap();
    app.store.classify_delivered(user.id, id, raw, false).unwrap();
    let other = mail_api::messages(&app, &user, &format!("folder={}&view=other", inbox.id)).unwrap();
    assert_eq!((other["messages"].as_array().unwrap().len(), other["otherUnread"].as_i64()), (1, Some(1)));
    assert!(mail_api::messages(&app, &user, &format!("folder={}&view=focused", inbox.id)).unwrap()["messages"].as_array().unwrap().is_empty());
    settings_api::focused_move(&app, &user, &body(serde_json::json!({ "ids": [id], "other": false, "always": true }))).unwrap();
    assert_eq!(settings_api::focused_senders(&app, &user).unwrap()["senders"][0]["sender"], "news@shop.de");
    // A Quick Step can only move into the account's own folders.
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let theirs = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    assert!(settings_api::save_quick_step(&app, &user, &body(serde_json::json!({ "name": "X", "actions": [{ "type": "move", "folder": theirs.id }] }))).is_err());
    settings_api::save_quick_step(&app, &user, &body(serde_json::json!({ "name": "X", "actions": [{ "type": "move", "folder": inbox.id }, { "type": "flag" }] }))).unwrap();
    assert_eq!(settings_api::quick_steps(&app, &user).unwrap()["steps"][0]["actions"][0]["folder"], inbox.id);
}

#[test]
fn stored_files_never_run_script() {
    let dir = std::env::temp_dir().join(format!("ondura-dl-{}", uuid::Uuid::new_v4().simple()));
    let (app, user) = App::test_in(dir.clone());
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let up = |name: &str, ct: &str, data: &'static [u8]| {
        let mut h = axum::http::HeaderMap::new();
        h.insert(axum::http::header::CONTENT_TYPE, ct.parse().unwrap());
        let r = drive_api::upload(&app, &user, &format!("drive={drive}&name={name}"), &h, &Bytes::from_static(data));
        assert!(r.status().is_success(), "{}", r.status());
        app.store.child_by_name(drive, None, name).unwrap().unwrap().id
    };
    let html = up("x.html", "text/html", b"<script>alert(1)</script>");
    let svg = up("x.svg", "image/svg+xml", b"<svg onload=alert(1)/>");
    let png = up("x.png", "image/png", b"\x89PNG\r\n\x1a\n");
    let pdf = up("x.pdf", "application/pdf", b"%PDF-1.4");
    let get = |id: i64| drive_api::download(&app, &user, &id.to_string());
    for id in [html, svg] {
        let r = get(id);
        assert!(r.headers()["content-disposition"].to_str().unwrap().starts_with("attachment"));
        assert!(r.headers()["content-security-policy"].to_str().unwrap().starts_with("sandbox"));
    }
    let r = get(png);
    assert!(r.headers()["content-disposition"].to_str().unwrap().starts_with("inline"));
    assert!(r.headers()["content-security-policy"].to_str().unwrap().starts_with("sandbox"));
    let r = get(pdf);
    assert!(r.headers()["content-disposition"].to_str().unwrap().starts_with("inline"));
    assert!(!r.headers()["content-security-policy"].to_str().unwrap().contains("script-src"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn contact_photos_are_checked() {
    let (app, user) = App::test();
    let ok = contacts_api::save(&app, &user, &body(serde_json::json!({ "contact": { "display_name": "A", "picture": "/9j/4AAQSkZJRg==" } })));
    assert!(ok.is_ok());
    let bad = contacts_api::save(&app, &user, &body(serde_json::json!({ "contact": { "display_name": "B", "picture": "<script>" } })));
    assert!(bad.is_err());
    let big = contacts_api::save(&app, &user, &body(serde_json::json!({ "contact": { "display_name": "C", "picture": "A".repeat(400_001) } })));
    assert!(big.is_err());
}

#[tokio::test]
async fn undo_send_holds_the_message_briefly() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let mail = |subject: &str, draft: Option<i64>| body(serde_json::json!({ "to": "anna@example.com", "subject": subject, "text": "Hallo", "hold": 1, "draftId": draft }));
    // Taken back in time: it becomes a draft again (only one) and never goes out.
    let d = mail_api::draft(&app, &user, &body(serde_json::json!({ "to": "anna@example.com", "subject": "Oops", "text": "x" }))).unwrap()["id"].as_i64().unwrap();
    let r = mail_api::send(&app, &user, &mail("Oops", Some(d))).await.unwrap();
    let held = r["held"].as_i64().unwrap();
    let c = mail_api::cancel_scheduled(&app, &user, &body(serde_json::json!({ "id": held }))).unwrap();
    assert!(c["draft"].as_i64().is_some());
    let drafts = app.store.folder_by_role(user.id, "drafts").unwrap().unwrap();
    assert_eq!(app.store.items(drafts.id, 0, 10).unwrap().iter().filter(|i| i.subject == "Oops").count(), 1);
    // Left alone, it is sent once the time is up.
    mail_api::send(&app, &user, &mail("Gone", None)).await.unwrap();
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    let has = |s: &str| app.store.items(inbox.id, 0, 10).unwrap().iter().any(|i| i.subject == s);
    assert!(!has("Gone"));
    for _ in 0..60 {
        if has("Gone") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(has("Gone") && !has("Oops"));
    assert!(mail_api::scheduled(&app, &user).unwrap()["items"].as_array().unwrap().is_empty());
    // The setting is limited to 30 seconds.
    assert!(super::settings_api::save(&app, &user, &body(serde_json::json!({ "undoSend": 60 }))).is_err());
    super::settings_api::save(&app, &user, &body(serde_json::json!({ "undoSend": 10 }))).unwrap();
    assert_eq!(me(&app, &user).unwrap()["undoSend"], 10);
}

#[tokio::test]
async fn signatures_per_address_with_pictures() {
    use super::settings_api as st;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let png = b"\x89PNG\r\n\x1a\n0000000000".to_vec();
    let token = app.store.add_image(user.id, &png).unwrap();
    let sig = format!("<b>Niklas</b><img src=\"/mail/api/image/{token}\" onerror=\"x()\"><script>x()</script>");
    st::save_signature(&app, &user, &body(serde_json::json!({ "address": "", "html": sig }))).unwrap();
    assert!(st::save_signature(&app, &user, &body(serde_json::json!({ "address": "anna@example.com", "html": "x" }))).is_err());
    st::save_signature(&app, &user, &body(serde_json::json!({ "address": user.email.to_uppercase(), "html": "<i>Work</i>" }))).unwrap();
    let m = me(&app, &user).unwrap();
    assert_eq!(m["signatures"][""], format!("<b>Niklas</b><img src=\"/mail/api/image/{token}\">"));
    assert_eq!(m["signatures"][user.email.as_str()], "<i>Work</i>");
    // A picture a signature uses is kept.
    app.store.db().execute("UPDATE user_images SET created = 0", crate::db::params![]).unwrap();
    assert_eq!(app.store.purge_unused_images(60).unwrap(), 0);
    // Sent, the picture travels with the message.
    let html = m["signatures"][""].as_str().unwrap().to_string();
    mail_api::send(&app, &user, &body(serde_json::json!({ "to": "anna@example.com", "subject": "Sig", "text": "Niklas", "html": html }))).await.unwrap();
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    let mut raw = None;
    for _ in 0..50 {
        if let Some(i) = app.store.items(inbox.id, 0, 10).unwrap().into_iter().find(|i| i.subject == "Sig") {
            raw = app.store.mime(i.id).unwrap();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let raw = String::from_utf8_lossy(&raw.unwrap()).to_string();
    assert!(raw.contains("Content-ID: <img1.") && !raw.contains("/mail/api/image/"));
    // An empty signature removes it.
    st::save_signature(&app, &user, &body(serde_json::json!({ "address": "", "html": "  " }))).unwrap();
    assert!(me(&app, &user).unwrap()["signatures"].get("").is_none());
}

#[test]
fn notes_have_sections_and_attachments() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let r = pim_api::save_note(&app, &user, &body(serde_json::json!({ "note": { "subject": "Messe", "body": "x", "notebook": " Marketing ", "section": " 2027 " } }))).unwrap();
    let id = r["id"].as_i64().unwrap();
    let n = &pim_api::notes(&app, &user).unwrap()["notes"][0];
    assert_eq!((n["notebook"].as_str(), n["section"].as_str()), (Some("Marketing"), Some("2027")));
    // A section needs a notebook.
    let r2 = pim_api::save_note(&app, &user, &body(serde_json::json!({ "note": { "subject": "Lose", "section": "x" } }))).unwrap();
    assert_eq!(app.store.item(r2["id"].as_i64().unwrap()).unwrap().unwrap().note().unwrap().section, "");

    // Uploads go to Files/Notes and are attached; a second file of the same
    // name gets a new name.
    let headers = axum::http::HeaderMap::new();
    let a = pim_api::upload_note_file(&app, &user, &format!("id={id}&name=plan.pdf"), &headers, &Bytes::from_static(b"%PDF-1.4")).unwrap();
    let b = pim_api::upload_note_file(&app, &user, &format!("id={id}&name=plan.pdf"), &headers, &Bytes::from_static(b"%PDF-1.4")).unwrap();
    assert_eq!((a["name"].as_str(), b["name"].as_str()), (Some("plan.pdf"), Some("plan (2).pdf")));
    let note = app.store.item(id).unwrap().unwrap().note().unwrap();
    assert_eq!(note.attachments.len(), 2);
    // Someone else can't upload to the note.
    assert!(pim_api::upload_note_file(&app, &anna, &format!("id={id}&name=x.txt"), &headers, &Bytes::from_static(b"x")).is_err());
    // Saving keeps only items the account can open, with the drive's names.
    let anna_drive = app.store.ensure_personal_drive(anna.id).unwrap();
    let foreign = app.store.create_drive_file(anna_drive, None, "secret.txt", 1, "text/plain", anna.id).unwrap();
    let mut atts = serde_json::to_value(&note.attachments).unwrap();
    atts[0]["name"] = "renamed".into();
    atts.as_array_mut().unwrap().push(serde_json::json!({ "item": foreign, "name": "secret.txt" }));
    pim_api::save_note(&app, &user, &body(serde_json::json!({ "id": id, "note": { "subject": "Messe", "notebook": "Marketing", "attachments": atts } }))).unwrap();
    let note = app.store.item(id).unwrap().unwrap().note().unwrap();
    assert_eq!(note.attachments.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["plan.pdf", "plan (2).pdf"]);
}

#[test]
fn shared_mailbox_signature_reaches_its_senders() {
    let (app, user) = App::test();
    let shared = app.store.create_user("vertrieb@example.com", "Vertrieb", "pw", "shared").unwrap();
    app.store.set_signature(shared.id, "", "<b>Ihr Vertriebsteam</b><script>x</script>").unwrap();
    assert!(me(&app, &user).unwrap()["mailboxSignatures"].as_object().unwrap().is_empty());
    app.store.grant(shared.id, user.id, true, true).unwrap();
    assert_eq!(me(&app, &user).unwrap()["mailboxSignatures"]["vertrieb@example.com"], "<b>Ihr Vertriebsteam</b>");

    // People who send from it may change it; others may not.
    use super::settings_api as st;
    let list = st::mailbox_signatures(&app, &user).unwrap();
    assert_eq!(list["mailboxes"][0]["html"], "<b>Ihr Vertriebsteam</b>");
    st::save_mailbox_signature(&app, &user, &body(serde_json::json!({ "id": shared.id, "html": "<i>Vertrieb</i><img src=x onerror=y>" }))).unwrap();
    assert_eq!(app.store.signatures(shared.id).unwrap()[""], "<i>Vertrieb</i><img>");
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    app.store.grant(shared.id, anna.id, true, false).unwrap();
    assert!(st::mailbox_signatures(&app, &anna).unwrap()["mailboxes"].as_array().unwrap().is_empty());
    assert!(st::save_mailbox_signature(&app, &anna, &body(serde_json::json!({ "id": shared.id, "html": "x" }))).is_err());
}

#[test]
fn library_views_personal_and_shared() {
    use crate::cloud::Role;
    let (app, owner) = App::test();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let eve = app.store.create_user("eve@example.com", "Eve", "pw", "user").unwrap();
    let lib = app.store.create_library(owner.id, "Team").unwrap();
    app.store.set_drive_member(lib, bob.id, Role::Editor).unwrap();
    let save = |u: &crate::store::User, v: serde_json::Value| drive_api::save_view(&app, u, &body(v));
    // The owner shares a default view; Bob keeps one for himself.
    let shared = save(&owner, serde_json::json!({ "drive": lib, "name": "Offene", "shared": true, "isDefault": true, "spec": { "sort": "modified", "filter": "3:Offen", "grid": true } })).unwrap()["id"].as_i64().unwrap();
    let mine = save(&bob, serde_json::json!({ "drive": lib, "name": "Meine", "spec": { "sort": "size", "descending": true } })).unwrap()["id"].as_i64().unwrap();
    assert!(save(&bob, serde_json::json!({ "drive": lib, "name": "Für alle", "shared": true })).is_err());
    assert!(save(&bob, serde_json::json!({ "drive": lib, "name": "Bad", "spec": { "sort": "x" } })).is_err());
    let names = |u: &crate::store::User| drive_api::views(&app, u, &format!("drive={lib}")).unwrap()["views"].as_array().unwrap().iter().map(|v| v["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(names(&bob), ["Offene", "Meine"]);
    assert_eq!(names(&owner), ["Offene"]);
    assert!(drive_api::views(&app, &eve, &format!("drive={lib}")).is_err());
    let v = &drive_api::views(&app, &bob, &format!("drive={lib}")).unwrap()["views"][0];
    assert_eq!((v["isDefault"].as_bool(), v["spec"]["grid"].as_bool()), (Some(true), Some(true)));
    // Only the owner changes the shared view; only Bob his own.
    assert!(drive_api::delete_view(&app, &bob, &body(serde_json::json!({ "id": shared }))).is_err());
    assert!(drive_api::delete_view(&app, &owner, &body(serde_json::json!({ "id": mine }))).is_err());
    save(&bob, serde_json::json!({ "id": mine, "drive": lib, "name": "Meine Dateien" })).unwrap();
    drive_api::delete_view(&app, &owner, &body(serde_json::json!({ "id": shared }))).unwrap();
    assert_eq!(names(&bob), ["Meine Dateien"]);
}

#[tokio::test]
async fn mail_merge_personalises_each_message() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna Becker", "pw", "user").unwrap();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    super::contacts_api::save(&app, &user, &body(serde_json::json!({ "contact": { "first_name": "Annie", "last_name": "Becker", "company": "Becker & Söhne", "emails": ["anna@example.com"] } }))).unwrap();
    let req = |extra: serde_json::Value| {
        let mut v = serde_json::json!({ "to": "anna@example.com, Bob <bob@example.com>, anna@example.com", "subject": "Angebot für {{Firma}}", "text": "Hallo {{Vorname}},\nanbei.", "html": "<p>Hallo {{Vorname}} – {{Firma}}</p>" });
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        body(v)
    };
    // Preview for one recipient.
    let p = mail_api::merge(&app, &user, &req(serde_json::json!({ "preview": "anna@example.com" }))).unwrap();
    assert_eq!((p["subject"].as_str(), p["count"].as_i64()), (Some("Angebot für Becker & Söhne"), Some(2)));
    assert_eq!(p["html"], "<p>Hallo Annie – Becker &amp; Söhne</p>");
    assert!(mail_api::merge(&app, &user, &req(serde_json::json!({ "cc": "x@example.com" }))).is_err());
    // Sending: one message each, through the queue.
    let r = mail_api::merge(&app, &user, &req(serde_json::json!({}))).unwrap();
    assert_eq!(r["count"], 2);
    let sched = mail_api::scheduled(&app, &user).unwrap();
    assert_eq!(sched["items"].as_array().unwrap().len(), 2);
    app.store.db().execute("UPDATE scheduled_mail SET send_at = 0", crate::db::params![]).unwrap();
    mail_api::send_due(&app).await;
    let first = |u: &crate::store::User| {
        let inbox = app.store.folder_by_role(u.id, "inbox").unwrap().unwrap();
        app.store.items(inbox.id, 0, 10).unwrap().into_iter().map(|i| i.subject).collect::<Vec<_>>()
    };
    for _ in 0..50 {
        if first(&anna).len() == 1 && first(&bob).len() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(first(&anna), ["Angebot für Becker & Söhne"]);
    assert_eq!(first(&bob), ["Angebot für"]);
    let inbox = app.store.folder_by_role(bob.id, "inbox").unwrap().unwrap();
    let raw = app.store.mime(app.store.items(inbox.id, 0, 1).unwrap()[0].id).unwrap().unwrap();
    let (text, _) = crate::mime::bodies(&raw);
    assert!(text.unwrap_or_default().starts_with("Hallo Bob,"));
    assert!(!String::from_utf8_lossy(&raw).contains("anna@example.com"));
    // A test goes to the sender only.
    mail_api::merge(&app, &user, &req(serde_json::json!({ "test": true }))).unwrap();
    let s = mail_api::scheduled(&app, &user).unwrap();
    assert!(s["items"][0]["subject"].as_str().unwrap().starts_with("[Test] "));
}

#[tokio::test]
async fn mail_merge_with_files_has_an_end() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let with = |size: usize| {
        let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, vec![b'x'; size]);
        body(serde_json::json!({ "to": "anna@example.com, bob@example.com", "subject": "Angebot", "text": "Hallo {{Vorname}}", "attachments": [{ "name": "a.txt", "type": "text/plain", "data": data }] }))
    };
    let waiting = || mail_api::scheduled(&app, &user).unwrap()["items"].as_array().unwrap().len();
    // Too much for everybody together: nobody gets anything.
    let refused = mail_api::merge(&app, &user, &with(400_000)).unwrap_err();
    assert!(refused.0 == axum::http::StatusCode::BAD_REQUEST && refused.1.starts_with("The messages of this mail merge are too large together"), "{refused:?}");
    assert_eq!(waiting(), 0);
    // The file goes to everyone.
    mail_api::merge(&app, &user, &with(5_000)).unwrap();
    assert_eq!(waiting(), 2);
    app.store.db().execute("UPDATE scheduled_mail SET send_at = 0", crate::db::params![]).unwrap();
    mail_api::send_due(&app).await;
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    for _ in 0..100 {
        if !app.store.items(inbox.id, 0, 1).unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let raw = app.store.mime(app.store.items(inbox.id, 0, 1).unwrap()[0].id).unwrap().unwrap();
    assert_eq!(crate::mime::bodies(&raw).0.unwrap().trim(), "Hallo Anna");
    let files = crate::mime::attachments(&raw);
    assert_eq!(files.iter().map(|a| (a.name.as_str(), a.size)).collect::<Vec<_>>(), [("a.txt", 5_000)]);
}

/// A mistyped address shares nothing with whoever takes the mail nobody
/// else gets (a catch-all alias).
#[tokio::test]
async fn sharing_needs_the_address_of_an_account() {
    use super::site_api as sa;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let boss = app.store.create_user("boss@example.com", "Boss", "pw", "user").unwrap();
    app.store.add_alias("@example.com", boss.id).unwrap();
    app.store.add_alias("a.meier@example.com", anna.id).unwrap();
    let site = sa::save(&app, &user, &body(serde_json::json!({ "name": "Team" }))).unwrap()["id"].as_i64().unwrap();
    for wrong in ["ana@example.com", "anna+x@example.com"] {
        assert!(sa::set_member(&app, &user, &body(serde_json::json!({ "site": site, "email": wrong, "role": "viewer" }))).is_err());
        assert!(calendar_api::share(&app, &user, &body(serde_json::json!({ "email": wrong, "level": "read" }))).is_err());
        let _ = pim_api::save_task(&app, &user, &body(serde_json::json!({ "task": { "subject": "Secret", "assignedTo": wrong } })));
    }
    for u in [&anna, &boss] {
        assert!(app.store.site_role(site, u.id).unwrap().is_none() && calendar_api::shares(&app, u).unwrap()["received"].as_array().unwrap().is_empty());
        let tasks = app.store.folder_by_role(u.id, "tasks").unwrap().unwrap();
        assert!(app.store.items(tasks.id, 0, 10).unwrap().is_empty());
    }
    // An alias is Anna's own address.
    sa::set_member(&app, &user, &body(serde_json::json!({ "site": site, "email": "a.meier@example.com", "role": "viewer" }))).unwrap();
    calendar_api::share(&app, &user, &body(serde_json::json!({ "email": "a.meier@example.com", "level": "read" }))).unwrap();
    assert!(app.store.site_role(site, anna.id).unwrap().is_some() && !calendar_api::shares(&app, &anna).unwrap()["received"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn sites_with_libraries_and_lists() {
    use super::site_api as sa;
    let (app, owner) = App::test();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let eve = app.store.create_user("eve@example.com", "Eve", "pw", "user").unwrap();
    let site = sa::save(&app, &owner, &body(serde_json::json!({ "name": "Marketing", "description": "Kampagnen & Messen" }))).unwrap()["id"].as_i64().unwrap();
    sa::set_member(&app, &owner, &body(serde_json::json!({ "site": site, "email": "bob@example.com", "role": "editor" }))).unwrap();
    sa::set_member(&app, &owner, &body(serde_json::json!({ "site": site, "email": "eve@example.com", "role": "viewer" }))).unwrap();
    assert!(sa::set_member(&app, &bob, &body(serde_json::json!({ "site": site, "email": "eve@example.com", "role": "owner" }))).is_err());
    // A new library in the site is open to its members.
    let lib = sa::add_library(&app, &owner, &body(serde_json::json!({ "site": site, "name": "Kampagnen" }))).unwrap()["drive"].as_i64().unwrap();
    assert_eq!(app.store.role_in_drive(bob.id, lib).unwrap(), Some(crate::cloud::Role::Editor));
    let g = sa::get(&app, &eve, &format!("id={site}")).unwrap();
    assert_eq!((g["libraries"][0]["name"].as_str(), g["role"].as_str()), (Some("Kampagnen"), Some("viewer")));
    assert_eq!(sa::list(&app, &bob).unwrap()["sites"][0]["name"], "Marketing");
    // A list: owners define it, editors fill it, viewers read.
    let cols = serde_json::json!([{ "name": "Status", "kind": "choice", "choices": ["Geplant", "Läuft"] }, { "name": "Budget", "kind": "number" }]);
    let list = sa::save_list(&app, &owner, &body(serde_json::json!({ "site": site, "name": "Kampagnen 2027", "columns": cols }))).unwrap()["id"].as_i64().unwrap();
    assert!(sa::save_list(&app, &bob, &body(serde_json::json!({ "site": site, "name": "X" }))).is_err());
    let item = sa::save_item(&app, &bob, &body(serde_json::json!({ "list": list, "title": "Frühjahr", "values": { "c1": "Geplant", "c2": "12000" } }))).unwrap()["id"].as_i64().unwrap();
    assert!(sa::save_item(&app, &eve, &body(serde_json::json!({ "list": list, "title": "Nope" }))).is_err());
    assert!(sa::save_item(&app, &bob, &body(serde_json::json!({ "list": list, "title": "Bad", "values": { "c1": "Vielleicht" } }))).is_err());
    let l = sa::get_list(&app, &eve, &format!("id={list}")).unwrap();
    assert_eq!(l["items"][0]["values"]["c2"], 12000.0);
    assert_eq!(l["items"][0]["createdBy"], "Bob");
    sa::save_item(&app, &bob, &body(serde_json::json!({ "list": list, "id": item, "title": "Frühjahr", "values": { "c1": "Läuft" } }))).unwrap();
    let l = sa::get_list(&app, &bob, &format!("id={list}")).unwrap();
    assert_eq!((l["items"][0]["values"]["c1"].as_str(), l["items"][0]["values"].get("c2")), (Some("Läuft"), None));
    // History records who changed what; saving without a change adds nothing.
    sa::save_item(&app, &bob, &body(serde_json::json!({ "list": list, "id": item, "title": "Frühjahr", "values": { "c1": "Läuft" } }))).unwrap();
    let it = sa::get_item(&app, &eve, &format!("id={item}")).unwrap();
    let h = it["history"].as_array().unwrap();
    assert_eq!((h.len(), h[1]["created"].as_bool()), (2, Some(true)));
    assert_eq!(h[0]["changes"], serde_json::json!([{ "field": "Status", "from": "Geplant", "to": "Läuft" }, { "field": "Budget", "from": 12000.0, "to": null }]));
    // Comments: viewers may comment; earlier commenters are told; only the author or an owner deletes.
    sa::add_comment(&app, &eve, &body(serde_json::json!({ "item": item, "body": "Wer bucht den Stand?" }))).unwrap();
    let c = sa::add_comment(&app, &bob, &body(serde_json::json!({ "item": item, "body": "Mache ich." }))).unwrap();
    let eve_comment = c["comments"][0]["id"].as_i64().unwrap();
    assert_eq!(c["comments"].as_array().unwrap().len(), 2);
    assert!(app.store.activities(eve.id, 10).unwrap().iter().any(|a| a.kind == "list_comment"));
    assert!(sa::add_comment(&app, &eve, &body(serde_json::json!({ "item": item, "body": "  " }))).is_err());
    assert!(sa::delete_comment(&app, &bob, &body(serde_json::json!({ "id": eve_comment }))).is_err());
    sa::delete_comment(&app, &owner, &body(serde_json::json!({ "id": eve_comment }))).unwrap();
    assert_eq!(sa::get_list(&app, &bob, &format!("id={list}")).unwrap()["items"][0]["comments"], 1);
    // Outsiders see nothing.
    let mallory = app.store.create_user("m@example.com", "M", "pw", "user").unwrap();
    assert!(sa::get(&app, &mallory, &format!("id={site}")).is_err());
    assert!(sa::get_list(&app, &mallory, &format!("id={list}")).is_err());
    assert!(sa::delete_item(&app, &mallory, &body(serde_json::json!({ "id": item }))).is_err());
    sa::delete_item(&app, &bob, &body(serde_json::json!({ "id": item }))).unwrap();
    // Views: everyone saves personal ones; only owners share and set the default.
    let spec = serde_json::json!({ "sort": "c2", "descending": true, "filter": "c1:Läuft", "group": "c1", "columns": ["c2", "nope"] });
    let mine = sa::save_view(&app, &eve, &body(serde_json::json!({ "list": list, "name": "Meine", "spec": spec }))).unwrap()["id"].as_i64().unwrap();
    assert!(sa::save_view(&app, &eve, &body(serde_json::json!({ "list": list, "name": "Alle", "shared": true }))).is_err());
    assert!(sa::save_view(&app, &eve, &body(serde_json::json!({ "list": list, "name": "X", "spec": { "sort": "c99" } }))).is_err());
    sa::save_view(&app, &owner, &body(serde_json::json!({ "list": list, "name": "Standard", "shared": true, "isDefault": true }))).unwrap();
    let l = sa::get_list(&app, &eve, &format!("id={list}")).unwrap();
    let views = l["views"].as_array().unwrap();
    assert_eq!((views.len(), views[0]["isDefault"].as_bool(), views[1]["spec"]["columns"].clone()), (2, Some(true), serde_json::json!(["c2"])));
    assert_eq!(sa::get_list(&app, &bob, &format!("id={list}")).unwrap()["views"].as_array().unwrap().len(), 1);
    assert!(sa::delete_view(&app, &bob, &body(serde_json::json!({ "id": mine }))).is_err());
    sa::delete_view(&app, &eve, &body(serde_json::json!({ "id": mine }))).unwrap();
    // Calendar: editors add events, viewers see them; upcoming ones show on the home.
    let t0 = crate::store::now() + 86_400;
    let ev = sa::save_event(&app, &bob, &body(serde_json::json!({ "site": site, "title": "Kickoff", "location": "Raum 1", "start": t0, "end": t0 + 3600 }))).await.unwrap()["id"].as_i64().unwrap();
    assert!(sa::save_event(&app, &eve, &body(serde_json::json!({ "site": site, "title": "X", "start": t0, "end": t0 + 60 }))).await.is_err());
    assert!(sa::save_event(&app, &bob, &body(serde_json::json!({ "site": site, "title": "Backwards", "start": t0, "end": t0 - 60 }))).await.is_err());
    let r = sa::events(&app, &eve, &format!("site={site}&from={}&to={}", t0 - 10, t0 + 10)).unwrap();
    assert_eq!((r["events"][0]["title"].as_str(), r["canEdit"].as_bool()), (Some("Kickoff"), Some(false)));
    assert_eq!(sa::events(&app, &eve, &format!("site={site}&from={}&to={}", t0 + 3600, t0 + 7200)).unwrap()["events"].as_array().unwrap().len(), 0);
    assert_eq!(sa::get(&app, &eve, &format!("id={site}")).unwrap()["upcoming"][0]["location"], "Raum 1");
    assert!(sa::events(&app, &mallory, &format!("site={site}&from={}&to={}", t0 - 10, t0 + 10)).is_err());
    sa::save_event(&app, &bob, &body(serde_json::json!({ "site": site, "id": ev, "title": "Kickoff 2", "start": t0, "end": t0 + 7200, "allDay": false }))).await.unwrap();
    // Calendar apps read it through a personal link.
    let path = sa::feed(&app, &eve, &body(serde_json::json!({ "site": site }))).unwrap()["path"].as_str().unwrap().to_string();
    let token = path.rsplit('/').next().unwrap().to_string();
    let ics = |tok: &str| {
        let r = sa::feed_ics(&app, tok);
        let ok = r.status().is_success();
        let b = futures::executor::block_on(axum::body::to_bytes(r.into_body(), 1 << 20)).unwrap();
        (ok, String::from_utf8_lossy(&b).into_owned())
    };
    let (ok, text) = ics(&token);
    assert!(ok && text.contains("SUMMARY:Kickoff 2") && text.contains("UID:site-") && text.contains("X-WR-CALNAME:Marketing"), "{text}");
    assert!(!ics("0000.ics").0);
    let renewed = sa::feed(&app, &eve, &body(serde_json::json!({ "site": site, "renew": true }))).unwrap()["path"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
    assert!(!ics(&token).0 && ics(&renewed).0);
    assert!(sa::feed(&app, &mallory, &body(serde_json::json!({ "site": site }))).is_err());
    assert!(sa::delete_event(&app, &eve, &body(serde_json::json!({ "id": ev }))).await.is_err());
    sa::delete_event(&app, &bob, &body(serde_json::json!({ "id": ev }))).await.unwrap();
    // Pages: editors write, viewers read, news show on the home.
    let page = sa::save_page(&app, &bob, &body(serde_json::json!({ "site": site, "title": "Messe 2027 gebucht", "body": "# Messe\n\nWir sind **dabei**.", "news": true }))).unwrap()["id"].as_i64().unwrap();
    assert!(sa::save_page(&app, &eve, &body(serde_json::json!({ "site": site, "title": "X" }))).is_err());
    let g = sa::get(&app, &eve, &format!("id={site}")).unwrap();
    assert_eq!((g["pages"][0]["news"].as_bool(), g["pages"][0]["excerpt"].as_str()), (Some(true), Some("Wir sind dabei.")));
    let p = sa::get_page(&app, &eve, &format!("id={page}")).unwrap();
    assert_eq!((p["canEdit"].as_bool(), p["page"]["createdBy"].as_str()), (Some(false), Some("Bob")));
    assert!(sa::get_page(&app, &mallory, &format!("id={page}")).is_err());
    assert!(sa::delete_page(&app, &eve, &body(serde_json::json!({ "id": page }))).is_err());
    sa::delete_page(&app, &owner, &body(serde_json::json!({ "id": page }))).unwrap();
    sa::delete(&app, &owner, &body(serde_json::json!({ "id": site }))).unwrap();
    assert!(app.store.site_list(list).unwrap().is_none());
    assert_eq!(app.store.role_in_drive(bob.id, lib).unwrap(), Some(crate::cloud::Role::Editor));
}

#[tokio::test]
async fn smime_sign_encrypt_and_read() {
    use super::smime_api as sm;
    use base64::Engine;
    let dir = std::env::temp_dir().join(format!("ondura-smime-{}", uuid::Uuid::new_v4().simple()));
    let (app, user) = crate::app::App::test_in(dir.clone());
    let anna = app.store.create_user("anna@example.com", "Anna Becker", "pw", "user").unwrap();
    let b64 = |d: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(d);
    // Wrong password, wrong owner, then the right file.
    assert!(sm::import(&app, &user, &body(serde_json::json!({ "data": b64(crate::smime::testdata::p12_aes()), "password": "x" }))).is_err());
    let pem_anna = format!(
        "{}-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        crate::smime::cert::to_pem(&crate::smime::testdata::cert2_der()),
        b64(crate::smime::testdata::key2_der())
    );
    assert!(sm::import(&app, &user, &body(serde_json::json!({ "data": b64(pem_anna.clone().into_bytes()) }))).is_err());
    let r = sm::import(&app, &user, &body(serde_json::json!({ "data": b64(crate::smime::testdata::p12_legacy()), "password": "geheim" }))).unwrap();
    assert_eq!(r["certs"][0]["email"], "niklas@example.com");
    sm::import(&app, &anna, &body(serde_json::json!({ "data": b64(pem_anna.into_bytes()) }))).unwrap();
    // Encrypting needs a certificate for every recipient.
    let c = sm::check(&app, &user, &body(serde_json::json!({ "addresses": ["anna@example.com", "max@other.org"] }))).unwrap();
    assert_eq!(c["missing"], serde_json::json!(["max@other.org"]));
    assert!(mail_api::send(&app, &user, &body(serde_json::json!({ "to": "max@other.org", "subject": "x", "text": "y", "encrypt": true }))).await.is_err());
    mail_api::send(&app, &user, &body(serde_json::json!({ "to": "Anna <anna@example.com>", "subject": "Vertraulich", "text": "Das Angebot liegt bei 42.000 €.", "sign": true, "encrypt": true })))
        .await
        .unwrap();
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    let item = &app.store.items(inbox.id, 0, 1).unwrap()[0];
    let stored = app.store.mime(item.id).unwrap().unwrap();
    assert!(crate::smime::is_encrypted(&stored) && !String::from_utf8_lossy(&stored).contains("Angebot"));
    let m = mail_api::message(&app, &anna, &item.id.to_string(), true).unwrap();
    assert_eq!((m["smime"]["encrypted"].as_bool(), m["smime"]["signed"].as_bool(), m["smime"]["valid"].as_bool()), (Some(true), Some(true), Some(true)));
    assert!(m["text"].as_str().unwrap().contains("42.000"));
    assert_eq!(m["smime"]["signer"]["matchesFrom"], true);
    // Anna now knows Niklas' certificate; the sender reads his own copy.
    assert_eq!(app.store.smime_known(anna.id).unwrap()[0].email, "niklas@example.com");
    let sent = app.store.folder_by_role(user.id, "sentitems").unwrap().unwrap();
    let copy = &app.store.items(sent.id, 0, 1).unwrap()[0];
    assert!(mail_api::message(&app, &user, &copy.id.to_string(), true).unwrap()["text"].as_str().unwrap().contains("42.000"));
    // Nothing is learned from mail whose sender the check at delivery
    // refuted, or that lies in Junk.
    let signed = crate::smime::sign_message(b"From: niklas@example.com\r\nSubject: x\r\nContent-Type: text/plain\r\n\r\nHallo\r\n", &crate::smime::import(&crate::smime::testdata::p12_aes(), "geheim").unwrap()).unwrap();
    let fp = app.store.smime_known(anna.id).unwrap()[0].fingerprint.clone();
    let learned = |role: &str, header: String| {
        app.store.forget_smime_cert(anna.id, "niklas@example.com", &fp).unwrap();
        let folder = app.store.folder_by_role(anna.id, role).unwrap().unwrap();
        let id = app.store.insert_mail(crate::store::NewMail { user_id: anna.id, folder_id: folder.id, mime: &[header.as_bytes(), &signed].concat(), flags: 0, received: crate::store::now(), writer: "test" }).unwrap();
        assert_eq!(mail_api::message(&app, &anna, &id.to_string(), true).unwrap()["smime"]["valid"], true);
        !app.store.smime_known(anna.id).unwrap().is_empty()
    };
    assert!(!learned("inbox", format!("Authentication-Results: {}; dmarc=fail header.from=example.com\r\n", app.hostname())));
    assert!(!learned("junkemail", String::new()));
    assert!(learned("inbox", format!("Authentication-Results: {}; dmarc=pass header.from=example.com\r\n", app.hostname())));
    // Without keys (a delegate) the message stays closed.
    let closed = mail_api::message(&app, &anna, &item.id.to_string(), false).unwrap();
    assert!(closed["smime"]["problem"].as_str().unwrap().contains("Settings"));
    let _ = std::fs::remove_dir_all(dir);
}

/// An encrypted message lists who can open it: nobody may see from it who
/// else got it hidden.
#[tokio::test]
async fn hidden_recipients_of_encrypted_mail() {
    use crate::mime;
    use crate::smime::{SenderCert, testdata};
    use base64::Engine;
    let dir = std::env::temp_dir().join(format!("ondura-smime-bcc-{}", uuid::Uuid::new_v4().simple()));
    let (app, user) = crate::app::App::test_in(dir.clone());
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let b64 = |d: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(d);
    super::smime_api::import(&app, &user, &body(serde_json::json!({ "data": b64(testdata::p12_aes()), "password": "geheim" }))).unwrap();
    for (who, issuer) in [("anna@example.com", "Anna CA"), ("bert@other.org", "Bert CA"), ("clara@other.org", "Clara CA")] {
        let cert = testdata::draft(who, issuer).mail(&[who]).sign();
        app.store.remember_smime_cert(user.id, &SenderCert { cert, email: who.into(), trusted: true, revoked: false }).unwrap();
    }
    // Whose certificates a message was encrypted for.
    let readers = |raw: &[u8]| -> Vec<&str> {
        let text: String = String::from_utf8_lossy(&raw[mime::find_header_end(raw)..]).split_whitespace().collect();
        let p7 = base64::engine::general_purpose::STANDARD.decode(text).unwrap();
        ["Anna CA", "Bert CA", "Clara CA"].into_iter().filter(|n| p7.windows(n.len()).any(|w| w == n.as_bytes())).collect()
    };
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap().id;
    let newest = |folder: i64| app.store.items(folder, 0, 10).unwrap().into_iter().max_by_key(|i| i.id).and_then(|i| app.store.mime(i.id).unwrap()).unwrap();
    let queued = |from: usize| -> Vec<(String, Vec<&str>)> {
        let sent: Vec<_> = app.store.queue().unwrap().into_iter().skip(from).collect();
        for q in &sent {
            // Only the headers: any letters can follow each other in what is encrypted.
            let head = String::from_utf8_lossy(&q.mime[..mime::find_header_end(&q.mime)]).to_ascii_lowercase();
            // As a line of its own: the letters also turn up in a Message-ID.
            assert!(!head.contains("\nbcc:") && !head.contains("bert") && !head.contains("clara"), "{head}");
        }
        sent.iter().map(|q| (q.recipients.join(","), readers(&q.mime))).collect()
    };
    let send = |v: serde_json::Value| {
        let (app, user) = (app.clone(), user.clone());
        async move { mail_api::send(&app, &user, &body(v)).await }
    };
    // Anna is named: she gets no second copy.
    send(serde_json::json!({ "to": "anna@example.com", "bcc": "Bert <bert@other.org>, clara@other.org, Anna@example.com, BERT@other.org", "subject": "x", "text": "y", "sign": true, "encrypt": true })).await.unwrap();
    assert_eq!(readers(&newest(inbox)), ["Anna CA"]);
    assert_eq!(app.store.items(inbox, 0, 10).unwrap().len(), 1);
    assert_eq!(queued(0), [("bert@other.org".to_string(), vec!["Anna CA", "Bert CA"]), ("clara@other.org".to_string(), vec!["Anna CA", "Clara CA"])]);
    // The sender still sees who got it.
    let sent = app.store.folder_by_role(user.id, "sentitems").unwrap().unwrap().id;
    assert_eq!(app.store.items(sent, 0, 10).unwrap().len(), 1);
    assert!(mime::recipients(&newest(sent)).contains(&"clara@other.org".to_string()) && readers(&newest(sent)) == ["Anna CA"]);

    // Only hidden recipients: still one message each.
    send(serde_json::json!({ "bcc": "bert@other.org, clara@other.org", "subject": "x", "text": "y", "encrypt": true })).await.unwrap();
    let mut two = queued(2);
    two.sort();
    assert_eq!(two, [("bert@other.org".to_string(), vec!["Bert CA"]), ("clara@other.org".to_string(), vec!["Clara CA"])]);

    // Somebody the message may not go to: nobody gets it.
    let label = app.store.save_label(&crate::labels::Label { name: "Intern".into(), internal_only: true, ..Default::default() }).unwrap();
    assert!(send(serde_json::json!({ "to": "anna@example.com", "bcc": "clara@other.org", "subject": "x", "text": "y", "encrypt": true, "label": label })).await.is_err());
    // The rules see the text before it is encrypted.
    let words = crate::transport::Conditions { to_outside: true, body_words: vec!["geheim".into()], ..Default::default() };
    let refuse = crate::transport::Actions { reject: "Das bleibt hier.".into(), ..Default::default() };
    app.store.save_transport_rule(None, "Geheim", true, false, &words, &refuse).unwrap();
    let refused = send(serde_json::json!({ "to": "anna@example.com", "bcc": "clara@other.org", "subject": "x", "text": "streng geheim", "encrypt": true })).await.unwrap_err();
    assert!(refused.1.contains("bleibt hier"), "{}", refused.1);
    assert_eq!((app.store.items(inbox, 0, 10).unwrap().len(), app.store.queue().unwrap().len()), (1, 4));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn plan_templates_and_start_dates() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let lib = app.store.create_library(user.id, "Team").unwrap();
    app.store.set_drive_member(lib, anna.id, crate::cloud::Role::Viewer).unwrap();
    // A plan from a given template: dates count from the start day.
    let start = 1_800_000_000;
    let spec = serde_json::json!({ "labels": ["Venue"], "buckets": [
        { "name": "Prep", "cards": [{ "title": "Book venue", "startDay": 0, "dueDay": 14, "labels": [0], "checklist": ["Quotes", "Sign"] }, { "title": "Budget", "dueDay": 3 }] },
        { "name": "Day", "cards": [{ "title": "Event", "dueDay": 56, "priority": 0 }] }
    ] });
    let id = plan_api::create(&app, &user, &body(serde_json::json!({ "drive": lib, "name": "Fest", "spec": spec, "start": start }))).unwrap()["id"].as_i64().unwrap();
    let board = plan_api::get(&app, &user, &format!("id={id}")).unwrap();
    assert_eq!(board["buckets"].as_array().unwrap().len(), 2);
    let cards = board["cards"].as_array().unwrap();
    let venue = cards.iter().find(|c| c["title"] == "Book venue").unwrap();
    assert_eq!((venue["start"].as_i64(), venue["due"].as_i64()), (Some(start), Some(start + 14 * 86_400)));
    assert_eq!(venue["checklist"][1]["text"], "Sign");
    assert_eq!(board["plan"]["labels"][0], "Venue");
    // Cards keep their order within a bucket.
    let prep: Vec<_> = cards.iter().filter(|c| c["bucketId"] == board["buckets"][0]["id"]).map(|c| c["title"].as_str().unwrap()).collect();
    assert_eq!(prep, vec!["Book venue", "Budget"]);
    // A start after the due date moves to it.
    let mut c = venue.clone();
    c["start"] = serde_json::json!(start + 30 * 86_400);
    plan_api::save_card(&app, &user, &body(serde_json::json!({ "card": c }))).unwrap();
    let again = plan_api::get(&app, &user, &format!("id={id}")).unwrap();
    let v = again["cards"].as_array().unwrap().iter().find(|c| c["title"] == "Book venue").unwrap().clone();
    assert_eq!(v["start"], v["due"]);
    // Saving as a template: library editors save, members see and use it.
    assert!(plan_api::save_template(&app, &anna, &body(serde_json::json!({ "plan": id, "name": "T" }))).is_err());
    let tid = plan_api::save_template(&app, &user, &body(serde_json::json!({ "plan": id, "name": "Sommerfest" }))).unwrap()["id"].as_i64().unwrap();
    let list = plan_api::templates(&app, &anna).unwrap();
    assert_eq!((list["templates"][0]["name"].as_str(), list["templates"][0]["tasks"].as_u64(), list["templates"][0]["canDelete"].as_bool()), (Some("Sommerfest"), Some(3), Some(false)));
    app.store.db().execute("UPDATE plan_templates SET counts = '' WHERE id = ?1", [tid]).unwrap();
    assert_eq!(plan_api::templates(&app, &anna).unwrap(), list);
    let t = app.store.plan_template(tid).unwrap().unwrap().template;
    // Dates count from the plan's earliest one (Budget, day 3, after the change above).
    let ev = t.buckets[1].cards.iter().find(|c| c.title == "Event").unwrap();
    assert_eq!(ev.due_day, Some(53));
    let copy = plan_api::create(&app, &user, &body(serde_json::json!({ "drive": lib, "name": "Herbstfest", "template": tid, "start": start + 100 * 86_400 }))).unwrap()["id"].as_i64().unwrap();
    let cb = plan_api::get(&app, &user, &format!("id={copy}")).unwrap();
    let ev2 = cb["cards"].as_array().unwrap().iter().find(|c| c["title"] == "Event").unwrap().clone();
    assert_eq!(ev2["due"].as_i64(), Some(start + 153 * 86_400));
    // Bad templates are refused.
    assert!(plan_api::create(&app, &user, &body(serde_json::json!({ "drive": lib, "name": "X", "spec": { "buckets": [] } }))).is_err());
    assert!(plan_api::delete_template(&app, &anna, &body(serde_json::json!({ "id": tid }))).is_err());
    plan_api::delete_template(&app, &user, &body(serde_json::json!({ "id": tid }))).unwrap();
}

#[test]
fn list_item_files() {
    use super::site_api as sa;
    let dir = std::env::temp_dir().join(format!("ondura-listfiles-{}", uuid::Uuid::new_v4().simple()));
    let (app, owner) = App::test_in(dir.clone());
    let eve = app.store.create_user("eve@example.com", "Eve", "pw", "user").unwrap();
    let site = sa::save(&app, &owner, &body(serde_json::json!({ "name": "Team" }))).unwrap()["id"].as_i64().unwrap();
    sa::set_member(&app, &owner, &body(serde_json::json!({ "site": site, "email": "eve@example.com", "role": "viewer" }))).unwrap();
    let list = sa::save_list(&app, &owner, &body(serde_json::json!({ "site": site, "name": "Aufgaben", "columns": [] }))).unwrap()["id"].as_i64().unwrap();
    let item = sa::save_item(&app, &owner, &body(serde_json::json!({ "list": list, "title": "Angebot" }))).unwrap()["id"].as_i64().unwrap();
    let mut h = axum::http::HeaderMap::new();
    h.insert(axum::http::header::CONTENT_TYPE, "application/pdf".parse().unwrap());
    let r = sa::upload_file(&app, &owner, &format!("item={item}&name=Angebot%20v2.pdf"), &h, &Bytes::from_static(b"%PDF-1.4 test")).unwrap();
    let fid = r["files"][0]["id"].as_i64().unwrap();
    assert_eq!(r["files"][0]["name"], "Angebot v2.pdf");
    // Viewers can't attach, but can download; the list counts files; history notes it.
    assert!(sa::upload_file(&app, &eve, &format!("item={item}&name=x.txt"), &h, &Bytes::from_static(b"x")).is_err());
    let resp = sa::download_file(&app, &eve, &fid.to_string());
    assert!(resp.status().is_success());
    assert_eq!(resp.headers()["content-type"], "application/pdf");
    assert!(resp.headers()["content-disposition"].to_str().unwrap().starts_with("inline"));
    assert_eq!(sa::get_list(&app, &eve, &format!("id={list}")).unwrap()["items"][0]["files"], 1);
    assert_eq!(sa::get_item(&app, &eve, &format!("id={item}")).unwrap()["history"][0]["changes"][0]["to"], "Angebot v2.pdf");
    let outsider = app.store.create_user("m@example.com", "M", "pw", "user").unwrap();
    assert!(!sa::download_file(&app, &outsider, &fid.to_string()).status().is_success());
    // Deleting the item removes the file from disk.
    let path = app.cfg.cloud.files_dir(&app.cfg.data_dir).join("site-files").join(site.to_string()).join(fid.to_string());
    assert!(path.exists());
    sa::delete_item(&app, &owner, &body(serde_json::json!({ "id": item }))).unwrap();
    assert!(!path.exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn repeating_site_events() {
    use super::site_api as sa;
    let (app, owner) = App::test();
    let site = sa::save(&app, &owner, &body(serde_json::json!({ "name": "Team" }))).unwrap()["id"].as_i64().unwrap();
    // Weekly on the start's weekday, four times.
    let start = 1_800_000_000;
    let ev = sa::save_event(&app, &owner, &body(serde_json::json!({ "site": site, "title": "Jour fixe", "start": start, "end": start + 1800, "recurrence": { "freq": "weekly", "interval": 1, "count": 4 } }))).await
        .unwrap()["id"].as_i64().unwrap();
    let r = sa::events(&app, &owner, &format!("site={site}&from={}&to={}", start - 10, start + 40 * 86_400)).unwrap();
    let list = r["events"].as_array().unwrap();
    assert_eq!(list.len(), 4);
    assert_eq!(list[1]["start"].as_i64(), Some(start + 7 * 86_400));
    assert_eq!((list[1]["seriesStart"].as_i64(), list[1]["id"].as_i64()), (Some(start), Some(ev)));
    // A range in the middle only has the occurrences there.
    assert_eq!(sa::events(&app, &owner, &format!("site={site}&from={}&to={}", start + 6 * 86_400, start + 15 * 86_400)).unwrap()["events"].as_array().unwrap().len(), 2);
    // The feed has the series once, with its rule.
    let path = sa::feed(&app, &owner, &body(serde_json::json!({ "site": site }))).unwrap()["path"].as_str().unwrap().to_string();
    let resp = sa::feed_ics(&app, path.rsplit('/').next().unwrap());
    let text = String::from_utf8(futures::executor::block_on(axum::body::to_bytes(resp.into_body(), 1 << 20)).unwrap().to_vec()).unwrap();
    assert_eq!(text.matches("BEGIN:VEVENT").count(), 1);
    assert!(text.contains("RRULE:FREQ=WEEKLY") && text.contains("COUNT=4"), "{text}");
    // One occurrence moved and renamed, another cancelled.
    let second = start + 7 * 86_400;
    sa::save_occurrence(&app, &owner, &body(serde_json::json!({ "id": ev, "occurrence": second, "title": "Jour fixe (verschoben)", "start": second + 3600, "end": second + 5400 }))).await.unwrap();
    sa::save_occurrence(&app, &owner, &body(serde_json::json!({ "id": ev, "occurrence": start + 14 * 86_400, "delete": true }))).await.unwrap();
    assert!(sa::save_occurrence(&app, &owner, &body(serde_json::json!({ "id": ev, "occurrence": start + 3600, "delete": true }))).await.is_err());
    let r = sa::events(&app, &owner, &format!("site={site}&from={}&to={}", start - 10, start + 40 * 86_400)).unwrap();
    let list = r["events"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!((list[1]["title"].as_str(), list[1]["start"].as_i64(), list[1]["occurrenceStart"].as_i64()), (Some("Jour fixe (verschoben)"), Some(second + 3600), Some(second)));
    let resp = sa::feed_ics(&app, path.rsplit('/').next().unwrap());
    let text = String::from_utf8(futures::executor::block_on(axum::body::to_bytes(resp.into_body(), 1 << 20)).unwrap().to_vec()).unwrap();
    assert!(text.contains("EXDATE") && text.contains("RECURRENCE-ID"), "{text}");
    // A calendar program that hears "not found" drops the calendar: while the
    // database can't be asked, it is told to come back later.
    let away = app.store.take_away("site_events");
    assert_eq!(sa::feed_ics(&app, path.rsplit('/').next().unwrap()).status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    drop(away);
    // Taking a change back, and changing the series' time, restore the pattern.
    sa::save_occurrence(&app, &owner, &body(serde_json::json!({ "id": ev, "occurrence": start + 14 * 86_400, "reset": true }))).await.unwrap();
    assert_eq!(sa::events(&app, &owner, &format!("site={site}&from={}&to={}", start - 10, start + 40 * 86_400)).unwrap()["events"].as_array().unwrap().len(), 4);
    sa::save_event(&app, &owner, &body(serde_json::json!({ "site": site, "id": ev, "title": "Jour fixe", "start": start + 600, "end": start + 2400, "recurrence": { "freq": "weekly", "interval": 1, "count": 4 } }))).await.unwrap();
    assert!(app.store.site_event(ev).unwrap().unwrap().exceptions.is_empty());
    // Saving without a rule makes it a single event again.
    sa::save_event(&app, &owner, &body(serde_json::json!({ "site": site, "id": ev, "title": "Jour fixe", "start": start, "end": start + 1800 }))).await.unwrap();
    assert_eq!(sa::events(&app, &owner, &format!("site={site}&from={}&to={}", start - 10, start + 40 * 86_400)).unwrap()["events"].as_array().unwrap().len(), 1);
    assert!(sa::save_event(&app, &owner, &body(serde_json::json!({ "site": site, "title": "X", "start": start, "end": start + 60, "recurrence": { "freq": "daily", "interval": 5000 } }))).await.is_err());
}

#[test]
fn plan_task_dependencies() {
    let (app, user) = App::test();
    let lib = app.store.create_library(user.id, "Team").unwrap();
    let id = plan_api::create(&app, &user, &body(serde_json::json!({ "drive": lib, "name": "P", "bucket": "To do" }))).unwrap()["id"].as_i64().unwrap();
    let bucket = plan_api::get(&app, &user, &format!("id={id}")).unwrap()["buckets"][0]["id"].as_i64().unwrap();
    let add = |title: &str, deps: Vec<i64>| {
        plan_api::save_card(&app, &user, &body(serde_json::json!({ "card": { "planId": id, "bucketId": bucket, "title": title, "dependsOn": deps } }))).unwrap()["card"]["id"].as_i64().unwrap()
    };
    let a = add("A", vec![]);
    let b = add("B", vec![a]);
    let c = add("C", vec![b, a]);
    let board = plan_api::get(&app, &user, &format!("id={id}")).unwrap();
    let card = |x: i64| board["cards"].as_array().unwrap().iter().find(|k| k["id"] == x).unwrap().clone();
    assert_eq!(card(c)["dependsOn"], serde_json::json!([a, b]));
    // Loops and foreign tasks are refused.
    let mut ca = card(a);
    ca["dependsOn"] = serde_json::json!([c]);
    assert!(plan_api::save_card(&app, &user, &body(serde_json::json!({ "card": ca }))).unwrap_err().1.contains("loop"));
    ca["dependsOn"] = serde_json::json!([a]);
    assert!(plan_api::save_card(&app, &user, &body(serde_json::json!({ "card": ca }))).is_err());
    let other = plan_api::create(&app, &user, &body(serde_json::json!({ "drive": lib, "name": "Q", "bucket": "x" }))).unwrap()["id"].as_i64().unwrap();
    let ob = plan_api::get(&app, &user, &format!("id={other}")).unwrap()["buckets"][0]["id"].as_i64().unwrap();
    assert!(plan_api::save_card(&app, &user, &body(serde_json::json!({ "card": { "planId": other, "bucketId": ob, "title": "X", "dependsOn": [a] } }))).is_err());
    // Templates keep them.
    let t = app.store.plan_as_template(id).unwrap();
    let all: Vec<_> = t.buckets.iter().flat_map(|b| &b.cards).collect();
    let pos = |name: &str| all.iter().position(|c| c.title == name).unwrap();
    assert_eq!(all[pos("C")].after.len(), 2);
    let copy = app.store.create_plan_from_template(lib, "Copy", &t, 1_800_000_000, user.id).unwrap();
    let cards = app.store.cards(copy).unwrap();
    let cc = cards.iter().find(|k| k.title == "C").unwrap();
    let names: Vec<_> = cc.depends_on.iter().map(|d| cards.iter().find(|k| k.id == *d).unwrap().title.clone()).collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"A".to_string()) && names.contains(&"B".to_string()));
    // Deleting a task removes the links to it.
    plan_api::delete_card(&app, &user, &body(serde_json::json!({ "id": a }))).unwrap();
    assert_eq!(app.store.card(c).unwrap().unwrap().depends_on, vec![b]);
}

#[test]
fn notebooks_are_shared_and_take_personal_notes() {
    use super::notebook_api as nb;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
    // A personal notebook with two notes moves into a new shared notebook.
    for (s, sec, text) in [("Agenda", "Treffen", "- Punkt 1"), ("Ideen", "", "Viel")] {
        pim_api::save_note(&app, &user, &body(serde_json::json!({ "note": { "subject": s, "body": text, "notebook": "Projekt", "section": sec } }))).unwrap();
    }
    pim_api::save_note(&app, &user, &body(serde_json::json!({ "note": { "subject": "Privat", "body": "x", "notebook": "Andere" } }))).unwrap();
    let r = nb::from_notes(&app, &user, &body(serde_json::json!({ "notebook": "Projekt" }))).unwrap();
    let id = r["id"].as_i64().unwrap();
    assert_eq!(r["pages"], 2);
    let notes = pim_api::notes(&app, &user).unwrap();
    assert_eq!(notes["notes"].as_array().unwrap().len(), 1);
    let got = nb::get(&app, &user, &format!("id={id}")).unwrap();
    assert_eq!(got["notebook"]["name"], "Projekt");
    let agenda = got["pages"].as_array().unwrap().iter().find(|p| p["title"] == "Agenda").unwrap().clone();
    assert_eq!(agenda["section"], "Treffen");
    let doc = agenda["docId"].as_i64().unwrap();
    assert_eq!(app.store.doc(doc).unwrap().unwrap().content, "- Punkt 1");

    // Others see nothing until it is shared.
    assert!(nb::get(&app, &anna, &format!("id={id}")).is_err());
    nb::set_member(&app, &user, &body(serde_json::json!({ "notebook": id, "email": "anna@example.com", "role": "editor" }))).unwrap();
    nb::set_member(&app, &user, &body(serde_json::json!({ "notebook": id, "email": "ben@example.com", "role": "viewer" }))).unwrap();
    assert!(nb::set_member(&app, &anna, &body(serde_json::json!({ "notebook": id, "email": "x@example.com" }))).is_err());
    assert_eq!(app.store.activities(anna.id, 10).unwrap()[0].kind, "notebook_shared");
    assert_eq!(nb::list(&app, &anna).unwrap()["notebooks"][0]["role"], "editor");
    // Editors add and change pages; viewers only read.
    let p = nb::save_page(&app, &anna, &body(serde_json::json!({ "notebook": id, "title": "Protokoll", "section": "Treffen" }))).unwrap();
    let pid = p["page"]["id"].as_i64().unwrap();
    assert!(nb::save_page(&app, &ben, &body(serde_json::json!({ "notebook": id, "title": "Nein" }))).is_err());
    assert!(nb::delete_page(&app, &ben, &body(serde_json::json!({ "id": pid }))).is_err());
    nb::save_page(&app, &anna, &body(serde_json::json!({ "notebook": id, "id": pid, "pinned": true, "title": "Protokoll 1" }))).unwrap();
    assert_eq!(app.store.notebook_page(pid).unwrap().unwrap().title, "Protokoll 1");
    nb::rename_section(&app, &anna, &body(serde_json::json!({ "notebook": id, "from": "Treffen", "to": "Meetings" }))).unwrap();
    assert_eq!(app.store.notebook_page(pid).unwrap().unwrap().section, "Meetings");
    // Only the owner renames or deletes it; a member can leave.
    assert!(nb::save(&app, &anna, &body(serde_json::json!({ "id": id, "name": "Neu" }))).is_err());
    nb::remove_member(&app, &ben, &body(serde_json::json!({ "notebook": id, "user": ben.id }))).unwrap();
    assert!(nb::get(&app, &ben, &format!("id={id}")).is_err());
    // A personal note becomes a page of a notebook the caller can write in.
    let n = pim_api::notes(&app, &user).unwrap()["notes"][0]["id"].as_i64().unwrap();
    nb::note_to_notebook(&app, &user, &body(serde_json::json!({ "id": n, "notebook": id, "section": "Sonstiges" }))).unwrap();
    assert!(pim_api::notes(&app, &user).unwrap()["notes"].as_array().unwrap().is_empty());
    assert_eq!(app.store.notebook_pages(id).unwrap().len(), 4);
    nb::delete(&app, &user, &body(serde_json::json!({ "id": id }))).unwrap();
    assert!(app.store.doc(doc).unwrap().is_none());
}

#[test]
fn site_notebooks_need_write_access_to_the_site() {
    use super::notebook_api as nb;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let site = app.store.create_site(user.id, "Team", "").unwrap();
    app.store.set_site_member(site, anna.id, crate::cloud::Role::Viewer).unwrap();
    assert!(nb::save(&app, &anna, &body(serde_json::json!({ "name": "Notizen", "site": site }))).is_err());
    let id = nb::save(&app, &user, &body(serde_json::json!({ "name": "Notizen", "site": site }))).unwrap()["id"].as_i64().unwrap();
    assert_eq!(nb::list(&app, &anna).unwrap()["notebooks"][0]["siteName"], "Team");
    assert!(nb::set_member(&app, &user, &body(serde_json::json!({ "notebook": id, "email": "anna@example.com" }))).is_err());
    let p = nb::save_page(&app, &user, &body(serde_json::json!({ "notebook": id, "title": "Wiki" }))).unwrap();
    let doc = p["page"]["docId"].as_i64().unwrap();
    assert!(app.store.doc_access(anna.id, doc).unwrap().is_some_and(|a| a.read && !a.write));
}

#[tokio::test]
async fn site_events_invite_people_and_collect_answers() {
    use super::site_api;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let site = app.store.create_site(user.id, "Team", "").unwrap();
    let ev = |extra: serde_json::Value| {
        let mut v = serde_json::json!({ "site": site, "title": "Sommerfest", "location": "Hof", "start": 1_900_000_000i64, "end": 1_900_010_000i64 });
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body(v)
    };
    assert!(site_api::save_event(&app, &user, &ev(serde_json::json!({ "attendees": [{ "email": "kein Mail" }] }))).await.is_err());
    let id = site_api::save_event(&app, &user, &ev(serde_json::json!({ "attendees": [{ "email": "Anna@example.com" }, { "email": "max@other.org" }, { "email": "anna@example.com" }] }))).await.unwrap()["id"].as_i64().unwrap();
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 1);
    assert!(app.store.queue().unwrap().iter().any(|q| q.recipients.iter().any(|a| a == "max@other.org")));
    let e = app.store.site_event(id).unwrap().unwrap();
    assert_eq!(e.attendees.len(), 2);
    assert_eq!(e.organizer.as_ref().unwrap().email, user.email);

    // Anna accepts in her calendar; the answer lands on the site event.
    let uid = crate::sites::site_event_uid(site, id, app.hostname());
    let item = crate::calendar::find_by_uid(&app, anna.id, &uid).unwrap().expect("invitation in Anna's calendar");
    crate::calendar::respond(&app, &anna, item.id, crate::model::Response::Accepted, None, true, "").await.unwrap();
    let e = app.store.site_event(id).unwrap().unwrap();
    assert_eq!(e.attendees.iter().find(|a| a.person.email == "anna@example.com").unwrap().status, crate::model::Response::Accepted);

    // Saving without a change sends nothing; a new title goes to everyone and
    // keeps the answers; dropping Max cancels for him.
    site_api::save_event(&app, &user, &ev(serde_json::json!({ "id": id, "attendees": e.attendees }))).await.unwrap();
    assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 1);
    let queued = app.store.queue().unwrap().len();
    site_api::save_event(&app, &user, &ev(serde_json::json!({ "id": id, "title": "Sommerfest 2030", "attendees": [{ "email": "anna@example.com" }] }))).await.unwrap();
    assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 2);
    assert_eq!(app.store.queue().unwrap().len(), queued + 1);
    let inv = app.store.site_invite(id).unwrap().unwrap();
    assert_eq!((inv.attendees.len(), inv.attendees[0].status, inv.sequence), (1, crate::model::Response::Accepted, 1));
    // A new time asks again.
    site_api::save_event(&app, &user, &ev(serde_json::json!({ "id": id, "start": 1_900_003_600i64, "end": 1_900_013_600i64, "attendees": [{ "email": "anna@example.com" }] }))).await.unwrap();
    assert_eq!(app.store.site_invite(id).unwrap().unwrap().attendees[0].status, crate::model::Response::NotResponded);
    // Deleting cancels.
    site_api::delete_event(&app, &user, &body(serde_json::json!({ "id": id }))).await.unwrap();
    assert_eq!(app.store.items(inbox.id, 0, 10).unwrap().len(), 4);
    assert!(app.store.site_invite(id).unwrap().is_none());
}

#[tokio::test]
async fn meeting_messages_are_answered_in_the_reader() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let event = serde_json::json!({ "uid": "mtg-r", "subject": "Review", "location": "Raum 2", "start": 1_800_000_000i64, "end": 1_800_003_600i64, "tz": "Europe/Berlin", "attendees": [{ "email": "anna@example.com" }] });
    let id = calendar_api::save(&app, &user, &body(serde_json::json!({ "event": event }))).await.unwrap()["id"].as_i64().unwrap();
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    let mail = app.store.items(inbox.id, 0, 10).unwrap()[0].id;
    let m = mail_api::message(&app, &anna, &mail.to_string(), true).unwrap();
    assert_eq!((m["meeting"]["method"].as_str(), m["meeting"]["location"].as_str()), (Some("REQUEST"), Some("Raum 2")));
    assert!(m["meeting"]["eventId"].is_i64());
    mail_api::answer_meeting(&app, &anna, &body(serde_json::json!({ "id": mail, "response": "accepted" }))).await.unwrap();
    assert_eq!(mail_api::message(&app, &anna, &mail.to_string(), true).unwrap()["meeting"]["response"], "accepted");
    // The organizer's copy of the answer says who answered how.
    let org_inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let reply = app.store.items(org_inbox.id, 0, 10).unwrap()[0].id;
    let r = mail_api::message(&app, &user, &reply.to_string(), true).unwrap();
    assert_eq!((r["meeting"]["method"].as_str(), r["meeting"]["answer"]["status"].as_str()), (Some("REPLY"), Some("accepted")));
    // Only requests can be answered.
    assert!(mail_api::answer_meeting(&app, &user, &body(serde_json::json!({ "id": reply, "response": "accepted" }))).await.is_err());
    // A cancellation can be taken out of the calendar from the message.
    calendar_api::delete(&app, &user, &body(serde_json::json!({ "id": id }))).await.unwrap();
    let cancel = app.store.items(inbox.id, 0, 10).unwrap().into_iter().find(|i| i.message_class.starts_with("IPM.Schedule.Meeting.Canceled")).unwrap().id;
    assert_eq!(mail_api::message(&app, &anna, &cancel.to_string(), true).unwrap()["meeting"]["cancelled"], true);
    mail_api::remove_cancelled_meeting(&app, &anna, &body(serde_json::json!({ "id": cancel }))).unwrap();
    assert!(crate::calendar::find_by_uid(&app, anna.id, "mtg-r").unwrap().is_none());
}

#[tokio::test]
async fn attendees_propose_new_times() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let event = serde_json::json!({ "uid": "mtg-p", "subject": "Planung", "start": 1_800_000_000i64, "end": 1_800_003_600i64, "tz": "Europe/Berlin", "attendees": [{ "email": "anna@example.com" }] });
    calendar_api::save(&app, &user, &body(serde_json::json!({ "event": event }))).await.unwrap();
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    let request = app.store.items(inbox.id, 0, 10).unwrap()[0].id;
    assert!(mail_api::propose_meeting_time(&app, &anna, &body(serde_json::json!({ "id": request, "start": 10, "end": 5 }))).await.is_err());
    mail_api::propose_meeting_time(&app, &anna, &body(serde_json::json!({ "id": request, "start": 1_800_007_200i64, "end": 1_800_010_800i64, "comment": "Vormittags geht nicht" }))).await.unwrap();
    // Anna's calendar keeps the time, answered tentatively.
    let mine = crate::calendar::find_by_uid(&app, anna.id, "mtg-p").unwrap().unwrap().event().unwrap();
    assert_eq!((mine.start, mine.response), (1_800_000_000, crate::model::Response::Tentative));
    // The organizer sees the proposal next to the current time.
    let org_inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let counter = app.store.items(org_inbox.id, 0, 10).unwrap()[0].id;
    let m = mail_api::message(&app, &user, &counter.to_string(), true).unwrap();
    assert_eq!((m["meeting"]["method"].as_str(), m["meeting"]["start"].as_i64(), m["meeting"]["current"]["start"].as_i64()), (Some("COUNTER"), Some(1_800_007_200), Some(1_800_000_000)));
    assert_eq!(m["meeting"]["comment"], "Vormittags geht nicht");
    assert!(mail_api::accept_meeting_proposal(&app, &anna, &body(serde_json::json!({ "id": request }))).await.is_err());
    mail_api::accept_meeting_proposal(&app, &user, &body(serde_json::json!({ "id": counter }))).await.unwrap();
    let moved = crate::calendar::find_by_uid(&app, user.id, "mtg-p").unwrap().unwrap().event().unwrap();
    assert_eq!((moved.start, moved.end, moved.sequence), (1_800_007_200, 1_800_010_800, 1));
    // The update reached Anna's calendar and asks her again.
    let mine = crate::calendar::find_by_uid(&app, anna.id, "mtg-p").unwrap().unwrap().event().unwrap();
    assert_eq!((mine.start, mine.response), (1_800_007_200, crate::model::Response::NotResponded));
}

#[tokio::test]
async fn organizers_decline_proposed_times() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let event = serde_json::json!({ "uid": "mtg-d", "subject": "Review", "start": 1_800_000_000i64, "end": 1_800_003_600i64, "tz": "Europe/Berlin", "attendees": [{ "email": "anna@example.com" }] });
    calendar_api::save(&app, &user, &body(serde_json::json!({ "event": event }))).await.unwrap();
    let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
    let request = app.store.items(inbox.id, 0, 10).unwrap()[0].id;
    mail_api::propose_meeting_time(&app, &anna, &body(serde_json::json!({ "id": request, "start": 1_800_007_200i64, "end": 1_800_010_800i64 }))).await.unwrap();
    let org_inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap();
    let counter = app.store.items(org_inbox.id, 0, 10).unwrap()[0].id;
    assert!(mail_api::message(&app, &user, &counter.to_string(), true).unwrap()["meeting"]["proposalAnswer"].is_null());
    // Only the organizer answers, and only proposals.
    assert!(mail_api::decline_meeting_proposal(&app, &anna, &body(serde_json::json!({ "id": request }))).await.is_err());
    mail_api::decline_meeting_proposal(&app, &user, &body(serde_json::json!({ "id": counter, "comment": "Der Raum ist nur morgens frei" }))).await.unwrap();
    assert_eq!(mail_api::message(&app, &user, &counter.to_string(), true).unwrap()["meeting"]["proposalAnswer"], "declined");
    // The meeting keeps its time.
    let kept = crate::calendar::find_by_uid(&app, user.id, "mtg-d").unwrap().unwrap().event().unwrap();
    assert_eq!((kept.start, kept.sequence), (1_800_000_000, 0));
    // Anna gets the answer with the comment and the time that stays.
    let answer = app.store.items(inbox.id, 0, 10).unwrap().into_iter().find(|i| i.message_class.ends_with("DeclineCounter")).unwrap();
    let m = mail_api::message(&app, &anna, &answer.id.to_string(), true).unwrap();
    assert_eq!((m["meeting"]["method"].as_str(), m["meeting"]["start"].as_i64(), m["meeting"]["comment"].as_str()), (Some("DECLINECOUNTER"), Some(1_800_000_000), Some("Der Raum ist nur morgens frei")));
    assert_eq!(m["subject"], "New time declined: Review");
    let mine = crate::calendar::find_by_uid(&app, anna.id, "mtg-d").unwrap().unwrap().event().unwrap();
    assert_eq!(mine.start, 1_800_000_000);
    // Taking it afterwards still works and is remembered.
    mail_api::accept_meeting_proposal(&app, &user, &body(serde_json::json!({ "id": counter }))).await.unwrap();
    assert_eq!(mail_api::message(&app, &user, &counter.to_string(), true).unwrap()["meeting"]["proposalAnswer"], "accepted");
}

#[tokio::test]
async fn shared_mailboxes_have_their_own_smime_certificate() {
    use base64::Engine;
    let (app, user) = App::test();
    let shared = app.store.create_user("ec@example.com", "Team", "pw", "shared").unwrap();
    let p12 = base64::engine::general_purpose::STANDARD.encode(crate::smime::testdata::ec_p12());
    // Only for one of the mailbox's addresses.
    assert!(super::smime_api::import_into(&app, &user, &p12, "demo123").is_err());
    super::smime_api::import_into(&app, &shared, &p12, "demo123").unwrap();
    app.store.grant(shared.id, user.id, true, true).unwrap();
    // Sending as the shared address signs with its certificate; encrypting
    // to it uses that certificate too.
    mail_api::send(&app, &user, &body(serde_json::json!({ "from": "ec@example.com", "to": "ec@example.com", "subject": "Vertraulich", "text": "Nur fürs Team", "sign": true, "encrypt": true }))).await.unwrap();
    let inbox = app.store.folder_by_role(shared.id, "inbox").unwrap().unwrap();
    let id = app.store.items(inbox.id, 0, 10).unwrap()[0].id;
    // Full access to the shared mailbox opens it with the mailbox's key.
    let m = mail_api::message(&app, &shared, &id.to_string(), true).unwrap();
    assert_eq!(m["smime"]["encrypted"], true);
    assert!(m["smime"]["problem"].is_null(), "{}", m["smime"]);
    assert!(m["text"].as_str().unwrap().contains("Nur fürs Team"));
    assert_eq!(m["smime"]["valid"], true);
    // Without the keys it stays closed.
    let closed = mail_api::message(&app, &shared, &id.to_string(), false).unwrap();
    assert!(!closed["text"].as_str().unwrap_or_default().contains("Nur fürs Team"));
}

#[test]
fn saved_site_templates_are_shared_but_owned() {
    use super::site_api;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let site = site_api::from_template(&app, &user, &body(serde_json::json!({ "template": "team", "name": "Vertrieb", "lang": "de" }))).unwrap()["id"].as_i64().unwrap();
    // Only site owners save templates.
    assert!(site_api::save_template(&app, &anna, &body(serde_json::json!({ "site": site, "name": "X" }))).is_err());
    // Everybody sees what a template holds: no names of folders that only
    // some people may open.
    let lib = app.store.site_drives(site).unwrap()[0];
    app.store.create_drive_folder(lib, None, "Vorlagen", user.id).unwrap();
    let hidden = app.store.create_drive_folder(lib, None, "Kündigungen", user.id).unwrap();
    app.store.set_restricted(hidden, true).unwrap();
    let t = site_api::save_template(&app, &user, &body(serde_json::json!({ "site": site, "name": "Abteilung" }))).unwrap()["id"].as_i64().unwrap();
    let (_, kept) = app.store.saved_site_template(t).unwrap().unwrap();
    assert!(kept.libraries[0].folders.contains(&"Vorlagen".to_string()) && !kept.libraries[0].folders.contains(&"Kündigungen".to_string()));
    let list = site_api::saved_templates(&app, &anna).unwrap();
    assert_eq!(list["templates"][0]["name"], "Abteilung");
    // One saved by an earlier release: what it holds is counted once.
    app.store.db().execute("UPDATE site_templates SET counts = '' WHERE id = ?1", [t]).unwrap();
    assert_eq!(site_api::saved_templates(&app, &anna).unwrap()["templates"][0]["counts"], list["templates"][0]["counts"]);
    assert_eq!(list["templates"][0]["counts"][0], kept.libraries.len());
    assert_eq!(list["templates"][0]["canDelete"], false);
    let copy = site_api::from_template(&app, &anna, &body(serde_json::json!({ "template": format!("saved:{t}"), "name": "Einkauf" }))).unwrap()["id"].as_i64().unwrap();
    assert_eq!(app.store.site_drives(copy).unwrap().len(), app.store.site_drives(site).unwrap().len());
    assert!(site_api::from_template(&app, &anna, &body(serde_json::json!({ "template": "saved:999", "name": "Y" }))).is_err());
    assert!(site_api::delete_template(&app, &anna, &body(serde_json::json!({ "id": t }))).is_err());
    site_api::delete_template(&app, &user, &body(serde_json::json!({ "id": t }))).unwrap();
    assert!(app.store.saved_site_templates().unwrap().is_empty());
}

#[test]
fn site_pages_embed_documents_and_pdfs() {
    use super::site_api;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let outsider = app.store.create_user("max@example.com", "Max", "pw", "user").unwrap();
    let site = app.store.create_site(user.id, "Team", "").unwrap();
    let lib = app.store.create_library(user.id, "Docs").unwrap();
    app.store.add_site_drive(site, lib).unwrap();
    app.store.set_site_member(site, anna.id, crate::cloud::Role::Viewer).unwrap();
    let folder = app.store.create_drive_folder(lib, None, "Handbuch", user.id).unwrap();
    let (doc_item, doc) = app.store.create_drive_doc(lib, Some(folder), "Leitfaden", user.id).unwrap();
    app.store.apply_op(doc, user.id, 0, &serde_json::json!(["# Willkommen"])).unwrap();
    let pdf = app.store.create_drive_file(lib, None, "Plan.pdf", 10, "application/pdf", user.id).unwrap();
    let txt = app.store.create_drive_file(lib, None, "notes.txt", 1, "text/plain", user.id).unwrap();
    let xlsx = app.store.create_drive_file(lib, None, "Budget.xlsx", 10, "application/octet-stream", user.id).unwrap();
    let other = app.store.create_library(user.id, "Privat").unwrap();
    let foreign = app.store.create_drive_file(other, None, "x.pdf", 1, "application/pdf", user.id).unwrap();

    let list = site_api::documents(&app, &anna, &format!("site={site}")).unwrap();
    let items: Vec<(String, String)> = list["items"].as_array().unwrap().iter().map(|i| (i["name"].as_str().unwrap().into(), i["path"].as_str().unwrap().into())).collect();
    assert_eq!(items, [("Budget.xlsx".to_string(), String::new()), ("Plan.pdf".into(), String::new()), ("Leitfaden".into(), "Handbuch".into())]);
    assert!(site_api::documents(&app, &outsider, &format!("site={site}")).is_err());

    let page = |item: i64, drive: i64| body(serde_json::json!({ "site": site, "title": "Handbuch", "body": "", "layout": { "sections": [{ "kind": "one", "columns": [[{ "kind": "document", "drive": drive, "item": item }]] }] } }));
    assert!(site_api::save_page(&app, &user, &page(txt, lib)).is_err());
    assert!(site_api::save_page(&app, &user, &page(foreign, lib)).is_err());
    assert!(site_api::save_page(&app, &user, &page(foreign, other)).is_err());
    site_api::save_page(&app, &user, &page(pdf, lib)).unwrap();
    site_api::save_page(&app, &user, &page(xlsx, lib)).unwrap();
    site_api::save_page(&app, &user, &page(doc_item, lib)).unwrap();

    let d = site_api::document(&app, &anna, &format!("site={site}&item={doc_item}")).unwrap();
    assert_eq!(d["content"], "# Willkommen");
    assert_eq!(site_api::document(&app, &anna, &format!("site={site}&item={pdf}")).unwrap()["contentType"], "application/pdf");
    assert!(site_api::document(&app, &anna, &format!("site={site}&item={foreign}")).is_err());
    assert!(site_api::document(&app, &outsider, &format!("site={site}&item={pdf}")).is_err());
}

#[test]
fn page_templates_for_oneself_and_for_notebooks() {
    use super::notebook_api as nb;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let max = app.store.create_user("max@example.com", "Max", "pw", "user").unwrap();
    let book = nb::save(&app, &user, &body(serde_json::json!({ "name": "Team" }))).unwrap()["id"].as_i64().unwrap();
    nb::set_member(&app, &user, &body(serde_json::json!({ "notebook": book, "email": "anna@example.com", "role": "editor" }))).unwrap();
    nb::set_member(&app, &user, &body(serde_json::json!({ "notebook": book, "email": "max@example.com", "role": "viewer" }))).unwrap();
    let own = nb::save_page_template(&app, &anna, &body(serde_json::json!({ "name": "Tagebuch", "body": "# {date}" }))).unwrap()["id"].as_i64().unwrap();
    // Viewers can't add to the notebook; editors can.
    assert!(nb::save_page_template(&app, &max, &body(serde_json::json!({ "name": "X", "notebook": book }))).is_err());
    let shared = nb::save_page_template(&app, &anna, &body(serde_json::json!({ "name": "Protokoll", "body": "## Teilnehmer", "notebook": book }))).unwrap()["id"].as_i64().unwrap();
    let r = nb::page_templates(&app, &max, &format!("notebook={book}")).unwrap();
    assert_eq!((r["mine"].as_array().unwrap().len(), r["notebook"][0]["name"].as_str(), r["notebook"][0]["canDelete"].as_bool(), r["canAddToNotebook"].as_bool()), (0, Some("Protokoll"), Some(false), Some(false)));
    assert_eq!(nb::page_templates(&app, &anna, "").unwrap()["mine"][0]["name"], "Tagebuch");
    // Outsiders see nothing of a notebook.
    let out = app.store.create_user("out@example.com", "Out", "pw", "user").unwrap();
    assert!(nb::page_templates(&app, &out, &format!("notebook={book}")).is_err());
    // Personal templates are only their owner's; the notebook's owner may
    // remove the notebook's.
    assert!(nb::delete_page_template(&app, &user, &body(serde_json::json!({ "id": own }))).is_err());
    assert!(nb::delete_page_template(&app, &max, &body(serde_json::json!({ "id": shared }))).is_err());
    nb::delete_page_template(&app, &user, &body(serde_json::json!({ "id": shared }))).unwrap();
    nb::delete_page_template(&app, &anna, &body(serde_json::json!({ "id": own }))).unwrap();
    assert!(nb::page_templates(&app, &anna, &format!("notebook={book}")).unwrap()["notebook"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn guests_on_a_document_link_see_its_pictures() {
    use axum::http::{HeaderMap, Method, StatusCode};
    let (app, user) = App::test();
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89\0\0\0\nIDATx\x9cc\0\x01\0\0\x05\0\x01\r\n-\xb4\0\0\0\0IEND\xaeB`\x82";
    let shown = app.store.add_image(user.id, png).unwrap();
    let other = app.store.add_image(user.id, png).unwrap();
    let doc = app.store.create_doc(user.id, "Plan").unwrap();
    app.store.apply_op(doc, user.id, 0, &serde_json::json!([format!("![Plan](/mail/api/image/{shown})")])).unwrap();
    let link = app.store.create_link(doc, false, None).unwrap();
    let get = |path: String, query: String| {
        let app = app.clone();
        async move { super::handle(app, Method::GET, &path, &query, &HeaderMap::new(), Bytes::new(), "127.0.0.1".parse().unwrap()).await.status() }
    };
    assert_eq!(get(format!("/mail/api/image/{shown}"), format!("link={link}")).await, StatusCode::OK);
    // Only the pictures that document shows, and only with a valid link.
    assert_eq!(get(format!("/mail/api/image/{other}"), format!("link={link}")).await, StatusCode::NOT_FOUND);
    assert_eq!(get(format!("/mail/api/image/{shown}"), "link=nope".into()).await, StatusCode::NOT_FOUND);
    assert_eq!(get(format!("/mail/api/image/{shown}"), String::new()).await, StatusCode::UNAUTHORIZED);
    app.store.revoke_link(&link).unwrap();
    assert_eq!(get(format!("/mail/api/image/{shown}"), format!("link={link}")).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn single_sign_on_endpoints_fail_safely() {
    use axum::http::{HeaderMap, Method, header};
    let (app, _) = App::test();
    let call = |path: &'static str, query: &'static str, cookie: Option<&'static str>| {
        let app = app.clone();
        async move {
            let mut h = HeaderMap::new();
            if let Some(c) = cookie {
                h.insert(header::COOKIE, c.parse().unwrap());
            }
            super::handle(app, Method::GET, path, query, &h, Bytes::new(), "127.0.0.1".parse().unwrap()).await
        }
    };
    let body = |r: axum::response::Response| async move { String::from_utf8(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap() };
    assert!(body(call("/mail/api/oidc", "", None).await).await.contains("\"enabled\":false"));
    // Not set up: back to the sign-in page with a reason.
    let r = call("/mail/api/oidc/start", "", None).await;
    assert_eq!(r.headers()[header::LOCATION], "http://mail.example.com/auth#sso-error=start");
    app.update_settings(&crate::app::SettingsOverrides { oidc: Some(crate::oidc::OidcSettings { enabled: true, issuer: "https://id.example.invalid".into(), client_id: "ondura".into(), client_secret: "s3cr3t".into(), label: "Keycloak".into() }), ..Default::default() }).unwrap();
    assert!(body(call("/mail/api/oidc", "", None).await).await.contains("\"label\":\"Keycloak\""));
    // An answer without the browser's state cookie, or with another state, is refused.
    let r = call("/mail/api/oidc/callback", "code=abc&state=s1", None).await;
    assert_eq!(r.headers()[header::LOCATION], "http://mail.example.com/auth#sso-error=failed");
    let r = call("/mail/api/oidc/callback", "code=abc&state=s1", Some("ondura_oidc=s2")).await;
    assert_eq!(r.headers()[header::LOCATION], "http://mail.example.com/auth#sso-error=failed");
    let r = call("/mail/api/oidc/callback", "error=access_denied&state=s1", Some("ondura_oidc=s1")).await;
    assert_eq!(r.headers()[header::LOCATION], "http://mail.example.com/auth#sso-error=denied");
    // The secret never goes back out.
    assert_eq!(app.settings_json()["editable"]["oidc"]["secretSet"], true);
    assert!(!app.settings_json().to_string().contains("s3cr3t"));
}

#[tokio::test]
async fn saml_sign_in() {
    use axum::http::{HeaderMap, Method, header};
    use base64::Engine;
    let (app, user) = App::test();
    let get = |path: &'static str| {
        let app = app.clone();
        async move { super::handle(app, Method::GET, path, "", &HeaderMap::new(), Bytes::new(), "127.0.0.1".parse().unwrap()).await }
    };
    let acs = |form: String, cookie: Option<String>| {
        let app = app.clone();
        async move {
            let mut h = HeaderMap::new();
            h.insert(header::CONTENT_TYPE, "application/x-www-form-urlencoded".parse().unwrap());
            if let Some(c) = cookie {
                h.insert(header::COOKIE, c.parse().unwrap());
            }
            super::handle(app, Method::POST, "/mail/api/saml/acs", "", &h, Bytes::from(form), "127.0.0.1".parse().unwrap()).await
        }
    };
    // Not set up.
    assert_eq!(get("/mail/api/saml/start").await.headers()[header::LOCATION], "http://mail.example.com/auth#sso-error=start");
    let pem = crate::smime::cert::to_pem(&crate::smime::testdata::cert_der());
    app.update_settings(&crate::app::SettingsOverrides { saml: Some(crate::saml::SamlSettings { enabled: true, sso_url: "https://idp.example.com/sso".into(), certificate: pem, label: "ADFS".into(), ..Default::default() }), ..Default::default() }).unwrap();
    assert!(get("/mail/api/saml/metadata").await.status().is_success());
    // Off to the provider with a request and a state cookie.
    let r = get("/mail/api/saml/start").await;
    let loc = r.headers()[header::LOCATION].to_str().unwrap().to_string();
    assert!(loc.starts_with("https://idp.example.com/sso?SAMLRequest="));
    let cookie = r.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
    let state = cookie.trim_start_matches("ondura_saml=").to_string();
    let packed = super::mail_api::decode(loc.split("SAMLRequest=").nth(1).unwrap().split('&').next().unwrap());
    let req = String::from_utf8(crate::zipread::inflate(&base64::engine::general_purpose::STANDARD.decode(packed).unwrap(), 1 << 20).unwrap()).unwrap();
    let id = req.split("ID=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
    let host = app.hostname().to_string();
    let resp = crate::saml::tests::signed_response(&crate::saml::entity_id_for(&host), &crate::saml::acs_for(&host), &id, &user.email, crate::store::now());
    let form = |r: &str, st: &str| format!("SAMLResponse={}&RelayState={st}", crate::saml::url_encode(&base64::engine::general_purpose::STANDARD.encode(r)));
    // Without the browser's cookie it is refused.
    assert_eq!(acs(form(&resp, &state), None).await.headers()[header::LOCATION], "http://mail.example.com/auth#sso-error=failed");
    // That spent the attempt; a new one signs in.
    let r = get("/mail/api/saml/start").await;
    let loc = r.headers()[header::LOCATION].to_str().unwrap().to_string();
    let cookie = r.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_string();
    let state = cookie.trim_start_matches("ondura_saml=").to_string();
    let packed = super::mail_api::decode(loc.split("SAMLRequest=").nth(1).unwrap().split('&').next().unwrap());
    let req = String::from_utf8(crate::zipread::inflate(&base64::engine::general_purpose::STANDARD.decode(packed).unwrap(), 1 << 20).unwrap()).unwrap();
    let id = req.split("ID=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
    let resp = crate::saml::tests::signed_response(&crate::saml::entity_id_for(&host), &crate::saml::acs_for(&host), &id, &user.email, crate::store::now());
    let r = acs(form(&resp, &state), Some(cookie.clone())).await;
    assert!(r.status().is_success(), "{:?}", r.headers());
    assert!(r.headers().get_all(header::SET_COOKIE).iter().any(|c| c.to_str().unwrap().contains("HttpOnly") && !c.to_str().unwrap().starts_with("ondura_saml")));
    // The same answer again is refused.
    assert_eq!(acs(form(&resp, &state), Some(cookie)).await.headers()[header::LOCATION], "http://mail.example.com/auth#sso-error=failed");
}

/// Who the provider vouches for is the account with that very address: with
/// a catch-all alias, someone the provider knows but this server doesn't
/// must not end up in the account that takes the domain's other mail.
#[tokio::test]
async fn single_sign_on_opens_the_accounts_own_address_only() {
    use axum::http::{HeaderMap, header};
    let (app, user) = App::test();
    app.store.add_alias("@example.com", user.id).unwrap();
    app.store.add_alias("chef@example.com", user.id).unwrap();
    let signed_in = |email: &str| {
        let r = super::sso_sign_in(&app, email, &HeaderMap::new(), "203.0.113.5".parse().unwrap(), "x=");
        r.headers().get_all(header::SET_COOKIE).iter().any(|c| c.to_str().unwrap().starts_with("ondura_webmail="))
    };
    for yes in ["niklas@example.com", "chef@example.com"] {
        assert!(signed_in(yes), "{yes}");
    }
    for no in ["new-colleague@example.com", "niklas+x@example.com", "@example.com", "someone\\niklas@example.com", "niklas"] {
        assert!(!signed_in(no), "{no}");
    }
    assert_eq!(app.store.sessions_of(user.id).unwrap().len(), 2);
}

#[tokio::test]
async fn chat_between_accounts() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let out = app.store.create_user("out@example.com", "Out", "pw", "user").unwrap();
    app.store.create_user("team@example.com", "Team", "pw", "shared").unwrap();
    assert!(chat::open(&app, &user, &body(serde_json::json!({ "email": "team@example.com" }))).await.is_err());
    assert!(chat::open(&app, &user, &body(serde_json::json!({ "email": "niemand@example.com" }))).await.is_err());
    let d = chat::open(&app, &user, &body(serde_json::json!({ "email": "Anna@example.com" }))).await.unwrap()["id"].as_i64().unwrap();
    chat::post(&app, &user, &body(serde_json::json!({ "chat": d, "body": "Hast du kurz Zeit?" }))).unwrap();
    let l = chat::list(&app, &anna).unwrap();
    assert_eq!((l["unread"].as_i64(), l["chats"][0]["last"]["body"].as_str()), (Some(1), Some("Hast du kurz Zeit?")));
    // Outsiders see nothing and can't write.
    assert!(chat::get(&app, &out, &format!("id={d}")).is_err());
    assert!(chat::post(&app, &out, &body(serde_json::json!({ "chat": d, "body": "x" }))).is_err());
    // Only the author edits; direct chats take no more people.
    let m = chat::get(&app, &anna, &format!("id={d}")).unwrap()["messages"][0]["id"].as_i64().unwrap();
    assert!(chat::edit(&app, &anna, &body(serde_json::json!({ "id": m, "body": "x" })), false).is_err());
    chat::edit(&app, &user, &body(serde_json::json!({ "id": m, "body": "Hast du gleich Zeit?" })), false).unwrap();
    assert!(chat::add_member(&app, &user, &body(serde_json::json!({ "chat": d, "email": "out@example.com" }))).is_err());
    chat::read(&app, &anna, &body(serde_json::json!({ "chat": d }))).unwrap();
    assert_eq!(chat::unread(&app, &anna).unwrap()["unread"], 0);
    // A group, with someone added later.
    let g = chat::open(&app, &user, &body(serde_json::json!({ "emails": ["anna@example.com"], "name": "Messe" }))).await.unwrap()["id"].as_i64().unwrap();
    chat::add_member(&app, &anna, &body(serde_json::json!({ "chat": g, "email": "out@example.com" }))).unwrap();
    assert_eq!(chat::get(&app, &out, &format!("id={g}")).unwrap()["members"].as_array().unwrap().len(), 3);
    chat::rename(&app, &out, &body(serde_json::json!({ "chat": g, "name": "Messe 2027" }))).unwrap();
    chat::leave(&app, &out, &body(serde_json::json!({ "chat": g }))).unwrap();
    assert!(chat::get(&app, &out, &format!("id={g}")).is_err());
    // Waiting returns once something happens.
    let seq = chat::list(&app, &user).unwrap()["seq"].as_i64().unwrap();
    let app2 = app.clone();
    let me = user.clone();
    let waiter = tokio::spawn(async move { chat::wait(&app, &me, &format!("seq={seq}")).await.unwrap()["seq"].as_i64().unwrap() });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    chat::post(&app2, &anna, &body(serde_json::json!({ "chat": d, "body": "Ja" }))).unwrap();
    assert!(waiter.await.unwrap() > seq);
}

#[tokio::test]
async fn chat_files_and_mentions() {
    use super::chat_api as chat;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna Becker", "pw", "user").unwrap();
    let out = app.store.create_user("out@example.com", "Out", "pw", "user").unwrap();
    let g = chat::open(&app, &user, &body(serde_json::json!({ "emails": ["anna@example.com"], "name": "Messe" }))).await.unwrap()["id"].as_i64().unwrap();
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    // Only people in the conversation send files, and not empty ones.
    assert!(chat::upload(&app, &out, &format!("chat={g}&name=a.png"), &h, &Bytes::from_static(b"png")).is_err());
    assert!(chat::upload(&app, &user, &format!("chat={g}&name=a.png"), &h, &Bytes::new()).is_err());
    let r = chat::upload(&app, &user, &format!("chat={g}&name=Stand%20Plan.png&text=F%C3%BCr%20%40anna"), &h, &Bytes::from_static(b"png")).unwrap();
    let f = r["message"]["file"]["id"].as_i64().unwrap();
    assert_eq!((r["message"]["file"]["name"].as_str(), r["message"]["body"].as_str()), (Some("Stand Plan.png"), Some("Für @anna")));
    let got = chat::download(&app, &anna, &f.to_string());
    assert_eq!(got.status(), StatusCode::OK);
    assert_eq!(got.headers()[header::CONTENT_TYPE], "image/png");
    assert!(got.headers()["Content-Security-Policy"].to_str().unwrap().contains("sandbox"));
    assert_eq!(chat::download(&app, &out, &f.to_string()).status(), StatusCode::NOT_FOUND);
    // The mention lands in Anna's bell, not in the author's.
    let bell = app.store.activities(anna.id, 10).unwrap();
    assert_eq!(bell.iter().map(|a| (a.kind.as_str(), a.subject.as_str(), a.link.clone())).collect::<Vec<_>>(), [("chat_mention", "Messe", format!("/meet/{g}?msg={}", r["message"]["id"]))]);
    chat::post(&app, &user, &body(serde_json::json!({ "chat": g, "body": "@Niklas notiere ich mir" }))).unwrap();
    assert!(app.store.activities(user.id, 10).unwrap().iter().all(|a| a.kind != "chat_mention"));
    // Deleting the message hides the file; its author can undo that for an
    // hour, then the file is removed.
    let mid = r["message"]["id"].as_i64().unwrap();
    chat::edit(&app, &user, &body(serde_json::json!({ "id": mid })), true).unwrap();
    assert_eq!(chat::download(&app, &anna, &f.to_string()).status(), StatusCode::NOT_FOUND);
    assert!(chat::restore(&app, &anna, &body(serde_json::json!({ "id": mid }))).is_err());
    chat::restore(&app, &user, &body(serde_json::json!({ "id": mid }))).unwrap();
    assert_eq!(chat::download(&app, &anna, &f.to_string()).status(), StatusCode::OK);
    chat::edit(&app, &user, &body(serde_json::json!({ "id": mid })), true).unwrap();
    let file = app.cfg.cloud.files_dir(&app.cfg.data_dir).join("chat-files").join(g.to_string()).join(f.to_string());
    chat::purge_deleted(&app);
    assert!(file.exists());
    app.store.db().execute("UPDATE chat_messages SET edited = edited - 4000 WHERE id = ?1", [mid]).unwrap();
    chat::purge_deleted(&app);
    assert!(!file.exists());
    assert!(chat::restore(&app, &user, &body(serde_json::json!({ "id": mid }))).is_err());
}

#[tokio::test]
async fn chat_forward_save_pin_and_format() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let max = app.store.create_user("max@example.com", "Max", "pw", "user").unwrap();
    let g = chat::open(&app, &user, &body(serde_json::json!({ "emails": ["anna@example.com"], "name": "Team" }))).await.unwrap()["id"].as_i64().unwrap();
    let r = chat::post(&app, &user, &body(serde_json::json!({ "chat": g, "body": "**Wichtig:** @[Anna](anna@example.com) bitte lesen", "fmt": true, "importance": 2 }))).unwrap();
    let mid = r["message"]["id"].as_i64().unwrap();
    assert_eq!(r["message"]["fmt"], true);
    assert_eq!(r["message"]["importance"], 2);
    // The mention reaches Anna's bell as plain text.
    let bell = app.store.activities(anna.id, 10).unwrap();
    assert_eq!(bell[0].detail, "Wichtig: @Anna bitte lesen");
    // Urgent and unread: Anna is reminded.
    assert_eq!(app.store.urgent_unread(anna.id, 0).unwrap().len(), 1);
    assert!(app.store.urgent_unread(user.id, 0).unwrap().is_empty());
    // Pinned for everyone in the chat.
    chat::pin(&app, &anna, &body(serde_json::json!({ "id": mid, "on": true }))).unwrap();
    let got = chat::get(&app, &user, &format!("id={g}")).unwrap();
    assert_eq!(got["pins"][0]["message"]["id"], mid);
    assert_eq!(got["pins"][0]["by"], "Anna");
    assert!(chat::pin(&app, &max, &body(serde_json::json!({ "id": mid, "on": true }))).is_err());
    // Saved for oneself only.
    chat::save(&app, &anna, &body(serde_json::json!({ "id": mid, "on": true }))).unwrap();
    assert_eq!(chat::saved(&app, &anna).unwrap()["saved"][0]["message"]["id"], mid);
    assert!(chat::saved(&app, &user).unwrap()["saved"].as_array().unwrap().is_empty());
    assert_eq!(chat::get(&app, &anna, &format!("id={g}")).unwrap()["messages"][0]["saved"], true);
    // Forwarded to Max, who gets a new one-to-one chat with the original quoted.
    let f = chat::forward(&app, &anna, &body(serde_json::json!({ "id": mid, "emails": ["max@example.com"], "comment": "FYI" }))).unwrap();
    let to = f["sent"][0]["chat"].as_i64().unwrap();
    let seen = chat::get(&app, &max, &format!("id={to}")).unwrap();
    let m = &seen["messages"][0];
    assert_eq!(m["body"], "FYI");
    assert_eq!(m["forward"]["author"], app.store.user(user.id).unwrap().unwrap().name);
    assert_eq!(m["forward"]["chat"], "Team");
    assert_eq!(m["forward"]["fmt"], true);
    // Max can't forward from a chat he is not in.
    assert!(chat::forward(&app, &max, &body(serde_json::json!({ "id": mid, "chats": [to] }))).is_err());
    // Any emoji as a reaction.
    chat::react(&app, &anna, &body(serde_json::json!({ "id": mid, "emoji": "🎉" }))).unwrap();
    // Unread from a message on.
    chat::read(&app, &anna, &body(serde_json::json!({ "chat": g }))).unwrap();
    chat::settings(&app, &anna, &body(serde_json::json!({ "chat": g, "unreadFrom": mid }))).unwrap();
    assert_eq!(app.store.chat_unread(anna.id).unwrap(), 1);
}

#[tokio::test]
async fn chat_files_and_photos_tabs() {
    use super::chat_api as chat;
    use axum::http::{HeaderMap, HeaderValue, header};
    let (app, user) = App::test();
    app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let out = app.store.create_user("out@example.com", "Out", "pw", "user").unwrap();
    let d = chat::open(&app, &user, &body(serde_json::json!({ "email": "anna@example.com" }))).await.unwrap()["id"].as_i64().unwrap();
    let send = |name: &str, ct: &'static str| {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
        chat::upload(&app, &user, &format!("chat={d}&name={name}"), &h, &Bytes::from_static(b"GIF89a")).unwrap()["message"]["id"].as_i64().unwrap()
    };
    send("a.png", "image/png");
    send("b.pdf", "application/pdf");
    let gone = send("c.gif", "image/gif");
    send("d.gif", "image/gif");
    // More messages than one page of the conversation: the tabs still list everything.
    for i in 0..60 {
        chat::post(&app, &user, &body(serde_json::json!({ "chat": d, "body": format!("{i}") }))).unwrap();
    }
    chat::edit(&app, &user, &body(serde_json::json!({ "id": gone })), true).unwrap();
    let names = |q: &str| chat::files(&app, &user, &format!("chat={d}{q}")).unwrap()["files"].as_array().unwrap().iter().map(|m| m["file"]["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(names("&pictures=1"), ["d.gif", "a.png"]);
    assert_eq!(names(""), ["b.pdf"]);
    assert!(chat::files(&app, &out, &format!("chat={d}")).is_err());
    // Without a GIPHY key the search isn't offered and nothing is fetched.
    let r = chat::gif_search(&app, "q=hallo").await.unwrap();
    assert_eq!((r["enabled"].as_bool(), r["search"].as_bool()), (Some(true), Some(false)));
    assert!(chat::gif_send(&app, &user, &body(serde_json::json!({ "chat": d, "id": "abc123" }))).await.is_err());
}

#[tokio::test]
async fn meeting_rooms_get_a_conversation() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let room = app.store.create_meeting_room(user.id, "Planung").unwrap();
    let c = app.store.join_meeting_chat(&room, user.id).unwrap();
    assert_eq!(app.store.join_meeting_chat(&room, anna.id).unwrap(), c);
    let list = chat::list(&app, &anna).unwrap();
    let row = list["chats"].as_array().unwrap().iter().find(|x| x["id"] == c).unwrap().clone();
    assert_eq!((row["kind"].as_str(), row["name"].as_str()), (Some("meeting"), Some("Planung")));
    assert!(row["meeting"]["url"].as_str().unwrap().ends_with(&room.token));
    assert_eq!(chat::get(&app, &user, &format!("id={c}")).unwrap()["members"].as_array().unwrap().len(), 2);
}

#[test]
fn an_old_meeting_link_leads_into_no_other_conversation() {
    let (app, anna) = App::test();
    let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
    let mallory = app.store.create_user("mallory@example.com", "Mallory", "pw", "user").unwrap();
    // A meeting whose conversation is gone, since everyone left it.
    let room = app.store.create_meeting_room(mallory.id, "Leer").unwrap();
    let old = app.store.join_meeting_chat(&room, mallory.id).unwrap();
    app.store.leave_chat(old, mallory.id).unwrap();
    assert!(app.store.chat(old).unwrap().is_none());
    // The next conversation of two others is not the meeting's.
    let private = app.store.direct_chat(anna.id, ben.id).unwrap();
    let again = app.store.join_meeting_chat(&room, mallory.id).unwrap();
    assert_ne!(again, private);
    assert!(app.store.chat_joined(private, mallory.id).unwrap().is_none());
}

#[test]
fn a_new_account_inherits_nothing() {
    let (app, anna) = App::test();
    let former = app.store.create_user("former@example.com", "Former", "pw", "user").unwrap();
    let ben = app.store.create_user("zzz@example.com", "Ben", "pw", "user").unwrap();
    app.store.delete_user(ben.id).unwrap();
    let chat = app.store.group_chat("Team", anna.id, &[former.id]).unwrap();
    let said = app.store.post_chat_reply(chat, former.id, "Bis morgen!", None).unwrap();
    app.store.delete_user(former.id).unwrap();
    // Whoever comes next is someone else, also to the messages that stay.
    let new = app.store.create_user("new@example.com", "New", "pw", "user").unwrap();
    assert!(new.id > former.id && new.id > ben.id);
    let m = app.store.chat_message(said.id).unwrap().unwrap();
    assert!(m.user_id != new.id && m.author != "New", "{m:?}");
}

#[tokio::test]
async fn calls_in_conversations() {
    use super::calls_api as calls;
    use super::chat_api as chat;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let out = app.store.create_user("out@example.com", "Out", "pw", "user").unwrap();
    let d = chat::open(&app, &user, &body(serde_json::json!({ "email": "anna@example.com" }))).await.unwrap()["id"].as_i64().unwrap();
    // Outsiders can't call into a conversation.
    assert!(calls::start(&app, &out, &body(serde_json::json!({ "chat": d }))).await.is_err());
    let w0 = calls::wait(&app, &anna, "after=-1").await.unwrap()["seq"].as_i64().unwrap();
    let c = calls::start(&app, &user, &body(serde_json::json!({ "chat": d, "video": true }))).await.unwrap();
    let id = c["call"]["id"].as_i64().unwrap();
    assert_eq!(c["call"]["ringing"][0]["email"], "anna@example.com");
    // It rings for Anna, with the caller's name; a new window sees it ringing too.
    let w = calls::wait(&app, &anna, &format!("after={w0}")).await.unwrap();
    assert_eq!((w["signals"][0]["kind"].as_str(), w["signals"][0]["name"].as_str()), (Some("ring"), Some("Niklas Linz")));
    assert_eq!(w["signals"][0]["email"].as_str(), Some(user.email.as_str()));
    assert_eq!(calls::wait(&app, &anna, "after=-1").await.unwrap()["ringing"][0]["id"].as_i64(), Some(id));
    assert!(calls::join(&app, &out, &body(serde_json::json!({ "call": id }))).is_err());
    assert!(calls::active(&app, &out, &format!("chat={d}")).is_err());
    let j = calls::join(&app, &anna, &body(serde_json::json!({ "call": id }))).unwrap();
    assert_eq!(j["call"]["members"].as_array().unwrap().len(), 2);
    // Connection messages pass between the two, not to others.
    calls::signal(&app, &anna, &body(serde_json::json!({ "call": id, "to": user.id, "data": { "sdp": { "type": "offer", "sdp": "v=0" } } }))).unwrap();
    assert!(calls::signal(&app, &out, &body(serde_json::json!({ "call": id, "to": user.id, "data": {} }))).is_err());
    let w = calls::wait(&app, &user, "after=0").await.unwrap();
    assert!(w["signals"].as_array().unwrap().iter().any(|s| s["kind"] == "signal" && s["data"]["sdp"]["type"] == "offer" && s["from"] == anna.id));
    calls::leave(&app, &user, &body(serde_json::json!({ "call": id }))).unwrap();
    assert_eq!(calls::leave(&app, &anna, &body(serde_json::json!({ "call": id }))).unwrap()["ended"], true);
    assert!(calls::active(&app, &user, &format!("chat={d}")).unwrap()["call"].is_null());
    // A call nobody answers is a missed call in the bell.
    let c = calls::start(&app, &user, &body(serde_json::json!({ "chat": d }))).await.unwrap();
    calls::leave(&app, &user, &body(serde_json::json!({ "call": c["call"]["id"] }))).unwrap();
    let bell = app.store.activities(anna.id, 5).unwrap();
    assert_eq!((bell[0].kind.as_str(), bell[0].link.clone()), ("call_missed", format!("/meet/{d}")));
    // Declining tells the caller and leaves no notice.
    let c = calls::start(&app, &user, &body(serde_json::json!({ "chat": d }))).await.unwrap();
    let cid = c["call"]["id"].as_i64().unwrap();
    calls::decline(&app, &anna, &body(serde_json::json!({ "call": cid }))).unwrap();
    let w = calls::wait(&app, &user, "after=0").await.unwrap();
    assert_eq!(w["signals"].as_array().unwrap().last().unwrap()["kind"], "declined");
    calls::leave(&app, &user, &body(serde_json::json!({ "call": cid }))).unwrap();
    assert_eq!(app.store.activities(anna.id, 5).unwrap().iter().filter(|a| a.kind == "call_missed").count(), 1);
    // Whoever blocked somebody isn't rung by them: not in their own
    // conversation, not through a group, and not from another call.
    chat::block(&app, &anna, &body(serde_json::json!({ "email": user.email, "block": true }))).unwrap();
    assert!(calls::start(&app, &user, &body(serde_json::json!({ "chat": d }))).await.is_err());
    let g = chat::open(&app, &user, &body(serde_json::json!({ "name": "Runde", "emails": ["anna@example.com", "out@example.com"] }))).await.unwrap()["id"].as_i64().unwrap();
    let c = calls::start(&app, &user, &body(serde_json::json!({ "chat": g }))).await.unwrap()["call"].clone();
    assert_eq!(c["ringing"].as_array().unwrap().iter().map(|p| p["email"].as_str().unwrap()).collect::<Vec<_>>(), ["out@example.com"]);
    let invite = |email: &str| body(serde_json::json!({ "call": c["id"], "emails": [email, email] }));
    assert!(calls::invite(&app, &user, &invite("anna@example.com")).await.is_err());
    // She can still join the group's call.
    calls::join(&app, &anna, &body(serde_json::json!({ "call": c["id"] }))).unwrap();
    // STUN/TURN servers from the settings.
    app.update_settings(&crate::app::SettingsOverrides { ice: Some(crate::calls::IceSettings { urls: vec!["stun:stun.example.com:3478".into()], ..Default::default() }), ..Default::default() }).unwrap();
    assert_eq!(calls::ice(&app, &user).unwrap()["iceServers"][0]["urls"][0], "stun:stun.example.com:3478");
}

#[tokio::test]
async fn meeting_rooms_with_guests() {
    use super::meet_api as meet;
    use axum::http::{HeaderMap, HeaderValue, Method};
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let r = meet::create(&app, &user, &body(serde_json::json!({ "title": "Kickoff" }))).unwrap();
    let token = r["token"].as_str().unwrap().to_string();
    assert!(r["url"].as_str().unwrap().ends_with(&format!("/meet/join/{token}")));
    let none = HeaderMap::new();
    let call = |who: Option<crate::store::User>, m: Method, sub: &str, h: HeaderMap, b: serde_json::Value| {
        let app = app.clone();
        let path = if sub.is_empty() { token.clone() } else { format!("{token}/{sub}") };
        async move { meet::handle(&app, who, &m, &path, "after=0", &h, &body(b)).await }
    };
    // The join page tells everyone about the meeting; unknown links are 404.
    let info = call(None, Method::GET, "", none.clone(), serde_json::json!({})).await.unwrap();
    assert_eq!((info["title"].as_str(), info["owner"].as_str(), info["running"].as_bool(), info["me"].is_null()), (Some("Kickoff"), Some("Niklas Linz"), Some(false), true));
    assert!(meet::handle(&app, None, &Method::GET, &"0".repeat(32), "", &none, &body(serde_json::json!({}))).await.is_err());
    // Without an account or a guest key nothing else works.
    assert!(call(None, Method::POST, "join", none.clone(), serde_json::json!({})).await.is_err());
    assert!(call(None, Method::POST, "guest", none.clone(), serde_json::json!({ "name": "  " })).await.is_err());
    let g = call(None, Method::POST, "guest", none.clone(), serde_json::json!({ "name": "Gast Müller" })).await.unwrap();
    let gid = g["id"].as_i64().unwrap();
    let mut gh = HeaderMap::new();
    gh.insert("X-Ondura-Guest", HeaderValue::from_str(g["key"].as_str().unwrap()).unwrap());
    // The guest waits; the organizer joins and sees them in the lobby.
    assert_eq!(call(None, Method::POST, "join", gh.clone(), serde_json::json!({})).await.unwrap()["waiting"], true);
    let j = call(Some(user.clone()), Method::POST, "join", none.clone(), serde_json::json!({ "video": true })).await.unwrap();
    assert_eq!(j["call"]["lobby"][0]["name"], "Gast Müller");
    // A guest can't let others in; someone in the call can.
    assert!(call(None, Method::POST, "admit", gh.clone(), serde_json::json!({ "guest": gid })).await.is_err());
    assert!(call(Some(anna.clone()), Method::POST, "admit", none.clone(), serde_json::json!({ "guest": gid })).await.is_err());
    call(Some(user.clone()), Method::POST, "admit", none.clone(), serde_json::json!({ "guest": gid })).await.unwrap();
    let w = call(None, Method::GET, "wait", gh.clone(), serde_json::json!({})).await.unwrap();
    assert!(w["signals"].as_array().unwrap().iter().any(|s| s["kind"] == "admitted"));
    let j = call(None, Method::POST, "join", gh.clone(), serde_json::json!({})).await.unwrap();
    let cid = j["call"]["id"].as_i64().unwrap();
    assert_eq!(j["call"]["members"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect::<Vec<_>>(), ["Niklas Linz", "Gast Müller"]);
    // Connection messages between guest and organizer; a key works only for its room.
    call(None, Method::POST, "signal", gh.clone(), serde_json::json!({ "call": cid, "to": user.id, "data": { "ice": {} } })).await.unwrap();
    let other = meet::create(&app, &anna, &body(serde_json::json!({}))).unwrap()["token"].as_str().unwrap().to_string();
    assert!(meet::handle(&app, None, &Method::GET, &format!("{other}/wait"), "after=0", &gh, &body(serde_json::json!({}))).await.is_err());
    // Signed-in people join directly.
    let a = call(Some(anna.clone()), Method::POST, "join", none.clone(), serde_json::json!({})).await.unwrap();
    assert_eq!(call(None, Method::GET, "", none.clone(), serde_json::json!({})).await.unwrap()["people"], 3);
    // They see each other's addresses, a guest sees names only.
    assert_eq!(a["call"]["members"][0]["email"], user.email.as_str());
    let j = call(None, Method::POST, "join", gh.clone(), serde_json::json!({})).await.unwrap();
    assert_eq!(j["call"]["members"].as_array().unwrap().len(), 3);
    assert!(!j.to_string().contains("@example.com"), "{j}");
    let w = call(None, Method::GET, "wait", gh.clone(), serde_json::json!({})).await.unwrap();
    assert!(w["signals"].as_array().unwrap().iter().any(|s| s["kind"] == "joined" && s["name"] == "Anna") && !w.to_string().contains("@example.com"), "{w}");
    // A second guest outside: only the people inside learn of them, and the
    // relay is for those in the call.
    let g2 = call(None, Method::POST, "guest", none.clone(), serde_json::json!({ "name": "Zweiter" })).await.unwrap();
    let mut gh2 = HeaderMap::new();
    gh2.insert("X-Ondura-Guest", HeaderValue::from_str(g2["key"].as_str().unwrap()).unwrap());
    assert_eq!(call(None, Method::POST, "join", gh2.clone(), serde_json::json!({})).await.unwrap()["waiting"], true);
    assert!(call(None, Method::POST, "join", gh.clone(), serde_json::json!({})).await.unwrap()["call"]["lobby"].as_array().unwrap().is_empty());
    assert!(call(None, Method::GET, "ice", gh.clone(), serde_json::json!({})).await.is_ok() && call(None, Method::GET, "ice", gh2, serde_json::json!({})).await.is_err());
    // Taken out by the organizer, the guest waits outside again.
    app.calls.remove_person(cid, user.id, gid, crate::store::now()).unwrap();
    assert!(call(None, Method::GET, "ice", gh.clone(), serde_json::json!({})).await.is_err());
    assert_eq!(call(None, Method::POST, "join", gh.clone(), serde_json::json!({})).await.unwrap()["waiting"], true);
    call(Some(user.clone()), Method::POST, "admit", none.clone(), serde_json::json!({ "guest": gid })).await.unwrap();
    assert_eq!(call(None, Method::POST, "join", gh.clone(), serde_json::json!({})).await.unwrap()["call"]["id"].as_i64(), Some(cid));
    for (w, h) in [(None, gh.clone()), (Some(user.clone()), none.clone()), (Some(anna.clone()), none.clone())] {
        call(w, Method::POST, "leave", h, serde_json::json!({})).await.unwrap();
    }
    assert_eq!(call(None, Method::GET, "", none.clone(), serde_json::json!({})).await.unwrap()["running"], false);
    // After the meeting, the guest has to be let in again.
    assert_eq!(call(None, Method::POST, "join", gh, serde_json::json!({})).await.unwrap()["waiting"], true);
}

#[tokio::test]
async fn webinar_attendees_see_the_presenters_only() {
    use super::meet_api as meet;
    use axum::http::{HeaderMap, HeaderValue, Method};
    let (app, user) = App::test();
    let now = crate::store::now();
    let r = meet::create_webinar(&app, &user, &body(serde_json::json!({ "title": "Neues", "start": now, "end": now + 3600 }))).unwrap();
    let token = r["token"].as_str().unwrap().to_string();
    let call = |who: Option<crate::store::User>, sub: &str, h: HeaderMap, b: serde_json::Value| {
        let (app, path) = (app.clone(), format!("{token}/{sub}"));
        async move { meet::handle(&app, who, &Method::POST, &path, "", &h, &body(b)).await }
    };
    let j = call(Some(user.clone()), "join", HeaderMap::new(), serde_json::json!({})).await.unwrap();
    let cid = j["call"]["id"].as_i64().unwrap();
    let mut guests = Vec::new();
    for name in ["Erste", "Zweiter"] {
        let g = call(None, "guest", HeaderMap::new(), serde_json::json!({ "name": name })).await.unwrap();
        let mut h = HeaderMap::new();
        h.insert("X-Ondura-Guest", HeaderValue::from_str(g["key"].as_str().unwrap()).unwrap());
        let j = call(None, "join", h.clone(), serde_json::json!({})).await.unwrap();
        assert_eq!(j["attendee"], true);
        guests.push((g["id"].as_i64().unwrap(), h, j));
    }
    // The second one learns of the presenter and themselves, not of the first.
    let c = &guests[1].2["call"];
    let names: Vec<&str> = c["members"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
    assert_eq!((names, c["attendees"].clone()), (vec!["Niklas Linz", "Zweiter"], serde_json::json!([guests[1].0])));
    // The presenter sees everyone.
    let j = call(Some(user.clone()), "join", HeaderMap::new(), serde_json::json!({})).await.unwrap();
    assert_eq!((j["call"]["members"].as_array().unwrap().len(), j["call"]["attendees"].as_array().unwrap().len()), (3, 2));
    // Who was taken out stays out until the webinar is over.
    app.calls.remove_person(cid, user.id, guests[0].0, now).unwrap();
    assert_eq!(call(None, "join", guests[0].1.clone(), serde_json::json!({})).await.unwrap_err().0, StatusCode::FORBIDDEN);
    assert!(call(None, "join", guests[1].1.clone(), serde_json::json!({})).await.is_ok());
}

#[test]
fn a_form_for_the_organisation_shows_its_questions_inside_only() {
    use super::forms_api as forms;
    use axum::http::Method;
    let (app, user) = App::test();
    let get = |who: Option<crate::store::User>, token: &str| forms::handle_public(&app, who, &Method::GET, token, &Bytes::new()).unwrap();
    let make = |who: &str| {
        let spec = serde_json::json!({ "who": who, "questions": [{ "id": "q1", "k": "text", "q": "Wie hoch ist dein Gehalt?" }] });
        forms::save(&app, &user, &body(serde_json::json!({ "title": "Umfrage", "spec": spec }))).unwrap()["token"].as_str().unwrap().to_string()
    };
    let open = make("anyone");
    assert!(get(None, &open).to_string().contains("Gehalt"));
    let inside = make("org");
    let v = get(None, &inside);
    assert!(v["needsSignIn"] == true && !v.to_string().contains("Gehalt"), "{v}");
    assert!(get(Some(user.clone()), &inside).to_string().contains("Gehalt"));
}

#[tokio::test]
async fn pages_of_an_account_turned_off_close() {
    use super::{bookings_api as bookings, site_api as sa};
    use axum::http::Method;
    let (app, _) = App::test();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let page = bookings::save(&app, &bob, &body(serde_json::json!({ "title": "Beratung", "spec": { "duration": 30, "horizon": 14, "days": (0..7).map(|d| serde_json::json!([d, "00:00", "23:00"])).collect::<Vec<_>>() } }))).unwrap();
    let token = page["token"].as_str().unwrap().to_string();
    let site = sa::save(&app, &bob, &body(serde_json::json!({ "name": "Team" }))).unwrap()["id"].as_i64().unwrap();
    let feed = sa::feed(&app, &bob, &body(serde_json::json!({ "site": site }))).unwrap()["path"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
    let slots = || async { bookings::handle_public(&app, None, &Method::GET, &token, "", &Bytes::new()).await.unwrap()["slots"].as_array().unwrap().len() };
    assert!(slots().await > 0 && sa::feed_ics(&app, &feed).status().is_success());
    app.store.update_user(bob.id, None, None, None, Some(false)).unwrap();
    assert_eq!((slots().await, sa::feed_ics(&app, &feed).status()), (0, StatusCode::NOT_FOUND));
}

#[tokio::test]
async fn chat_typing_reading_and_reacting() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let out = app.store.create_user("out@example.com", "Out", "pw", "user").unwrap();
    let d = chat::open(&app, &user, &body(serde_json::json!({ "email": "anna@example.com" }))).await.unwrap()["id"].as_i64().unwrap();
    // Typing reaches the others, not the writer; outsiders can't.
    chat::typing(&app, &user, &body(serde_json::json!({ "chat": d }))).unwrap();
    assert!(chat::typing(&app, &out, &body(serde_json::json!({ "chat": d }))).is_err());
    let w = super::calls_api::wait_for(&app, anna.id, "after=0").await.unwrap();
    assert_eq!((w["signals"][0]["kind"].as_str(), w["signals"][0]["chat"].as_i64(), w["signals"][0]["data"]["name"].as_str()), (Some("typing"), Some(d), Some("Niklas Linz")));
    assert!(app.calls.poll(user.id, 0, crate::store::now()).0.is_empty());
    // An answer with a reaction; reading tells the writer once.
    let m = chat::post(&app, &user, &body(serde_json::json!({ "chat": d, "body": "Frage" }))).unwrap()["message"]["id"].as_i64().unwrap();
    let r = chat::post(&app, &anna, &body(serde_json::json!({ "chat": d, "body": "Antwort", "reply_to": m }))).unwrap();
    assert_eq!(r["message"]["reply"]["text"], "Frage");
    assert_eq!(chat::react(&app, &anna, &body(serde_json::json!({ "id": m, "emoji": "👍" }))).unwrap()["on"], true);
    assert!(chat::react(&app, &out, &body(serde_json::json!({ "id": m, "emoji": "👍" }))).is_err());
    assert_eq!(chat::get(&app, &user, &format!("id={d}")).unwrap()["messages"][0]["reactions"][0]["users"][0], anna.id);
    chat::read(&app, &user, &body(serde_json::json!({ "chat": d }))).unwrap();
    chat::read(&app, &user, &body(serde_json::json!({ "chat": d }))).unwrap();
    let reads = app.calls.poll(anna.id, 0, crate::store::now()).0.into_iter().filter(|s| s.kind == "read").count();
    assert_eq!(reads, 1);
}

#[tokio::test]
async fn site_channels_in_meet() {
    use super::calls_api as calls;
    use super::chat_api as chat;
    use crate::cloud::Role;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let viewer = app.store.create_user("vera@example.com", "Vera", "pw", "user").unwrap();
    let out = app.store.create_user("out@example.com", "Out", "pw", "user").unwrap();
    let site = app.store.create_site(user.id, "Messe", "").unwrap();
    app.store.set_site_member(site, anna.id, Role::Editor).unwrap();
    app.store.set_site_member(site, viewer.id, Role::Viewer).unwrap();
    // Editors add channels; viewers and outsiders don't.
    assert!(chat::create_channel(&app, &viewer, &body(serde_json::json!({ "site": site, "name": "X" }))).is_err());
    assert!(chat::create_channel(&app, &out, &body(serde_json::json!({ "site": site, "name": "X" }))).is_err());
    let ch = chat::create_channel(&app, &anna, &body(serde_json::json!({ "site": site, "name": "Allgemein" }))).unwrap()["id"].as_i64().unwrap();
    // The list of teams: channels by name, and how many people are in it.
    let quiet = app.store.create_site(user.id, "Ablage", "").unwrap();
    let teams = super::teams_api::list(&app, &user).unwrap();
    let team = &teams["teams"][0];
    assert_eq!((teams["teams"].as_array().unwrap().len(), team["name"].as_str(), team["members"].as_i64(), team["channels"][0]["name"].as_str()), (1, Some("Messe"), Some(3), Some("Allgemein")));
    assert_eq!((teams["sites"].as_array().unwrap().len(), teams["sites"][0]["id"].as_i64()), (1, Some(quiet)));
    assert!(super::teams_api::list(&app, &out).unwrap()["teams"].as_array().unwrap().is_empty());
    let away = app.store.take_away("site_members");
    assert!(super::teams_api::list(&app, &user).is_err());
    drop(away);
    // Everyone in the site has it in Ondura Meet, with the site named.
    let l = chat::list(&app, &viewer).unwrap();
    let row = l["chats"].as_array().unwrap().iter().find(|c| c["id"] == ch).unwrap().clone();
    assert_eq!((row["kind"].as_str(), row["site"]["name"].as_str()), (Some("channel"), Some("Messe")));
    assert!(chat::get(&app, &out, &format!("id={ch}")).is_err());
    let m = chat::post(&app, &viewer, &body(serde_json::json!({ "chat": ch, "body": "Hallo @anna" }))).unwrap();
    assert!(m["message"]["id"].as_i64().is_some());
    assert_eq!(app.store.activities(anna.id, 5).unwrap()[0].kind, "chat_mention");
    assert_eq!(chat::site_channels(&app, &anna, &format!("site={site}")).unwrap()["channels"][0]["unread"], 1);
    // Replies to and reactions on one's message land in one's activity (not one's own).
    let mid = m["message"]["id"].as_i64().unwrap();
    chat::post(&app, &anna, &body(serde_json::json!({ "chat": ch, "body": "Gern", "reply_to": mid }))).unwrap();
    chat::react(&app, &anna, &body(serde_json::json!({ "id": mid, "emoji": "👍" }))).unwrap();
    chat::react(&app, &viewer, &body(serde_json::json!({ "id": mid, "emoji": "👍" }))).unwrap();
    let act = app.store.activities(viewer.id, 5).unwrap();
    assert_eq!(act.iter().map(|a| (a.kind.as_str(), a.detail.as_str())).collect::<Vec<_>>(), [("chat_reaction", "👍 Hallo @anna"), ("chat_reply", "Gern")]);
    // Channels can't be left or added to; only editors rename them.
    assert!(chat::leave(&app, &viewer, &body(serde_json::json!({ "chat": ch }))).is_err());
    assert!(chat::add_member(&app, &anna, &body(serde_json::json!({ "chat": ch, "email": "out@example.com" }))).is_err());
    assert!(chat::rename(&app, &viewer, &body(serde_json::json!({ "chat": ch, "name": "Y" }))).is_err());
    chat::rename(&app, &anna, &body(serde_json::json!({ "chat": ch, "name": "General" }))).unwrap();
    // Calls in a channel ring nobody.
    let c = calls::start(&app, &user, &body(serde_json::json!({ "chat": ch }))).await.unwrap();
    assert!(c["call"]["ringing"].as_array().unwrap().is_empty());
    calls::leave(&app, &user, &body(serde_json::json!({ "call": c["call"]["id"] }))).unwrap();
    // Only owners delete channels.
    assert!(chat::delete_channel(&app, &anna, &body(serde_json::json!({ "chat": ch }))).is_err());
    chat::delete_channel(&app, &user, &body(serde_json::json!({ "chat": ch }))).unwrap();
    assert!(chat::get(&app, &anna, &format!("id={ch}")).is_err());
}

#[test]
fn meeting_links_in_descriptions() {
    use super::calendar_api::meeting_link;
    let t = "a".repeat(32);
    assert_eq!(meeting_link(&format!("Join:\nhttps://mail.example.com/meet/join/{t}\n")), Some(format!("https://mail.example.com/meet/join/{t}")));
    assert_eq!(meeting_link(&format!("(http://127.0.0.1:8099/meet/join/{t})")), Some(format!("http://127.0.0.1:8099/meet/join/{t}")));
    assert_eq!(meeting_link("https://x.example/meet/join/abc"), None);
    assert_eq!(meeting_link(&format!("ftp://x/meet/join/{t}")), None);
    assert_eq!(meeting_link("nothing here"), None);
}

#[test]
fn site_digest_and_language_settings() {
    let (app, user) = App::test();
    assert_eq!(settings_api::get(&app, &user).unwrap()["siteDigest"], true);
    settings_api::save(&app, &user, &body(serde_json::json!({ "siteDigest": false, "language": "de" }))).unwrap();
    let s = app.store.settings(user.id).unwrap();
    assert!(s.no_site_digest && s.language.as_deref() == Some("de"));
    assert!(settings_api::save(&app, &user, &body(serde_json::json!({ "language": "xx" }))).is_err());
}

#[test]
fn files_are_found_by_what_they_say() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let item = drive_api::store_new_file(&app, &user, drive, None, "Brief.docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document", include_bytes!("../testdata/libreoffice.docx")).unwrap();
    assert!(crate::filetext::index_files(&app, 100) >= 1);
    let r = drive_api::search(&app, &user, "q=messestand").unwrap();
    let hit = r["items"].as_array().unwrap().iter().find(|i| i["id"] == item).unwrap().clone();
    assert!(hit["snippet"].as_str().unwrap().contains("angebot messestand"), "{hit}");
    // Only for those who can open the file.
    assert!(drive_api::search(&app, &anna, "q=messestand").unwrap()["items"].as_array().unwrap().is_empty());
    // Online documents as well, and what is asked for has an end.
    app.store.create_drive_doc(drive, None, "Notiz", user.id).map(|(_, doc)| app.store.apply_op(doc, user.id, 0, &serde_json::json!(["Treffen am MESSESTAND"])).unwrap()).unwrap();
    assert_eq!(drive_api::search(&app, &user, "q=Messestand").unwrap()["items"].as_array().unwrap().len(), 2);
    assert!(drive_api::search(&app, &user, &format!("q={}", "a".repeat(20_000))).unwrap()["items"].as_array().unwrap().is_empty());
    // Changed files are read again.
    let r = drive_api::upload(&app, &user, &format!("drive={drive}&name=Brief.docx"), &axum::http::HeaderMap::new(), &Bytes::from(crate::docxfile::empty_docx()));
    assert_eq!(r.status(), axum::http::StatusCode::OK);
    crate::filetext::index_files(&app, 100);
    assert!(!drive_api::search(&app, &user, "q=messestand").unwrap()["items"].as_array().unwrap().iter().any(|i| i["id"] == item));
}

#[test]
fn the_newest_notes_are_listed() {
    let (app, user) = App::test();
    let save = |n: usize| pim_api::save_note(&app, &user, &body(serde_json::json!({ "note": { "subject": format!("Notiz {n}"), "body": "x".repeat(90_000) } }))).unwrap();
    (0..3).for_each(|n| { save(n); });
    let listed = pim_api::notes(&app, &user).unwrap();
    let subjects: Vec<&str> = listed["notes"].as_array().unwrap().iter().map(|n| n["subject"].as_str().unwrap()).collect();
    assert_eq!(subjects, ["Notiz 2", "Notiz 1"]);
    assert_eq!(pim_api::tasks(&app, &user).unwrap()["tasks"], serde_json::json!([]));
}

#[test]
fn tracked_changes_are_accepted_for_everyone() {
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let item = drive_api::store_new_file(&app, &user, drive, None, "a.docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document", include_bytes!("../testdata/revisions.docx")).unwrap();
    let o = office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap();
    let doc = o["doc"].as_i64().unwrap();
    assert!(app.store.doc(doc).unwrap().unwrap().content.contains("lk=1"));
    let r = office_api::revisions(&app, &user, &body(serde_json::json!({ "item": item, "doc": doc, "rev": 0, "accept": true }))).unwrap();
    let new_doc = r["doc"].as_i64().unwrap();
    assert_ne!(new_doc, doc);
    let text = app.store.doc(new_doc).unwrap().unwrap().content;
    assert!(!text.contains("lk=1") && text.contains("120") && !text.contains("100"), "{text}");
    // The file before is a version.
    assert_eq!(app.store.item_versions(item).unwrap().len(), 1);
}

#[test]
fn uploads_grow_by_appending_to_ones_own_files() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let lib = app.store.create_library(user.id, "Team").unwrap();
    app.store.set_drive_member(lib, anna.id, crate::cloud::Role::Editor).unwrap();
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    let mut h = HeaderMap::new();
    h.insert("content-type", HeaderValue::from_static("video/webm"));
    let r = drive_api::upload(&app, &user, &format!("drive={lib}&name=rec.webm"), &h, &Bytes::from_static(b"abc"));
    assert!(r.status().is_success());
    let id = app.store.child_by_name(lib, None, "rec.webm").unwrap().unwrap().id;
    let r = drive_api::upload(&app, &user, &format!("drive={lib}&append={id}"), &h, &Bytes::from_static(b"def"));
    assert!(r.status().is_success());
    assert_eq!(std::fs::read(drive_api::file_path(&app, lib, id)).unwrap(), b"abcdef");
    assert_eq!(app.store.drive_item(id).unwrap().unwrap().size, 6);
    // Only to one's own files, even for others who may edit them.
    let r = drive_api::upload(&app, &anna, &format!("drive={lib}&append={id}"), &h, &Bytes::from_static(b"x"));
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(std::fs::read(drive_api::file_path(&app, lib, id)).unwrap(), b"abcdef");
}

/// What a sync client saw a while ago can be out of date: what came from
/// another computer since is neither written over nor deleted.
#[test]
fn a_sync_client_changes_only_what_it_saw() {
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let mut h = axum::http::HeaderMap::new();
    h.insert("content-type", axum::http::HeaderValue::from_static("text/plain"));
    let up = |query: &str| drive_api::upload(&app, &user, &format!("drive={drive}&{query}"), &h, &Bytes::from_static(b"text")).status();
    let get = |parent: Option<i64>, name: &str| app.store.child_by_name(drive, parent, name).unwrap();

    // New here means new there.
    assert_eq!(up("name=a.txt&over=new"), StatusCode::OK);
    assert_eq!(up("name=a.txt&over=new"), StatusCode::PRECONDITION_FAILED);
    // Over the contents that were listed, and no others.
    let a = get(None, "a.txt").unwrap();
    assert_eq!(up(&format!("name=a.txt&over={}%3A{}", a.id, a.contents)), StatusCode::OK);
    assert_eq!(up(&format!("name=a.txt&over={}:{}", a.id, a.contents)), StatusCode::PRECONDITION_FAILED);
    let now = get(None, "a.txt").unwrap();
    assert_eq!(app.store.item_versions(a.id).unwrap().len(), 1);
    // Another file has the name, or none.
    assert_eq!(up(&format!("name=a.txt&over={}:{}", a.id + 1, now.contents)), StatusCode::PRECONDITION_FAILED);
    assert_eq!(up(&format!("name=b.txt&over={}:{}", a.id, now.contents)), StatusCode::PRECONDITION_FAILED);
    assert!(get(None, "b.txt").is_none());
    assert_eq!(up("name=a.txt&over=7"), StatusCode::BAD_REQUEST);
    // A folder in the way is told as before: trying again doesn't help.
    app.store.create_drive_folder(drive, None, "Plan", user.id).unwrap();
    assert_eq!(up("name=Plan&over=new"), StatusCode::METHOD_NOT_ALLOWED);
    // Who doesn't say writes over it.
    assert_eq!(up("name=a.txt"), StatusCode::OK);

    // Deleting: by the mark of the list.
    let folder = app.store.create_drive_folder(drive, None, "Ordner", user.id).unwrap();
    let other = app.store.create_drive_folder(drive, None, "Andere", user.id).unwrap();
    assert_eq!(up(&format!("name=x.txt&parent={other}")), StatusCode::OK);
    let x = get(Some(other), "x.txt").unwrap().id;
    let mark = || {
        let tree = drive_api::tree(&app, &user, &format!("drive={drive}")).into_body();
        let text = tokio::runtime::Runtime::new().unwrap().block_on(axum::body::to_bytes(tree, 1 << 20)).unwrap();
        serde_json::from_slice::<serde_json::Value>(&text).unwrap()["mark"].as_i64().unwrap()
    };
    let delete = |item: i64, known: i64| drive_api::delete_item(&app, &user, &body(serde_json::json!({ "item": item, "known": known }))).map_err(|e| e.0);
    let gone = |item: i64| app.store.is_trashed(item).unwrap();
    let seen = mark();
    app.store.move_drive_item(x, Some(folder), user.id).unwrap();
    assert_eq!(delete(folder, seen), Err(StatusCode::PRECONDITION_FAILED));
    assert_eq!(delete(x, seen), Err(StatusCode::PRECONDITION_FAILED));
    assert!(!gone(folder) && !gone(x));
    // The empty one is as it was.
    delete(other, seen).unwrap();
    assert!(gone(other));
    let seen = mark();
    assert_eq!(up(&format!("name=x.txt&parent={folder}")), StatusCode::OK);
    assert_eq!(delete(folder, seen), Err(StatusCode::PRECONDITION_FAILED));
    // What is in the recycle bin doesn't keep the folder, nor does what is
    // changed elsewhere.
    let seen = mark();
    app.store.trash_item(x, user.id).unwrap();
    assert_eq!(up("name=c.txt"), StatusCode::OK);
    delete(folder, seen).unwrap();
    assert!(gone(folder));
    assert_eq!(mark(), get(None, "c.txt").unwrap().mark);
}

/// Whoever still has a folder open that somebody else deleted, or has just
/// begun to send something there, is told so. It would be in the recycle bin
/// otherwise, and nobody would know.
#[test]
fn nothing_is_put_into_the_recycle_bin() {
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let mut h = axum::http::HeaderMap::new();
    h.insert("content-type", axum::http::HeaderValue::from_static("text/plain"));
    let up = |query: &str, text: &'static [u8]| drive_api::upload(&app, &user, &format!("drive={drive}&{query}"), &h, &Bytes::from_static(text)).status();
    let gone = |r: Result<serde_json::Value, (StatusCode, String)>| assert_eq!(r.unwrap_err().0, StatusCode::GONE);
    let folder = app.store.create_drive_folder(drive, None, "Projekt", user.id).unwrap();
    let inside = app.store.create_drive_folder(drive, Some(folder), "Bilder", user.id).unwrap();
    assert_eq!(up(&format!("name=a.txt&parent={inside}"), b"one"), StatusCode::OK);
    assert_eq!(up("name=b.txt", b"two"), StatusCode::OK);
    let a = app.store.child_by_name(drive, Some(inside), "a.txt").unwrap().unwrap();
    let b = app.store.child_by_name(drive, None, "b.txt").unwrap().unwrap();
    app.store.trash_item(folder, user.id).unwrap();

    for parent in [folder, inside] {
        assert_eq!(up(&format!("name=new.txt&parent={parent}"), b"new"), StatusCode::GONE);
        assert_eq!(up(&format!("name=new.txt&parent={parent}&over=new"), b"new"), StatusCode::GONE);
        for existing in [false, true] {
            gone(drive_api::create_folder(&app, &user, &body(serde_json::json!({ "drive": drive, "parent": parent, "name": "Neu", "existing": existing }))));
        }
        gone(drive_api::create_doc(&app, &user, &body(serde_json::json!({ "drive": drive, "parent": parent, "name": "Neu" }))));
        for taken in [serde_json::Value::Null, "number".into()] {
            gone(drive_api::move_item(&app, &user, &body(serde_json::json!({ "item": b.id, "parent": parent, "taken": taken }))));
        }
    }
    assert_eq!(up(&format!("name=a.txt&parent={inside}"), b"other"), StatusCode::GONE);
    assert_eq!(up(&format!("append={}", a.id), b"more"), StatusCode::GONE);
    for taken in [serde_json::Value::Null, "number".into()] {
        gone(drive_api::rename_item(&app, &user, &body(serde_json::json!({ "item": a.id, "name": "c.txt", "taken": taken }))));
        gone(drive_api::move_item(&app, &user, &body(serde_json::json!({ "item": a.id, "parent": null, "taken": taken }))));
    }

    // All as it was, and as it can be again.
    drive_api::restore_item(&app, &user, &body(serde_json::json!({ "item": folder }))).unwrap();
    let list = |parent: i64| app.store.drive_items(drive, Some(parent)).unwrap().into_iter().map(|it| (it.name, it.size)).collect::<Vec<_>>();
    assert_eq!((list(folder), list(inside)), (vec![("Bilder".into(), 0)], vec![("a.txt".into(), 3)]));
    assert_eq!(std::fs::read(drive_api::file_path(&app, drive, a.id)).unwrap(), b"one");
    assert_eq!(app.store.drive_item(b.id).unwrap().unwrap().parent_id, None);
    assert_eq!(up(&format!("name=new.txt&parent={inside}"), b"new"), StatusCode::OK);
    assert_eq!(up(&format!("append={}", a.id), b"more"), StatusCode::OK);
}

/// In a drive two things can have one name, on a computer they can't: nobody
/// gets there by making a folder, renaming or moving in the web app.
#[test]
fn a_name_is_given_once() {
    let (app, owner) = App::test();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let lib = app.store.create_library(owner.id, "Team").unwrap();
    app.store.set_drive_member(lib, bob.id, crate::cloud::Role::Editor).unwrap();
    let folder = |who: &User, parent: Option<i64>, name: &str, existing: bool| drive_api::create_folder(&app, who, &body(serde_json::json!({ "drive": lib, "parent": parent, "name": name, "existing": existing }))).unwrap()["id"].as_i64().unwrap();
    let docs = folder(&owner, None, "Docs", true);
    assert_eq!(folder(&bob, None, " Docs ", true), docs);
    // Without asking for it there is a second one, as sync clients had it.
    let second = folder(&bob, None, "Docs", false);
    assert_ne!(second, docs);
    app.store.trash_item(second, owner.id).unwrap();
    app.store.trash_item(docs, owner.id).unwrap();
    // Not the one in the recycle bin, nor a file.
    let again = folder(&owner, None, "Docs", true);
    assert!(again != docs && again != second);
    let file = app.store.create_drive_file(lib, None, "Plan", 1, "text/plain", owner.id).unwrap();
    assert_ne!(folder(&owner, None, "Plan", true), file);
    // One that is closed to Bob: he gets his own instead of an error that
    // tells him about it.
    let closed = folder(&owner, None, "Leitung", true);
    drive_api::set_restricted(&app, &owner, &body(serde_json::json!({ "item": closed, "restricted": true }))).unwrap();
    drive_api::remove_permission(&app, &owner, &body(serde_json::json!({ "item": closed, "user": bob.id }))).unwrap();
    let own = folder(&bob, None, "Leitung", true);
    assert_ne!(own, closed);
    assert_eq!(folder(&bob, None, "Leitung", true), own);
    assert_eq!(folder(&owner, None, "Leitung", true), closed);

    let a = app.store.create_drive_file(lib, None, "a.txt", 1, "text/plain", owner.id).unwrap();
    let b = app.store.create_drive_file(lib, None, "b.txt", 1, "text/plain", owner.id).unwrap();
    let inside = app.store.create_drive_file(lib, Some(again), "a.txt", 1, "text/plain", owner.id).unwrap();
    let rename = |v: serde_json::Value| drive_api::rename_item(&app, &owner, &body(v));
    let moves = |v: serde_json::Value| drive_api::move_item(&app, &owner, &body(v));
    let place = |id: i64| app.store.drive_item(id).unwrap().map(|it| (it.parent_id, it.name)).unwrap();
    assert_eq!(rename(serde_json::json!({ "item": b, "name": "a.txt", "taken": "refuse" })).unwrap_err().0, StatusCode::PRECONDITION_FAILED);
    assert_eq!(place(b), (None, "b.txt".into()));
    assert_eq!(rename(serde_json::json!({ "item": b, "name": "a.txt", "taken": "number" })).unwrap()["name"], "a (2).txt");
    // Its own name isn't taken.
    assert_eq!(rename(serde_json::json!({ "item": b, "name": "a (2).txt", "taken": "refuse" })).unwrap()["name"], "a (2).txt");
    assert_eq!(rename(serde_json::json!({ "item": b, "name": "a.txt", "taken": "number" })).unwrap()["name"], "a (2).txt");
    assert_eq!(moves(serde_json::json!({ "item": inside, "parent": null, "taken": "refuse" })).unwrap_err().0, StatusCode::PRECONDITION_FAILED);
    assert_eq!(place(inside), (Some(again), "a.txt".into()));
    assert_eq!(moves(serde_json::json!({ "item": inside, "parent": null, "taken": "number" })).unwrap()["name"], "a (3).txt");
    assert_eq!(place(inside), (None, "a (3).txt".into()));
    // A long name is cut for its number.
    let long = format!("{}.txt", "ä".repeat(125));
    let first = app.store.create_drive_file(lib, None, &long, 1, "text/plain", owner.id).unwrap();
    let name = rename(serde_json::json!({ "item": b, "name": long, "taken": "number" })).unwrap()["name"].as_str().unwrap().to_string();
    assert!(name.ends_with("ä (2).txt") && name.len() <= 255, "{name}");
    app.store.trash_item(b, owner.id).unwrap();
    app.store.rename_drive_item(first, &name, owner.id).unwrap();
    app.store.restore_item(b).unwrap();
    assert_eq!(place(b).1, name.replace("(2)", "(3)"));
    // Not into itself.
    let deep = app.store.create_drive_folder(lib, Some(again), "Deep", owner.id).unwrap();
    assert!(moves(serde_json::json!({ "item": again, "parent": deep, "taken": "number" })).is_err());
    // Sync clients that carry over one step after the other need both.
    rename(serde_json::json!({ "item": b, "name": "a.txt" })).unwrap();
    assert_eq!((place(a).1, place(b).1), ("a.txt".into(), "a.txt".into()));
    assert!(rename(serde_json::json!({ "item": b, "name": "x.txt", "taken": "whatever" })).is_err());

    // A document of the web app goes by the name of its item.
    let doc = drive_api::create_doc(&app, &owner, &body(serde_json::json!({ "drive": lib, "parent": null, "name": "Notes" }))).unwrap();
    let (item, doc) = (doc["id"].as_i64().unwrap(), doc["doc"].as_i64().unwrap());
    rename(serde_json::json!({ "item": item, "name": "a.txt", "taken": "number" })).unwrap();
    let title: String = app.store.db_read().query_row("SELECT name FROM collab_docs WHERE id = ?1", [doc], |r| r.get(0)).unwrap();
    assert_eq!((title, place(item).1), ("a (2).txt".into(), "a (2).txt".into()));
}

#[test]
fn files_keep_the_date_they_have_on_the_computer() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let mut h = axum::http::HeaderMap::new();
    h.insert("content-type", axum::http::HeaderValue::from_static("text/plain"));
    let up = |query: &str, text: &'static [u8]| assert!(drive_api::upload(&app, &user, &format!("drive={drive}&{query}"), &h, &Bytes::from_static(text)).status().is_success());
    let get = |id: i64| app.store.drive_item(id).unwrap().unwrap();
    let year = 1_600_000_000;
    up(&format!("name=old.txt&modified={year}"), b"abc");
    let id = app.store.child_by_name(drive, None, "old.txt").unwrap().unwrap().id;
    let first = get(id);
    assert_eq!(first.updated, year);
    let sum = drive_api::digest(&app, &user, &id.to_string()).unwrap();
    assert_eq!(sum["sha256"], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(sum["contents"], first.contents);
    assert_eq!(drive_api::digest(&app, &anna, &id.to_string()).unwrap_err().0, axum::http::StatusCode::NOT_FOUND);
    assert!(first.contents > 0);
    // A new name or place changes neither the date nor the contents.
    let folder = drive_api::create_folder(&app, &user, &body(serde_json::json!({ "drive": drive, "name": "Old", "modified": year }))).unwrap()["id"].as_i64().unwrap();
    assert_eq!((get(folder).updated, get(folder).contents), (year, 1));
    app.store.rename_drive_item(id, "older.txt", user.id).unwrap();
    app.store.move_drive_item(id, Some(folder), user.id).unwrap();
    let moved = get(id);
    assert_eq!((moved.updated, moved.contents), (year, first.contents));
    assert_ne!(moved.mark, first.mark);
    // New contents do, and appending keeps what is told.
    up(&format!("append={id}&modified={}", year + 5), b"def");
    let grown = get(id);
    assert_eq!(grown.updated, year + 5);
    assert_ne!(grown.contents, first.contents);
    // Nonsense is no date.
    up("name=new.txt&modified=99999999999999", b"x");
    let new = app.store.child_by_name(drive, None, "new.txt").unwrap().unwrap();
    assert!(new.updated > year + 1000);

    // Uploaded without a date: told later, for the contents it belongs to.
    let date = |who, items: serde_json::Value| drive_api::date_items(&app, who, &body(serde_json::json!({ "drive": drive, "items": items })));
    assert!(date(&anna, serde_json::json!([[new.id, new.contents, year]])).is_err());
    assert_eq!(date(&user, serde_json::json!([[new.id, new.contents - 1, year]])).unwrap()["dated"], 0);
    let plain = app.store.create_drive_folder(drive, None, "Plain", user.id).unwrap();
    assert_eq!(date(&user, serde_json::json!([[new.id, new.contents, year], [plain, 0, year]])).unwrap()["dated"], 2);
    let dated = get(new.id);
    assert_eq!((dated.updated, dated.contents, dated.mark), (year, new.contents, new.mark));
    assert_eq!((get(plain).updated, get(plain).contents), (year, 1));
    // Never a later one.
    assert_eq!(date(&user, serde_json::json!([[new.id, new.contents, year + 9]])).unwrap()["dated"], 0);
}

#[test]
fn opendocument_files_are_copied_for_the_editors() {
    let (app, owner) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let lib = app.store.create_library(owner.id, "Team").unwrap();
    app.store.set_drive_member(lib, anna.id, crate::cloud::Role::Viewer).unwrap();
    let ods = drive_api::store_new_file(&app, &owner, lib, None, "Plan.ods", "application/vnd.oasis.opendocument.spreadsheet", include_bytes!("../testdata/libreoffice.ods")).unwrap();
    let odt = drive_api::store_new_file(&app, &owner, lib, None, "Brief.odt", "application/vnd.oasis.opendocument.text", include_bytes!("../testdata/libreoffice.odt")).unwrap();
    // Beside the original for those who may add files there.
    let r = office_api::convert(&app, &owner, &body(serde_json::json!({ "item": ods }))).unwrap();
    assert_eq!((r["name"].as_str(), r["drive"].as_i64(), r["elsewhere"].as_bool()), (Some("Plan.xlsx"), Some(lib), Some(false)));
    let o = office_api::open(&app, &office_api::Who::User(&owner), &body(serde_json::json!({ "item": r["item"] }))).unwrap();
    assert!(app.store.doc(o["doc"].as_i64().unwrap()).unwrap().unwrap().content.contains("=SUM(B2:B4)"));
    // A reader's copy goes to their own files.
    let r2 = office_api::convert(&app, &anna, &body(serde_json::json!({ "item": odt }))).unwrap();
    assert_eq!((r2["name"].as_str(), r2["elsewhere"].as_bool()), (Some("Brief.docx"), Some(true)));
    assert_eq!(r2["drive"].as_i64(), Some(app.store.ensure_personal_drive(anna.id).unwrap()));
    // Other files aren't.
    let txt = drive_api::store_new_file(&app, &owner, lib, None, "a.txt", "text/plain", b"x").unwrap();
    assert!(office_api::convert(&app, &owner, &body(serde_json::json!({ "item": txt }))).is_err());
}

#[test]
fn files_open_in_the_editors_through_share_links() {
    use office_api::Who;
    let (app, owner) = App::test();
    let drive = app.store.ensure_personal_drive(owner.id).unwrap();
    let folder = app.store.create_drive_folder(drive, None, "Shared", owner.id).unwrap();
    let r = office_api::create(&app, &owner, &body(serde_json::json!({ "drive": drive, "parent": folder, "name": "Budget", "sheet": "Sheet1" }))).unwrap();
    let item = r["item"].as_i64().unwrap();
    let other = office_api::create(&app, &owner, &body(serde_json::json!({ "drive": drive, "parent": null, "name": "Private", "sheet": "Sheet1" }))).unwrap()["item"].as_i64().unwrap();
    let edit = drive_api::create_item_link(&app, &owner, &body(serde_json::json!({ "item": folder, "write": true }))).unwrap()["token"].as_str().unwrap().to_string();
    let view = drive_api::create_item_link(&app, &owner, &body(serde_json::json!({ "item": item, "write": false }))).unwrap()["token"].as_str().unwrap().to_string();

    // An edit link on the folder opens and saves the file in it.
    let o = office_api::open(&app, &Who::Guest(&edit), &body(serde_json::json!({ "item": item }))).unwrap();
    assert_eq!(o["canWrite"], true);
    let doc = o["doc"].as_i64().unwrap();
    let (rev, _) = app.store.apply_op(doc, 0, 0, &serde_json::json!([app.store.doc(doc).unwrap().unwrap().content.encode_utf16().count(), "C\t1\tA1\tGast\t\n"])).unwrap();
    assert_eq!(office_api::save(&app, &Who::Guest(&edit), &body(serde_json::json!({ "item": item, "doc": doc, "rev": rev }))).unwrap()["saved"], true);
    let book = crate::sheetfile::read_xlsx(&std::fs::read(drive_api::file_path(&app, drive, item)).unwrap()).unwrap();
    assert_eq!(book.sheets[0].cells[&(0, 0)].raw, "Gast");
    // Files the link doesn't reach stay closed.
    assert!(office_api::open(&app, &Who::Guest(&edit), &body(serde_json::json!({ "item": other }))).is_err());
    // A view link opens read-only and can't save or add pictures.
    let v = office_api::open(&app, &Who::Guest(&view), &body(serde_json::json!({ "item": item }))).unwrap();
    assert_eq!((v["doc"].as_i64(), v["canWrite"].as_bool()), (Some(doc), Some(false)));
    assert!(office_api::save(&app, &Who::Guest(&view), &body(serde_json::json!({ "item": item, "doc": doc, "rev": rev }))).is_err());
    assert!(office_api::upload(&app, &Who::Guest(&view), &format!("item={item}"), &Bytes::from_static(b"\x89PNG\r\n\x1a\n")).is_err());
    assert!(office_api::sheet_extras(&app, &Who::Guest(&view), &format!("item={item}")).is_ok());
    // Checked out by someone: guests read only. Revoked: nothing.
    app.store.check_out(item, owner.id).unwrap();
    assert_eq!(office_api::open(&app, &Who::Guest(&edit), &body(serde_json::json!({ "item": item }))).unwrap()["canWrite"], false);
    drive_api::revoke_item_link(&app, &owner, &body(serde_json::json!({ "token": edit }))).unwrap();
    assert!(office_api::open(&app, &Who::Guest(&edit), &body(serde_json::json!({ "item": item }))).is_err());
}

#[test]
fn spreadsheets_open_and_save_in_place() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let r = office_api::create(&app, &user, &body(serde_json::json!({ "drive": drive, "parent": null, "name": "Budget", "sheet": "Tabelle1" }))).unwrap();
    let item = r["item"].as_i64().unwrap();
    assert_eq!(app.store.drive_item(item).unwrap().unwrap().name, "Budget.xlsx");
    let o = office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap();
    let doc = o["doc"].as_i64().unwrap();
    assert_eq!(o["format"], "xlsx");
    assert_eq!(o["canWrite"], true);
    assert_eq!(app.store.doc(doc).unwrap().unwrap().content, "O\tcharts\nO\tnotes\nO\tfonts\nO\tborders\nO\tvalign\nO\tpivots\nO\toutline\nO\tnames\nS\t1\tTabelle1\nQ\t1\tp\tnormal\t\t\n");
    // Opening again joins the same document; others without access can't.
    assert_eq!(office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap()["doc"], doc);
    assert!(office_api::open(&app, &office_api::Who::User(&anna), &body(serde_json::json!({ "item": item }))).is_err());
    // An edit, then saving it writes the file.
    let op = serde_json::json!([app.store.doc(doc).unwrap().unwrap().content.encode_utf16().count(), "C\t1\tA1\t5\t\nC\t1\tA2\t=A1*2\tb\n"]);
    let (rev, _) = app.store.apply_op(doc, user.id, 0, &op).unwrap();
    let saved = office_api::save(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item, "doc": doc, "rev": rev, "values": { "1": { "A2": 10 } } }))).unwrap();
    assert_eq!(saved["saved"], true);
    let path = drive_api::file_path(&app, drive, item);
    let book = crate::sheetfile::read_xlsx(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(book.sheets[0].cells[&(1, 0)].raw, "=A1*2");
    // The state before the first save of a round is kept as a version.
    assert_eq!(app.store.item_versions(item).unwrap().len(), 1);
    // An older revision isn't written.
    let (rev2, _) = app.store.apply_op(doc, user.id, rev, &serde_json::json!([app.store.doc(doc).unwrap().unwrap().content.encode_utf16().count(), "C\t1\tB1\tx\t\n"])).unwrap();
    assert_eq!(office_api::save(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item, "doc": doc, "rev": rev }))).unwrap()["stale"], true);
    // A file changed elsewhere isn't overwritten, and opening reads it again.
    std::fs::write(&path, crate::sheetfile::write_xlsx(&crate::sheetfile::Book::empty("Neu"), &Default::default())).unwrap();
    assert_eq!(office_api::save(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item, "doc": doc, "rev": rev2 }))).unwrap()["conflict"], true);
    let o2 = office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap();
    assert_ne!(o2["doc"], doc);
    assert_eq!(app.store.doc(o2["doc"].as_i64().unwrap()).unwrap().unwrap().content, "O\tcharts\nO\tnotes\nO\tfonts\nO\tborders\nO\tvalign\nO\tpivots\nO\toutline\nO\tnames\nS\t1\tNeu\nQ\t1\tp\tnormal\t\t\n");
    assert!(app.store.doc(doc).unwrap().is_none());
    // CSV files are written as the browser sends them.
    let csv = drive_api::store_new_file(&app, &user, drive, None, "Liste.csv", "text/csv", b"Name;Wert\nA;1,5\n").unwrap();
    let o3 = office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": csv }))).unwrap();
    let d3 = o3["doc"].as_i64().unwrap();
    assert!(app.store.doc(d3).unwrap().unwrap().content.contains("C\t1\tB2\t1,5\t"));
    let (r3, _) = app.store.apply_op(d3, user.id, 0, &serde_json::json!([app.store.doc(d3).unwrap().unwrap().content.encode_utf16().count(), "C\t1\tA3\tB\t\n"])).unwrap();
    office_api::save(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": csv, "doc": d3, "rev": r3, "text": "Name;Wert\r\nA;1,5\r\nB;\r\n" }))).unwrap();
    assert_eq!(std::fs::read_to_string(drive_api::file_path(&app, drive, csv)).unwrap(), "Name;Wert\r\nA;1,5\r\nB;\r\n");
    // Other kinds of files aren't opened.
    let txt = drive_api::store_new_file(&app, &user, drive, None, "a.txt", "text/plain", b"x").unwrap();
    assert!(office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": txt }))).is_err());
}

#[test]
fn spreadsheets_keep_what_the_editor_does_not_hold() {
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let file = include_bytes!("../testdata/libreoffice-chart.xlsx");
    let item = drive_api::store_new_file(&app, &user, drive, None, "Bericht.xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", file).unwrap();
    let o = office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap();
    let doc = o["doc"].as_i64().unwrap();
    assert_eq!(o["unsaved"], false);
    let content = app.store.doc(doc).unwrap().unwrap().content;
    assert!(content.contains("M\t1\tE1:G1\n"));
    let len = content.encode_utf16().count();
    let (rev, _) = app.store.apply_op(doc, user.id, 0, &serde_json::json!([len, "C\t1\tB2\t111\t\n"])).unwrap();
    assert_eq!(office_api::save(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item, "doc": doc, "rev": rev, "values": {} }))).unwrap()["saved"], true);
    let path = drive_api::file_path(&app, drive, item);
    let written = std::fs::read(&path).unwrap();
    let zip = crate::zipread::Archive::open(&written).unwrap();
    assert!(zip.names().any(|n| n == "xl/charts/chart1.xml"), "the chart stays");
    assert!(zip.names().any(|n| n == "xl/comments1.xml"), "the comment stays");
    assert_eq!(crate::sheetfile::read_xlsx(&written).unwrap().sheets[0].cells[&(1, 1)].raw, "111");
    // An edit nobody wrote (the editor was closed first) is written by the
    // server once quiet, and opening tells the editor about unwritten edits.
    let len = app.store.doc(doc).unwrap().unwrap().content.encode_utf16().count();
    app.store.apply_op(doc, user.id, rev, &serde_json::json!([len, "C\t1\tB3\t222\t\n"])).unwrap();
    assert_eq!(office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap()["unsaved"], true);
    office_api::save_idle(&app);
    assert_eq!(crate::sheetfile::read_xlsx(&std::fs::read(&path).unwrap()).unwrap().sheets[0].cells[&(2, 1)].raw, "120", "too recent");
    app.store.db().execute("UPDATE collab_docs SET updated = updated - 1000 WHERE id = ?1", [doc]).unwrap();
    office_api::save_idle(&app);
    let after = std::fs::read(&path).unwrap();
    assert_eq!(crate::sheetfile::read_xlsx(&after).unwrap().sheets[0].cells[&(2, 1)].raw, "222");
    assert!(crate::zipread::Archive::open(&after).unwrap().names().any(|n| n == "xl/charts/chart1.xml"));
    assert_eq!(office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap()["unsaved"], false);
}

#[tokio::test]
async fn mentions_in_office_comments() {
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let item = drive_api::store_new_file(&app, &user, drive, None, "Angebot.docx", "application/octet-stream", include_bytes!("../testdata/libreoffice.docx")).unwrap();
    // Anna can't open the file: her address comes back, she gets nothing.
    let r = office_api::mention(&app, &user, &body(serde_json::json!({ "item": item, "text": "Bitte prüfen @anna@example.com und @me" }))).unwrap();
    assert_eq!(r["missing"], serde_json::json!(["anna@example.com"]));
    assert!(app.store.activities(anna.id, 10).unwrap().is_empty());
    assert!(office_api::item_info(&app, &anna, &format!("item={item}")).is_err());
    let it = office_api::item_info(&app, &user, &format!("item={item}")).unwrap();
    assert_eq!((it["name"].as_str(), it["driveKind"].as_str()), (Some("Angebot.docx"), Some("personal")));
    assert!(office_api::mention(&app, &anna, &body(serde_json::json!({ "item": item, "text": "@x@example.com" }))).is_err());
}

#[test]
fn word_documents_open_and_save_in_place() {
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let file = include_bytes!("../testdata/libreoffice.docx");
    let item = drive_api::store_new_file(&app, &user, drive, None, "Angebot.docx", "application/octet-stream", file).unwrap();
    let o = office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap();
    assert_eq!(o["format"], "docx");
    let doc = o["doc"].as_i64().unwrap();
    let content = app.store.doc(doc).unwrap().unwrap().content;
    let line = content.lines().find(|l| l.starts_with("P\tp3\t")).unwrap().to_string();
    let (start, _) = content.split_once(&line).unwrap();
    let pos = start.encode_utf16().count();
    let op = serde_json::json!([pos, -(line.encode_utf16().count() as i64), "P\tp3\ts=Normal\tx=7\u{1f}Neuer Text", content.encode_utf16().count() - pos - line.encode_utf16().count()]);
    let (rev, _) = app.store.apply_op(doc, user.id, 0, &op).unwrap();
    assert_eq!(office_api::save(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item, "doc": doc, "rev": rev }))).unwrap()["saved"], true);
    let written = std::fs::read(drive_api::file_path(&app, drive, item)).unwrap();
    let text = crate::docxfile::read_docx(&written).unwrap();
    assert!(text.contains("Neuer Text") && !text.contains("Zweiter Absatz"));
    assert!(crate::zipread::Archive::open(&written).unwrap().names().any(|n| n == "word/footnotes.xml"));
    // Pictures of the open file for the editor.
    let r = office_api::media(&app, &office_api::Who::User(&user), &format!("item={item}&path=word%2Fmedia%2Fimage1.png"));
    assert_eq!(r.status(), axum::http::StatusCode::OK);
    assert_eq!(office_api::media(&app, &office_api::Who::User(&user), &format!("item={item}&path=word%2Fdocument.xml")).status(), axum::http::StatusCode::NOT_FOUND);
    // A new Word document.
    let n = office_api::create(&app, &user, &body(serde_json::json!({ "drive": drive, "parent": null, "name": "Brief", "kind": "text" }))).unwrap();
    let it = app.store.drive_item(n["item"].as_i64().unwrap()).unwrap().unwrap();
    assert_eq!(it.name, "Brief.docx");
    assert_eq!(office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": it.id }))).unwrap()["format"], "docx");
}

#[tokio::test]
async fn pdf_files_open_and_save_in_place() {
    if std::process::Command::new("pdftoppm").arg("-v").output().is_err() {
        return;
    }
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let file = include_bytes!("../testdata/forms.pdf");
    let item = drive_api::store_new_file(&app, &user, drive, None, "Formular.pdf", "application/pdf", file).unwrap();
    let o = office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap();
    assert_eq!(o["format"], "pdf");
    let doc = o["doc"].as_i64().unwrap();
    let content = app.store.doc(doc).unwrap().unwrap().content;
    assert!(content.starts_with("F ") && content.contains("\"n\":\"name\""));
    let add = "A {\"id\":\"x1\",\"p\":0,\"k\":\"text\",\"r\":[72,400,300,460],\"t\":\"Aus dem Browser\",\"fs\":12}\n";
    let op = serde_json::json!([content.encode_utf16().count(), add]);
    let (rev, _) = app.store.apply_op(doc, user.id, 0, &op).unwrap();
    assert_eq!(office_api::save(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item, "doc": doc, "rev": rev }))).unwrap()["saved"], true);
    let written = std::fs::read(drive_api::file_path(&app, drive, item)).unwrap();
    assert!(written.starts_with(file), "appended, the original stays as it was");
    assert!(crate::pdfedit::read_pdf(&written).unwrap().contains("Aus dem Browser"));
    // Page pictures and words for the editor.
    let r = office_api::pdf_page(&app, &office_api::Who::User(&user), &format!("item={item}&page=0&w=300")).await;
    assert_eq!(r.status(), axum::http::StatusCode::OK);
    let png = axum::body::to_bytes(r.into_body(), 1 << 24).await.unwrap();
    assert!(png.starts_with(b"\x89PNG"));
    let r = office_api::pdf_words(&app, &office_api::Who::User(&user), &format!("item={item}&page=0")).await;
    if r.status() == axum::http::StatusCode::OK {
        let w: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
        assert_eq!(w["words"][0][4], "Hello");
    }
    assert_eq!(office_api::pdf_page(&app, &office_api::Who::User(&user), &format!("item={item}&page=9&w=300")).await.status(), axum::http::StatusCode::NOT_FOUND);
    // Pages copied into a new PDF beside it, with what the editor shows.
    let x = office_api::extract(&app, &user, &body(serde_json::json!({ "item": item, "pages": [0] }))).unwrap();
    assert_eq!(x["name"], "Formular (1 page).pdf");
    let copy = std::fs::read(drive_api::file_path(&app, drive, x["item"].as_i64().unwrap())).unwrap();
    assert!(crate::pdfedit::read_pdf(&copy).unwrap().contains("Aus dem Browser"));
    assert!(office_api::extract(&app, &user, &body(serde_json::json!({ "item": item, "pages": [7] }))).is_err());
    // Someone without access to the file gets nothing.
    let other = app.store.create_user("fremd@example.com", "Fremd", "pw", "user").unwrap();
    assert!(office_api::extract(&app, &other, &body(serde_json::json!({ "item": item, "pages": [0] }))).is_err());
    assert_eq!(office_api::pdf_page(&app, &office_api::Who::User(&other), &format!("item={item}&page=0&w=300")).await.status(), axum::http::StatusCode::NOT_FOUND);
}

#[test]
fn presentations_open_and_save_in_place() {
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let n = office_api::create(&app, &user, &body(serde_json::json!({ "drive": drive, "parent": null, "name": "Vortrag", "kind": "slides" }))).unwrap();
    let item = n["item"].as_i64().unwrap();
    assert_eq!(app.store.drive_item(item).unwrap().unwrap().name, "Vortrag.pptx");
    let o = office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap();
    assert_eq!(o["format"], "pptx");
    let doc = o["doc"].as_i64().unwrap();
    // A picture for the slide, then a line placing it.
    let png = crate::zipread::Archive::open(include_bytes!("../testdata/libreoffice.pptx")).unwrap().read("ppt/media/image1.png").unwrap().unwrap();
    let up = office_api::upload(&app, &office_api::Who::User(&user), &format!("item={item}"), &Bytes::from(png)).unwrap();
    let src = up["src"].as_str().unwrap().to_string();
    assert!(office_api::upload(&app, &office_api::Who::User(&user), &format!("item={item}"), &Bytes::from_static(b"<svg/>")).is_err(), "only pictures");
    let r = office_api::media(&app, &office_api::Who::User(&user), &format!("item={item}&path={}", src.replace(':', "%3A")));
    assert_eq!(r.status(), axum::http::StatusCode::OK);
    let content = app.store.doc(doc).unwrap().unwrap().content;
    let slide = content.lines().find(|l| l.starts_with("S ")).unwrap();
    let sid: serde_json::Value = serde_json::from_str(&slide[2..]).unwrap();
    let add = format!("E {}\n", serde_json::json!({ "id": "p1", "s": sid["id"], "k": "pic", "x": 10, "y": 10, "w": 40, "h": 20, "src": src }));
    let op = serde_json::json!([content.encode_utf16().count(), add]);
    let (rev, _) = app.store.apply_op(doc, user.id, 0, &op).unwrap();
    assert_eq!(office_api::save(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item, "doc": doc, "rev": rev }))).unwrap()["saved"], true);
    let written = std::fs::read(drive_api::file_path(&app, drive, item)).unwrap();
    let text = crate::pptxfile::read_pptx(&written).unwrap();
    assert!(text.contains("\"k\":\"pic\""));
    let zip = crate::zipread::Archive::open(&written).unwrap();
    assert!(zip.names().any(|n| n.starts_with("ppt/media/u")), "the picture is in the file");
}

#[test]
fn file_drops_hidden_downloads_and_link_options() {
    let dir = std::env::temp_dir().join(format!("ondura-drop-{}", std::process::id()));
    let (app, user) = App::test_in(dir.clone());
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let folder = app.store.create_drive_folder(drive, None, "Eingang", user.id).unwrap();
    let file = app.store.create_drive_file(drive, Some(folder), "liste.txt", 3, "text/plain", user.id).unwrap();
    std::fs::create_dir_all(dir.join("cloud").join(drive.to_string())).unwrap();
    std::fs::write(dir.join("cloud").join(drive.to_string()).join(file.to_string()), b"abc").unwrap();

    // A file drop: guests upload, see nothing, and never overwrite.
    let r = drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder, "upload_only": true, "label": "Bewerbungen", "note": "Bitte als PDF" }))).unwrap();
    let drop = r["token"].as_str().unwrap().to_string();
    let meta = drive_api::shared_meta(&app, &drop).unwrap();
    assert_eq!((meta["uploadOnly"].clone(), meta["canWrite"].clone(), meta["note"].clone()), (serde_json::json!(true), serde_json::json!(false), serde_json::json!("Bitte als PDF")));
    assert!(drive_api::shared_items(&app, &drop, "").is_err());
    assert_eq!(drive_api::shared_download(&app, &drop, &format!("item={file}")).status(), StatusCode::NOT_FOUND);
    let h = axum::http::HeaderMap::new();
    assert_eq!(drive_api::shared_upload(&app, &drop, "name=liste.txt", &h, &Bytes::from_static(b"neu")).status(), StatusCode::OK);
    let names: Vec<String> = app.store.drive_items(drive, Some(folder)).unwrap().into_iter().map(|i| i.name).collect();
    assert!(names.contains(&"liste.txt".to_string()) && names.contains(&"liste (2).txt".to_string()));
    assert_eq!(std::fs::read(dir.join("cloud").join(drive.to_string()).join(file.to_string())).unwrap(), b"abc");
    // Not into a folder below either.
    let sub = app.store.create_drive_folder(drive, Some(folder), "Intern", user.id).unwrap();
    assert_eq!(drive_api::shared_upload(&app, &drop, &format!("parent={sub}&name=x.txt"), &h, &Bytes::from_static(b"x")).status(), StatusCode::NOT_FOUND);
    // A file can't be a file drop.
    assert!(drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": file, "upload_only": true }))).is_err());

    // Hidden download: viewing works, downloading doesn't; downloads are counted.
    let view = drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder, "hide_download": true }))).unwrap()["token"].as_str().unwrap().to_string();
    assert_eq!(drive_api::shared_download(&app, &view, &format!("item={file}&inline=1")).status(), StatusCode::OK);
    assert_eq!(drive_api::shared_download(&app, &view, &format!("item={file}")).status(), StatusCode::FORBIDDEN);
    assert_eq!(drive_api::shared_zip(&app, &view, "").status(), StatusCode::FORBIDDEN);
    let open = drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder }))).unwrap()["token"].as_str().unwrap().to_string();
    assert_eq!(drive_api::shared_download(&app, &open, &format!("item={file}")).status(), StatusCode::OK);
    let zip = drive_api::shared_zip(&app, &open, "");
    assert_eq!(zip.status(), StatusCode::OK);
    assert!(zip.headers()["content-disposition"].to_str().unwrap().contains("Eingang.zip"));
    let links = drive_api::item_links(&app, &user, &format!("item={folder}")).unwrap();
    let l = links["links"].as_array().unwrap().iter().find(|l| l["token"] == open).unwrap();
    assert_eq!(l["downloads"], 2);
    let d = links["links"].as_array().unwrap().iter().find(|l| l["token"] == drop).unwrap();
    assert_eq!((d["label"].clone(), d["uploadOnly"].clone()), (serde_json::json!("Bewerbungen"), serde_json::json!(true)));

    // A change leaves what it doesn't name alone; an exact expiry date works.
    let at = crate::store::now() + 5 * 86_400;
    drive_api::update_item_link(&app, &user, &body(serde_json::json!({ "token": open, "expires_at": at, "label": "Kunde" }))).unwrap();
    let links = drive_api::item_links(&app, &user, &format!("item={folder}")).unwrap();
    let l = links["links"].as_array().unwrap().iter().find(|l| l["token"] == open).unwrap();
    assert_eq!((l["expires"].clone(), l["label"].clone(), l["canWrite"].clone()), (serde_json::json!(at), serde_json::json!("Kunde"), serde_json::json!(false)));
    assert!(drive_api::update_item_link(&app, &user, &body(serde_json::json!({ "token": open, "expires_at": 1000 }))).is_err());

    // Revoking forgets the link's options too.
    drive_api::revoke_item_link(&app, &user, &body(serde_json::json!({ "token": drop }))).unwrap();
    assert_eq!(app.store.link_options(&drop).unwrap(), Default::default());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_link_policy_limits_new_links() {
    use crate::cloud::LinkPolicy;
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let folder = app.store.create_drive_folder(drive, None, "Projekt", user.id).unwrap();
    let old = drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder, "write": true }))).unwrap()["token"].as_str().unwrap().to_string();
    let set = |p: LinkPolicy| app.update_settings(&crate::app::SettingsOverrides { share_links: Some(p), ..Default::default() }).unwrap();

    // Passwords required, at most 7 days, view only.
    set(LinkPolicy { require_password: true, max_expiry_days: 7, allow_upload: false, ..Default::default() });
    assert!(drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder }))).is_err());
    assert!(drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder, "password": "geheim123", "write": true }))).is_err());
    let t = drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder, "password": "geheim123", "expires_days": 30 }))).unwrap()["token"].as_str().unwrap().to_string();
    let links = drive_api::item_links(&app, &user, &format!("item={folder}")).unwrap();
    let l = links["links"].as_array().unwrap().iter().find(|l| l["token"] == t).unwrap();
    assert!(l["expires"].as_i64().unwrap() <= crate::store::now() + 7 * 86_400);
    assert_eq!(links["policy"]["requirePassword"], true);
    // The password of a link can't be taken away now; older links keep working.
    assert!(drive_api::update_item_link(&app, &user, &body(serde_json::json!({ "token": t, "password": "" }))).is_err());
    assert!(drive_api::shared_meta(&app, &old).is_ok());

    // Links turned off: none opens, none can be made.
    set(LinkPolicy { enabled: false, ..Default::default() });
    assert!(drive_api::shared_meta(&app, &old).is_err());
    assert!(drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder, "password": "geheim123" }))).is_err());
    set(LinkPolicy::default());
    assert!(drive_api::shared_meta(&app, &old).is_ok());
}

#[test]
fn listings_mark_items_shared_by_link() {
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let folder = app.store.create_drive_folder(drive, None, "Geteilt", user.id).unwrap();
    app.store.create_drive_folder(drive, None, "Privat", user.id).unwrap();
    let shared = |app: &crate::app::Shared| -> Vec<String> {
        let r = drive_api::items(app, &user, &format!("drive={drive}")).unwrap();
        r["items"].as_array().unwrap().iter().filter(|i| i["shared"] == true).map(|i| i["name"].as_str().unwrap().to_string()).collect()
    };
    assert!(shared(&app).is_empty());
    let t = drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder }))).unwrap()["token"].as_str().unwrap().to_string();
    assert_eq!(shared(&app), ["Geteilt"]);
    drive_api::revoke_item_link(&app, &user, &body(serde_json::json!({ "token": t }))).unwrap();
    assert!(shared(&app).is_empty());
}

#[test]
fn everything_shared_in_one_list() {
    let (app, user) = App::test();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let folder = app.store.create_drive_folder(drive, None, "Angebote", user.id).unwrap();
    drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder }))).unwrap();
    drive_api::create_item_link(&app, &user, &body(serde_json::json!({ "item": folder, "write": true }))).unwrap();
    let lib = app.store.create_library(user.id, "Team").unwrap();
    let sub = app.store.create_drive_folder(lib, None, "Intern", user.id).unwrap();
    app.store.set_restricted(sub, true).unwrap();
    app.store.set_item_acl(sub, bob.id, crate::cloud::Role::Viewer).unwrap();
    let r = drive_api::shared_by_me(&app, &user).unwrap();
    let items = r["items"].as_array().unwrap();
    let f = items.iter().find(|g| g["name"] == "Angebote").unwrap();
    assert_eq!(f["shares"].as_array().unwrap().len(), 2);
    let i = items.iter().find(|g| g["name"] == "Intern").unwrap();
    assert_eq!((i["driveKind"].clone(), i["shares"][0]["email"].clone()), (serde_json::json!("library"), serde_json::json!("bob@example.com")));
    // Bob shares nothing.
    assert!(drive_api::shared_by_me(&app, &bob).unwrap()["items"].as_array().unwrap().is_empty());
}

#[test]
fn profile_folders_are_marked_and_guarded() {
    let (app, owner) = App::test();
    let bob = app.store.create_user("bob@example.com", "Bob", "pw", "user").unwrap();
    let drive = app.store.ensure_personal_drive(owner.id).unwrap();
    let desk = app.store.create_drive_folder(drive, None, "Desktop", owner.id).unwrap();
    let sub = app.store.create_drive_folder(drive, Some(desk), "Inner", owner.id).unwrap();
    let mark = |item: i64, kind: &str, on: bool| drive_api::set_profile_folder(&app, &owner, &body(serde_json::json!({ "item": item, "kind": kind, "device": "PC-1", "on": on })));
    // Only folders at the top of one's own personal drive, of a known kind.
    assert!(mark(sub, "desktop", true).is_err());
    assert!(mark(desk, "secrets", true).is_err());
    assert!(drive_api::set_profile_folder(&app, &bob, &body(serde_json::json!({ "item": desk, "kind": "desktop", "device": "X", "on": true }))).is_err());
    mark(desk, "desktop", true).unwrap();
    let list = drive_api::items(&app, &owner, &format!("drive={drive}")).unwrap();
    let it = list["items"].as_array().unwrap().iter().find(|i| i["id"] == desk).unwrap();
    assert_eq!(it["profile"]["kind"], "desktop");
    assert_eq!(it["profile"]["devices"][0]["name"], "PC-1");

    // The folder itself is locked; what is inside is not.
    let e = drive_api::delete_item(&app, &owner, &body(serde_json::json!({ "item": desk }))).unwrap_err();
    assert_eq!(e.0, StatusCode::CONFLICT);
    assert!(drive_api::rename_item(&app, &owner, &body(serde_json::json!({ "item": desk, "name": "X" }))).is_err());
    assert!(drive_api::move_item(&app, &owner, &body(serde_json::json!({ "item": desk, "parent": null }))).is_err());
    drive_api::rename_item(&app, &owner, &body(serde_json::json!({ "item": sub, "name": "Inner 2" }))).unwrap();
    assert!(drive_api::delete_item(&app, &owner, &body(serde_json::json!({ "item": desk, "force": true }))).is_err());
    assert!(drive_api::rename_item(&app, &owner, &body(serde_json::json!({ "item": desk, "name": "X", "force": true }))).is_err());

    // A computer that stopped reporting long ago no longer locks it.
    app.store.db().execute("UPDATE drive_profile_folders SET updated = ?1", [crate::store::now() - crate::library::PROFILE_STALE - 1]).unwrap();
    assert!(!app.store.is_profile_folder(desk).unwrap());
    mark(desk, "desktop", true).unwrap();

    // The backup ending (or the computer released) takes the mark away.
    mark(desk, "", false).unwrap();
    drive_api::delete_item(&app, &owner, &body(serde_json::json!({ "item": desk }))).unwrap();
}

#[tokio::test]
async fn presence_of_people() {
    use super::calls_api as calls;
    use super::chat_api as chat;
    use super::presence_api as presence;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    // Nobody reported yet: offline.
    let r = presence::get(&app, &user, &format!("users={}", anna.id)).unwrap();
    assert_eq!(r["people"][anna.id.to_string()], "offline");
    // Anna's client reports; she is available, then busy by choice.
    presence::post(&app, &anna, &body(serde_json::json!({ "idle": false }))).unwrap();
    let r = presence::get(&app, &user, &format!("users={}%2C{}", anna.id, user.id)).unwrap();
    assert_eq!(r["people"][anna.id.to_string()], "online");
    assert_eq!(r["people"][user.id.to_string()], "offline");
    let r = presence::post(&app, &anna, &body(serde_json::json!({ "status": "busy" }))).unwrap();
    assert_eq!((r["me"]["status"].as_str(), r["me"]["choice"].as_str()), (Some("busy"), Some("busy")));
    assert!(presence::post(&app, &anna, &body(serde_json::json!({ "status": "nap" }))).is_err());
    presence::post(&app, &anna, &body(serde_json::json!({ "status": "auto" }))).unwrap();
    // In a call: busy by itself.
    let d = chat::open(&app, &user, &body(serde_json::json!({ "email": "anna@example.com" }))).await.unwrap()["id"].as_i64().unwrap();
    let c = calls::start(&app, &user, &body(serde_json::json!({ "chat": d }))).await.unwrap();
    calls::join(&app, &anna, &body(serde_json::json!({ "call": c["call"]["id"] }))).unwrap();
    let r = presence::post(&app, &user, &body(serde_json::json!({ "idle": false, "users": [anna.id] }))).unwrap();
    assert_eq!((r["me"]["status"].as_str(), r["people"][anna.id.to_string()].as_str()), (Some("busy"), Some("busy")));
    // Like Teams, it says why: in a call.
    assert_eq!((r["me"]["detail"].as_str(), r["details"][anna.id.to_string()].as_str()), (Some("call"), Some("call")));
    calls::leave(&app, &anna, &body(serde_json::json!({ "call": c["call"]["id"] }))).unwrap();
    calls::leave(&app, &user, &body(serde_json::json!({ "call": c["call"]["id"] }))).unwrap();
    // An appointment in the calendar right now: in a meeting (the calendar
    // is looked at once a minute, so Ben, with the appointment made before anyone asked).
    let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
    let now = crate::store::now();
    let event = serde_json::json!({ "uid": "p1", "subject": "Planning", "start": now - 600, "end": now + 1800, "tz": "UTC" });
    calendar_api::save(&app, &ben, &body(serde_json::json!({ "event": event }))).await.unwrap();
    presence::post(&app, &ben, &body(serde_json::json!({ "idle": false }))).unwrap();
    let r = presence::post(&app, &user, &body(serde_json::json!({ "idle": false, "users": [ben.id] }))).unwrap();
    assert_eq!((r["people"][ben.id.to_string()].as_str(), r["details"][ben.id.to_string()].as_str()), (Some("busy"), Some("meeting")));
    assert_eq!((r["me"]["status"].as_str(), r["me"]["detail"].as_str()), (Some("online"), Some("")));
    // Signing off: offline at once.
    presence::post(&app, &anna, &body(serde_json::json!({ "leave": true }))).unwrap();
    assert_eq!(presence::get(&app, &user, &format!("users={}", anna.id)).unwrap()["people"][anna.id.to_string()], "offline");
    // Watching for calls in the background answers without counting as being there.
    assert!(calls::wait(&app, &anna, "after=-1&watch=1").await.unwrap()["seq"].as_i64().is_some());
}

/// The noise suppression files of calls are served without sign-in, the
/// DeepFilterNet wasm gzip-compressed, and the page may run WebAssembly.
#[tokio::test]
async fn denoise_files_are_served() {
    use axum::http::{HeaderMap, Method};
    let (app, _) = App::test();
    let get = |path: &'static str| {
        let app = app.clone();
        async move { super::handle(app, Method::GET, path, "", &HeaderMap::new(), Bytes::new(), "127.0.0.1".parse().unwrap()).await }
    };
    let r = get("/mail/denoise/df.wasm").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-type"], "application/wasm");
    assert_eq!(r.headers()["content-encoding"], "gzip");
    let r = get("/mail/denoise/df-worklet.js").await;
    assert!(r.headers()["content-type"].to_str().unwrap().starts_with("application/javascript"));
    assert!(r.headers().get("content-encoding").is_none());
    let r = get("/mail/").await;
    assert!(r.headers()["content-security-policy"].to_str().unwrap().contains("'wasm-unsafe-eval'"));
}

/// Every symbol the web app names is there for both themes, without sign-in.
#[tokio::test]
async fn symbols_are_served() {
    use axum::http::{HeaderMap, Method};
    let (app, _) = App::test();
    let get = |path: String| {
        let app = app.clone();
        async move { super::handle(app, Method::GET, &path, "", &HeaderMap::new(), Bytes::new(), "127.0.0.1".parse().unwrap()).await }
    };
    let list = |name: &str| super::INDEX.split_once(&format!("const {name} = [")).unwrap().1.split_once("];").unwrap().0;
    let mut names: Vec<&str> = list("FILE_SYMBOLS").split("[\"").skip(1).map(|s| s.split_once('"').unwrap().0).collect();
    names.extend(list("BACKED_UP").split('"').skip(1).step_by(2));
    names.extend(["folder", "doc", "file", "image", "video", "sound"]);
    assert!(names.contains(&"pdf") && names.contains(&"zip") && names.contains(&"desktop"), "{names:?}");
    for name in names {
        let mut drawings = Vec::new();
        for theme in ["", "dark/"] {
            let r = get(format!("/mail/symbols/{theme}{name}.svg")).await;
            assert_eq!(r.status(), StatusCode::OK, "{theme}{name}");
            assert_eq!(r.headers()["content-type"], "image/svg+xml");
            drawings.push(axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap());
        }
        assert_ne!(drawings[0], drawings[1], "{name}");
    }
    for unknown in ["nope", "dark/nope", "dark/dark/file"] {
        assert_eq!(get(format!("/mail/symbols/{unknown}.svg")).await.status(), StatusCode::NOT_FOUND, "{unknown}");
    }
}

#[tokio::test]
async fn chat_members_picture_notify_and_schedule() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna Muster", "pw", "user").unwrap();
    let max = app.store.create_user("max@example.com", "Max", "pw", "user").unwrap();
    let g = chat::open(&app, &user, &body(serde_json::json!({ "emails": ["anna@example.com"], "name": "Team" }))).await.unwrap()["id"].as_i64().unwrap();
    chat::post(&app, &user, &body(serde_json::json!({ "chat": g, "body": "alt" }))).unwrap();
    app.store.db().execute("UPDATE chat_messages SET created = created - 100", crate::db::params![]).unwrap();
    app.store.db().execute("UPDATE chat_members SET joined = joined - 200", crate::db::params![]).unwrap();
    // Added without the history: Max sees nothing from before.
    chat::add_member(&app, &anna, &body(serde_json::json!({ "chat": g, "email": "max@example.com", "history": "none" }))).unwrap();
    assert!(chat::get(&app, &max, &format!("id={g}")).unwrap()["messages"].as_array().unwrap().is_empty());
    // Removed by someone else, added again with all of it.
    chat::remove_member(&app, &user, &body(serde_json::json!({ "chat": g, "user": max.id }))).unwrap();
    assert!(chat::get(&app, &max, &format!("id={g}")).is_err());
    chat::add_member(&app, &user, &body(serde_json::json!({ "chat": g, "email": "max@example.com", "history": "all" }))).unwrap();
    assert_eq!(chat::get(&app, &max, &format!("id={g}")).unwrap()["messages"].as_array().unwrap().len(), 1);
    // The group's picture.
    assert!(chat::picture(&app, &anna, &body(serde_json::json!({ "chat": g, "picture": "data:text/html;base64,AA==" }))).is_err());
    chat::picture(&app, &anna, &body(serde_json::json!({ "chat": g, "picture": "data:image/png;base64,iVBORw0KGgo=" }))).unwrap();
    assert_eq!(chat::list(&app, &max).unwrap()["chats"][0]["picture"], "data:image/png;base64,iVBORw0KGgo=");
    // Only mentions: Anna is notified of the message naming her, not the other.
    chat::settings(&app, &anna, &body(serde_json::json!({ "chat": g, "notify": 1 }))).unwrap();
    let mark = app.store.chat_last_id().unwrap();
    chat::post(&app, &user, &body(serde_json::json!({ "chat": g, "body": "für alle" }))).unwrap();
    chat::post(&app, &user, &body(serde_json::json!({ "chat": g, "body": "@[Anna Muster](anna@example.com) schau mal", "fmt": true }))).unwrap();
    let n = app.store.chat_to_notify(anna.id, mark).unwrap();
    assert_eq!(n.len(), 1);
    assert!(n[0].text.contains("schau mal"));
    assert_eq!(app.store.chat_to_notify(max.id, mark).unwrap().len(), 2);
    // Scheduled: waits, then goes out.
    let now = crate::store::now();
    assert!(chat::schedule(&app, &user, &body(serde_json::json!({ "chat": g, "body": "später", "at": now - 10 }))).is_err());
    let id = chat::schedule(&app, &user, &body(serde_json::json!({ "chat": g, "body": "später", "at": now + 3600 }))).unwrap()["id"].as_i64().unwrap();
    assert_eq!(chat::get(&app, &user, &format!("id={g}")).unwrap()["scheduled"][0]["id"], id);
    assert!(chat::get(&app, &anna, &format!("id={g}")).unwrap()["scheduled"].as_array().unwrap().is_empty());
    chat::reschedule(&app, &user, &body(serde_json::json!({ "id": id, "now": true }))).unwrap();
    let got = chat::get(&app, &anna, &format!("id={g}")).unwrap();
    assert_eq!(got["messages"].as_array().unwrap().last().unwrap()["body"], "später");
    assert!(chat::scheduled(&app, &user, "").unwrap()["scheduled"].as_array().unwrap().is_empty());
}

#[test]
fn link_preview_meta() {
    let head = r#"<html><head><title>Fallback</title><meta property="og:title" content="Ondura &amp; Co"><meta name="description" content='Mail, Dateien und Meet'><meta property="og:image" content="/img/card.png"></head>"#;
    let m = super::chat_api::link_meta(head, "https://www.example.com/a/b");
    assert_eq!(m.title, "Ondura & Co");
    assert_eq!(m.description, "Mail, Dateien und Meet");
    assert_eq!(m.image, "https://www.example.com/img/card.png");
    assert_eq!(m.site, "example.com");
    let m = super::chat_api::link_meta("<title>Nur Titel</title>", "https://x.de");
    assert_eq!(m.title, "Nur Titel");
}

#[test]
fn meet_block_and_privacy_settings() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let d = app.store.direct_chat(user.id, anna.id).unwrap();
    chat::post(&app, &anna, &body(serde_json::json!({ "chat": d, "body": "Hallo" }))).unwrap();
    // Blocked: no one-to-one messages, the blocker shows as offline.
    chat::block(&app, &user, &body(serde_json::json!({ "email": "anna@example.com", "block": true }))).unwrap();
    assert!(chat::post(&app, &anna, &body(serde_json::json!({ "chat": d, "body": "Noch da?" }))).is_err());
    assert!(chat::post(&app, &user, &body(serde_json::json!({ "chat": d, "body": "Ich schon" }))).is_ok());
    let s = super::settings_api::get(&app, &user).unwrap();
    assert_eq!(s["meetBlocked"][0]["email"], "anna@example.com");
    // Saving settings keeps the blocked list; turning reactions off stops those notices.
    let mut m = s["meet"].clone();
    m["blocked"] = serde_json::json!([]);
    m["reactions"] = serde_json::json!(false);
    m["readReceipts"] = serde_json::json!(false);
    super::settings_api::save(&app, &user, &body(serde_json::json!({ "meet": m }))).unwrap();
    let st = app.store.settings(user.id).unwrap().meet;
    assert_eq!((st.blocked.clone(), st.reactions, st.read_receipts), (vec![anna.id], false, false));
    chat::block(&app, &user, &body(serde_json::json!({ "email": "anna@example.com", "block": false }))).unwrap();
    let mid = chat::post(&app, &user, &body(serde_json::json!({ "chat": d, "body": "Wieder da" }))).unwrap()["message"]["id"].as_i64().unwrap();
    chat::react(&app, &anna, &body(serde_json::json!({ "id": mid, "emoji": "👍" }))).unwrap();
    assert!(app.store.activities(user.id, 5).unwrap().iter().all(|a| a.kind != "chat_reaction"));
    // Read receipts off: Anna's read state isn't shown to me, mine not to her.
    chat::read(&app, &anna, &body(serde_json::json!({ "chat": d }))).unwrap();
    let g = chat::get(&app, &user, &format!("id={d}")).unwrap();
    assert!(g["members"].as_array().unwrap().iter().filter(|m| m["userId"] != user.id).all(|m| m["lastRead"] == 0));
}

#[tokio::test]
async fn messages_from_before_joining_stay_hidden() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let late = app.store.create_user("late@example.com", "Late", "pw", "user").unwrap();
    let g = chat::open(&app, &user, &body(serde_json::json!({ "emails": ["anna@example.com"], "name": "G" }))).await.unwrap()["id"].as_i64().unwrap();
    let old = chat::post(&app, &user, &body(serde_json::json!({ "chat": g, "body": "before" }))).unwrap()["message"]["id"].as_i64().unwrap();
    app.store.add_chat_member_from(g, late.id, crate::store::now() + 5, 10).unwrap();
    // Saving, reacting to or voting on an older message is refused, and the
    // saved list doesn't carry it.
    assert!(chat::save(&app, &late, &body(serde_json::json!({ "id": old, "on": true }))).is_err());
    assert!(chat::react(&app, &late, &body(serde_json::json!({ "id": old, "emoji": "👍" }))).is_err());
    assert!(chat::vote(&app, &late, &body(serde_json::json!({ "id": old, "choices": [0] })), false).is_err());
    app.store.save_chat_message(old, g, late.id, true).unwrap();
    assert!(chat::saved(&app, &late).unwrap()["saved"].as_array().unwrap().is_empty());
    assert!(chat::save(&app, &user, &body(serde_json::json!({ "id": old, "on": true }))).is_ok());
}

#[tokio::test]
async fn nobody_shows_more_of_a_conversation_than_they_see() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    let person = |name: &str| app.store.create_user(&format!("{name}@example.com"), name, "pw", "user").unwrap();
    let (anna, late, max, eva) = (person("anna"), person("late"), person("max"), person("eva"));
    let g = chat::open(&app, &user, &body(serde_json::json!({ "emails": ["anna@example.com"], "name": "G" }))).await.unwrap()["id"].as_i64().unwrap();
    let say = |who: &User, text: &str, to: Option<i64>| chat::post(&app, who, &body(serde_json::json!({ "chat": g, "body": text, "reply_to": to })));
    let old = say(&anna, "before", None).unwrap()["message"]["id"].as_i64().unwrap();
    app.store.db().execute("UPDATE chat_messages SET created = created - 100 WHERE id = ?1", [old]).unwrap();
    app.store.db().execute("UPDATE chat_members SET joined = joined - 200 WHERE chat_id = ?1", [g]).unwrap();
    let add = |by: &User, who: &User, history: serde_json::Value| chat::add_member(&app, by, &body(serde_json::json!({ "chat": g, "email": who.email, "history": history }))).unwrap();
    let sees = |who: &User| chat::get(&app, who, &format!("id={g}")).unwrap()["messages"].as_array().unwrap().iter().any(|m| m["id"] == old);
    // Someone who came without the earlier messages can't give them to others.
    add(&user, &late, serde_json::Value::Null);
    add(&late, &max, serde_json::json!("all"));
    add(&anna, &eva, serde_json::json!("all"));
    assert_eq!((sees(&late), sees(&max), sees(&eva)), (false, false, true));
    chat::remove_member(&app, &late, &body(serde_json::json!({ "chat": g, "user": max.id }))).unwrap();
    add(&late, &max, serde_json::json!(30));
    assert!(!sees(&max));
    // Nor see how such a message starts by answering it.
    let later = |who: &User| chat::schedule(&app, who, &body(serde_json::json!({ "chat": g, "body": "x", "reply_to": old, "at": crate::store::now() + 3600 })));
    assert!(say(&late, "x", Some(old)).is_err() && later(&late).is_err() && later(&eva).is_ok());
    assert_eq!(say(&eva, "x", Some(old)).unwrap()["message"]["reply"]["text"], "before");
    // Who has left hears no more of what is written there.
    let heard = || app.store.activities(anna.id, 50).unwrap().iter().filter(|a| a.kind == "chat_reply").count();
    assert_eq!(heard(), 1);
    chat::leave(&app, &anna, &body(serde_json::json!({ "chat": g }))).unwrap();
    say(&eva, "geheim", Some(old)).unwrap();
    assert_eq!(heard(), 1);
}

#[tokio::test]
async fn everyone_is_told_of_a_message_to_everyone() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    let person = |name: &str| app.store.create_user(&format!("{name}@example.com"), name, "pw", "user").unwrap();
    let (anna, quiet, blocks) = (person("anna"), person("quiet"), person("blocks"));
    app.store.change_settings(quiet.id, |s| { s.meet.mentions = false; Ok(()) }).unwrap();
    app.store.change_settings(blocks.id, |s| { s.meet.blocked.push(user.id); Ok(()) }).unwrap();
    let g = chat::open(&app, &user, &body(serde_json::json!({ "emails": ["anna@example.com", "quiet@example.com", "blocks@example.com"], "name": "G" }))).await.unwrap()["id"].as_i64().unwrap();
    for _ in 0..3 {
        chat::post(&app, &user, &body(serde_json::json!({ "chat": g, "body": "@[Alle](everyone) los", "fmt": true }))).unwrap();
    }
    let told = |id: i64| app.store.activities(id, 50).unwrap().iter().filter(|a| a.kind == "chat_mention" && a.detail == "@Alle los").count();
    assert_eq!((told(anna.id), told(quiet.id), told(blocks.id), told(user.id)), (3, 0, 0, 0));
}

#[tokio::test]
async fn blocked_people_send_nothing() {
    use super::chat_api as chat;
    let (app, user) = App::test();
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let d = chat::open(&app, &user, &body(serde_json::json!({ "email": "anna@example.com" }))).await.unwrap()["id"].as_i64().unwrap();
    let m = chat::post(&app, &user, &body(serde_json::json!({ "chat": d, "body": "hi" }))).unwrap()["message"]["id"].as_i64().unwrap();
    chat::block(&app, &anna, &body(serde_json::json!({ "email": user.email, "block": true }))).unwrap();
    assert!(chat::post(&app, &user, &body(serde_json::json!({ "chat": d, "body": "x" }))).is_err());
    assert!(chat::poll(&app, &user, &body(serde_json::json!({ "chat": d, "question": "?", "options": ["a", "b"] }))).is_err());
    assert!(chat::forward(&app, &user, &body(serde_json::json!({ "id": m, "chats": [d] }))).is_err());
    assert!(chat::forward(&app, &user, &body(serde_json::json!({ "id": m, "emails": ["anna@example.com"] }))).is_err());
    let at = crate::store::now() + 3600;
    assert!(chat::schedule(&app, &user, &body(serde_json::json!({ "chat": d, "body": "later", "at": at }))).is_err());
    let h = axum::http::HeaderMap::new();
    assert!(chat::upload(&app, &user, &format!("chat={d}&name=a.txt"), &h, &Bytes::from_static(b"x")).is_err());
}

#[test]
fn files_opened_at_once_share_one_document() {
    let (app, user) = App::test();
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let r = office_api::create(&app, &user, &body(serde_json::json!({ "drive": drive, "parent": null, "name": "Budget", "sheet": "Tabelle1" }))).unwrap();
    let item = r["item"].as_i64().unwrap();
    let docs: Vec<i64> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..8).map(|_| s.spawn(|| office_api::open(&app, &office_api::Who::User(&user), &body(serde_json::json!({ "item": item }))).unwrap()["doc"].as_i64().unwrap())).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(docs.iter().all(|d| *d == docs[0]), "{docs:?}");
    assert!(app.store.doc(docs[0]).unwrap().is_some());
}

/// A tile of a photo loads a small picture, not the photo.
#[tokio::test]
async fn photos_have_small_previews() {
    let dir = std::env::temp_dir().join(format!("ondura-tiles-{}", uuid::Uuid::new_v4().simple()));
    let (app, user) = App::test_in(dir.clone());
    let drive = app.store.ensure_personal_drive(user.id).unwrap();
    let mut photo = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_fn(1600, 1200, |x, y| image::Rgb([((x * 7) ^ (y * 13)) as u8, (x * y) as u8, (y * 5) as u8])).write_to(&mut photo, image::ImageFormat::Jpeg).unwrap();
    let photo = photo.into_inner();
    let mut h = axum::http::HeaderMap::new();
    h.insert("content-type", "image/jpeg".parse().unwrap());
    assert!(drive_api::upload(&app, &user, &format!("drive={drive}&name=photo.jpg"), &h, &Bytes::from(photo.clone())).status().is_success());
    let id = app.store.resolve_path(drive, "photo.jpg").unwrap().unwrap().id.to_string();
    let r = drive_api::thumb(&app, &user, &id).await;
    assert_eq!((r.status().as_u16(), r.headers()["content-type"].to_str().unwrap()), (200, "image/jpeg"));
    let small = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
    let pic = image::load_from_memory(&small).unwrap();
    assert_eq!((pic.width(), pic.height()), (512, 384));
    assert!(small.len() * 4 < photo.len(), "{} of {}", small.len(), photo.len());
    // Not for people who can't open the photo.
    app.store.create_user("stranger@example.com", "Stranger", "secret", "user").unwrap();
    let stranger = app.store.user_for_login("stranger@example.com").unwrap().unwrap();
    assert_eq!(drive_api::thumb(&app, &stranger, &id).await.status().as_u16(), 404);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Pictures in chats load small versions; what is small or animated comes as
/// it is, and the small version goes with the picture.
#[tokio::test]
async fn chat_pictures_have_small_previews() {
    use super::chat_api as chat;
    let dir = std::env::temp_dir().join(format!("ondura-chatpics-{}", uuid::Uuid::new_v4().simple()));
    let (app, user) = App::test_in(dir.clone());
    let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let out = app.store.create_user("out@example.com", "Out", "pw", "user").unwrap();
    let g = chat::open(&app, &user, &body(serde_json::json!({ "emails": ["anna@example.com"], "name": "Team" }))).await.unwrap()["id"].as_i64().unwrap();
    let encode = |w, h, f| {
        let mut b = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_fn(w, h, |x, y| image::Rgb([((x * 7) ^ (y * 13)) as u8, (x * y) as u8, (y * 5) as u8])).write_to(&mut b, f).unwrap();
        Bytes::from(b.into_inner())
    };
    let send = |name: &str, ct: &'static str, data: &Bytes| {
        let mut h = axum::http::HeaderMap::new();
        h.insert("content-type", ct.parse().unwrap());
        let m = chat::upload(&app, &user, &format!("chat={g}&name={name}"), &h, data).unwrap();
        (m["message"]["id"].as_i64().unwrap(), m["message"]["file"]["id"].as_i64().unwrap().to_string())
    };
    async fn read(r: axum::response::Response) -> (String, Bytes) {
        let ct = r.headers()["content-type"].to_str().unwrap().to_string();
        (ct, axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap())
    }
    let photo = encode(1600, 1200, image::ImageFormat::Jpeg);
    let (mid, fid) = send("photo.jpg", "image/jpeg", &photo);
    let r = chat::thumb(&app, &anna, &fid).await;
    assert!(r.headers()["Content-Security-Policy"].to_str().unwrap().contains("sandbox"));
    let (ct, small) = read(r).await;
    let pic = image::load_from_memory(&small).unwrap();
    assert_eq!((ct.as_str(), pic.width(), pic.height()), ("image/jpeg", 640, 480));
    assert!(small.len() * 3 < photo.len());
    assert_eq!(read(chat::download(&app, &anna, &fid)).await.1, photo);
    assert_eq!(chat::thumb(&app, &out, &fid).await.status().as_u16(), 404);
    let little = encode(40, 30, image::ImageFormat::Png);
    assert_eq!(read(chat::thumb(&app, &anna, &send("a.png", "image/png", &little).1).await).await.1, little);
    let gif = encode(600, 500, image::ImageFormat::Gif);
    assert_eq!(read(chat::thumb(&app, &anna, &send("a.gif", "image/gif", &gif).1).await).await, ("image/gif".to_string(), gif));
    let broken = Bytes::from(vec![7u8; 100_000]);
    assert_eq!(read(chat::thumb(&app, &anna, &send("b.jpg", "image/jpeg", &broken).1).await).await.1, broken);
    // Deleted: no preview any more, and nothing of it stays on disk.
    let kept = app.cfg.cloud.files_dir(&app.cfg.data_dir).join("chat-files").join(g.to_string()).join(format!("{fid}.thumb.jpg"));
    assert!(kept.exists());
    chat::edit(&app, &user, &body(serde_json::json!({ "id": mid })), true).unwrap();
    assert_eq!(chat::thumb(&app, &anna, &fid).await.status().as_u16(), 404);
    app.store.db().execute("UPDATE chat_messages SET edited = edited - 4000 WHERE id = ?1", [mid]).unwrap();
    chat::purge_deleted(&app);
    assert!(!kept.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A refusal of the server's own is told as it is. What the database, the disk
/// or a library says is for the log: nobody else hears of tables or paths.
#[test]
fn failures_are_not_told() {
    let general = "Something went wrong on the server. Please try again later.";
    let told = |e: anyhow::Error| super::internal(e);
    assert_eq!(told(anyhow::anyhow!("The name is taken.")), (StatusCode::BAD_REQUEST, "The name is taken.".to_string()));
    assert_eq!(told(anyhow::anyhow!("At most {} of them.", 7)), (StatusCode::BAD_REQUEST, "At most 7 of them.".to_string()));
    assert_eq!(told(crate::store::Refused("Too long.").into()), (StatusCode::BAD_REQUEST, "Too long.".to_string()));
    for hidden in [
        crate::db::Failure("no such table: x (in: SELECT 1)".into()).into(),
        std::io::Error::other("/var/lib/ondura-server/x").into(),
        anyhow::Error::from(std::io::Error::other("/var/lib/ondura-server/x")).context("reading it"),
    ] {
        assert_eq!(told(hidden), (StatusCode::INTERNAL_SERVER_ERROR, general.to_string()));
    }

    // The same with the real database.
    let (app, user) = App::test();
    app.store.db().execute_batch("ALTER TABLE drive_items RENAME TO away").unwrap();
    let r = drive_api::recent(&app, &user, "");
    app.store.db().execute_batch("ALTER TABLE away RENAME TO drive_items").unwrap();
    assert_eq!(r.unwrap_err(), (StatusCode::INTERNAL_SERVER_ERROR, general.to_string()));
    assert!(drive_api::recent(&app, &user, "").is_ok());
}

/// What goes into a message is read once, and only as much as fits.
#[tokio::test]
async fn messages_take_what_fits() {
    let (app, user) = App::test();
    let send = |v: serde_json::Value| {
        let (app, user) = (app.clone(), user.clone());
        async move { mail_api::send(&app, &user, &body(v)).await }
    };
    let file = |data: &str| serde_json::json!({ "to": "niklas@example.com", "subject": "Plan", "text": "", "attachments": [{ "name": "Pläne \"1\".txt", "contentType": "text/plain", "data": data }] });
    let (code, why) = send(file("kein Base64!")).await.unwrap_err();
    assert!(code == StatusCode::BAD_REQUEST && why.contains("invalid attachment encoding"), "{why}");
    send(file("R2VoZWltcGxhbg==")).await.unwrap();
    let inbox = app.store.folder_by_role(user.id, "inbox").unwrap().unwrap().id;
    let got = app.store.items(inbox, 0, 10).unwrap().remove(0);
    let r = mail_api::attachment(&app, &user, &got.id.to_string(), "0", false);
    assert_eq!(r.headers()["content-disposition"], "attachment; filename=\"Pl_ne _1_.txt\"; filename*=UTF-8''Pl%C3%A4ne%20%221%22.txt");
    assert_eq!(axum::body::to_bytes(r.into_body(), 100).await.unwrap(), "Geheimplan");

    // Pictures of the own store go along until the message is full.
    let mut cfg = app.cfg.clone();
    cfg.smtp.max_message_size = 100_000;
    app.cfg.replace(cfg);
    let picture = |size: usize| {
        let token = uuid::Uuid::new_v4().simple().to_string();
        app.store.db().execute("INSERT INTO user_images (token, user_id, content_type, data, size, created) VALUES (?1, ?2, 'image/png', ?3, ?4, 0)", crate::db::params![&token, user.id, vec![1u8; size], size as i64]).unwrap();
        format!("<img src=\"/mail/api/image/{token}\">")
    };
    let (small, large) = (picture(20_000), picture(70_000));
    let html = |html: String| serde_json::json!({ "to": "niklas@example.com", "subject": "Bilder", "text": "", "html": html });
    send(html(small.repeat(40))).await.unwrap();
    let (code, why) = send(html([small, large, picture(20_000)].concat())).await.unwrap_err();
    assert!(code == StatusCode::BAD_REQUEST && why.contains("larger than the allowed"), "{why}");
}

/// A full disk is told as one, not as a mistake of the server.
#[test]
fn a_full_disk_is_told() {
    let (app, user) = App::test();
    app.store.is_in(std::env::temp_dir());
    app.store.room_for(1000).unwrap();
    let e = app.store.room_for(1 << 60).unwrap_err();
    assert_eq!(super::internal(e).0, StatusCode::INSUFFICIENT_STORAGE);
    mail_api::draft(&app, &user, &body(serde_json::json!({ "subject": "Entwurf" }))).unwrap();
}
