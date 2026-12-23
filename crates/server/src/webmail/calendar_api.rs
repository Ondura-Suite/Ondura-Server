//! Calendar endpoints: list a date range, create/update/delete, respond.

use axum::body::Bytes;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{bad, internal, not_found, own_item, parse, ApiResult, WRITER};
use crate::app::Shared;
use crate::calendar::CalendarAccess;
use crate::model::{Event, ItemKind, Person, Response as MeetingResponse};
use crate::store::User;

fn calendar_folders(app: &Shared, owner: i64) -> Result<Vec<i64>, (axum::http::StatusCode, String)> {
    let folders = app.store.folders(owner).map_err(internal)?;
    // Copies of site calendars for mail apps stay out; site calendars show themselves.
    Ok(folders.iter().filter(|f| matches!(f.class, crate::model::FolderClass::Calendar) && !app.store.is_mirror_folder(f.id).unwrap_or(false)).map(|f| f.id).collect())
}

/// The calendar owner a request is about: `owner=<id>` or the caller, with the
/// caller's access to that calendar. Only enabled accounts with a mailbox
/// have a calendar.
fn calendar_owner(app: &Shared, user: &User, owner: Option<i64>) -> Result<(i64, CalendarAccess), (axum::http::StatusCode, String)> {
    let owner = owner.unwrap_or(user.id);
    if owner != user.id {
        app.store.user(owner).map_err(internal)?.filter(|u| u.enabled && u.mailbox).ok_or_else(not_found)?;
    }
    Ok((owner, crate::calendar::calendar_access(app, user.id, owner)))
}

/// A calendar item the caller may read (own, or in a calendar shared at least
/// for reading; another person's private events need write access).
fn readable_event(app: &Shared, user: &User, id: i64) -> Result<(crate::store::Item, Event, CalendarAccess), (axum::http::StatusCode, String)> {
    let item = app.store.item(id).map_err(internal)?.filter(|i| i.kind == ItemKind::Event).ok_or_else(not_found)?;
    let e = item.event().ok_or_else(|| bad("not a calendar item"))?;
    let access = crate::calendar::calendar_access(app, user.id, item.user_id);
    let private = matches!(e.sensitivity, crate::model::Sensitivity::Private | crate::model::Sensitivity::Confidential);
    if access < CalendarAccess::Read || (private && access < CalendarAccess::Write) {
        return Err(not_found());
    }
    Ok((item, e, access))
}

/// Whether the caller may change this event: always in their own calendar; in
/// another person's calendar with write access, except meetings, whose mail
/// would go out in the owner's name.
fn may_edit(user: &User, item: &crate::store::Item, e: &Event, access: CalendarAccess) -> bool {
    item.user_id == user.id || (access == CalendarAccess::Write && e.attendees.is_empty())
}

/// A calendar item the caller may change.
fn writable_event(app: &Shared, user: &User, id: i64) -> Result<(crate::store::Item, Event), (axum::http::StatusCode, String)> {
    let (item, e, access) = readable_event(app, user, id)?;
    if !may_edit(user, &item, &e, access) {
        return Err((axum::http::StatusCode::FORBIDDEN, "You can't change this event.".into()));
    }
    Ok((item, e))
}

/// `times` is (start, end, original_start) in UTC seconds.
/// `meet` is the link to its call, looked up once for all of a series.
fn occurrence_json(item_id: i64, folder: i64, e: &Event, meet: Option<&str>, times: (i64, i64, i64), ex: Option<&crate::model::Exception>) -> Value {
    let (start, end, original) = times;
    let subject = ex.and_then(|x| x.subject.clone()).unwrap_or_else(|| e.subject.clone());
    let location = ex.and_then(|x| x.location.clone()).unwrap_or_else(|| e.location.clone());
    let all_day = ex.and_then(|x| x.all_day).unwrap_or(e.all_day);
    let reminder = ex.and_then(|x| x.reminder).unwrap_or(e.reminder);
    json!({
        "id": item_id,
        "folder": folder,
        "uid": e.uid,
        "subject": subject,
        "location": location,
        "start": start,
        "end": end,
        "allDay": all_day,
        "tz": e.tz,
        "isRecurring": e.recurrence.is_some(),
        "occurrenceStart": original,
        "busy": format!("{:?}", e.busy).to_ascii_lowercase(),
        "organizer": e.organizer.as_ref().map(|p| json!({ "name": p.name, "email": p.email })),
        "hasAttendees": !e.attendees.is_empty(),
        "response": format!("{:?}", e.response).to_ascii_lowercase(),
        "cancelled": e.cancelled,
        "reminder": reminder,
        "meetUrl": meet,
    })
}

