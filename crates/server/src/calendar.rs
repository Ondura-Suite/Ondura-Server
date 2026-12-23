//! Meetings: invitations, replies and cancellations between mailboxes and
//! with other servers (iTIP over e-mail), room mailboxes, free/busy.

use anyhow::{Result, anyhow};
use tracing::{debug, info};

use crate::app::Shared;
use crate::ical::{self, WriteOptions};
use crate::mime::{self, Outgoing};
use crate::model::{Attendee, AttendeeKind, BusyStatus, Event, FolderClass, ItemKind, Person, Response};
use crate::smtp::submit;
use crate::store::{Folder, Item, User};

pub fn default_calendar(app: &Shared, user_id: i64) -> Result<Folder> {
    app.store.ensure_folder(user_id, "calendar")
}

fn calendar_folders(app: &Shared, user_id: i64) -> Result<Vec<Folder>> {
    Ok(app.store.folders(user_id)?.into_iter().filter(|f| f.class == FolderClass::Calendar).collect())
}

/// How much of another account's calendar a viewer may see or change. Every
/// account sees everyone's free/busy times; a calendar share raises that to
/// reading the details or editing, and full access to the mailbox means editing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CalendarAccess {
    FreeBusy,
    Read,
    Write,
}

impl CalendarAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            CalendarAccess::FreeBusy => "freebusy",
            CalendarAccess::Read => "read",
            CalendarAccess::Write => "write",
        }
    }
}

pub fn calendar_access(app: &Shared, viewer: i64, owner: i64) -> CalendarAccess {
    access_to(app, viewer, owner).unwrap_or(CalendarAccess::FreeBusy)
}

/// The same for those who have to tell "not allowed" from "can't be looked up".
pub fn access_to(app: &Shared, viewer: i64, owner: i64) -> Result<CalendarAccess> {
    if viewer == owner || app.store.has_full_access(viewer, owner)? {
        return Ok(CalendarAccess::Write);
    }
    Ok(match app.store.calendar_share_level(owner, viewer)?.as_deref() {
        Some("write") => CalendarAccess::Write,
        Some("read") => CalendarAccess::Read,
        _ => CalendarAccess::FreeBusy,
    })
}

/// Whether `viewer` may see the subjects and details of `owner`'s events.
pub fn can_see_details(app: &Shared, viewer: i64, owner: i64) -> bool {
    calendar_access(app, viewer, owner) >= CalendarAccess::Read
}

/// The calendar item with this UID, if any.
pub fn find_by_uid(app: &Shared, user_id: i64, uid: &str) -> Result<Option<Item>> {
    Ok(app.store.items_by_uid(user_id, uid)?.into_iter().find(|i| i.kind == ItemKind::Event))
}

fn is_me(app: &Shared, user: &User, email: &str) -> bool {
    email.eq_ignore_ascii_case(&user.email) || app.store.send_as_addresses(user.id).unwrap_or_default().iter().any(|a| a.eq_ignore_ascii_case(email))
}

/// Whether `user` organizes the meeting `e` (no organizer means the user, who is
/// creating it, is the organizer).
pub fn user_is_organizer(app: &Shared, user: &User, e: &Event) -> bool {
    match &e.organizer {
        None => true,
        Some(p) => is_me(app, user, &p.email),
    }
}

/// Whether mail from `from` speaks for `who`: written from one of their
/// addresses, or by an account here that keeps their calendar or may write on
/// their behalf.
fn acts_for(app: &Shared, from: &str, who: &str) -> bool {
    if from.is_empty() || from.eq_ignore_ascii_case(who) {
        return !from.is_empty();
    }
    let account = |a: &str| app.store.user_of_address(a).ok().flatten();
    let (Some(f), Some(w)) = (account(from), account(who)) else { return false };
    calendar_access(app, f.id, w.id) == CalendarAccess::Write || app.store.on_behalf_addresses(f.id).is_ok_and(|l| l.iter().any(|a| a.eq_ignore_ascii_case(&w.email)))
}

/// Whether mail from `from` may change or cancel the meeting `e` that is in
/// `user`'s calendar. The UID is known to everyone invited, so it is not
/// enough: the mail has to come from the organizer, or from whoever sent the
/// invitation (some calendar services name an address of their own as the
/// organizer). A site's event is in the hands of all the site's editors.
fn may_change(app: &Shared, user: &User, e: &Event, from: &str) -> bool {
    if e.organizer.as_ref().is_some_and(|o| is_me(app, user, &o.email)) {
        return false;
    }
    let site_editor = || {
        let (site, _) = crate::sites::parse_site_event_uid(&e.uid).filter(|_| e.uid.ends_with(&format!("@{}", app.hostname())))?;
        let by = app.store.user_of_address(from).ok().flatten()?;
        app.store.site_role(site, by.id).ok().flatten().map(|r| r.can_write())
    };
    e.organizer.iter().map(|o| o.email.as_str()).chain(e.invited_by.as_deref()).any(|who| acts_for(app, from, who)) || site_editor() == Some(true)
}

/// Put a meeting request into the calendar of `user`: a new meeting, or the
/// change of the one in `existing`. Returns the calendar item.
fn take_request(app: &Shared, user: &User, incoming: &Event, existing: Option<&Item>, from: &str, writer: &str) -> Result<i64> {
    // An update of a single occurrence: no rule, one exception marker.
    let single_occurrence = incoming.recurrence.is_none() && incoming.exceptions.len() == 1 && !incoming.exceptions[0].deleted;
    let known = existing.map(|i| (i.id, i.event().unwrap_or_default()));
    match known {
        Some((id, mut e)) if single_occurrence && e.recurrence.is_some() => {
            let original = incoming.exceptions[0].original_start;
            let ex = e.exception_mut(original);
            ex.start = Some(incoming.start);
            ex.end = Some(incoming.end);
            ex.subject = Some(incoming.subject.clone());
            ex.location = Some(incoming.location.clone());
            e.sequence = e.sequence.max(incoming.sequence);
            app.store.update_pim(id, &serde_json::to_string(&e)?, writer)?;
            Ok(id)
        }
        Some((id, old)) => {
            let mut e = incoming.clone();
            e.exceptions.retain(|x| x.deleted || x.start.is_some());
            let times_changed = old.start != e.start || old.end != e.end || old.recurrence != e.recurrence;
            e.response = if times_changed { Response::NotResponded } else { old.response };
            e.busy = if e.response == Response::Accepted { incoming.busy } else { BusyStatus::Tentative };
            e.reminder = old.reminder.or(e.reminder);
            e.categories = old.categories;
            e.invited_by = old.invited_by;
            app.store.update_pim(id, &serde_json::to_string(&e)?, writer)?;
            Ok(id)
        }
        None => {
            let mut e = incoming.clone();
            e.exceptions.retain(|x| x.deleted || x.start.is_some());
            e.response = Response::NotResponded;
            e.busy = BusyStatus::Tentative;
            if e.reminder.is_none() {
                e.reminder = Some(15);
            }
            e.invited_by = (!from.is_empty() && e.organizer.as_ref().is_none_or(|o| !o.email.eq_ignore_ascii_case(from))).then(|| from.to_ascii_lowercase());
            let folder = default_calendar(app, user.id)?;
            app.store.insert_pim(user.id, folder.id, ItemKind::Event, &serde_json::to_string(&e)?, Some(&e.uid), writer)
        }
    }
}