/// The first Ondura Meet link in a description (`…/meet/join/<token>`).
pub(crate) fn meeting_link(text: &str) -> Option<String> {
    let at = text.find("/meet/join/")?;
    let prefix = text[..at].rsplit(|c: char| c.is_whitespace() || c == '<' || c == '"' || c == '(').next().unwrap_or("");
    let token: String = text[at + 11..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    if !crate::meetings::is_token(&token) || !(prefix.starts_with("https://") || prefix.starts_with("http://")) {
        return None;
    }
    Some(format!("{prefix}/meet/join/{token}"))
}

/// GET /calendar?from=<ts>&to=<ts>[&owner=<id>] — the caller's calendar, or a
/// calendar shared with them. With free/busy access only the busy blocks are
/// returned, and private events show as blocks unless the caller may edit.
pub fn list(app: &Shared, user: &User, query: &str) -> ApiResult {
    let get = |k: &str| query.split('&').filter_map(|p| p.split_once('=')).find(|(x, _)| *x == k).and_then(|(_, v)| v.parse::<i64>().ok());
    let from = get("from").ok_or_else(|| bad("from required"))?;
    let to = get("to").ok_or_else(|| bad("to required"))?;
    if to <= from {
        return Err(bad("to must be after from"));
    }
    if to.saturating_sub(from) > crate::calendar::MOST_DAYS * 86_400 {
        return Err(bad("At most two years at once."));
    }
    let (owner, access) = calendar_owner(app, user, get("owner"))?;
    let mut out = Vec::new();
    for folder in calendar_folders(app, owner)? {
        for item in app.store.events_in_range(folder, from, to).map_err(internal)? {
            if out.len() >= crate::calendar::MOST_SHOWN {
                break;
            }
            let item = item.map_err(internal)?;
            let Some(e) = item.event() else { continue };
            let private = matches!(e.sensitivity, crate::model::Sensitivity::Private | crate::model::Sensitivity::Confidential);
            let blocks_only = access < CalendarAccess::Read || (private && access < CalendarAccess::Write);
            if blocks_only && (e.cancelled || e.busy == crate::model::BusyStatus::Free) {
                continue;
            }
            let editable = may_edit(user, &item, &e, access);
            let meet = meeting_link(&e.body);
            let occurrences: Vec<_> = if e.recurrence.is_some() {
                e.occurrences(from, to).into_iter().map(|o| (o.start, o.end, o.original_start, o.exception)).collect()
            } else {
                vec![(e.start, e.end, e.start, None)]
            };
            for (start, end, original, ex) in occurrences {
                let mut v = occurrence_json(item.id, folder, &e, meet.as_deref(), (start, end, original), ex.as_ref());
                v["owner"] = json!(owner);
                v["canEdit"] = json!(editable);
                if blocks_only {
                    // Only that the time is taken, not what for.
                    for k in ["subject", "location", "organizer", "uid", "reminder", "meetUrl"] {
                        v[k] = Value::Null;
                    }
                    v["blocksOnly"] = json!(true);
                    v["id"] = Value::Null;
                }
                out.push(v);
            }
        }
    }
    Ok(json!({ "events": out, "owner": owner, "access": access.as_str() }))
}

/// POST /event — create or update an event. Body: the Event plus optional id.
pub async fn save(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct SaveBody {
        #[serde(default)]
        id: Option<i64>,
        /// Calendar owner for a new event (default: the caller).
        #[serde(default)]
        owner: Option<i64>,
        /// Send meeting invitations to attendees (default true).
        #[serde(default = "crate::serde_true")]
        send: bool,
        event: Event,
    }
    let mut req: SaveBody = parse(body)?;
    // On an update, keep what identifies the event: its UID, its organizer and
    // the meeting sequence (raised so attendees' clients accept the change).
    let existing = match req.id {
        Some(id) => {
            let (item, e) = writable_event(app, user, id)?;
            if item.user_id != user.id && !req.event.attendees.is_empty() {
                return Err(bad("Meetings can only be planned in your own calendar."));
            }
            Some((item.id, e))
        }
        None => None,
    };
    // A new event goes into the caller's calendar, or into a calendar shared
    // with them for writing.
    let target_owner = match (&existing, req.owner) {
        (None, Some(owner)) if owner != user.id => {
            let (owner, access) = calendar_owner(app, user, Some(owner))?;
            if access < CalendarAccess::Write {
                return Err((axum::http::StatusCode::FORBIDDEN, "You can't add events to this calendar.".into()));
            }
            if !req.event.attendees.is_empty() {
                return Err(bad("Meetings can only be planned in your own calendar."));
            }
            owner
        }
        _ => user.id,
    };
    if let Some((_, old)) = &existing {
        if req.event.uid.is_empty() || req.event.uid != old.uid {
            req.event.uid = old.uid.clone();
        }
        if req.event.organizer.is_none() {
            req.event.organizer = old.organizer.clone();
        }
        req.event.invited_by = old.invited_by.clone();
        // Changing a series' time or pattern resets its changed occurrences,
        // since their original start times no longer line up.
        if old.recurrence.is_some() && (old.recurrence != req.event.recurrence || old.start != req.event.start || old.end != req.event.end) {
            req.event.exceptions.clear();
        }
        req.event.sequence = old.sequence.max(req.event.sequence);
        if !req.event.attendees.is_empty() || !old.attendees.is_empty() {
            req.event.sequence += 1;
        }
    }
    if req.event.uid.is_empty() {
        req.event.uid = uuid::Uuid::new_v4().simple().to_string();
    }
    // A meeting we organize carries us as the organizer so invitations are valid.
    if !req.event.attendees.is_empty() && req.event.organizer.is_none() {
        req.event.organizer = Some(Person::new(&user.name, &user.email));
    }
    req.event.dtstamp = crate::store::now();
    let data = serde_json::to_string(&req.event).map_err(|e| internal(e.into()))?;

    // Attendees taken off a meeting we organize get a cancellation.
    let removed: Vec<Person> = match &existing {
        Some((_, old)) if crate::calendar::user_is_organizer(app, user, old) => old
            .attendees
            .iter()
            .filter(|a| !req.event.attendees.iter().any(|n| n.person.email.eq_ignore_ascii_case(&a.person.email)))
            .map(|a| a.person.clone())
            .collect(),
        _ => Vec::new(),
    };
    let id = if let Some((id, _)) = existing {
        app.store.update_pim(id, &data, WRITER).map_err(internal)?;
        id
    } else {
        let folder = app.store.folder_by_role(target_owner, "calendar").map_err(internal)?.ok_or_else(not_found)?;
        app.store.insert_pim(target_owner, folder.id, ItemKind::Event, &data, Some(&req.event.uid), WRITER).map_err(internal)?
    };
    if req.send
        && !removed.is_empty()
        && let Err(e) = crate::calendar::send_invitations(app, user, &req.event, "CANCEL", Some(&removed), None).await
    {
        tracing::warn!("meeting cancellation failed: {e:#}");
    }

    // Send a meeting request to the attendees of a meeting we organize.
    if req.send
        && !req.event.attendees.is_empty()
        && crate::calendar::user_is_organizer(app, user, &req.event)
        && let Err(e) = crate::calendar::send_invitations(app, user, &req.event, "REQUEST", None, None).await
    {
        tracing::warn!("meeting request failed: {e:#}");
    }
    Ok(json!({ "ok": true, "id": id }))
}

/// GET /calendar/freebusy?emails=a,b&from=&to= — when each person is busy, for
/// scheduling. Accounts on this server report their busy blocks (free/busy is
/// visible across the organisation); subjects are included only
/// where the caller may see that calendar's details. Other addresses are
/// reported as unknown.
pub async fn freebusy(app: &Shared, user: &User, query: &str) -> ApiResult {
    let param = |k: &str| query.split('&').filter_map(|p| p.split_once('=')).find(|(x, _)| *x == k).map(|(_, v)| v.to_string());
    let num = |k: &str| param(k).and_then(|v| v.parse::<i64>().ok());
    let from = num("from").ok_or_else(|| bad("from required"))?;
    let to = num("to").ok_or_else(|| bad("to required"))?;
    if to <= from || to.saturating_sub(from) > 62 * 86_400 {
        return Err(bad("invalid range"));
    }
    let emails = param("emails").map(|v| super::mail_api::decode(&v)).unwrap_or_default();
    let mut out = Vec::new();
    let list: Vec<&str> = emails.split(',').map(str::trim).filter(|e| !e.is_empty()).take(50).collect();
    // People of partner organisations on other Ondura servers (see `federation`).
    let mut external: Vec<String> = Vec::new();
    for e in &list {
        if crate::federation::is_external(app, e).map_err(internal)? {
            external.push(e.to_string());
        }
    }
    let remote = if external.is_empty() { Default::default() } else { crate::federation::remote_free_busy(app, user, &external, from, to).await };
    for email in list {
        let owner = app.store.user_of_address(email).map_err(internal)?;
        let Some(owner) = owner.filter(|u| u.enabled && u.mailbox) else {
            match remote.get(&email.to_ascii_lowercase()).filter(|p| p["known"].as_bool() == Some(true)) {
                Some(p) => out.push(json!({ "email": email, "known": true, "external": true, "name": p["name"], "busy": p["busy"] })),
                None => out.push(json!({ "email": email, "known": false })),
            }
            continue;
        };
        let details = crate::calendar::can_see_details(app, user.id, owner.id);
        let busy = crate::calendar::busy_times(app, owner.id, from, to).map_err(internal)?;
        out.push(json!({
            "email": email,
            "known": true,
            "name": owner.name,
            "busy": busy.iter().map(|b| json!({
                "start": b.start, "end": b.end,
                "status": format!("{:?}", b.status).to_ascii_lowercase(),
                "subject": if details && !b.private { Some(b.subject.clone()) } else { None },
                "id": if details { Some(b.item_id) } else { None },
            })).collect::<Vec<_>>(),
        }));
    }
    Ok(json!({ "people": out }))
}

/// GET /calendar/export.ics[?owner=<id>] — the whole calendar as an iCalendar
/// file. Another person's calendar needs read access, and their private events
/// are left out unless the caller may edit.
pub fn export(app: &Shared, user: &User, query: &str) -> axum::response::Response {
    use axum::http::{header, HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    let owner = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == "owner").and_then(|(_, v)| v.parse::<i64>().ok());
    let Ok((owner, access)) = calendar_owner(app, user, owner) else { return StatusCode::NOT_FOUND.into_response() };
    if access < CalendarAccess::Read {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut events = Vec::new();
    let Ok(folders) = calendar_folders(app, owner) else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
    for folder in folders {
        let Ok(items) = app.store.events_in_range(folder, i64::MIN / 2, i64::MAX / 2) else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
        for item in items {
            let Ok(item) = item else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
            let Some(e) = item.event() else { continue };
            let private = matches!(e.sensitivity, crate::model::Sensitivity::Private | crate::model::Sensitivity::Confidential);
            if private && access < CalendarAccess::Write {
                continue;
            }
            events.push(e);
        }
    }
    let name = app.store.user(owner).ok().flatten().map(|u| if u.name.is_empty() { u.email } else { u.name }).unwrap_or_default();
    let mut r = crate::ical::write_many(&events, &name).into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/calendar; charset=utf-8"));
    h.insert(header::CONTENT_DISPOSITION, HeaderValue::from_static("attachment; filename=\"calendar.ics\""));
    r
}

/// POST /calendar/import — add the events of an iCalendar file (the request
/// body) to the caller's calendar. An event whose UID is already there replaces
/// it, so importing the same file twice does not duplicate anything. No
/// invitations are sent.
pub fn import(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    let text = std::str::from_utf8(body).map_err(|_| bad("The file is not text."))?;
    if !text.contains("BEGIN:VCALENDAR") {
        return Err(bad("That is not an iCalendar (.ics) file."));
    }
    let cal = crate::ical::parse(text);
    if cal.events.len() > 10_000 {
        return Err(bad("Too many events in one file."));
    }
    let folder = app.store.folder_by_role(user.id, "calendar").map_err(internal)?.ok_or_else(not_found)?;
    let (mut added, mut updated) = (0, 0);
    for mut e in cal.events {
        if e.uid.is_empty() {
            e.uid = uuid::Uuid::new_v4().simple().to_string();
        }
        if e.tz.is_empty() {
            e.tz = "UTC".into();
        }
        let data = serde_json::to_string(&e).map_err(|x| internal(x.into()))?;
        match crate::calendar::find_by_uid(app, user.id, &e.uid).map_err(internal)? {
            Some(item) => {
                app.store.update_pim(item.id, &data, WRITER).map_err(internal)?;
                updated += 1;
            }
            None => {
                app.store.insert_pim(user.id, folder.id, ItemKind::Event, &data, Some(&e.uid), WRITER).map_err(internal)?;
                added += 1;
            }
        }
    }
    Ok(json!({ "added": added, "updated": updated }))
}

/// GET /calendar/shares — who the caller shares their calendar with, and the
/// calendars the caller can open (shared with them, or mailboxes they have full
/// access to).
pub fn shares(app: &Shared, user: &User) -> ApiResult {
    let person = |id: i64| app.store.user(id).ok().flatten().filter(|u| u.enabled && u.mailbox);
    let given: Vec<Value> = app
        .store
        .calendar_shares_of(user.id)
        .map_err(internal)?
        .into_iter()
        .filter_map(|(id, level)| person(id).map(|u| json!({ "id": u.id, "email": u.email, "name": u.name, "level": level })))
        .collect();
    let mut owners: Vec<i64> = app.store.calendars_shared_with(user.id).map_err(internal)?.into_iter().map(|(id, _)| id).collect();
    owners.extend(app.store.full_access_owners(user.id).map_err(internal)?);
    owners.sort_unstable();
    owners.dedup();
    let received: Vec<Value> = owners
        .into_iter()
        .filter(|id| *id != user.id)
        .filter_map(|id| person(id).map(|u| json!({ "id": u.id, "email": u.email, "name": u.name, "access": crate::calendar::calendar_access(app, user.id, u.id).as_str() })))
        .collect();
    Ok(json!({ "given": given, "received": received }))
}

/// POST /calendar/share { email, level } — share the caller's calendar with an
/// account on this server at `freebusy`, `read` or `write`, or stop sharing it
/// with `none`.
pub fn share(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct ShareBody {
        email: String,
        level: String,
    }
    let b: ShareBody = parse(body)?;
    let grantee = app
        .store
        .user_of_address(&b.email)
        .map_err(internal)?
        .filter(|u| u.enabled && u.kind == "user")
        .ok_or_else(|| bad("No account with that address on this server."))?;
    if grantee.id == user.id {
        return Err(bad("That is your own calendar."));
    }
    let level = match b.level.as_str() {
        "none" => None,
        l @ ("freebusy" | "read" | "write") => Some(l),
        _ => return Err(bad("invalid level")),
    };
    let before = app.store.calendar_share_level(user.id, grantee.id).map_err(internal)?;
    app.store.set_calendar_share(user.id, grantee.id, level).map_err(internal)?;
    app.store.audit(&user.email, "share.calendar", &format!("{} {}", grantee.email, level.unwrap_or("none")));
    if let Some(l) = level
        && before.as_deref() != Some(l)
    {
        let _ = app.store.add_activity(grantee.id, (user.id, &crate::activity::display_name(user)), "calendar_shared", l, "", "/mail/calendar");
    }
    Ok(json!({ "ok": true }))
}

/// GET /event?id= — the full stored event, so an editor can change it without
/// losing fields it does not show.
pub fn get(app: &Shared, user: &User, query: &str) -> ApiResult {
    let id: i64 = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == "id").and_then(|(_, v)| v.parse().ok()).ok_or_else(|| bad("id required"))?;
    let (item, e, access) = readable_event(app, user, id)?;
    let own = item.user_id == user.id;
    Ok(json!({
        "id": item.id,
        "folder": item.folder_id,
        "owner": item.user_id,
        "canEdit": may_edit(user, &item, &e, access),
        "isOrganizer": !own || e.attendees.is_empty() || crate::calendar::user_is_organizer(app, user, &e),
        "event": e,
    }))
}

/// POST /event/occurrence — change or delete one occurrence of a series. The
/// change is stored as an exception of the series; for a meeting we organize
/// the attendees get an update (or a cancellation) for that occurrence.
pub async fn occurrence(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct OccBody {
        id: i64,
        /// Original start of the occurrence, as given by the pattern.
        occurrence: i64,
        #[serde(default)]
        delete: bool,
        subject: Option<String>,
        location: Option<String>,
        body: Option<String>,
        start: Option<i64>,
        end: Option<i64>,
        all_day: Option<bool>,
        busy: Option<crate::model::BusyStatus>,
        #[serde(default = "crate::serde_true")]
        send: bool,
    }
    let b: OccBody = parse(body)?;
    let (item, mut ev) = writable_event(app, user, b.id)?;
    if ev.recurrence.is_none() {
        return Err(bad("not a recurring event"));
    }
    // The occurrence has to be one the pattern produces.
    let mut pattern = ev.clone();
    pattern.exceptions.clear();
    if !pattern.occurrences(b.occurrence - 1, b.occurrence + 1).iter().any(|o| o.original_start == b.occurrence) {
        return Err(bad("no such occurrence"));
    }
    if let (Some(s), Some(e)) = (b.start, b.end)
        && e < s
    {
        return Err(bad("end before start"));
    }
    let mut ex = ev.exceptions.iter().find(|x| x.original_start == b.occurrence).cloned().unwrap_or(crate::model::Exception { original_start: b.occurrence, ..Default::default() });
    if b.delete {
        ex.deleted = true;
    } else {
        if b.subject.is_some() {
            ex.subject = b.subject;
        }
        if b.location.is_some() {
            ex.location = b.location;
        }
        if b.body.is_some() {
            ex.body = b.body;
        }
        if b.start.is_some() {
            ex.start = b.start;
        }
        if b.end.is_some() {
            ex.end = b.end;
        }
        if b.all_day.is_some() {
            ex.all_day = b.all_day;
        }
        if b.busy.is_some() {
            ex.busy = b.busy;
        }
    }
    ev.exceptions.retain(|x| x.original_start != b.occurrence);
    ev.exceptions.push(ex);
    ev.exceptions.sort_by_key(|x| x.original_start);
    let organizer = !ev.attendees.is_empty() && crate::calendar::user_is_organizer(app, user, &ev);
    if organizer {
        ev.sequence += 1;
    }
    ev.dtstamp = crate::store::now();
    let data = serde_json::to_string(&ev).map_err(|e| internal(e.into()))?;
    app.store.update_pim(item.id, &data, WRITER).map_err(internal)?;
    if b.send
        && organizer
        && let Err(e) = crate::calendar::send_invitations(app, user, &ev, if b.delete { "CANCEL" } else { "REQUEST" }, None, Some(b.occurrence)).await
    {
        tracing::warn!("occurrence update failed: {e:#}");
    }
    Ok(json!({ "ok": true }))
}

/// POST /event/delete
pub async fn delete(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct DelBody {
        id: i64,
        #[serde(default = "crate::serde_true")]
        send: bool,
    }
    let d: DelBody = parse(body)?;
    let (item, _) = writable_event(app, user, d.id)?;
    // Cancel the meeting for its attendees when we organize it.
    if d.send
        && let Some(data) = &item.data
        && let Ok(ev) = serde_json::from_str::<Event>(data)
        && !ev.attendees.is_empty()
        && crate::calendar::user_is_organizer(app, user, &ev)
        && let Err(e) = crate::calendar::send_invitations(app, user, &ev, "CANCEL", None, None).await
    {
        tracing::warn!("meeting cancellation failed: {e:#}");
    }
    app.store.delete_item(item.id, WRITER).map_err(internal)?;
    Ok(json!({ "ok": true }))
}


/// POST /event/respond — accept/decline/tentative a meeting invitation.
pub async fn respond(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RespondBody {
        id: i64,
        /// "accepted" | "declined" | "tentative"
        response: String,
        #[serde(default)]
        occurrence: Option<i64>,
        #[serde(default = "crate::serde_true")]
        send: bool,
        #[serde(default)]
        comment: String,
    }
    let r: RespondBody = parse(body)?;
    let response = match r.response.as_str() {
        "accepted" | "accept" => MeetingResponse::Accepted,
        "declined" | "decline" => MeetingResponse::Declined,
        "tentative" => MeetingResponse::Tentative,
        _ => return Err(bad("invalid response")),
    };
    // Ownership check before acting.
    own_item(app, user, r.id)?;
    crate::calendar::respond(app, user, r.id, response, r.occurrence, r.send, &r.comment).await.map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// GET /calendar/rooms?from=&to=[&uid=][&building=][&seats=][&needs=a,b] —
/// the room accounts with their details, each with whether it is free in
/// `[from, to)`; rooms in another building, with too few seats or missing
/// equipment are left out. A meeting being edited (`uid`) doesn't count
/// against the room it already holds. `bookable` says whether the room's
/// booking policy (length, booking window, who may book) allows the caller
/// this meeting. `buildings` and `equipment` list what all rooms offer, for
/// the filters.
pub fn rooms(app: &Shared, user: &User, query: &str) -> ApiResult {
    let param = |k: &str| query.split('&').filter_map(|p| p.split_once('=')).find(|(x, _)| *x == k).map(|(_, v)| super::mail_api::decode(v));
    let from: i64 = param("from").and_then(|v| v.parse().ok()).ok_or_else(|| bad("from required"))?;
    let to: i64 = param("to").and_then(|v| v.parse().ok()).ok_or_else(|| bad("to required"))?;
    if to <= from || to.saturating_sub(from) > 62 * 86_400 {
        return Err(bad("invalid range"));
    }
    let uid = param("uid").unwrap_or_default();
    let building = param("building").unwrap_or_default();
    let seats: u32 = param("seats").and_then(|v| v.parse().ok()).unwrap_or(0);
    let needs: Vec<String> = param("needs").unwrap_or_default().split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let infos = app.store.room_infos().map_err(internal)?;
    let mut rooms: Vec<_> = app.store.users().map_err(internal)?.into_iter().filter(|u| u.kind == "room" && u.enabled && !u.hidden).collect();
    rooms.sort_by_key(|u| u.name.to_lowercase());
    let mut buildings = std::collections::BTreeSet::new();
    let mut equipment = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for r in rooms {
        let info = infos.get(&r.id).cloned().unwrap_or_default();
        if !info.building.is_empty() {
            buildings.insert(info.building.clone());
        }
        equipment.extend(info.equipment.iter().cloned());
        if !info.fits(&building, seats, &needs) {
            continue;
        }
        let busy = crate::calendar::busy_times(app, r.id, from, to).map_err(internal)?;
        let taken = busy.iter().any(|b| uid.is_empty() || app.store.item(b.item_id).ok().flatten().and_then(|i| i.event()).is_none_or(|e| e.uid != uid));
        let refusal = info.refusal(&user.email, from, to, crate::store::now());
        out.push(json!({
            "bookable": refusal.is_none(),
            "refusal": refusal,
            "maxMinutes": info.max_minutes,
            "windowDays": info.window_days,
            "email": r.email,
            "name": if r.name.is_empty() { r.email.clone() } else { r.name.clone() },
            "free": !taken,
            "building": info.building,
            "floor": info.floor,
            "capacity": info.capacity,
            "equipment": info.equipment,
        }));
    }
    Ok(json!({ "rooms": out, "buildings": buildings, "equipment": equipment }))
}

// ------------------------------------------------------- subscriptions

/// Largest calendar file a subscription may download.
const MAX_FEED: usize = 5 * 1024 * 1024;
/// Characters of all descriptions sent with a feed's view.
const MOST_TEXT: usize = 5_000_000;
/// How often subscribed calendars are fetched again.
pub const REFRESH_EVERY: i64 = 3600;

#[derive(Debug, Clone)]
pub struct Subscription {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub url: String,
    pub fetched: i64,
    pub error: String,
}

impl crate::store::Store {
    pub fn subscriptions(&self, user_id: i64) -> anyhow::Result<Vec<Subscription>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, user_id, name, url, fetched, error FROM calendar_subscriptions WHERE user_id = ?1 ORDER BY LOWER(name), id")?;
        st.query_map([user_id], |r| Ok(Subscription { id: r.get(0)?, user_id: r.get(1)?, name: r.get(2)?, url: r.get(3)?, fetched: r.get(4)?, error: r.get(5)? }))
    }

    pub fn subscription_data(&self, user_id: i64, id: i64) -> anyhow::Result<Option<String>> {
        use crate::db::OptionalExtension;
        self.db_read().query_row("SELECT data FROM calendar_subscriptions WHERE id = ?1 AND user_id = ?2", crate::db::params![id, user_id], |r| r.get(0)).optional()
    }

    pub fn add_subscription(&self, user_id: i64, name: &str, url: &str, data: &str) -> anyhow::Result<i64> {
        self.db().query_row(
            "INSERT INTO calendar_subscriptions (user_id, name, url, fetched, error, data) VALUES (?1, ?2, ?3, ?4, '', ?5) RETURNING id",
            crate::db::params![user_id, name, url, crate::store::now(), data],
            |r| r.get(0),
        )
    }

    /// Store a fetch result: new data, or (on failure) just the error.
    pub fn set_subscription_result(&self, id: i64, data: Result<&str, &str>) -> anyhow::Result<()> {
        match data {
            Ok(d) => self.db().execute("UPDATE calendar_subscriptions SET data = ?1, error = '', fetched = ?2 WHERE id = ?3", crate::db::params![d, crate::store::now(), id])?,
            Err(e) => self.db().execute("UPDATE calendar_subscriptions SET error = ?1, fetched = ?2 WHERE id = ?3", crate::db::params![e, crate::store::now(), id])?,
        };
        Ok(())
    }

    pub fn delete_subscription(&self, user_id: i64, id: i64) -> anyhow::Result<()> {
        self.db().execute("DELETE FROM calendar_subscriptions WHERE id = ?1 AND user_id = ?2", crate::db::params![id, user_id])?;
        Ok(())
    }

    /// Subscriptions last fetched before `older_than`, oldest first.
    pub fn stale_subscriptions(&self, older_than: i64, limit: i64) -> anyhow::Result<Vec<Subscription>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, user_id, name, url, fetched, error FROM calendar_subscriptions WHERE fetched < ?1 ORDER BY fetched LIMIT ?2")?;
        st.query_map(crate::db::params![older_than, limit], |r| Ok(Subscription { id: r.get(0)?, user_id: r.get(1)?, name: r.get(2)?, url: r.get(3)?, fetched: r.get(4)?, error: r.get(5)? }))
    }
}

/// Download a calendar and check that it is one.
async fn fetch_feed(url: &str) -> Result<String, String> {
    let body = crate::fetch::get(url, MAX_FEED).await.map_err(|e| e.to_string())?;
    if !body.contains("BEGIN:VCALENDAR") {
        return Err("the address does not return a calendar (.ics)".into());
    }
    Ok(body)
}

fn subscription_json(s: &Subscription) -> Value {
    json!({ "id": s.id, "name": s.name, "url": s.url, "fetched": s.fetched, "error": s.error })
}

/// GET /calendar/subscriptions
pub fn subscriptions(app: &Shared, user: &User) -> ApiResult {
    let list = app.store.subscriptions(user.id).map_err(internal)?;
    Ok(json!({ "subscriptions": list.iter().map(subscription_json).collect::<Vec<_>>() }))
}

/// POST /calendar/subscription { url, name? } — subscribe to a published
/// calendar (an .ics address, `webcal://` too). It is fetched right away and
/// then every hour; its events are shown read-only.
/// GET /calendar/room-requests — meeting requests waiting for the caller as
/// booking delegate of a room.
pub fn room_requests(app: &Shared, user: &User) -> ApiResult {
    let rooms = crate::calendar::approver_rooms(app, user).map_err(internal)?;
    let ids: Vec<i64> = rooms.iter().map(|r| r.id).collect();
    let mut out = Vec::new();
    for req in app.store.room_requests(&ids).map_err(internal)? {
        let Some(e) = app.store.item(req.item).map_err(internal)?.and_then(|i| i.event()) else { continue };
        let room = rooms.iter().find(|r| r.id == req.room);
        out.push(json!({
            "item": req.item,
            "room": room.map(|r| r.name.clone()).unwrap_or_default(),
            "roomEmail": room.map(|r| r.email.clone()).unwrap_or_default(),
            "organizer": e.organizer.as_ref().map(|p| if p.name.is_empty() { p.email.clone() } else { p.name.clone() }).unwrap_or(req.organizer.clone()),
            "subject": e.subject,
            "start": e.start,
            "end": e.end,
            "allDay": e.all_day,
            "recurring": e.recurrence.is_some(),
            "requested": req.created,
        }));
    }
    Ok(json!({ "requests": out, "delegate": !rooms.is_empty() }))
}