/// Meetings taken from one message, and requests a room answers, each with a
/// mail. An invitation is about one meeting (RFC 5546, 3.2.2); a published
/// calendar with many events is a file to import.
const MOST_MEETINGS: usize = 100;
const MOST_ROOM_REQUESTS: usize = 10;

/// Apply a meeting message (METHOD REQUEST/CANCEL/REPLY) to the calendar of
/// `user`. `from` is who wrote it, `None` when that isn't sure.
pub async fn process_incoming(app: &Shared, user: &User, ics: &str, from: Option<&Person>) -> Result<()> {
    let cal = ical::parse(ics);
    let by = from.map(|f| f.email.trim()).unwrap_or_default();
    let most = if user.kind == "room" { MOST_ROOM_REQUESTS } else { MOST_MEETINGS };
    if cal.events.len() > most {
        info!(user = %user.email, %by, events = cal.events.len(), "only the first {most} meetings of a message are taken");
    }
    for mut incoming in cal.events.into_iter().take(most) {
        if incoming.organizer.as_ref().is_some_and(|o| is_me(app, user, &o.email)) && cal.method != "REPLY" {
            continue;
        }
        let existing = find_by_uid(app, user.id, &incoming.uid)?;
        if cal.method != "REPLY"
            && let Some(e) = existing.as_ref().and_then(|i| i.event())
            && !may_change(app, user, &e, by)
        {
            info!(user = %user.email, uid = %incoming.uid, %by, method = %cal.method, "meeting left as it is: the message is not from its organizer");
            continue;
        }
        match cal.method.as_str() {
            "REQUEST" | "PUBLISH" | "" => {
                // A room goes by who asks for it, and answers them, whatever
                // organizer the request names.
                if let Some(f) = from.filter(|_| user.kind == "room")
                    && incoming.organizer.as_ref().is_none_or(|o| !acts_for(app, by, &o.email))
                {
                    incoming.organizer = Some(f.clone());
                }
                if user.kind == "room" && by.is_empty() {
                    info!(room = %user.email, uid = %incoming.uid, "room booking ignored: it is not sure who wrote it");
                    continue;
                }
                let stored = take_request(app, user, &incoming, existing.as_ref(), by, "itip")?;
                debug!(user = %user.email, uid = %incoming.uid, "meeting request stored");
                if user.kind == "room" {
                    auto_answer_room(app, user, stored).await?;
                }
            }
            "CANCEL" => {
                let Some(item) = existing else { continue };
                let mut e = item.event().ok_or_else(|| anyhow!("broken calendar item"))?;
                let single_occurrence = incoming.recurrence.is_none() && incoming.exceptions.len() == 1 && !incoming.exceptions[0].deleted;
                if single_occurrence || (!incoming.exceptions.is_empty() && incoming.recurrence.is_none() && e.recurrence.is_some()) {
                    e.delete_occurrences(incoming.exceptions.iter().map(|x| x.original_start));
                } else {
                    e.cancelled = true;
                }
                if user.kind == "room" {
                    app.store.delete_item(item.id, "itip")?;
                } else {
                    app.store.update_pim(item.id, &serde_json::to_string(&e)?, "itip")?;
                }
            }
            "REPLY" => {
                let Some(item) = existing else {
                    reply_to_site_event(app, user, &incoming, by)?;
                    continue;
                };
                let mut e = item.event().ok_or_else(|| anyhow!("broken calendar item"))?;
                if by.is_empty() || !user_is_organizer(app, user, &e) {
                    continue;
                }
                // Everyone answers for themselves only, so there is one.
                for a in incoming.attendees.iter().take(10) {
                    let email = if acts_for(app, by, &a.person.email) { a.person.email.clone() } else { by.to_string() };
                    match e.attendees.iter_mut().find(|x| x.person.email.eq_ignore_ascii_case(&email)) {
                        Some(x) => x.status = a.status,
                        None => e.attendees.push(Attendee { person: Person::new(a.person.name.clone(), email), kind: AttendeeKind::Optional, status: a.status }),
                    }
                }
                app.store.update_pim(item.id, &serde_json::to_string(&e)?, "itip")?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// An answer to a site event's invitation, received by whoever sent it (or
/// another member of the site): it is recorded on the site event.
fn reply_to_site_event(app: &Shared, user: &User, incoming: &Event, by: &str) -> Result<()> {
    let Some((site, id)) = crate::sites::parse_site_event_uid(&incoming.uid) else { return Ok(()) };
    if !incoming.uid.ends_with(&format!("@{}", app.hostname())) || app.store.site_role(site, user.id)?.is_none() {
        return Ok(());
    }
    if !app.store.site_event(id)?.is_some_and(|e| e.site_id == site) {
        return Ok(());
    }
    for a in incoming.attendees.iter().take(10) {
        let email = if a.person.email.is_empty() { by } else { a.person.email.as_str() };
        // Only the person answering may set their own answer.
        if !acts_for(app, by, email) {
            continue;
        }
        if app.store.site_invite_reply(id, email, a.status)? {
            debug!(site, event = id, %email, "site event reply recorded");
        }
    }
    Ok(())
}

/// Whether something else has the room at a time of the meeting `e` (the item
/// `item_id`) within a year. `counts` says for another item if it does.
fn is_taken(app: &Shared, room: i64, item_id: i64, e: &Event, counts: impl Fn(i64) -> bool) -> Result<bool> {
    let wanted = e.occurrences(e.start, e.start + 366 * 86_400);
    let (Some(from), Some(to)) = (wanted.iter().map(|o| o.start).min(), wanted.iter().map(|o| o.end).max()) else { return Ok(false) };
    let busy = busy_times(app, room, from, to)?;
    let mut others: Vec<i64> = busy.iter().map(|b| b.item_id).filter(|id| *id != item_id).collect();
    others.sort_unstable();
    others.dedup();
    others.retain(|id| counts(*id));
    // One after the other, those that overlap as one.
    let mut taken: Vec<(i64, i64)> = Vec::new();
    for b in busy.iter().filter(|b| others.binary_search(&b.item_id).is_ok()) {
        match taken.last_mut() {
            Some(last) if b.start <= last.1 => last.1 = last.1.max(b.end),
            _ => taken.push((b.start, b.end)),
        }
    }
    Ok(wanted.iter().any(|o| taken.get(taken.partition_point(|t| t.1 <= o.start)).is_some_and(|t| t.0 < o.end)))
}

/// Room mailboxes accept requests when free and decline conflicts.
async fn auto_answer_room(app: &Shared, room: &User, item_id: i64) -> Result<()> {
    let item = app.store.item(item_id)?.ok_or_else(|| anyhow!("item vanished"))?;
    let e = item.event().ok_or_else(|| anyhow!("broken calendar item"))?;
    let conflict = is_taken(app, room.id, item_id, &e, |_| true)?;
    let organizer = e.organizer.as_ref().map(|p| p.email.clone()).unwrap_or_default();
    let info = app.store.room_info(room.id)?;
    let refusal = info.refusal(&organizer, e.start, e.end, crate::store::now());
    if !conflict && refusal.is_none() && info.needs_approval(&organizer) {
        // Held tentatively until a booking delegate decides.
        info!(room = %room.email, uid = %e.uid, "room booking waits for approval");
        app.store.add_room_request(room.id, item_id, &organizer)?;
        for a in &info.approvers {
            if let Ok(Some(u)) = app.store.user_of_address(a) {
                let _ = app.store.add_activity(u.id, (room.id, &room.name), "room_request", &e.subject, &room.name, "/mail/calendar");
            }
        }
        return respond(app, room, item_id, Response::Tentative, None, true, "This room needs approval; the booking delegate has been asked.").await;
    }
    let answer = if conflict || refusal.is_some() { Response::Declined } else { Response::Accepted };
    info!(room = %room.email, uid = %e.uid, ?answer, "room booking");
    respond(app, room, item_id, answer, None, true, refusal.as_deref().unwrap_or("")).await
}

/// Rooms `user` is a booking delegate for.
pub fn approver_rooms(app: &Shared, user: &User) -> Result<Vec<User>> {
    let mine: Vec<String> = app.store.send_as_addresses(user.id)?.into_iter().map(|a| a.to_ascii_lowercase()).collect();
    let infos = app.store.room_infos()?;
    let mut out = Vec::new();
    for (id, info) in infos {
        if info.approvers.iter().any(|a| mine.contains(a))
            && let Some(r) = app.store.user(id)?
            && r.kind == "room"
        {
            out.push(r);
        }
    }
    Ok(out)
}

/// A booking delegate approves or declines a waiting room request. An
/// approval is turned into a decline when the room has been booked in the
/// meantime.
pub async fn decide_room_request(app: &Shared, user: &User, item_id: i64, approve: bool, comment: &str) -> Result<Response> {
    let req = app.store.room_request(item_id)?.ok_or_else(|| anyhow!("no such request"))?;
    let room = approver_rooms(app, user)?.into_iter().find(|r| r.id == req.room).ok_or_else(|| anyhow!("not a booking delegate of this room"))?;
    let item = app.store.item(item_id)?.ok_or_else(|| anyhow!("item vanished"))?;
    let e = item.event().ok_or_else(|| anyhow!("broken calendar item"))?;
    let conflict = approve && is_taken(app, room.id, item_id, &e, |other| app.store.room_request(other).ok().flatten().is_none())?;
    let answer = if approve && !conflict { Response::Accepted } else { Response::Declined };
    let note = if approve && conflict { "The room has been booked in the meantime." } else { comment };
    app.store.remove_room_request(item_id)?;
    app.store.audit(&user.email, if answer == Response::Accepted { "room.approve" } else { "room.decline" }, &format!("{} {}", room.email, e.subject));
    respond(app, &room, item_id, answer, None, true, note).await?;
    Ok(answer)
}

pub fn method_subject(method: &str, subject: &str, response: Option<Response>) -> String {
    match (method, response) {
        ("CANCEL", _) => format!("Canceled: {subject}"),
        ("REPLY", Some(Response::Accepted)) => format!("Accepted: {subject}"),
        ("REPLY", Some(Response::Tentative)) => format!("Tentative: {subject}"),
        ("REPLY", Some(Response::Declined)) => format!("Declined: {subject}"),
        _ => subject.to_string(),
    }
}

/// Send invitations (REQUEST) or cancellations (CANCEL) for an event
/// organised by `user` to its attendees (or `only` these people).
pub async fn send_invitations(app: &Shared, user: &User, e: &Event, method: &str, only: Option<&[Person]>, occurrence: Option<i64>) -> Result<()> {
    let to: Vec<Person> = match only {
        Some(list) => list.to_vec(),
        None => e.attendees.iter().map(|a| a.person.clone()).collect(),
    };
    let to: Vec<Person> = to.into_iter().filter(|p| !p.email.is_empty() && !is_me(app, user, &p.email)).collect();
    if to.is_empty() {
        return Ok(());
    }
    let mut ev = e.clone();
    if ev.organizer.is_none() {
        ev.organizer = Some(user.person());
    }
    let ics = ical::write(&ev, &WriteOptions { method, reply_from: None, occurrence });
    let about = occurrence.map(|original| ev.alone(original));
    let about = about.as_ref().unwrap_or(&ev);
    let text = ical::summary_text(about);
    let out = Outgoing {
        from: user.person(),
        to,
        subject: method_subject(method, &about.subject, None),
        html: Some(mime::text_to_html(&text)),
        text,
        calendar: Some((method.to_string(), ics)),
        ..Default::default()
    };
    submit::send_generated(app, user, &out, true).await
}

/// Answer a meeting request: update the own calendar item and (optionally)
/// send a reply to the organiser. Declined meetings are removed.
pub async fn respond(app: &Shared, user: &User, item_id: i64, response: Response, occurrence: Option<i64>, send: bool, comment: &str) -> Result<()> {
    let item = app.store.item(item_id)?.ok_or_else(|| anyhow!("calendar item not found"))?;
    let mut e = item.event().ok_or_else(|| anyhow!("not a calendar item"))?;
    let organizer = e.organizer.clone();
    match occurrence {
        Some(original) if e.recurrence.is_some() => {
            let ex = e.exception_mut(original);
            if response == Response::Declined {
                ex.deleted = true;
            } else {
                ex.busy = Some(if response == Response::Tentative { BusyStatus::Tentative } else { BusyStatus::Busy });
            }
            app.store.update_pim(item_id, &serde_json::to_string(&e)?, "respond")?;
        }
        _ => {
            e.response = response;
            e.busy = match response {
                Response::Tentative => BusyStatus::Tentative,
                Response::Declined => BusyStatus::Free,
                _ => BusyStatus::Busy,
            };
            if let Some(me) = e.attendees.iter_mut().find(|a| is_me(app, user, &a.person.email)) {
                me.status = response;
            }
            if response == Response::Declined {
                app.store.delete_item(item_id, "respond")?;
            } else {
                app.store.update_pim(item_id, &serde_json::to_string(&e)?, "respond")?;
            }
        }
    }
    if send {
        let mut e = e;
        e.organizer = organizer;
        send_reply(app, user, &e, response, occurrence, comment).await?;
    }
    Ok(())
}

/// Send `user`'s answer to a meeting to its organizer (nothing when the
/// user organizes it or there is no organizer to write to).
pub async fn send_reply(app: &Shared, user: &User, e: &Event, response: Response, occurrence: Option<i64>, comment: &str) -> Result<()> {
    let Some(org) = e.organizer.clone().filter(|o| !is_me(app, user, &o.email) && !o.email.is_empty()) else { return Ok(()) };
    let me = e.attendees.iter().find(|a| is_me(app, user, &a.person.email)).map(|a| a.person.clone()).unwrap_or_else(|| user.person());
    let ics = ical::write(e, &WriteOptions { method: "REPLY", reply_from: Some((&me, response)), occurrence });
    let text = if comment.trim().is_empty() { ical::summary_text(e) } else { comment.to_string() };
    let out = Outgoing {
        from: user.person(),
        to: vec![org],
        subject: method_subject("REPLY", &e.subject, Some(response)),
        html: Some(mime::text_to_html(&text)),
        text,
        calendar: Some(("REPLY".into(), ics)),
        ..Default::default()
    };
    submit::send_generated(app, user, &out, false).await
}

/// `user`'s own answer as an attendee of a meeting, if they are one.
pub fn own_answer(app: &Shared, user: &User, e: &Event) -> Option<Response> {
    e.attendees.iter().find(|a| is_me(app, user, &a.person.email)).map(|a| a.status)
}

/// Propose another time for a meeting (iTIP COUNTER to the organizer). The
/// own answer becomes tentative; the calendar keeps the current time until
/// the organizer changes the meeting.
pub async fn propose_time(app: &Shared, user: &User, item_id: i64, start: i64, end: i64, comment: &str) -> Result<()> {
    if end <= start {
        return Err(anyhow!("The end is before the start."));
    }
    let item = app.store.item(item_id)?.ok_or_else(|| anyhow!("calendar item not found"))?;
    let mut e = item.event().ok_or_else(|| anyhow!("not a calendar item"))?;
    let org = e.organizer.clone().filter(|o| !o.email.is_empty() && !is_me(app, user, &o.email)).ok_or_else(|| anyhow!("You organize this meeting yourself."))?;
    let me = e.attendees.iter().find(|a| is_me(app, user, &a.person.email)).map(|a| a.person.clone()).unwrap_or_else(|| user.person());
    e.response = Response::Tentative;
    e.busy = BusyStatus::Tentative;
    if let Some(a) = e.attendees.iter_mut().find(|a| is_me(app, user, &a.person.email)) {
        a.status = Response::Tentative;
    }
    app.store.update_pim(item_id, &serde_json::to_string(&e)?, "respond")?;
    let mut proposal = e.clone();
    proposal.start = start;
    proposal.end = end;
    proposal.body = comment.trim().to_string();
    let ics = ical::write(&proposal, &WriteOptions { method: "COUNTER", reply_from: Some((&me, Response::Tentative)), occurrence: None });
    // The summary ends with the comment (the proposal's description).
    let text = ical::summary_text(&proposal);
    let out = Outgoing {
        from: user.person(),
        to: vec![org],
        subject: format!("New time proposed: {}", e.subject),
        html: Some(mime::text_to_html(&text)),
        text,
        calendar: Some(("COUNTER".into(), ics)),
        ..Default::default()
    };
    submit::send_generated(app, user, &out, false).await
}

/// Take a proposed time for a meeting `user` organizes: the meeting moves
/// there and everyone gets the update (answers are asked for again).
pub async fn accept_proposal(app: &Shared, user: &User, uid: &str, start: i64, end: i64) -> Result<()> {
    if end <= start {
        return Err(anyhow!("The end is before the start."));
    }
    let item = find_by_uid(app, user.id, uid)?.ok_or_else(|| anyhow!("The meeting is no longer in your calendar."))?;
    let mut e = item.event().ok_or_else(|| anyhow!("not a calendar item"))?;
    if !user_is_organizer(app, user, &e) {
        return Err(anyhow!("Only the organizer can move the meeting."));
    }
    e.start = start;
    e.end = end;
    e.sequence += 1;
    e.exceptions.clear();
    for a in &mut e.attendees {
        a.status = Response::NotResponded;
    }
    app.store.update_pim(item.id, &serde_json::to_string(&e)?, "respond")?;
    send_invitations(app, user, &e, "REQUEST", None, None).await
}

/// Turn down a proposed time for a meeting `user` organizes (iTIP
/// DECLINECOUNTER to the person who proposed it). The meeting keeps its time.
pub async fn decline_proposal(app: &Shared, user: &User, uid: &str, proposer: &Person, comment: &str) -> Result<()> {
    let item = find_by_uid(app, user.id, uid)?.ok_or_else(|| anyhow!("The meeting is no longer in your calendar."))?;
    let e = item.event().ok_or_else(|| anyhow!("not a calendar item"))?;
    if !user_is_organizer(app, user, &e) {
        return Err(anyhow!("Only the organizer can answer a proposal."));
    }
    if proposer.email.is_empty() {
        return Err(anyhow!("The proposal names nobody to answer."));
    }
    let mut answer = e.clone();
    answer.body = comment.trim().to_string();
    let ics = ical::write(&answer, &WriteOptions { method: "DECLINECOUNTER", reply_from: Some((proposer, Response::Tentative)), occurrence: None });
    let mut text = ical::summary_text(&answer);
    text.insert_str(0, "The proposed time was declined; the meeting stays as it is.\n\n");
    let out = Outgoing {
        from: user.person(),
        to: vec![proposer.clone()],
        subject: format!("New time declined: {}", e.subject),
        html: Some(mime::text_to_html(&text)),
        text,
        calendar: Some(("DECLINECOUNTER".into(), ics)),
        ..Default::default()
    };
    submit::send_generated(app, user, &out, false).await
}

/// Calendar item for the meeting request in a mail item (creating it from
/// the attached iCalendar data if needed).
pub fn event_for_request(app: &Shared, user: &User, mail: &Item) -> Result<Item> {
    let ics = app.store.meeting_text(mail).ok_or_else(|| anyhow!("the message is not a meeting request"))?;
    let cal = ical::parse(&ics);
    let e = cal.events.into_iter().next().ok_or_else(|| anyhow!("meeting request without event"))?;
    let existing = find_by_uid(app, user.id, &e.uid)?;
    if let Some(item) = &existing {
        // A change that didn't come from the organizer was not taken over
        // when it arrived; whoever answers it has read it.
        let known = item.event().unwrap_or_default();
        if user_is_organizer(app, user, &known) || (e.sequence, e.dtstamp) <= (known.sequence, known.dtstamp) {
            return Ok(item.clone());
        }
    }
    let from = mail.sender.as_ref().map(|p| p.email.as_str()).unwrap_or_default();
    let id = take_request(app, user, &e, existing.as_ref(), from, "respond")?;
    app.store.item(id)?.ok_or_else(|| anyhow!("item vanished"))
}

#[derive(Debug, Clone)]
pub struct Busy {
    pub item_id: i64,
    pub start: i64,
    pub end: i64,
    pub status: BusyStatus,
    pub subject: String,
    pub location: String,
    pub private: bool,
    pub recurring: bool,
}

/// Entries read for one view. A calendar somebody else fills, with
/// invitations or as a feed, can have thousands of daily series, and each
/// comes once for every day shown.
pub const MOST_SHOWN: usize = 20_000;

/// Busy times of a mailbox in `[from, to)` (all calendars, free and
/// cancelled items left out).
pub fn busy_times(app: &Shared, user_id: i64, from: i64, to: i64) -> Result<Vec<Busy>> {
    let mut out = Vec::new();
    for f in calendar_folders(app, user_id)? {
        for item in app.store.events_in_range(f.id, from, to)? {
            if out.len() >= MOST_SHOWN {
                break;
            }
            let item = item?;
            let Some(e) = item.event() else { continue };
            if e.cancelled {
                continue;
            }
            for o in e.occurrences(from, to) {
                let status = o.exception.as_ref().and_then(|x| x.busy).unwrap_or(e.busy);
                if status == BusyStatus::Free {
                    continue;
                }
                out.push(Busy {
                    item_id: item.id,
                    start: o.start,
                    end: o.end,
                    status,
                    subject: o.exception.as_ref().and_then(|x| x.subject.clone()).unwrap_or_else(|| e.subject.clone()),
                    location: o.exception.as_ref().and_then(|x| x.location.clone()).unwrap_or_else(|| e.location.clone()),
                    private: matches!(e.sensitivity, crate::model::Sensitivity::Private | crate::model::Sensitivity::Confidential),
                    recurring: e.recurrence.is_some(),
                });
            }
        }
    }
    out.sort_by_key(|b| b.start);
    Ok(out)
}

/// The longest time asked for at once, in days: two years, as in Exchange.
pub const MOST_DAYS: i64 = 2 * 366;

/// Merged free/busy string (one digit per interval: 0 free, 1 tentative,
/// 2 busy, 3 OOF, 4 working elsewhere) as used by EWS and ActiveSync.
pub fn merged_free_busy(busy: &[Busy], from: i64, to: i64, interval_minutes: i64) -> String {
    // Five minutes to a day, as in Exchange.
    let step = interval_minutes.clamp(5, 1440) * 60;
    let to = to.min(from.saturating_add(MOST_DAYS * 86_400));
    let slots = (to.saturating_sub(from).max(0) + step - 1) / step;
    let mut out = vec![b'0'; slots as usize];
    // What counts more comes last, and each kind fills a time once.
    for (level, status) in [(b'1', BusyStatus::Tentative), (b'2', BusyStatus::Busy), (b'3', BusyStatus::Oof), (b'4', BusyStatus::WorkingElsewhere)] {
        let mut covered: Vec<(i64, i64)> = busy
            .iter()
            .filter(|b| b.status == status && b.start < to && b.end > from)
            .map(|b| ((b.start - from).div_euclid(step).max(0), (b.end - from + step - 1).div_euclid(step).min(slots)))
            .collect();
        covered.sort_unstable();
        let mut done = 0;
        for (first, end) in covered {
            for slot in first.max(done)..end {
                out[slot as usize] = level;
            }
            done = done.max(end);
        }
    }
    out.into_iter().map(char::from).collect()
}

impl crate::store::Store {
    /// How the organizer answered a proposal message, if they did.
    pub fn proposal_answer(&self, message_id: i64) -> Result<Option<String>> {
        use crate::db::OptionalExtension;
        self.db_read().query_row("SELECT answer FROM meeting_proposal_answers WHERE message_id = ?1", [message_id], |r| r.get(0)).optional()
    }

    pub fn set_proposal_answer(&self, message_id: i64, answer: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO meeting_proposal_answers (message_id, answer, at) VALUES (?1, ?2, ?3) ON CONFLICT (message_id) DO UPDATE SET answer = excluded.answer, at = excluded.at",
            crate::db::params![message_id, answer, crate::store::now()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smtp::delivery;

    #[tokio::test]
    async fn invitation_round_trip_between_mailboxes() {
        let (app, niklas) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let start = 1_795_000_000;
        let e = Event {
            uid: "meet-1".into(),
            subject: "Planung".into(),
            start,
            end: start + 3600,
            tz: "Europe/Berlin".into(),
            organizer: Some(niklas.person()),
            attendees: vec![Attendee { person: Person::new("Anna", "anna@example.com"), kind: AttendeeKind::Required, status: Response::NotResponded }],
            ..Default::default()
        };
        let cal = default_calendar(&app, niklas.id).unwrap();
        let own = app.store.insert_pim(niklas.id, cal.id, ItemKind::Event, &serde_json::to_string(&e).unwrap(), Some("meet-1"), "test").unwrap();
        send_invitations(&app, &niklas, &e, "REQUEST", None, None).await.unwrap();

        let item = find_by_uid(&app, anna.id, "meet-1").unwrap().expect("event created at attendee");
        assert_eq!(item.event().unwrap().response, Response::NotResponded);
        assert_eq!(busy_times(&app, anna.id, start - 10, start + 10).unwrap()[0].status, BusyStatus::Tentative);
        let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
        let mails = app.store.items(inbox.id, 0, 10).unwrap();
        assert_eq!(mails[0].message_class, "IPM.Schedule.Meeting.Request");

        respond(&app, &anna, item.id, Response::Accepted, None, true, "").await.unwrap();
        let organizer_view = app.store.item(own).unwrap().unwrap().event().unwrap();
        assert_eq!(organizer_view.attendees[0].status, Response::Accepted);

        send_invitations(&app, &niklas, &e, "CANCEL", None, None).await.unwrap();
        assert!(find_by_uid(&app, anna.id, "meet-1").unwrap().unwrap().event().unwrap().cancelled);
        let _ = delivery::Options::default();
    }

    /// A meeting message as mail: who writes, and what the calendar part says.
    fn meeting_mail(from: &str, method: &str, e: &Event, reply_from: Option<(&Person, Response)>) -> Vec<u8> {
        let ics = ical::write(e, &WriteOptions { method, reply_from, occurrence: None });
        Outgoing { from: Person::new("", from), to: vec![Person::new("", "x@example.com")], subject: "Termin".into(), text: "x".into(), calendar: Some((method.into(), ics)), ..Default::default() }.build("example.com")
    }

    fn event_of(app: &Shared, user: &User, uid: &str) -> Event {
        find_by_uid(app, user.id, uid).unwrap().expect("in the calendar").event().unwrap()
    }

    #[tokio::test]
    async fn only_the_organizer_changes_a_meeting() {
        let (app, niklas) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        let invited = |p: Person| Attendee { person: p, kind: AttendeeKind::Required, status: Response::NotResponded };
        let start = 1_795_000_000;
        let e = Event {
            uid: "meet-2".into(),
            subject: "Planung".into(),
            start,
            end: start + 3600,
            organizer: Some(niklas.person()),
            attendees: vec![invited(anna.person()), invited(ben.person()), invited(Person::new("Max", "max@other.org"))],
            ..Default::default()
        };
        let cal = default_calendar(&app, niklas.id).unwrap();
        app.store.insert_pim(niklas.id, cal.id, ItemKind::Event, &serde_json::to_string(&e).unwrap(), Some("meet-2"), "test").unwrap();
        send_invitations(&app, &niklas, &e, "REQUEST", None, None).await.unwrap();
        // Another attendee knows the meeting's UID: from an account here, and
        // from outside, also with the organizer's or an account's address.
        let mut moved = e.clone();
        moved.start += 7200;
        moved.end += 7200;
        moved.sequence = 5;
        let local = || delivery::Options { local: true, ..Default::default() };
        for to in [&anna, &niklas] {
            send_invitations(&app, &ben, &moved, "REQUEST", Some(&[to.person()]), None).await.unwrap();
            send_invitations(&app, &ben, &moved, "CANCEL", Some(&[to.person()]), None).await.unwrap();
            let mut taken = moved.clone();
            taken.organizer = Some(ben.person());
            for (from, how) in [("ben@example.com", local()), ("max@other.org", delivery::Options::default()), ("niklas@example.com", delivery::Options::default())] {
                for method in ["REQUEST", "PUBLISH", "CANCEL"] {
                    for ev in [&moved, &taken] {
                        let how = delivery::Options { local: how.local, ..Default::default() };
                        delivery::deliver(&app, to.id, &meeting_mail(from, method, ev, None), how).await.unwrap();
                    }
                }
            }
            let now = event_of(&app, to, "meet-2");
            assert_eq!((now.start, now.cancelled, now.organizer.unwrap().email.as_str()), (start, false, "niklas@example.com"));
        }
        // Everyone answers for themselves: what Ben and Max say in Anna's
        // name is their own answer, and from outside nobody is Anna.
        let answers = || event_of(&app, &niklas, "meet-2").attendees.iter().map(|a| a.status).collect::<Vec<Response>>();
        for (from, how) in [("ben@example.com", local()), ("max@other.org", delivery::Options::default()), ("anna@example.com", delivery::Options::default())] {
            delivery::deliver(&app, niklas.id, &meeting_mail(from, "REPLY", &e, Some((&anna.person(), Response::Declined))), how).await.unwrap();
        }
        assert_eq!(answers(), vec![Response::NotResponded, Response::Declined, Response::Declined]);
        delivery::deliver(&app, niklas.id, &meeting_mail("max@other.org", "REPLY", &e, Some((&Person::new("Max", "max@other.org"), Response::Accepted))), delivery::Options::default()).await.unwrap();
        let ann = find_by_uid(&app, anna.id, "meet-2").unwrap().unwrap();
        respond(&app, &anna, ann.id, Response::Tentative, None, true, "").await.unwrap();
        assert_eq!(answers(), vec![Response::Tentative, Response::Declined, Response::Accepted]);
        // The organizer still moves and cancels it.
        send_invitations(&app, &niklas, &moved, "REQUEST", None, None).await.unwrap();
        assert_eq!(event_of(&app, &anna, "meet-2").start, start + 7200);
        send_invitations(&app, &niklas, &moved, "CANCEL", None, None).await.unwrap();
        assert!(event_of(&app, &anna, "meet-2").cancelled);
    }

    #[tokio::test]
    async fn who_else_may_change_a_meeting() {
        let (app, niklas) = crate::app::App::test();
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        let mk = |uid: &str, organizer: Person| Event {
            uid: uid.into(),
            subject: "Termin".into(),
            start: 1_795_000_000,
            end: 1_795_003_600,
            organizer: Some(organizer),
            attendees: vec![Attendee { person: anna.person(), kind: AttendeeKind::Required, status: Response::NotResponded }],
            ..Default::default()
        };
        let later = |e: &Event| Event { start: e.start + 7200, end: e.end + 7200, sequence: e.sequence + 1, ..e.clone() };
        let start = |uid: &str| event_of(&app, &anna, uid).start - 1_795_000_000;
        let from_outside = |from: &'static str, method: &'static str, e: Event| {
            let raw = meeting_mail(from, method, &e, None);
            let (app, to) = (app.clone(), anna.id);
            async move { delivery::deliver(&app, to, &raw, delivery::Options::default()).await.unwrap() }
        };
        // A calendar service with an organizer address of its own: whoever
        // sent the invitation changes it, nobody else. Answering an update
        // from elsewhere takes it over.
        let e = mk("cloud", Person::new("Max", "2_x@imip.example.net"));
        from_outside("max@cloud.example", "REQUEST", e.clone()).await;
        from_outside("eve@evil.example", "REQUEST", later(&e)).await;
        from_outside("eve@evil.example", "CANCEL", later(&e)).await;
        assert_eq!((start("cloud"), event_of(&app, &anna, "cloud").cancelled), (0, false));
        from_outside("max@cloud.example", "REQUEST", later(&e)).await;
        assert_eq!(start("cloud"), 7200);
        from_outside("max@elsewhere.example", "REQUEST", later(&later(&e))).await;
        assert_eq!(start("cloud"), 7200);
        let inbox = app.store.folder_by_role(anna.id, "inbox").unwrap().unwrap();
        let newest = app.store.items(inbox.id, 0, 50).unwrap().into_iter().max_by_key(|i| i.id).unwrap();
        event_for_request(&app, &anna, &newest).unwrap();
        assert_eq!(start("cloud"), 14_400);
        // An appointment of one's own is nobody else's to change.
        let own = Event { attendees: vec![], organizer: None, ..mk("own", niklas.person()) };
        let cal = default_calendar(&app, anna.id).unwrap();
        app.store.insert_pim(anna.id, cal.id, ItemKind::Event, &serde_json::to_string(&own).unwrap(), Some("own"), "test").unwrap();
        from_outside("eve@evil.example", "PUBLISH", later(&own)).await;
        from_outside("eve@evil.example", "CANCEL", later(&own)).await;
        assert_eq!((start("own"), event_of(&app, &anna, "own").cancelled), (0, false));
        // Someone who keeps the organizer's calendar writes for them.
        let e = mk("office", niklas.person());
        send_invitations(&app, &niklas, &e, "REQUEST", None, None).await.unwrap();
        send_invitations(&app, &ben, &later(&e), "REQUEST", None, None).await.unwrap();
        assert_eq!(start("office"), 0);
        app.store.set_calendar_share(niklas.id, ben.id, Some("write")).unwrap();
        send_invitations(&app, &ben, &later(&e), "REQUEST", None, None).await.unwrap();
        assert_eq!(start("office"), 7200);
        // A site's event: every editor of the site, no one else.
        let site = app.store.create_site(niklas.id, "Team", "").unwrap();
        app.store.set_site_member(site, ben.id, crate::cloud::Role::Viewer).unwrap();
        let uid = crate::sites::site_event_uid(site, 1, app.hostname());
        let e = mk(&uid, Person::new("Eva", "eva@example.com"));
        send_invitations(&app, &niklas, &e, "REQUEST", None, None).await.unwrap();
        app.store.set_calendar_share(niklas.id, ben.id, None).unwrap();
        send_invitations(&app, &ben, &later(&e), "REQUEST", None, None).await.unwrap();
        assert_eq!(start(&uid), 0);
        app.store.set_site_member(site, ben.id, crate::cloud::Role::Editor).unwrap();
        send_invitations(&app, &ben, &later(&e), "REQUEST", None, None).await.unwrap();
        assert_eq!(start(&uid), 7200);
    }

    #[tokio::test]
    async fn rooms_go_by_who_really_asks() {
        let (app, boss) = crate::app::App::test();
        let ben = app.store.create_user("ben@example.com", "Ben", "pw", "user").unwrap();
        let room = app.store.create_user("raum@example.com", "Raum", "pw", "room").unwrap();
        let mk = |uid: &str, day: i64| Event {
            uid: uid.into(),
            subject: "Termin".into(),
            start: 1_795_000_000 + day * 86_400,
            end: 1_795_003_600 + day * 86_400,
            organizer: Some(boss.person()),
            attendees: vec![Attendee { person: room.person(), kind: AttendeeKind::Resource, status: Response::NotResponded }],
            ..Default::default()
        };
        app.store.set_room_info(room.id, &crate::rooms::RoomInfo { bookers: vec![boss.email.clone()], ..Default::default() }).unwrap();
        // In the name of someone who may: by a colleague, from outside, and
        // from outside with the address of the one who may.
        let booked = |uid: &str| find_by_uid(&app, room.id, uid).unwrap().is_some();
        send_invitations(&app, &ben, &mk("a", 0), "REQUEST", None, None).await.unwrap();
        delivery::deliver(&app, room.id, &meeting_mail("max@other.org", "REQUEST", &mk("b", 1), None), delivery::Options::default()).await.unwrap();
        delivery::deliver(&app, room.id, &meeting_mail(&boss.email, "REQUEST", &mk("c", 2), None), delivery::Options::default()).await.unwrap();
        assert!(!booked("a") && !booked("b") && !booked("c"));
        send_invitations(&app, &boss, &mk("d", 3), "REQUEST", None, None).await.unwrap();
        assert!(booked("d"));
        // Nobody else gives the room free again.
        send_invitations(&app, &ben, &mk("d", 3), "CANCEL", None, None).await.unwrap();
        assert!(booked("d"));
        send_invitations(&app, &boss, &mk("d", 3), "CANCEL", None, None).await.unwrap();
        assert!(!booked("d"));
    }

    #[tokio::test]
    async fn rooms_decline_conflicts() {
        let (app, niklas) = crate::app::App::test();
        let room = app.store.create_user("raum@example.com", "Raum Saar", "pw", "room").unwrap();
        let mk = |uid: &str| Event {
            uid: uid.into(),
            subject: "Termin".into(),
            start: 1_795_000_000,
            end: 1_795_003_600,
            organizer: Some(niklas.person()),
            attendees: vec![Attendee { person: room.person(), kind: AttendeeKind::Resource, status: Response::NotResponded }],
            ..Default::default()
        };
        send_invitations(&app, &niklas, &mk("a"), "REQUEST", None, None).await.unwrap();
        send_invitations(&app, &niklas, &mk("b"), "REQUEST", None, None).await.unwrap();
        assert!(find_by_uid(&app, room.id, "a").unwrap().is_some());
        assert!(find_by_uid(&app, room.id, "b").unwrap().is_none());
        assert_eq!(merged_free_busy(&busy_times(&app, room.id, 1_795_000_000 - 1800, 1_795_003_600).unwrap(), 1_795_000_000 - 1800, 1_795_003_600, 30), "022");

        // The room's policy turns down meetings that are too long.
        app.store.set_room_info(room.id, &crate::rooms::RoomInfo { max_minutes: 30, ..Default::default() }).unwrap();
        let mut long = mk("c");
        long.start += 86_400;
        long.end += 86_400;
        send_invitations(&app, &niklas, &long, "REQUEST", None, None).await.unwrap();
        assert!(find_by_uid(&app, room.id, "c").unwrap().is_none());

        // With a booking delegate, requests wait for a decision.
        let anna = app.store.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        app.store.set_room_info(room.id, &crate::rooms::RoomInfo { approvers: vec!["anna@example.com".into()], ..Default::default() }).unwrap();
        let mut d = mk("d");
        d.start += 2 * 86_400;
        d.end += 2 * 86_400;
        send_invitations(&app, &niklas, &d, "REQUEST", None, None).await.unwrap();
        let held = find_by_uid(&app, room.id, "d").unwrap().unwrap();
        assert_eq!(held.event().unwrap().response, Response::Tentative);
        assert_eq!(approver_rooms(&app, &anna).unwrap().len(), 1);
        assert!(approver_rooms(&app, &niklas).unwrap().is_empty());
        assert!(decide_room_request(&app, &niklas, held.id, true, "").await.is_err());
        assert_eq!(decide_room_request(&app, &anna, held.id, true, "").await.unwrap(), Response::Accepted);
        assert_eq!(find_by_uid(&app, room.id, "d").unwrap().unwrap().event().unwrap().response, Response::Accepted);
        assert!(app.store.room_request(held.id).unwrap().is_none());
        // Declined: the booking is gone.
        let mut f = mk("f");
        f.start += 3 * 86_400;
        f.end += 3 * 86_400;
        send_invitations(&app, &niklas, &f, "REQUEST", None, None).await.unwrap();
        let held = find_by_uid(&app, room.id, "f").unwrap().unwrap();
        assert_eq!(decide_room_request(&app, &anna, held.id, false, "Renovation").await.unwrap(), Response::Declined);
        assert!(find_by_uid(&app, room.id, "f").unwrap().is_none());
        // The delegate's own requests go through at once.
        let mut g = mk("g");
        g.start += 4 * 86_400;
        g.end += 4 * 86_400;
        g.organizer = Some(anna.person());
        send_invitations(&app, &anna, &g, "REQUEST", None, None).await.unwrap();
        assert_eq!(find_by_uid(&app, room.id, "g").unwrap().unwrap().event().unwrap().response, Response::Accepted);
    }

    /// One message brings one meeting, or a few: a room doesn't answer
    /// hundreds of requests somebody put into a mail.
    #[tokio::test]
    async fn a_message_brings_a_few_meetings() {
        let (app, niklas) = crate::app::App::test();
        let room = app.store.create_user("raum@example.com", "Raum Saar", "pw", "room").unwrap();
        let mut ics = String::from("BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\n");
        for i in 0..150 {
            ics.push_str(&format!("BEGIN:VEVENT\r\nUID:m{i}\r\nDTSTART:20261201T{:02}0000Z\r\nDTEND:20261201T{:02}3000Z\r\nORGANIZER:mailto:boss@elsewhere.example\r\nATTENDEE:mailto:raum@example.com\r\nATTENDEE:mailto:{}\r\nEND:VEVENT\r\n", i % 24, i % 24, niklas.email));
        }
        ics.push_str("END:VCALENDAR\r\n");
        let boss = Person::new("Boss", "boss@elsewhere.example");
        for (user, kept) in [(&niklas, MOST_MEETINGS), (&room, MOST_ROOM_REQUESTS)] {
            process_incoming(&app, user, &ics, Some(&boss)).await.unwrap();
            let n = (0..150).filter(|i| find_by_uid(&app, user.id, &format!("m{i}")).unwrap().is_some()).count();
            assert_eq!(n, kept, "{}", user.email);
        }
    }

    /// A room is taken when anything it holds overlaps any date of the
    /// meeting, found out in one look at its calendar.
    #[test]
    fn taken_rooms() {
        let (app, _) = crate::app::App::test();
        let room = app.store.create_user("raum@example.com", "Raum Saar", "pw", "room").unwrap();
        let calendar = calendar_folders(&app, room.id).unwrap()[0].id;
        let hour = |day: i64, h: i64| 1_795_996_800 + day * 86_400 + h * 3600;
        let weekly = crate::model::Recurrence {
            freq: crate::model::Frequency::Weekly,
            interval: 1,
            days: 0,
            day_of_month: 0,
            week_of_month: 0,
            month: 0,
            until: None,
            count: None,
            first_day_of_week: 1,
        };
        let event = |start: i64, end: i64, series: bool| Event { uid: format!("e{start}"), start, end, recurrence: series.then(|| weekly.clone()), ..Default::default() };
        let add = |e: &Event| app.store.insert_pim(room.id, calendar, crate::model::ItemKind::Event, &serde_json::to_string(e).unwrap(), Some(&e.uid), "t").unwrap();
        let single = add(&event(hour(8, 9), hour(8, 11), false));
        let inside = add(&event(hour(8, 9) + 60, hour(8, 10), false));
        let series = add(&event(hour(2, 14), hour(2, 15), true));
        let taken = |e: &Event, item: i64, not: i64| is_taken(&app, room.id, item, e, |other| other != not).unwrap();
        for (start, end, repeats, want) in [
            (hour(8, 8), hour(8, 9), false, false),
            (hour(8, 11), hour(8, 12), false, false),
            (hour(8, 10), hour(8, 12), false, true),
            (hour(8, 10), hour(8, 10), false, true),
            (hour(8, 8), hour(8, 13), false, true),
            // Its second date is the taken one.
            (hour(1, 10), hour(1, 11), true, true),
            (hour(1, 11), hour(1, 12), true, false),
            // Against a series that goes on.
            (hour(303, 14), hour(303, 15), false, true),
            (hour(303, 15), hour(303, 16), false, false),
        ] {
            assert_eq!(taken(&event(start, end, repeats), 0, 0), want, "day {} from {} to {}", (start - hour(0, 0)) / 86_400, start % 86_400 / 3600, end % 86_400 / 3600);
        }
        // The meeting itself doesn't count, nor what the caller leaves out.
        assert!(!taken(&event(hour(8, 10), hour(8, 11), false), single, 0));
        assert!(taken(&event(hour(8, 9), hour(8, 10), false), single, 0));
        assert!(!taken(&event(hour(8, 9), hour(8, 10), false), single, inside));
        assert!(!taken(&event(hour(9, 14), hour(9, 15), false), 0, series));
    }

    #[test]
    fn merged_free_busy_strings() {
        // One time after the other, asked of every appointment.
        let simple = |busy: &[Busy], from: i64, to: i64, step: i64| -> String {
            let level = |b: &Busy| match b.status {
                BusyStatus::Free => 0,
                BusyStatus::Tentative => 1,
                BusyStatus::Busy => 2,
                BusyStatus::Oof => 3,
                BusyStatus::WorkingElsewhere => 4,
            };
            let times = (0..).map(|i| from + i * step).take_while(|t| *t < to);
            times.map(|t| busy.iter().filter(|b| b.start < (t + step).min(to) && b.end > t).map(level).max().unwrap_or(0).to_string()).collect()
        };
        let all = [BusyStatus::Tentative, BusyStatus::Busy, BusyStatus::Oof, BusyStatus::WorkingElsewhere, BusyStatus::Free];
        let mut seed = 7u64;
        let mut any = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((seed >> 33) % n) as i64
        };
        let from = 1_795_000_000;
        for round in 0..500 {
            let (step, to) = ([300, 900, 1800, 3600, 86_400][any(5) as usize], from + 60 * (1 + any(6_000)));
            let busy: Vec<Busy> = (0..any(12))
                .map(|_| {
                    let start = from - 100_000 + 60 * any(8_000);
                    Busy { item_id: 1, start, end: start + 60 * any(700), status: all[any(5) as usize], subject: String::new(), location: String::new(), private: false, recurring: false }
                })
                .collect();
            assert_eq!(merged_free_busy(&busy, from, to, step / 60), simple(&busy, from, to, step), "round {round}: {step} {to} {busy:?}");
        }
        // Whatever is asked for, the answer has an end.
        for (from, to, minutes) in [(0, i64::MAX, 1), (i64::MIN, 0, 0), (i64::MIN, i64::MAX, -5), (10, 5, 30), (0, 86_400, i64::MAX)] {
            assert!(merged_free_busy(&[], from, to, minutes).len() <= 2 * 366 * 288);
        }
    }
}