/// POST /calendar/room-request { item, approve, comment } — approve or
/// decline a waiting room request.
pub async fn decide_room_request(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        item: i64,
        approve: bool,
        #[serde(default)]
        comment: String,
    }
    let b: B = parse(body)?;
    let comment: String = b.comment.chars().take(500).collect();
    let answer = crate::calendar::decide_room_request(app, user, b.item, b.approve, &comment).await.map_err(internal)?;
    Ok(json!({ "ok": true, "accepted": answer == crate::model::Response::Accepted }))
}

pub async fn subscribe(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        url: String,
        #[serde(default)]
        name: String,
    }
    let b: B = parse(body)?;
    if app.store.subscriptions(user.id).map_err(internal)?.len() >= 20 {
        return Err(bad("You can subscribe to at most 20 calendars."));
    }
    if b.url.len() > 4000 {
        return Err(bad("The address is too long."));
    }
    let data = fetch_feed(&b.url).await.map_err(bad)?;
    let name = if b.name.trim().is_empty() {
        data.lines().find_map(|l| l.strip_prefix("X-WR-CALNAME:")).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| b.url.clone())
    } else {
        b.name.trim().to_string()
    };
    let name: String = name.chars().filter(|c| !c.is_control()).take(200).collect();
    let id = app.store.add_subscription(user.id, &name, b.url.trim(), &data).map_err(internal)?;
    Ok(json!({ "id": id, "name": name }))
}

/// POST /calendar/subscription/delete { id }
pub fn unsubscribe(app: &Shared, user: &User, body: &Bytes) -> ApiResult {
    #[derive(Deserialize)]
    struct B {
        id: i64,
    }
    let b: B = parse(body)?;
    app.store.delete_subscription(user.id, b.id).map_err(internal)?;
    Ok(json!({ "ok": true }))
}

/// GET /calendar/subscription/events?id=&from=&to= — a subscribed calendar's
/// events in a range, expanded like the own calendar's.
pub fn subscription_events(app: &Shared, user: &User, query: &str) -> ApiResult {
    let get = |k: &str| query.split('&').filter_map(|p| p.split_once('=')).find(|(x, _)| *x == k).and_then(|(_, v)| v.parse::<i64>().ok());
    let (id, from, to) = (get("id").ok_or_else(|| bad("id required"))?, get("from").ok_or_else(|| bad("from required"))?, get("to").ok_or_else(|| bad("to required"))?);
    if to <= from || to.saturating_sub(from) > 62 * 86_400 {
        return Err(bad("invalid range"));
    }
    let data = app.store.subscription_data(user.id, id).map_err(internal)?.ok_or_else(super::not_found)?;
    let cal = crate::ical::parse(&data);
    let (mut out, mut text) = (Vec::new(), 0);
    for e in &cal.events {
        if out.len() >= crate::calendar::MOST_SHOWN {
            break;
        }
        let meet = meeting_link(&e.body);
        let description: String = e.body.chars().take(20_000).collect();
        for o in e.occurrences(from, to) {
            let mut v = occurrence_json(0, 0, e, meet.as_deref(), (o.start, o.end, o.original_start), o.exception.as_ref());
            v["subscription"] = json!(id);
            text += description.len();
            v["description"] = json!(if text <= MOST_TEXT { description.as_str() } else { "" });
            out.push(v);
        }
    }
    out.sort_by_key(|v| v["start"].as_i64().unwrap_or(0));
    Ok(json!({ "events": out }))
}

/// Fetch subscribed calendars that are due again. Run in the background.
pub async fn refresh_subscriptions(app: &Shared) {
    let stale = app.store.stale_subscriptions(crate::store::now() - REFRESH_EVERY, 50).unwrap_or_default();
    // Several at once: one slow server doesn't keep the others waiting.
    futures::stream::iter(stale)
        .for_each_concurrent(10, |s| async move {
            let r = fetch_feed(&s.url).await;
            if let Err(e) = &r {
                tracing::info!(id = s.id, "calendar subscription not updated: {e}");
            }
            let _ = app.store.set_subscription_result(s.id, r.as_deref().map_err(|e| e.as_str()));
        })
        .await;
}
