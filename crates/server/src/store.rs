//! Persistent storage (SQLite): domains, mailboxes, folders, items, sync
//! state of the protocol front ends and the outbound queue.
//!
//! Every change to a folder or item gets a new *modseq* from a per-user
//! counter. Deleted items leave a tombstone with the modseq of the deletion.
//! ActiveSync and EWS sync states are just modseq values, so any number of
//! clients can sync incrementally with the same data.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use anyhow::{Context, Result, anyhow, bail};
use crate::db::{Backend, Db, IntoParams, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::mime;
use crate::model::{self, DEFAULT_FOLDERS, FolderClass, ItemKind, Person};

/// Version of the database schema; raise it with every schema change and
/// upgrade older databases in `init`.
pub const SCHEMA_VERSION: u32 = 1;

/// The kind of a session the Admin Center started.
pub const ADMIN_SESSION: &str = "admin";

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS domains (
    name TEXT PRIMARY KEY,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY,
    email TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL DEFAULT '',
    password TEXT NOT NULL,
    is_admin INTEGER NOT NULL DEFAULT 0,
    enabled INTEGER NOT NULL DEFAULT 1,
    quota INTEGER NOT NULL DEFAULT 0,
    kind TEXT NOT NULL DEFAULT 'user',
    modseq INTEGER NOT NULL DEFAULT 0,
    settings TEXT NOT NULL DEFAULT '{}',
    created INTEGER NOT NULL,
    mailbox INTEGER NOT NULL DEFAULT 1,
    hidden INTEGER NOT NULL DEFAULT 0,
    last_imap_uid INTEGER NOT NULL DEFAULT 0,
    forgotten_modseq INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS aliases (
    address TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS avatars (
    user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    content_type TEXT NOT NULL,
    data BLOB NOT NULL,
    updated INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS permissions (
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    grantee_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    full_access INTEGER NOT NULL DEFAULT 1,
    send_as INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (owner_id, grantee_id)
);
CREATE TABLE IF NOT EXISTS calendar_shares (
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    grantee_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    level TEXT NOT NULL,
    PRIMARY KEY (owner_id, grantee_id)
);
CREATE TABLE IF NOT EXISTS folders (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    parent_id INTEGER,
    name TEXT NOT NULL,
    class TEXT NOT NULL,
    role TEXT,
    modseq INTEGER NOT NULL,
    created_modseq INTEGER NOT NULL DEFAULT 0,
    deleted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS folders_user ON folders(user_id, modseq);
CREATE TABLE IF NOT EXISTS items (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    folder_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    uid TEXT,
    modseq INTEGER NOT NULL,
    created_modseq INTEGER NOT NULL,
    writer TEXT NOT NULL DEFAULT '',
    received INTEGER NOT NULL,
    size INTEGER NOT NULL DEFAULT 0,
    flags INTEGER NOT NULL DEFAULT 0,
    categories TEXT NOT NULL DEFAULT '[]',
    subject TEXT NOT NULL DEFAULT '',
    sender TEXT,
    recipients TEXT NOT NULL DEFAULT '{}',
    preview TEXT NOT NULL DEFAULT '',
    has_attachments INTEGER NOT NULL DEFAULT 0,
    importance TEXT NOT NULL DEFAULT 'normal',
    message_id TEXT,
    message_class TEXT NOT NULL DEFAULT '',
    data TEXT,
    mime BLOB,
    range_start INTEGER,
    range_end INTEGER,
    in_reply_to TEXT,
    refs TEXT,
    body_text TEXT,
    imap_uid INTEGER
);
CREATE INDEX IF NOT EXISTS items_folder ON items(folder_id, modseq);
CREATE INDEX IF NOT EXISTS items_folder_created ON items(folder_id, created_modseq);
CREATE INDEX IF NOT EXISTS items_folder_received ON items(folder_id, received);
CREATE INDEX IF NOT EXISTS items_uid ON items(user_id, uid);
CREATE INDEX IF NOT EXISTS items_imap_uid ON items(user_id, imap_uid);
-- Only the beginning: an index can't hold a line of any length.
CREATE INDEX IF NOT EXISTS items_message ON items(SUBSTR(message_id, 1, 250));
CREATE TABLE IF NOT EXISTS tombstones (
    user_id INTEGER NOT NULL,
    folder_id INTEGER NOT NULL,
    item_id INTEGER NOT NULL,
    modseq INTEGER NOT NULL,
    writer TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS tombstones_folder ON tombstones(folder_id, modseq);
CREATE INDEX IF NOT EXISTS tombstones_user ON tombstones(user_id, modseq);
CREATE TABLE IF NOT EXISTS devices (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    device_id TEXT NOT NULL,
    device_type TEXT NOT NULL DEFAULT '',
    user_agent TEXT NOT NULL DEFAULT '',
    info TEXT NOT NULL DEFAULT '{}',
    ip TEXT NOT NULL DEFAULT '',
    protocol TEXT NOT NULL DEFAULT '',
    policy_key INTEGER NOT NULL DEFAULT 0,
    wipe INTEGER NOT NULL DEFAULT 0,
    blocked INTEGER NOT NULL DEFAULT 0,
    first_seen INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    updates TEXT NOT NULL DEFAULT '',
    push_version TEXT NOT NULL DEFAULT '',
    push_at INTEGER NOT NULL DEFAULT 0,
    push_by TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (user_id, device_id)
);
CREATE TABLE IF NOT EXISTS sync_keys (
    user_id INTEGER NOT NULL,
    device_id TEXT NOT NULL,
    collection TEXT NOT NULL,
    sync_key INTEGER NOT NULL,
    modseq INTEGER NOT NULL,
    created INTEGER NOT NULL,
    added INTEGER NOT NULL DEFAULT -1,
    PRIMARY KEY (user_id, device_id, collection, sync_key)
);
CREATE TABLE IF NOT EXISTS device_state (
    user_id INTEGER NOT NULL,
    device_id TEXT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (user_id, device_id, key)
);
CREATE TABLE IF NOT EXISTS queue (
    id INTEGER PRIMARY KEY,
    sender TEXT NOT NULL,
    recipients TEXT NOT NULL,
    mime BLOB NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt INTEGER NOT NULL,
    created INTEGER NOT NULL,
    last_error TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS dkim (
    domain TEXT PRIMARY KEY,
    selector TEXT NOT NULL,
    private_key TEXT NOT NULL,
    public_key TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    token TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created INTEGER NOT NULL,
    expires INTEGER NOT NULL,
    kind TEXT NOT NULL DEFAULT '',
    agent TEXT NOT NULL DEFAULT '',
    ip TEXT NOT NULL DEFAULT '',
    last_seen INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS audit (
    id INTEGER PRIMARY KEY,
    time INTEGER NOT NULL,
    actor TEXT NOT NULL,
    action TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS collab_docs (
    id INTEGER PRIMARY KEY,
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    content TEXT NOT NULL DEFAULT '',
    revision INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    log_size INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS collab_docs_owner ON collab_docs(owner_id);
CREATE TABLE IF NOT EXISTS collab_ops (
    doc_id INTEGER NOT NULL REFERENCES collab_docs(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    op TEXT NOT NULL,
    base_len INTEGER NOT NULL,
    ts INTEGER NOT NULL,
    added INTEGER NOT NULL DEFAULT 0,
    removed INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (doc_id, revision)
);
CREATE TABLE IF NOT EXISTS collab_snapshots (
    doc_id INTEGER NOT NULL REFERENCES collab_docs(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL,
    content TEXT NOT NULL,
    ts INTEGER NOT NULL DEFAULT 0,
    user_id INTEGER NOT NULL DEFAULT 0,
    added INTEGER NOT NULL DEFAULT 0,
    removed INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (doc_id, revision)
);
CREATE TABLE IF NOT EXISTS collab_shares (
    doc_id INTEGER NOT NULL REFERENCES collab_docs(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    can_write INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (doc_id, user_id)
);
CREATE INDEX IF NOT EXISTS collab_shares_user ON collab_shares(user_id);
CREATE TABLE IF NOT EXISTS collab_comments (
    id INTEGER PRIMARY KEY,
    doc_id INTEGER NOT NULL REFERENCES collab_docs(id) ON DELETE CASCADE,
    parent_id INTEGER,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    start_pos INTEGER NOT NULL DEFAULT 0,
    end_pos INTEGER NOT NULL DEFAULT 0,
    quote TEXT NOT NULL DEFAULT '',
    body TEXT NOT NULL,
    created INTEGER NOT NULL,
    resolved INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS collab_comments_doc ON collab_comments(doc_id);
CREATE TABLE IF NOT EXISTS collab_links (
    token TEXT PRIMARY KEY,
    doc_id INTEGER NOT NULL REFERENCES collab_docs(id) ON DELETE CASCADE,
    can_write INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    expires INTEGER
);
CREATE INDEX IF NOT EXISTS collab_links_doc ON collab_links(doc_id);
CREATE TABLE IF NOT EXISTS drives (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS drives_owner ON drives(owner_id);
CREATE TABLE IF NOT EXISTS drive_members (
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role TEXT NOT NULL DEFAULT 'editor',
    PRIMARY KEY (drive_id, user_id)
);
CREATE INDEX IF NOT EXISTS drive_members_user ON drive_members(user_id);
CREATE TABLE IF NOT EXISTS drive_items (
    id INTEGER PRIMARY KEY,
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    parent_id INTEGER,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    size INTEGER NOT NULL DEFAULT 0,
    content_type TEXT NOT NULL DEFAULT '',
    doc_id INTEGER REFERENCES collab_docs(id) ON DELETE CASCADE,
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    updated_by INTEGER NOT NULL,
    trashed INTEGER NOT NULL DEFAULT 0,
    trashed_at INTEGER,
    stamp INTEGER NOT NULL DEFAULT 0,
    contents INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS drive_delete_notices (
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    last_sent INTEGER NOT NULL,
    PRIMARY KEY (drive_id, user_id)
);
CREATE INDEX IF NOT EXISTS drive_delete_notices_user ON drive_delete_notices(user_id);
CREATE INDEX IF NOT EXISTS drive_items_loc ON drive_items(drive_id, parent_id);
CREATE INDEX IF NOT EXISTS drive_items_parent ON drive_items(parent_id);
CREATE INDEX IF NOT EXISTS drive_items_doc ON drive_items(doc_id);
CREATE TABLE IF NOT EXISTS drive_links (
    token TEXT PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES drive_items(id) ON DELETE CASCADE,
    can_write INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL,
    expires INTEGER
);
CREATE INDEX IF NOT EXISTS drive_links_item ON drive_links(item_id);
CREATE TABLE IF NOT EXISTS drive_file_versions (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES drive_items(id) ON DELETE CASCADE,
    size INTEGER NOT NULL,
    content_type TEXT NOT NULL DEFAULT '',
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS drive_file_versions_item ON drive_file_versions(item_id);
CREATE TABLE IF NOT EXISTS drive_restricted (
    item_id INTEGER NOT NULL REFERENCES drive_items(id) ON DELETE CASCADE,
    PRIMARY KEY (item_id)
);
CREATE TABLE IF NOT EXISTS drive_item_acl (
    item_id INTEGER NOT NULL REFERENCES drive_items(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    PRIMARY KEY (item_id, user_id)
);
CREATE INDEX IF NOT EXISTS drive_item_acl_user ON drive_item_acl(user_id);
CREATE TABLE IF NOT EXISTS drive_checkouts (
    item_id INTEGER NOT NULL REFERENCES drive_items(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    since INTEGER NOT NULL,
    PRIMARY KEY (item_id)
);
CREATE TABLE IF NOT EXISTS drive_columns (
    id INTEGER PRIMARY KEY,
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    choices TEXT NOT NULL DEFAULT '',
    position INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS drive_columns_drive ON drive_columns(drive_id);
CREATE TABLE IF NOT EXISTS drive_item_fields (
    item_id INTEGER NOT NULL REFERENCES drive_items(id) ON DELETE CASCADE,
    column_id INTEGER NOT NULL REFERENCES drive_columns(id) ON DELETE CASCADE,
    value TEXT NOT NULL,
    PRIMARY KEY (item_id, column_id)
);
CREATE TABLE IF NOT EXISTS library_links (
    token TEXT PRIMARY KEY,
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    can_write INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL,
    expires INTEGER
);
CREATE INDEX IF NOT EXISTS library_links_drive ON library_links(drive_id);
CREATE TABLE IF NOT EXISTS drive_settings (
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    require_approval INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (drive_id)
);
CREATE TABLE IF NOT EXISTS drive_approvals (
    item_id INTEGER NOT NULL REFERENCES drive_items(id) ON DELETE CASCADE,
    status TEXT NOT NULL,
    submitted_by INTEGER NOT NULL,
    submitted_at INTEGER NOT NULL,
    reviewed_by INTEGER,
    reviewed_at INTEGER,
    note TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (item_id)
);
CREATE TABLE IF NOT EXISTS activity (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    actor TEXT NOT NULL,
    subject TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '',
    link TEXT NOT NULL DEFAULT '',
    created INTEGER NOT NULL,
    seen INTEGER NOT NULL DEFAULT 0,
    actor_id INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS activity_user ON activity(user_id, id);
CREATE TABLE IF NOT EXISTS plans (
    id INTEGER PRIMARY KEY,
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    labels TEXT NOT NULL DEFAULT '[]',
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS plans_drive ON plans(drive_id);
CREATE TABLE IF NOT EXISTS plan_buckets (
    id INTEGER PRIMARY KEY,
    plan_id INTEGER NOT NULL REFERENCES plans(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    pos INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS plan_buckets_plan ON plan_buckets(plan_id);
CREATE TABLE IF NOT EXISTS plan_tasks (
    id INTEGER PRIMARY KEY,
    plan_id INTEGER NOT NULL REFERENCES plans(id) ON DELETE CASCADE,
    bucket_id INTEGER NOT NULL REFERENCES plan_buckets(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    notes TEXT NOT NULL DEFAULT '',
    labels TEXT NOT NULL DEFAULT '[]',
    checklist TEXT NOT NULL DEFAULT '[]',
    priority INTEGER NOT NULL DEFAULT 1,
    progress INTEGER NOT NULL DEFAULT 0,
    start_at INTEGER,
    due INTEGER,
    pos INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    completed_at INTEGER,
    completed_by INTEGER
);
CREATE INDEX IF NOT EXISTS plan_tasks_plan ON plan_tasks(plan_id, bucket_id, pos);
CREATE TABLE IF NOT EXISTS plan_assignees (
    task_id INTEGER NOT NULL REFERENCES plan_tasks(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (task_id, user_id)
);
CREATE INDEX IF NOT EXISTS plan_assignees_user ON plan_assignees(user_id);
CREATE TABLE IF NOT EXISTS plan_comments (
    id INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES plan_tasks(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    body TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS plan_comments_task ON plan_comments(task_id, id);
CREATE TABLE IF NOT EXISTS plan_attachments (
    id INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES plan_tasks(id) ON DELETE CASCADE,
    item_id INTEGER REFERENCES drive_items(id) ON DELETE CASCADE,
    url TEXT NOT NULL DEFAULT '',
    name TEXT NOT NULL DEFAULT '',
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS plan_attachments_task ON plan_attachments(task_id);
CREATE TABLE IF NOT EXISTS mail_other (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    PRIMARY KEY (item_id)
);
CREATE TABLE IF NOT EXISTS focused_senders (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    sender TEXT NOT NULL,
    focused INTEGER NOT NULL,
    PRIMARY KEY (user_id, sender)
);
CREATE TABLE IF NOT EXISTS quick_steps (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    actions TEXT NOT NULL DEFAULT '[]',
    pos INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS quick_steps_user ON quick_steps(user_id, pos);
CREATE TABLE IF NOT EXISTS transport_rules (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    stop INTEGER NOT NULL DEFAULT 0,
    conditions TEXT NOT NULL DEFAULT '{}',
    actions TEXT NOT NULL DEFAULT '{}',
    pos INTEGER NOT NULL DEFAULT 0,
    updated INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS user_images (
    token TEXT NOT NULL,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    content_type TEXT NOT NULL,
    data BLOB NOT NULL,
    size INTEGER NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (token)
);
CREATE INDEX IF NOT EXISTS user_images_user ON user_images(user_id);
CREATE TABLE IF NOT EXISTS send_on_behalf (
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    grantee_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (owner_id, grantee_id)
);
CREATE TABLE IF NOT EXISTS mail_signatures (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    address TEXT NOT NULL,
    html TEXT NOT NULL,
    updated INTEGER NOT NULL,
    PRIMARY KEY (user_id, address)
);
CREATE TABLE IF NOT EXISTS room_info (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    data TEXT NOT NULL,
    updated INTEGER NOT NULL,
    PRIMARY KEY (user_id)
);
CREATE TABLE IF NOT EXISTS room_requests (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    room_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    organizer TEXT NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (item_id)
);
CREATE TABLE IF NOT EXISTS push_subscriptions (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    endpoint TEXT NOT NULL UNIQUE,
    p256dh TEXT NOT NULL,
    auth TEXT NOT NULL,
    lang TEXT NOT NULL,
    created INTEGER NOT NULL,
    session TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS push_state (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    last_activity INTEGER NOT NULL,
    PRIMARY KEY (user_id)
);
CREATE TABLE IF NOT EXISTS library_views (
    id INTEGER PRIMARY KEY,
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    shared INTEGER NOT NULL,
    is_default INTEGER NOT NULL,
    data TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sites (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    created_by INTEGER NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS site_members (
    site_id INTEGER NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    PRIMARY KEY (site_id, user_id)
);
CREATE TABLE IF NOT EXISTS site_drives (
    site_id INTEGER NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    pos INTEGER NOT NULL,
    PRIMARY KEY (drive_id)
);
CREATE TABLE IF NOT EXISTS site_lists (
    id INTEGER PRIMARY KEY,
    site_id INTEGER NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    columns TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS site_list_items (
    id INTEGER PRIMARY KEY,
    list_id INTEGER NOT NULL REFERENCES site_lists(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    data TEXT NOT NULL,
    created INTEGER NOT NULL,
    created_by TEXT NOT NULL,
    updated INTEGER NOT NULL,
    updated_by TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS site_pages (
    id INTEGER PRIMARY KEY,
    site_id INTEGER NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    news INTEGER NOT NULL,
    created INTEGER NOT NULL,
    created_by TEXT NOT NULL,
    updated INTEGER NOT NULL,
    updated_by TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS site_page_layouts (
    page_id INTEGER PRIMARY KEY REFERENCES site_pages(id) ON DELETE CASCADE,
    layout TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS site_list_comments (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES site_list_items(id) ON DELETE CASCADE,
    author_id INTEGER NOT NULL,
    author TEXT NOT NULL,
    body TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS site_list_history (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES site_list_items(id) ON DELETE CASCADE,
    by_name TEXT NOT NULL,
    at INTEGER NOT NULL,
    changes TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS site_events (
    id INTEGER PRIMARY KEY,
    site_id INTEGER NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    location TEXT NOT NULL DEFAULT '',
    notes TEXT NOT NULL DEFAULT '',
    start_at INTEGER NOT NULL,
    end_at INTEGER NOT NULL,
    all_day INTEGER NOT NULL DEFAULT 0,
    created_by TEXT NOT NULL,
    updated INTEGER NOT NULL,
    updated_by TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS site_events_range ON site_events(site_id, start_at);
CREATE TABLE IF NOT EXISTS smime_keys (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    cert TEXT NOT NULL,
    chain TEXT NOT NULL DEFAULT '',
    key TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    issuer TEXT NOT NULL DEFAULT '',
    not_after INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS smime_keys_user ON smime_keys(user_id);
CREATE TABLE IF NOT EXISTS smime_known (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    cert TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    issuer TEXT NOT NULL DEFAULT '',
    not_after INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    seen INTEGER NOT NULL,
    trusted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS smime_known_user ON smime_known(user_id, email);
CREATE TABLE IF NOT EXISTS site_list_views (
    id INTEGER PRIMARY KEY,
    list_id INTEGER NOT NULL REFERENCES site_lists(id) ON DELETE CASCADE,
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    shared INTEGER NOT NULL,
    is_default INTEGER NOT NULL,
    data TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS site_feeds (
    token TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    site_id INTEGER NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS plan_templates (
    id INTEGER PRIMARY KEY,
    drive_id INTEGER NOT NULL REFERENCES drives(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    data TEXT NOT NULL,
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL,
    counts TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS smime_roots (
    id INTEGER PRIMARY KEY,
    cert TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    not_after INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS smime_crls (
    url TEXT PRIMARY KEY,
    data TEXT NOT NULL,
    issuer TEXT NOT NULL,
    this_update INTEGER NOT NULL,
    next_update INTEGER NOT NULL,
    fetched INTEGER NOT NULL,
    tried INTEGER NOT NULL,
    error TEXT NOT NULL,
    used INTEGER NOT NULL,
    entries INTEGER NOT NULL DEFAULT -1
);
CREATE TABLE IF NOT EXISTS notebooks (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    site_id INTEGER NOT NULL,
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS notebook_members (
    notebook_id INTEGER NOT NULL REFERENCES notebooks(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    PRIMARY KEY (notebook_id, user_id)
);
CREATE TABLE IF NOT EXISTS notebook_pages (
    id INTEGER PRIMARY KEY,
    notebook_id INTEGER NOT NULL REFERENCES notebooks(id) ON DELETE CASCADE,
    section TEXT NOT NULL,
    doc_id INTEGER NOT NULL,
    pinned INTEGER NOT NULL,
    created INTEGER NOT NULL,
    created_by INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS notebook_pages_doc ON notebook_pages(doc_id);
CREATE TABLE IF NOT EXISTS site_event_invites (
    event_id INTEGER PRIMARY KEY REFERENCES site_events(id) ON DELETE CASCADE,
    data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS site_templates (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    data TEXT NOT NULL,
    created_by INTEGER NOT NULL,
    created INTEGER NOT NULL,
    counts TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS smime_ocsp (
    url TEXT PRIMARY KEY,
    subject TEXT NOT NULL,
    data TEXT NOT NULL,
    status TEXT NOT NULL,
    this_update INTEGER NOT NULL,
    next_update INTEGER NOT NULL,
    fetched INTEGER NOT NULL,
    tried INTEGER NOT NULL,
    error TEXT NOT NULL,
    used INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS meeting_proposal_answers (
    message_id INTEGER PRIMARY KEY,
    answer TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS forms (
    id INTEGER PRIMARY KEY,
    owner_id INTEGER NOT NULL,
    token TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    spec TEXT NOT NULL,
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS forms_owner ON forms(owner_id);
CREATE TABLE IF NOT EXISTS form_responses (
    id INTEGER PRIMARY KEY,
    form_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    answers TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS form_responses_form ON form_responses(form_id);
CREATE INDEX IF NOT EXISTS form_responses_person ON form_responses(form_id, user_id);
CREATE TABLE IF NOT EXISTS form_files (
    id INTEGER PRIMARY KEY,
    form_id INTEGER NOT NULL,
    question TEXT NOT NULL,
    token TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    size INTEGER NOT NULL,
    content_type TEXT NOT NULL,
    response_id INTEGER NOT NULL,
    created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS form_files_form ON form_files(form_id);
CREATE TABLE IF NOT EXISTS online_archives (
    user_id INTEGER PRIMARY KEY,
    after_days INTEGER NOT NULL,
    quota_mb INTEGER NOT NULL,
    since INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS online_archive_folders (
    folder_id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL,
    source_id INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS online_archive_folders_user ON online_archive_folders(user_id, source_id);
CREATE TABLE IF NOT EXISTS litigation_holds (
    user_id INTEGER PRIMARY KEY,
    since INTEGER NOT NULL,
    by_email TEXT NOT NULL,
    note TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS held_items (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    folder TEXT NOT NULL,
    subject TEXT NOT NULL,
    sender TEXT NOT NULL,
    received INTEGER NOT NULL,
    deleted_at INTEGER NOT NULL,
    writer TEXT NOT NULL,
    data TEXT,
    mime BLOB,
    size INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS held_items_user ON held_items(user_id, deleted_at);
CREATE TABLE IF NOT EXISTS passkeys (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL,
    cred_id TEXT NOT NULL UNIQUE,
    rp_id TEXT NOT NULL,
    cose TEXT NOT NULL,
    sign_count INTEGER NOT NULL,
    name TEXT NOT NULL,
    created INTEGER NOT NULL,
    last_used INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS passkeys_user ON passkeys(user_id);
CREATE TABLE IF NOT EXISTS booking_pages (
    id INTEGER PRIMARY KEY,
    owner_id INTEGER NOT NULL,
    token TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    spec TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS bookings (
    id INTEGER PRIMARY KEY,
    page_id INTEGER NOT NULL,
    owner_id INTEGER NOT NULL,
    item_id INTEGER NOT NULL,
    uid TEXT NOT NULL,
    name TEXT NOT NULL,
    email TEXT NOT NULL,
    note TEXT NOT NULL,
    start_at INTEGER NOT NULL,
    end_at INTEGER NOT NULL,
    cancel_token TEXT NOT NULL UNIQUE,
    created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS bookings_page ON bookings(page_id, end_at);
CREATE TABLE IF NOT EXISTS booking_services (
    booking_id INTEGER PRIMARY KEY,
    service TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS booking_staff (
    page_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    state TEXT NOT NULL,
    changed INTEGER NOT NULL,
    PRIMARY KEY (page_id, user_id)
);
CREATE INDEX IF NOT EXISTS booking_staff_user ON booking_staff(user_id);
CREATE TABLE IF NOT EXISTS page_templates (
    id INTEGER PRIMARY KEY,
    owner_id INTEGER NOT NULL,
    notebook_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    body TEXT NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS caldav_site_events (
    event_id INTEGER PRIMARY KEY,
    site_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    uid TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS caldav_site_events_name ON caldav_site_events (site_id, name);
CREATE TABLE IF NOT EXISTS retention_seen (
    item_id INTEGER PRIMARY KEY,
    seen INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS dav_names (
    item_id INTEGER PRIMARY KEY,
    folder_id INTEGER NOT NULL,
    name TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS dav_names_name ON dav_names (folder_id, name);
CREATE TABLE IF NOT EXISTS chats (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    created_by INTEGER NOT NULL,
    created INTEGER NOT NULL,
    picture TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS chat_scheduled (
    id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    body TEXT NOT NULL,
    fmt INTEGER NOT NULL,
    importance INTEGER NOT NULL,
    reply_to INTEGER NOT NULL,
    at INTEGER NOT NULL,
    created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS chat_scheduled_at ON chat_scheduled (at);
CREATE INDEX IF NOT EXISTS chat_scheduled_user ON chat_scheduled (user_id);
CREATE TABLE IF NOT EXISTS call_log (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    call_id INTEGER NOT NULL,
    chat_id INTEGER NOT NULL,
    outgoing INTEGER NOT NULL DEFAULT 0,
    video INTEGER NOT NULL DEFAULT 0,
    started INTEGER NOT NULL,
    answered INTEGER NOT NULL DEFAULT 0,
    ended INTEGER NOT NULL DEFAULT 0,
    declined INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS call_log_user ON call_log (user_id, id);
CREATE INDEX IF NOT EXISTS call_log_call ON call_log (call_id);
CREATE TABLE IF NOT EXISTS call_speed_dial (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    pos INTEGER NOT NULL,
    PRIMARY KEY (user_id, email)
);
CREATE TABLE IF NOT EXISTS chat_notes (
    chat_id INTEGER PRIMARY KEY,
    body TEXT NOT NULL,
    updated INTEGER NOT NULL,
    updated_by TEXT NOT NULL DEFAULT ''
);
-- MTA-STS policies that ask for TLS (see smtp::mtasts): host patterns, one per line.
CREATE TABLE IF NOT EXISTS mta_sts (
    domain TEXT PRIMARY KEY,
    mx TEXT NOT NULL,
    valid_until INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS link_previews (
    url TEXT PRIMARY KEY,
    data TEXT NOT NULL,
    fetched INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS chat_members (
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    last_read INTEGER NOT NULL,
    joined INTEGER NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0,
    muted INTEGER NOT NULL DEFAULT 0,
    hidden INTEGER NOT NULL DEFAULT 0,
    marked_unread INTEGER NOT NULL DEFAULT 0,
    notify INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (chat_id, user_id)
);
CREATE INDEX IF NOT EXISTS chat_members_user ON chat_members (user_id);
CREATE TABLE IF NOT EXISTS chat_messages (
    id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    body TEXT NOT NULL,
    created INTEGER NOT NULL,
    edited INTEGER NOT NULL,
    deleted INTEGER NOT NULL,
    fmt INTEGER NOT NULL DEFAULT 0,
    importance INTEGER NOT NULL DEFAULT 0,
    fwd TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS chat_messages_chat ON chat_messages (chat_id, id);
CREATE INDEX IF NOT EXISTS chat_messages_deleted ON chat_messages (edited) WHERE deleted = 1;
CREATE TABLE IF NOT EXISTS chat_saved (
    user_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    chat_id INTEGER NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (user_id, message_id)
);
CREATE INDEX IF NOT EXISTS chat_saved_message ON chat_saved (message_id);
CREATE TABLE IF NOT EXISTS chat_pins (
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (chat_id, message_id)
);
CREATE TABLE IF NOT EXISTS chat_files (
    id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS chat_files_message ON chat_files (message_id);
CREATE INDEX IF NOT EXISTS chat_files_chat ON chat_files (chat_id, message_id);
CREATE TABLE IF NOT EXISTS chat_reactions (
    message_id INTEGER NOT NULL,
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    emoji TEXT NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (message_id, user_id, emoji)
);
CREATE INDEX IF NOT EXISTS chat_reactions_chat ON chat_reactions (chat_id);
CREATE TABLE IF NOT EXISTS chat_replies (
    message_id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    reply_to INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS chat_replies_chat ON chat_replies (chat_id);
CREATE TABLE IF NOT EXISTS mail_groups (
    id INTEGER PRIMARY KEY,
    address TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    who TEXT NOT NULL,
    mailbox_id INTEGER NOT NULL,
    library_id INTEGER NOT NULL,
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS mail_group_members (
    group_id INTEGER NOT NULL,
    address TEXT NOT NULL,
    PRIMARY KEY (group_id, address)
);
CREATE INDEX IF NOT EXISTS mail_group_members_address ON mail_group_members (address);
CREATE TABLE IF NOT EXISTS chat_polls (
    message_id INTEGER PRIMARY KEY,
    chat_id INTEGER NOT NULL,
    spec TEXT NOT NULL,
    closed INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS chat_polls_chat ON chat_polls (chat_id);
CREATE TABLE IF NOT EXISTS chat_poll_votes (
    message_id INTEGER NOT NULL,
    chat_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    choice INTEGER NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (message_id, user_id, choice)
);
CREATE INDEX IF NOT EXISTS chat_poll_votes_chat ON chat_poll_votes (chat_id);
CREATE TABLE IF NOT EXISTS signin_rules (
    user_id INTEGER PRIMARY KEY,
    spec TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sensitivity_labels (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    color TEXT NOT NULL,
    description TEXT NOT NULL,
    internal_only INTEGER NOT NULL,
    encrypt INTEGER NOT NULL,
    sort INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS item_labels (
    item_id INTEGER PRIMARY KEY,
    label_id INTEGER NOT NULL,
    by_id INTEGER NOT NULL,
    at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS webinars (
    room_id INTEGER PRIMARY KEY,
    spec TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS webinar_regs (
    id INTEGER PRIMARY KEY,
    room_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    email TEXT NOT NULL,
    token TEXT NOT NULL UNIQUE,
    created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS webinar_regs_room ON webinar_regs (room_id);
CREATE TABLE IF NOT EXISTS webinar_questions (
    id INTEGER PRIMARY KEY,
    room_id INTEGER NOT NULL,
    by_id INTEGER NOT NULL,
    author TEXT NOT NULL,
    text TEXT NOT NULL,
    votes TEXT NOT NULL,
    answered INTEGER NOT NULL,
    hidden INTEGER NOT NULL,
    created INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS webinar_questions_room ON webinar_questions (room_id);
CREATE TABLE IF NOT EXISTS ldap_links (
    kind TEXT NOT NULL,
    local_id INTEGER NOT NULL,
    guid TEXT NOT NULL,
    dn TEXT NOT NULL,
    synced INTEGER NOT NULL,
    PRIMARY KEY (kind, local_id)
);
CREATE INDEX IF NOT EXISTS ldap_links_guid ON ldap_links (kind, guid);
CREATE TABLE IF NOT EXISTS scim_links (
    kind TEXT NOT NULL,
    local_id INTEGER NOT NULL,
    external_id TEXT NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (kind, local_id)
);
CREATE TABLE IF NOT EXISTS quarantine (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL,
    received INTEGER NOT NULL,
    sender TEXT NOT NULL,
    subject TEXT NOT NULL,
    reason TEXT NOT NULL,
    size INTEGER NOT NULL,
    mime BLOB NOT NULL,
    notified INTEGER NOT NULL DEFAULT 0,
    token TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS quarantine_user ON quarantine (user_id, received);
CREATE INDEX IF NOT EXISTS quarantine_token ON quarantine (token);
CREATE TABLE IF NOT EXISTS quarantine_notices (
    user_id INTEGER PRIMARY KEY,
    last_sent INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS mail_log (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    direction TEXT NOT NULL,
    outcome TEXT NOT NULL,
    sender TEXT NOT NULL,
    recipient TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    reason TEXT NOT NULL DEFAULT '',
    peer TEXT NOT NULL DEFAULT '',
    sender_domain TEXT NOT NULL DEFAULT '',
    recipient_domain TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS mail_log_at ON mail_log (at);
CREATE TABLE IF NOT EXISTS admin_roles (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    permissions TEXT NOT NULL DEFAULT '{}',
    domains TEXT NOT NULL DEFAULT '[]',
    created INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS admin_role_members (
    role_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (role_id, user_id)
);
CREATE TABLE IF NOT EXISTS spam_tokens (
    token INTEGER NOT NULL PRIMARY KEY,
    spam INTEGER NOT NULL DEFAULT 0,
    ham INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS spam_learned (
    hash TEXT PRIMARY KEY,
    spam INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS junk_senders (
    user_id INTEGER NOT NULL,
    entry TEXT NOT NULL,
    blocked INTEGER NOT NULL,
    created INTEGER NOT NULL,
    PRIMARY KEY (user_id, entry)
);
CREATE TABLE IF NOT EXISTS greylist (
    key TEXT PRIMARY KEY,
    first_seen INTEGER NOT NULL,
    passed INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS mdn_answered (
    user_id INTEGER NOT NULL,
    message_id TEXT NOT NULL,
    sent INTEGER NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (user_id, message_id)
);
CREATE TABLE IF NOT EXISTS mail_receipts (
    user_id INTEGER NOT NULL,
    message_id TEXT NOT NULL,
    recipient TEXT NOT NULL,
    disposition TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (user_id, message_id, recipient)
);
CREATE TABLE IF NOT EXISTS site_digests (
    user_id INTEGER PRIMARY KEY,
    last_sent INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS plan_mirror_folders (
    user_id INTEGER PRIMARY KEY,
    folder_id INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS plan_mirror_items (
    item_id INTEGER PRIMARY KEY,
    folder_id INTEGER NOT NULL,
    task_id INTEGER NOT NULL,
    sig TEXT NOT NULL,
    item_modseq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS plan_mirror_items_folder ON plan_mirror_items (folder_id);
CREATE TABLE IF NOT EXISTS site_calendar_mirror_folders (
    site_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    folder_id INTEGER NOT NULL,
    PRIMARY KEY (site_id, user_id)
);
CREATE INDEX IF NOT EXISTS site_calendar_mirror_folders_folder ON site_calendar_mirror_folders (folder_id);
CREATE TABLE IF NOT EXISTS site_calendar_mirror_items (
    item_id INTEGER PRIMARY KEY,
    folder_id INTEGER NOT NULL,
    event_id INTEGER NOT NULL,
    sig TEXT NOT NULL,
    item_modseq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS site_calendar_mirror_items_folder ON site_calendar_mirror_items (folder_id);
CREATE TABLE IF NOT EXISTS notebook_mirror_folders (
    notebook_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL,
    folder_id INTEGER NOT NULL,
    PRIMARY KEY (notebook_id, user_id)
);
CREATE INDEX IF NOT EXISTS notebook_mirror_folders_folder ON notebook_mirror_folders (folder_id);
CREATE TABLE IF NOT EXISTS notebook_mirror_items (
    item_id INTEGER PRIMARY KEY,
    folder_id INTEGER NOT NULL,
    page_id INTEGER NOT NULL,
    doc_rev INTEGER NOT NULL,
    item_modseq INTEGER NOT NULL,
    sig TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS notebook_mirror_items_folder ON notebook_mirror_items (folder_id);
CREATE TABLE IF NOT EXISTS site_channels (
    chat_id INTEGER PRIMARY KEY,
    site_id INTEGER NOT NULL,
    created INTEGER NOT NULL,
    folder_id INTEGER
);
CREATE INDEX IF NOT EXISTS site_channels_site ON site_channels (site_id);
CREATE TABLE IF NOT EXISTS chat_push (
    user_id INTEGER PRIMARY KEY,
    last_id INTEGER NOT NULL
);
-- Federation (see `federation`): people on other Ondura servers as each
-- person here knows them, the uids other servers know messages by, and the
-- calls waiting to go out.
CREATE TABLE IF NOT EXISTS fed_contacts (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    address TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    state TEXT NOT NULL,
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    UNIQUE (user_id, address)
);
CREATE TABLE IF NOT EXISTS fed_messages (
    message_id INTEGER PRIMARY KEY,
    contact_id INTEGER NOT NULL,
    remote_uid TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS fed_messages_uid ON fed_messages (contact_id, remote_uid);
CREATE TABLE IF NOT EXISTS fed_outbox (
    id INTEGER PRIMARY KEY,
    contact_id INTEGER NOT NULL,
    op TEXT NOT NULL,
    body TEXT NOT NULL,
    attempts INTEGER NOT NULL,
    next_try INTEGER NOT NULL,
    created INTEGER NOT NULL,
    last_error TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS fed_outbox_due ON fed_outbox (next_try);
CREATE INDEX IF NOT EXISTS fed_outbox_contact ON fed_outbox (contact_id, id);
CREATE TABLE IF NOT EXISTS presence (
    user_id INTEGER PRIMARY KEY,
    status TEXT NOT NULL,
    until INTEGER NOT NULL DEFAULT 0,
    note TEXT NOT NULL DEFAULT '',
    note_until INTEGER NOT NULL DEFAULT 0,
    note_show INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS meeting_rooms (
    id INTEGER PRIMARY KEY,
    token TEXT NOT NULL UNIQUE,
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    title TEXT NOT NULL DEFAULT '',
    created INTEGER NOT NULL,
    chat_id INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS meeting_rooms_owner ON meeting_rooms(owner_id);
CREATE INDEX IF NOT EXISTS meeting_rooms_chat ON meeting_rooms(chat_id);
CREATE TABLE IF NOT EXISTS drive_text (
    item_id INTEGER PRIMARY KEY,
    updated INTEGER NOT NULL,
    text TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS office_sessions (
    item_id INTEGER PRIMARY KEY,
    doc_id INTEGER NOT NULL,
    sig TEXT NOT NULL,
    saved_rev INTEGER NOT NULL DEFAULT 0,
    saved_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS office_sessions_doc ON office_sessions (doc_id);
CREATE TABLE IF NOT EXISTS site_list_files (
    id INTEGER PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES site_list_items(id) ON DELETE CASCADE,
    site_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size INTEGER NOT NULL,
    created INTEGER NOT NULL,
    created_by TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS site_list_files_item ON site_list_files(item_id);
CREATE TABLE IF NOT EXISTS site_event_rules (
    event_id INTEGER PRIMARY KEY REFERENCES site_events(id) ON DELETE CASCADE,
    data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS plan_task_deps (
    task_id INTEGER NOT NULL REFERENCES plan_tasks(id) ON DELETE CASCADE,
    depends_on INTEGER NOT NULL REFERENCES plan_tasks(id) ON DELETE CASCADE,
    PRIMARY KEY (task_id, depends_on)
);
CREATE INDEX IF NOT EXISTS plan_task_deps_on ON plan_task_deps(depends_on);
CREATE TABLE IF NOT EXISTS site_event_exceptions (
    event_id INTEGER PRIMARY KEY REFERENCES site_events(id) ON DELETE CASCADE,
    data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS user_profiles (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    title TEXT NOT NULL DEFAULT '',
    department TEXT NOT NULL DEFAULT '',
    office TEXT NOT NULL DEFAULT '',
    phone TEXT NOT NULL DEFAULT '',
    mobile TEXT NOT NULL DEFAULT '',
    manager TEXT NOT NULL DEFAULT '',
    manager_id INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id)
);
CREATE TABLE IF NOT EXISTS totp (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    secret TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 0,
    recovery TEXT NOT NULL DEFAULT '',
    last_step INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id)
);
CREATE TABLE IF NOT EXISTS contact_groups (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    members TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX IF NOT EXISTS contact_groups_user ON contact_groups(user_id);
CREATE TABLE IF NOT EXISTS scheduled_mail (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    send_at INTEGER NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    recipients TEXT NOT NULL DEFAULT '',
    created INTEGER NOT NULL,
    started INTEGER NOT NULL DEFAULT 0,
    body TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS scheduled_mail_due ON scheduled_mail(send_at);
CREATE INDEX IF NOT EXISTS scheduled_mail_started ON scheduled_mail(started, send_at, user_id);
CREATE TABLE IF NOT EXISTS snoozed_mail (
    item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    until INTEGER NOT NULL,
    folder_id INTEGER NOT NULL,
    PRIMARY KEY (item_id)
);
CREATE INDEX IF NOT EXISTS snoozed_mail_due ON snoozed_mail(until);
CREATE TABLE IF NOT EXISTS mail_templates (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    html TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS mail_templates_user ON mail_templates(user_id);
CREATE TABLE IF NOT EXISTS calendar_subscriptions (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    url TEXT NOT NULL,
    fetched INTEGER NOT NULL DEFAULT 0,
    error TEXT NOT NULL DEFAULT '',
    data TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS calendar_subscriptions_user ON calendar_subscriptions(user_id);
CREATE TABLE IF NOT EXISTS link_passwords (
    token TEXT NOT NULL,
    hash TEXT NOT NULL,
    PRIMARY KEY (token)
);
CREATE TABLE IF NOT EXISTS link_options (
    token TEXT NOT NULL,
    upload_only INTEGER NOT NULL DEFAULT 0,
    hide_download INTEGER NOT NULL DEFAULT 0,
    label TEXT NOT NULL DEFAULT '',
    note TEXT NOT NULL DEFAULT '',
    downloads INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (token)
);
CREATE TABLE IF NOT EXISTS drive_favorites (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_id INTEGER NOT NULL REFERENCES drive_items(id) ON DELETE CASCADE,
    created INTEGER NOT NULL,
    PRIMARY KEY (user_id, item_id)
);
-- Folders at the top of a personal drive that the Ondura Drive desktop app
-- backs up a profile folder into (Desktop, Documents …), one row per
-- computer. The web app marks them and keeps them from being deleted.
CREATE TABLE IF NOT EXISTS drive_profile_folders (
    item_id INTEGER NOT NULL REFERENCES drive_items(id) ON DELETE CASCADE,
    device TEXT NOT NULL,
    kind TEXT NOT NULL,
    updated INTEGER NOT NULL,
    PRIMARY KEY (item_id, device)
);
CREATE TABLE IF NOT EXISTS app_passwords (
    token TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL DEFAULT '',
    created INTEGER NOT NULL,
    last_used INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS app_passwords_user ON app_passwords(user_id);
CREATE TABLE IF NOT EXISTS nc_notes (
    item_id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    hash TEXT NOT NULL,
    modified INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS nc_notes_user ON nc_notes(user_id);
CREATE TABLE IF NOT EXISTS mail_categories (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    color TEXT NOT NULL DEFAULT 'blue',
    sort INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS mail_categories_user ON mail_categories(user_id);
CREATE TABLE IF NOT EXISTS mail_rules (
    id INTEGER PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    match_all INTEGER NOT NULL DEFAULT 1,
    stop INTEGER NOT NULL DEFAULT 0,
    conditions TEXT NOT NULL DEFAULT '[]',
    actions TEXT NOT NULL DEFAULT '[]',
    sort INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS mail_rules_user ON mail_rules(user_id);
CREATE TABLE IF NOT EXISTS dms_docs (
    id INTEGER PRIMARY KEY,
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    file_name TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    created TEXT NOT NULL DEFAULT '',
    added INTEGER NOT NULL,
    modified INTEGER NOT NULL,
    added_by INTEGER NOT NULL,
    correspondent_id INTEGER NOT NULL DEFAULT 0,
    type_id INTEGER NOT NULL DEFAULT 0,
    asn INTEGER NOT NULL DEFAULT 0,
    note TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL DEFAULT '',
    search TEXT NOT NULL DEFAULT '',
    state TEXT NOT NULL DEFAULT 'new',
    auto TEXT NOT NULL DEFAULT '',
    source TEXT NOT NULL DEFAULT '',
    deleted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS dms_docs_owner ON dms_docs(owner_id, deleted);
DROP INDEX IF EXISTS dms_docs_sha;
CREATE INDEX IF NOT EXISTS dms_docs_same ON dms_docs(owner_id, sha256, deleted, id);
CREATE INDEX IF NOT EXISTS dms_docs_modified ON dms_docs(owner_id, modified);
CREATE INDEX IF NOT EXISTS dms_docs_asn ON dms_docs(owner_id, asn);
CREATE INDEX IF NOT EXISTS dms_docs_waiting ON dms_docs(owner_id, state, id) WHERE state <> 'ready';
CREATE TABLE IF NOT EXISTS dms_labels (
    id INTEGER PRIMARY KEY,
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    color TEXT NOT NULL DEFAULT '',
    matching TEXT NOT NULL DEFAULT '',
    algorithm TEXT NOT NULL DEFAULT 'auto',
    insensitive INTEGER NOT NULL DEFAULT 1,
    inbox INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS dms_labels_owner ON dms_labels(owner_id);
CREATE TABLE IF NOT EXISTS dms_doc_tags (
    doc_id INTEGER NOT NULL REFERENCES dms_docs(id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES dms_labels(id) ON DELETE CASCADE,
    PRIMARY KEY (doc_id, tag_id)
);
CREATE INDEX IF NOT EXISTS dms_doc_tags_tag ON dms_doc_tags(tag_id);
CREATE TABLE IF NOT EXISTS dms_shares (
    owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    doc_id INTEGER NOT NULL,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    can_edit INTEGER NOT NULL DEFAULT 0,
    created INTEGER NOT NULL,
    PRIMARY KEY (owner_id, doc_id, user_id)
);
CREATE INDEX IF NOT EXISTS dms_shares_user ON dms_shares(user_id);
CREATE TABLE IF NOT EXISTS dms_models (
    owner_id INTEGER PRIMARY KEY,
    trained INTEGER NOT NULL,
    docs INTEGER NOT NULL,
    hash TEXT NOT NULL,
    model TEXT NOT NULL,
    hits INTEGER NOT NULL DEFAULT 0,
    misses INTEGER NOT NULL DEFAULT 0,
    info TEXT NOT NULL DEFAULT '',
    stale INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS dms_seeded (
    owner_id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS client_devices (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    device_id TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    platform TEXT NOT NULL DEFAULT '',
    version TEXT NOT NULL DEFAULT '',
    main INTEGER NOT NULL DEFAULT 0,
    ip TEXT NOT NULL DEFAULT '',
    first_seen INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    updates TEXT NOT NULL DEFAULT '',
    push_version TEXT NOT NULL DEFAULT '',
    push_at INTEGER NOT NULL DEFAULT 0,
    push_by TEXT NOT NULL DEFAULT '',
    signed_out INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, device_id)
);
CREATE TABLE IF NOT EXISTS device_sign_ins (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    device_id TEXT NOT NULL,
    token TEXT NOT NULL REFERENCES app_passwords(token) ON DELETE CASCADE,
    PRIMARY KEY (user_id, device_id, token)
);
CREATE INDEX IF NOT EXISTS device_sign_ins_token ON device_sign_ins(token);
CREATE TABLE IF NOT EXISTS managed_devices (
    id TEXT PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    installation TEXT NOT NULL,
    secret TEXT NOT NULL,
    created INTEGER NOT NULL,
    last_seen INTEGER NOT NULL,
    version TEXT NOT NULL DEFAULT '',
    report TEXT NOT NULL DEFAULT '{}',
    reported INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL DEFAULT '',
    state_text TEXT NOT NULL DEFAULT '',
    state_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS managed_devices_user ON managed_devices(user_id, installation);
-- When a row is deleted, the database looks for what hangs on it in every
-- table that refers to it. Without an index it reads all of such a table for
-- each row: deleting a list with thousands of entries took minutes, and
-- nobody else can write meanwhile.
CREATE INDEX IF NOT EXISTS aliases_user ON aliases(user_id);
CREATE INDEX IF NOT EXISTS permissions_grantee ON permissions(grantee_id);
CREATE INDEX IF NOT EXISTS calendar_shares_grantee ON calendar_shares(grantee_id);
CREATE INDEX IF NOT EXISTS sessions_user ON sessions(user_id);
CREATE INDEX IF NOT EXISTS collab_comments_user ON collab_comments(user_id);
CREATE INDEX IF NOT EXISTS drive_checkouts_user ON drive_checkouts(user_id);
CREATE INDEX IF NOT EXISTS drive_item_fields_column ON drive_item_fields(column_id);
CREATE INDEX IF NOT EXISTS plan_tasks_bucket ON plan_tasks(bucket_id);
CREATE INDEX IF NOT EXISTS plan_comments_user ON plan_comments(user_id);
CREATE INDEX IF NOT EXISTS plan_attachments_item ON plan_attachments(item_id);
CREATE INDEX IF NOT EXISTS send_on_behalf_grantee ON send_on_behalf(grantee_id);
CREATE INDEX IF NOT EXISTS room_requests_room ON room_requests(room_id);
CREATE INDEX IF NOT EXISTS push_subscriptions_user ON push_subscriptions(user_id);
CREATE INDEX IF NOT EXISTS library_views_drive ON library_views(drive_id);
CREATE INDEX IF NOT EXISTS library_views_owner ON library_views(owner_id);
CREATE INDEX IF NOT EXISTS site_members_user ON site_members(user_id);
CREATE INDEX IF NOT EXISTS site_drives_site ON site_drives(site_id);
CREATE INDEX IF NOT EXISTS site_lists_site ON site_lists(site_id);
CREATE INDEX IF NOT EXISTS site_list_items_list ON site_list_items(list_id);
CREATE INDEX IF NOT EXISTS site_pages_site ON site_pages(site_id);
CREATE INDEX IF NOT EXISTS site_list_comments_item ON site_list_comments(item_id);
CREATE INDEX IF NOT EXISTS site_list_history_item ON site_list_history(item_id);
CREATE INDEX IF NOT EXISTS site_list_views_list ON site_list_views(list_id);
CREATE INDEX IF NOT EXISTS site_list_views_owner ON site_list_views(owner_id);
CREATE INDEX IF NOT EXISTS site_feeds_user ON site_feeds(user_id);
CREATE INDEX IF NOT EXISTS site_feeds_site ON site_feeds(site_id);
CREATE INDEX IF NOT EXISTS plan_templates_drive ON plan_templates(drive_id);
CREATE INDEX IF NOT EXISTS notebooks_owner ON notebooks(owner_id);
CREATE INDEX IF NOT EXISTS notebook_members_user ON notebook_members(user_id);
CREATE INDEX IF NOT EXISTS notebook_pages_notebook ON notebook_pages(notebook_id);
CREATE INDEX IF NOT EXISTS admin_role_members_user ON admin_role_members(user_id);
CREATE INDEX IF NOT EXISTS scheduled_mail_user ON scheduled_mail(user_id);
CREATE INDEX IF NOT EXISTS snoozed_mail_user ON snoozed_mail(user_id);
CREATE INDEX IF NOT EXISTS drive_favorites_item ON drive_favorites(item_id);
CREATE INDEX IF NOT EXISTS notebooks_site ON notebooks(site_id);

-- Looked up often, or while strangers wait.
CREATE INDEX IF NOT EXISTS queue_due ON queue(next_attempt, attempts);
CREATE INDEX IF NOT EXISTS audit_time ON audit(time);
CREATE INDEX IF NOT EXISTS drive_items_bin ON drive_items(trashed_at) WHERE trashed = 1;
CREATE INDEX IF NOT EXISTS drive_links_creator ON drive_links(created_by);
CREATE INDEX IF NOT EXISTS site_list_files_site ON site_list_files(site_id);
CREATE INDEX IF NOT EXISTS page_templates_owner ON page_templates(owner_id);
CREATE INDEX IF NOT EXISTS page_templates_notebook ON page_templates(notebook_id);
CREATE INDEX IF NOT EXISTS booking_pages_owner ON booking_pages(owner_id);
CREATE INDEX IF NOT EXISTS bookings_owner ON bookings(owner_id, end_at);
CREATE INDEX IF NOT EXISTS dms_shares_doc ON dms_shares(doc_id);
CREATE INDEX IF NOT EXISTS collab_comments_parent ON collab_comments(parent_id);
"#;

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// How many rows of a long table to load at once, of which these are the sizes
/// in bytes: eight megabytes together, or a single larger one. Most are
/// short, but some hold megabytes, and there may be thousands of those.
pub fn at_once(sizes: impl Iterator<Item = i64>) -> usize {
    let mut room = 8i64 << 20;
    let fits = sizes.take(500).take_while(|n| {
        room = room.saturating_sub(*n);
        room >= 0
    });
    fits.count().max(1)
}

/// Rows that are loaded one portion after the other while they are gone
/// through (see [`at_once`]). Those deleted meanwhile are left out.
pub struct Portions<'a, T> {
    /// The keys and sizes of those to come.
    rest: std::vec::IntoIter<(i64, i64)>,
    loaded: std::vec::IntoIter<T>,
    load: Box<Load<'a, T>>,
}

type Load<'a, T> = dyn Fn(&[i64]) -> Result<Vec<T>> + 'a;

impl<'a, T> Portions<'a, T> {
    /// `load` gets the rows with these keys, in their order.
    pub fn new(rows: Vec<(i64, i64)>, load: impl Fn(&[i64]) -> Result<Vec<T>> + 'a) -> Portions<'a, T> {
        Portions { rest: rows.into_iter(), loaded: Vec::new().into_iter(), load: Box::new(load) }
    }

    /// Only the first ones, as many as `most` bytes hold, and how much they
    /// have together.
    pub fn up_to(mut self, most: i64) -> (Self, i64) {
        let mut size = 0;
        let fits = self.rest.as_slice().iter().take_while(|(_, n)| {
            let fits = size + n <= most;
            size += if fits { *n } else { 0 };
            fits
        });
        let n = fits.count();
        self.rest = self.rest.by_ref().take(n).collect::<Vec<_>>().into_iter();
        (self, size)
    }
}

impl<T> Iterator for Portions<'_, T> {
    type Item = Result<T>;

    fn next(&mut self) -> Option<Result<T>> {
        loop {
            if let Some(row) = self.loaded.next() {
                return Some(Ok(row));
            }
            if self.rest.len() == 0 {
                return None;
            }
            let n = at_once(self.rest.as_slice().iter().map(|r| r.1));
            let keys: Vec<i64> = self.rest.by_ref().take(n).map(|r| r.0).collect();
            match (self.load)(&keys) {
                Ok(rows) => self.loaded = rows.into_iter(),
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

/// How many deletions each mailbox keeps, for clients that ask what changed.
const KEPT_DELETIONS: usize = if cfg!(test) { 20 } else { 50_000 };

/// How many phones, tablets and mail programs an account can have (with
/// ActiveSync, where each names itself).
const MAX_DEVICES: i64 = if cfg!(test) { 5 } else { 100 };

/// How many categories an account can have, how long their names can be, and
/// how many of them an item can carry.
const MAX_CATEGORIES: i64 = if cfg!(test) { 20 } else { 1_000 };
const MAX_CATEGORY_NAME: usize = 255;
const MAX_CATEGORIES_EACH: usize = 100;

/// How many conditions and actions an inbox rule can have, and how long all
/// rules of an account can be together (as with Exchange).
const MAX_RULE_PARTS: usize = 100;
const MAX_RULES_SIZE: usize = 256 * 1024;

/// How large a contact, a task, a note or an event can be. They are read as a
/// whole for every list they are in.
const MAX_PIM: usize = if cfg!(test) { 1 << 20 } else { 16 << 20 };

/// How long the text of an automatic reply can be. It is sent to everybody
/// who writes.
const MAX_REPLY: usize = 128 * 1024;

/// Something that can't be kept as it is. The reason is for the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused(pub &'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

fn check_category(name: &str, color: &str) -> Result<()> {
    if name.chars().count() > MAX_CATEGORY_NAME || color.len() > 50 {
        bail!(Refused("The name of the category is too long."));
    }
    Ok(())
}

/// Numbers as a list for `IN (…)`.
pub fn sql_list(numbers: &[i64]) -> String {
    numbers.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// Maximum size of an avatar image.
pub const MAX_AVATAR_BYTES: usize = 1024 * 1024;

// ---------------------------------------------------------------- records

#[derive(Debug, Clone, Serialize)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub name: String,
    #[serde(skip)]
    pub password: String,
    pub is_admin: bool,
    pub enabled: bool,
    /// Bytes, 0 = unlimited.
    pub quota: i64,
    /// `user`, `shared` or `room`.
    pub kind: String,
    pub created: i64,
    /// Whether this account has a mailbox: receives mail and can use the mail
    /// protocols (SMTP/IMAP/POP3/EWS/ActiveSync) and the Mail app. An account
    /// without a mailbox is still a full account for Files, Sites, Tasks
    /// and Notes.
    pub mailbox: bool,
    /// Left out of the address list: people search, pickers, recipient
    /// suggestions and directory searches of mail apps (like Exchange's
    /// "hide from address lists"). Mail to it is delivered as usual and its
    /// exact address still resolves.
    pub hidden: bool,
}

impl User {
    pub fn person(&self) -> Person {
        Person::new(self.name.clone(), self.email.clone())
    }

    pub fn domain(&self) -> &str {
        self.email.rsplit_once('@').map(|(_, d)| d).unwrap_or_default()
    }
}

/// Folders holding copies of shared things for mail apps (notebooks, site
/// calendars, plan tasks); they don't count as the person's own storage.
pub(crate) const MIRROR_FOLDERS: &str = "SELECT folder_id FROM notebook_mirror_folders UNION SELECT folder_id FROM site_calendar_mirror_folders UNION SELECT folder_id FROM plan_mirror_folders";

/// Per-mailbox settings stored as JSON.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UserSettings {
    pub oof: OofSettings,
    /// IANA zone used for all-day events and when a client sends none.
    pub time_zone: Option<String>,
    /// Signature appended to new messages composed in webmail.
    pub signature: String,
    pub forward_to: Option<String>,
    pub keep_forwarded_copy: bool,
    /// Senders that recently got an automatic reply (address → time).
    pub oof_sent: HashMap<String, i64>,
    /// Whether the Nextcloud-compatible interface (WebDAV, app passwords) is
    /// enabled for this mailbox. Off by default.
    pub nextcloud: bool,
    /// Mail and sync apps (IMAP, POP3, SMTP, ActiveSync, EWS, Nextcloud) may
    /// only sign in with an app password, not with the account password.
    pub app_passwords_only: bool,
    /// The inbox is split into Focused and Other in the web app.
    pub focused_inbox: bool,
    /// Seconds the web app holds a sent message so it can still be taken
    /// back (0 = send at once).
    pub undo_send: u32,
    /// Leave the signature out of replies and forwards.
    pub signature_new_only: bool,
    /// S/MIME: sign new messages by default.
    pub smime_sign: bool,
    /// S/MIME: encrypt new messages by default (when every recipient can
    /// get encrypted mail).
    pub smime_encrypt: bool,
    /// No weekly site digest by mail (see [`crate::digest`]).
    pub no_site_digest: bool,
    /// No mail when the server holds messages in the quarantine (see
    /// [`crate::quarantine::notify`]).
    pub no_quarantine_notice: bool,
    /// The web app's language (a code of [`crate::i18n::LANGUAGES`]), for
    /// mails the server writes.
    pub language: Option<String>,
    /// Answering read receipt requests: `""` (ask), `always`, `never`.
    pub read_receipts: String,
    /// Colours of the web app: `""` (the organization's default, see
    /// [`crate::branding::look`]), `system`, `light`, `dark`.
    pub theme: String,
    /// Accent colour of the web app: `""` (the organization's default),
    /// `blue`, `teal`, `violet`, `green`, `orange`, `graphite`.
    pub accent: String,
    /// Personal Meet settings (notifications, read receipts, blocked people).
    pub meet: MeetPrefs,
}

/// Personal Meet settings, like Teams' Settings > Notifications and Privacy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct MeetPrefs {
    /// Others see how far one has read (and one sees theirs). Only counts
    /// when the organization has read receipts on.
    pub read_receipts: bool,
    /// People (account ids) who can't message or call one in a one-to-one
    /// chat and see one as offline.
    pub blocked: Vec<i64>,
    /// Notifications for new chat messages (mentions and urgent ones come
    /// anyway).
    pub messages: bool,
    /// Show the message text in notifications.
    pub previews: bool,
    /// Activity entries for @mentions, replies and reactions.
    pub mentions: bool,
    pub replies: bool,
    pub reactions: bool,
    /// A notice when a meeting one is invited to starts.
    pub meeting_started: bool,
    /// Play a sound with notifications.
    pub sound: bool,
}

impl Default for MeetPrefs {
    fn default() -> Self {
        MeetPrefs { read_receipts: true, blocked: Vec::new(), messages: true, previews: true, mentions: true, replies: true, reactions: true, meeting_started: true, sound: true }
    }
}

impl MeetPrefs {
    /// Whether an activity of this kind is wanted.
    pub fn wants(&self, kind: &str) -> bool {
        match kind {
            "chat_mention" => self.mentions,
            "chat_reply" => self.replies,
            "chat_reaction" => self.reactions,
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OofSettings {
    /// `Disabled`, `Enabled` or `Scheduled`.
    pub state: String,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub internal_reply: String,
    pub external_reply: String,
    /// `None`, `Known` or `All`.
    pub external_audience: String,
}

impl UserSettings {
    /// Pass mail on to this address (empty: to nobody).
    pub fn forward(&mut self, address: &str) -> Result<()> {
        let address = address.trim();
        if !address.is_empty() && !(address.contains('@') && crate::smtp::outbound::wire_safe(address)) {
            bail!("invalid forwarding address");
        }
        self.forward_to = (!address.is_empty()).then(|| address.to_string());
        Ok(())
    }

    /// New out-of-office settings. Switched on or off, everybody gets an
    /// answer again.
    pub fn set_oof(&mut self, oof: OofSettings) {
        if oof.state != self.oof.state {
            self.oof_sent.clear();
        }
        self.oof = oof;
    }
}

impl OofSettings {
    /// Settings as a client sent them, unless they say something else than
    /// they can.
    pub fn checked(self) -> std::result::Result<OofSettings, Refused> {
        if !["Disabled", "Enabled", "Scheduled"].contains(&self.state.as_str()) {
            return Err(Refused("invalid out-of-office state"));
        }
        if !["None", "Known", "All"].contains(&self.external_audience.as_str()) {
            return Err(Refused("invalid audience"));
        }
        if self.internal_reply.len() > MAX_REPLY || self.external_reply.len() > MAX_REPLY {
            return Err(Refused("The automatic reply is too long."));
        }
        Ok(self)
    }

    pub fn active(&self, at: i64) -> bool {
        match self.state.as_str() {
            "Enabled" => true,
            "Scheduled" => self.start.is_none_or(|s| at >= s) && self.end.is_none_or(|e| at < e),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Folder {
    pub id: i64,
    pub user_id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    pub class: FolderClass,
    pub role: Option<String>,
    pub modseq: i64,
    pub deleted: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Recipients {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<Person>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<Person>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bcc: Vec<Person>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reply_to: Vec<Person>,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub id: i64,
    pub user_id: i64,
    pub folder_id: i64,
    pub kind: ItemKind,
    pub uid: Option<String>,
    pub modseq: i64,
    pub created_modseq: i64,
    pub received: i64,
    pub size: i64,
    pub flags: i64,
    pub categories: Vec<String>,
    pub subject: String,
    pub sender: Option<Person>,
    pub recipients: Recipients,
    pub preview: String,
    pub has_attachments: bool,
    pub importance: model::Importance,
    pub message_id: Option<String>,
    pub message_class: String,
    /// JSON of the calendar/contact/task/note item.
    pub data: Option<String>,
    /// Parent message-id (`In-Reply-To`) for conversation threading.
    pub in_reply_to: Option<String>,
    /// Space-joined `References` message-ids for conversation threading.
    pub references: Option<String>,
    /// Monotonic per-mailbox IMAP UID (mail items only).
    pub imap_uid: Option<i64>,
}

/// One condition of an inbox rule: a case-insensitive substring match against
/// a header field (`from`, `to` or `subject`).
#[derive(Clone, Serialize, Deserialize)]
pub struct RuleCondition {
    pub field: String,
    pub value: String,
}

/// One action an inbox rule performs: move, mark read, categorize or delete.
#[derive(Clone, Serialize, Deserialize)]
pub struct RuleAction {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub folder: Option<i64>,
    #[serde(default)]
    pub category: Option<String>,
}

/// An inbox rule, applied to messages as they are delivered.
#[derive(Clone, Serialize, Deserialize)]
pub struct Rule {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    /// true: all conditions must match; false: any one is enough.
    pub match_all: bool,
    /// Stop evaluating further rules once this one matches.
    pub stop: bool,
    pub conditions: Vec<RuleCondition>,
    pub actions: Vec<RuleAction>,
}

impl Item {
    #[cfg(test)]
    pub fn is_read(&self) -> bool {
        self.flags & model::flags::READ != 0
    }

    pub fn event(&self) -> Option<model::Event> {
        self.data.as_deref().and_then(|d| serde_json::from_str(d).ok())
    }

    pub fn contact(&self) -> Option<model::Contact> {
        self.data.as_deref().and_then(|d| serde_json::from_str(d).ok())
    }

    pub fn task(&self) -> Option<model::Task> {
        self.data.as_deref().and_then(|d| serde_json::from_str(d).ok())
    }

    pub fn note(&self) -> Option<model::Note> {
        self.data.as_deref().and_then(|d| serde_json::from_str(d).ok())
    }
}

/// A message with the `Message-ID` `?1`, found through the index `items_message`.
const SAME_MESSAGE: &str = "SUBSTR(i.message_id, 1, 250) = SUBSTR(?1, 1, 250) AND i.message_id = ?1";

const ITEM_COLUMNS: &str = "id, user_id, folder_id, kind, uid, modseq, created_modseq, received, size, flags, categories, subject, sender, recipients, preview, has_attachments, importance, message_id, message_class, data, in_reply_to, refs, imap_uid";

/// What the conditions of inbox rules look at in a delivered item.
struct RuleText {
    from: String,
    to: String,
    subject: String,
}

impl RuleText {
    fn of(item: &Item) -> RuleText {
        let people = |list: &mut dyn Iterator<Item = &Person>| list.map(|p| format!("{} {}", p.name, p.email)).collect::<Vec<_>>().join(" ").to_lowercase();
        RuleText {
            from: people(&mut item.sender.iter()),
            to: people(&mut item.recipients.to.iter().chain(&item.recipients.cc)),
            subject: item.subject.to_lowercase(),
        }
    }

    /// Whether the conditions of a rule hold for it.
    fn matches(&self, rule: &Rule) -> bool {
        let hit = |c: &RuleCondition| {
            let text = match c.field.as_str() {
                "from" => &self.from,
                "to" => &self.to,
                "subject" => &self.subject,
                _ => return false,
            };
            !c.value.trim().is_empty() && text.contains(&c.value.to_lowercase())
        };
        if rule.match_all { rule.conditions.iter().all(hit) } else { rule.conditions.iter().any(hit) }
    }
}

/// The item columns for a list, of the table named `i`. The calendar text of
/// a meeting message stays out, since it can be long and a list is loaded as
/// a whole; `Store::meeting_text` gets it for the message that needs it.
pub(crate) fn list_columns() -> String {
    let column = |c: &str| if c == "data" { "CASE WHEN i.kind = 'mail' THEN NULL ELSE i.data END".to_string() } else { format!("i.{c}") };
    ITEM_COLUMNS.split(", ").map(column).collect::<Vec<_>>().join(", ")
}

pub(crate) fn item_row(r: &Row) -> Result<Item> {
    item_from_row(r)
}

fn item_from_row(r: &Row) -> Result<Item> {
    let kind: String = r.get(3)?;
    let categories: String = r.get(10)?;
    let sender: Option<String> = r.get(12)?;
    let recipients: String = r.get(13)?;
    let importance: String = r.get(16)?;
    Ok(Item {
        id: r.get(0)?,
        user_id: r.get(1)?,
        folder_id: r.get(2)?,
        kind: ItemKind::parse(&kind).unwrap_or(ItemKind::Mail),
        uid: r.get(4)?,
        modseq: r.get(5)?,
        created_modseq: r.get(6)?,
        received: r.get(7)?,
        size: r.get(8)?,
        flags: r.get(9)?,
        categories: serde_json::from_str(&categories).unwrap_or_default(),
        subject: r.get(11)?,
        sender: sender.and_then(|s| serde_json::from_str(&s).ok()),
        recipients: serde_json::from_str(&recipients).unwrap_or_default(),
        preview: r.get(14)?,
        has_attachments: r.get::<_, i64>(15)? != 0,
        importance: match importance.as_str() {
            "high" => model::Importance::High,
            "low" => model::Importance::Low,
            _ => model::Importance::Normal,
        },
        message_id: r.get(17)?,
        message_class: r.get(18)?,
        data: r.get(19)?,
        in_reply_to: r.get(20)?,
        references: r.get(21)?,
        imap_uid: r.get(22)?,
    })
}

fn folder_from_row(r: &Row) -> Result<Folder> {
    let class: String = r.get(4)?;
    Ok(Folder {
        id: r.get(0)?,
        user_id: r.get(1)?,
        parent_id: r.get(2)?,
        name: r.get(3)?,
        class: FolderClass::parse(&class).unwrap_or(FolderClass::Mail),
        role: r.get(5)?,
        modseq: r.get(6)?,
        deleted: r.get::<_, i64>(7)? != 0,
    })
}

/// Folders of a mailbox, and levels of them inside each other. Whatever
/// lists folders goes through all of them and from each one to the top.
pub const MAX_FOLDERS: usize = 10_000;
pub const MAX_FOLDER_DEPTH: usize = 50;
const MAX_FOLDER_NAME: usize = 255;

/// Why a folder can't be made, renamed or moved as someone asked. The
/// protocols each have their own answer for some of these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderRefused {
    NoName,
    LongName,
    Taken(String),
    NoParent,
    IntoItself,
    TooDeep,
    TooMany,
}

impl std::fmt::Display for FolderRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoName => write!(f, "folder name is empty"),
            Self::LongName => write!(f, "a folder name can have at most {MAX_FOLDER_NAME} characters"),
            Self::Taken(name) => write!(f, "a folder named {name} already exists"),
            Self::NoParent => write!(f, "parent folder not found"),
            Self::IntoItself => write!(f, "a folder can't be moved into itself"),
            Self::TooDeep => write!(f, "folders can be at most {MAX_FOLDER_DEPTH} levels deep"),
            Self::TooMany => write!(f, "a mailbox can have at most {MAX_FOLDERS} folders"),
        }
    }
}

impl std::error::Error for FolderRefused {}

/// The name a folder gets when someone asks for `name`.
fn folder_name(name: &str) -> Result<String> {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).collect();
    if name.is_empty() {
        bail!(FolderRefused::NoName);
    }
    if name.chars().count() > MAX_FOLDER_NAME {
        bail!(FolderRefused::LongName);
    }
    Ok(name)
}

/// The start of a title, for the folder that shows what has it (there is
/// room for a number behind it).
pub fn as_folder_name(title: &str) -> String {
    title.trim().chars().filter(|c| !c.is_control()).take(MAX_FOLDER_NAME - 10).collect()
}

const FOLDER_COLUMNS: &str = "id, user_id, parent_id, name, class, role, modseq, deleted";

fn user_from_row(r: &Row) -> Result<User> {
    Ok(User {
        id: r.get(0)?,
        email: r.get(1)?,
        name: r.get(2)?,
        password: r.get(3)?,
        is_admin: r.get::<_, i64>(4)? != 0,
        enabled: r.get::<_, i64>(5)? != 0,
        quota: r.get(6)?,
        kind: r.get(7)?,
        created: r.get(8)?,
        mailbox: r.get::<_, i64>(9)? != 0,
        hidden: r.get::<_, i64>(10)? != 0,
    })
}

const USER_COLUMNS: &str = "id, email, name, password, is_admin, enabled, quota, kind, created, mailbox, hidden";

/// The point a sync key stands for; one from before there were two numbers
/// has only the first.
fn point_from(r: &Row, at: usize) -> Result<SyncPoint> {
    let (changed, added): (i64, i64) = (r.get(at)?, r.get(at + 1)?);
    Ok(SyncPoint { changed, added: if added < 0 { changed } else { added } })
}

/// How far a client's copy of a folder goes: it has what came into the
/// folder up to the change number `added`, the way it was at `changed`. The
/// two differ while a client fetches a folder in portions: a message that
/// was read long after it had come is still a new one for it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncPoint {
    pub changed: i64,
    pub added: i64,
}

impl SyncPoint {
    /// Of a client that knows everything up to this change.
    pub fn at(modseq: i64) -> SyncPoint {
        SyncPoint { changed: modseq, added: modseq }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Add,
    Update,
    Delete,
}

/// A change in a folder. The item itself is loaded with
/// [`Store::items_by_number`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub kind: ChangeKind,
    pub item_id: i64,
    /// How much there is to load, in bytes.
    pub size: i64,
    /// How far a client is that was told this one and those before it.
    pub then: SyncPoint,
}

/// Some of the changes in a folder, in the order to tell them.
#[derive(Debug, Clone)]
pub struct Changes {
    pub list: Vec<Change>,
    /// How far a client is that was told all of them.
    pub then: SyncPoint,
    /// There are others after them.
    pub more: bool,
}

impl Changes {
    /// What to load for them, for [`Store::items_by_number`].
    pub fn to_load(&self) -> Vec<(i64, i64)> {
        self.list.iter().filter(|c| c.kind != ChangeKind::Delete).map(|c| (c.item_id, c.size)).collect()
    }
}

/// Which changes a client wants to hear of.
#[derive(Debug, Clone, Copy, Default)]
pub struct Interest<'a> {
    /// Not of those it made itself.
    pub not_by: Option<&'a str>,
    /// Not of new mail from before this time, or events that were over by then.
    pub since: Option<i64>,
}

/// Some of the changes in all folders of a mailbox.
#[derive(Debug)]
pub struct MailboxChanges {
    /// The number of each and what it was, in the order they happened.
    pub list: Vec<(i64, Change)>,
    /// There are no others up to this number.
    pub upto: i64,
    /// The number of the newest change.
    pub current: i64,
}

/// Where to find the changes a client at some point doesn't know, each with
/// what comes after `SELECT … FROM`: items it has that were changed, items
/// that were deleted, and new ones.
struct ChangeQueries {
    old: String,
    gone: String,
    new: String,
    writer: Vec<crate::db::Val>,
}

/// What is read of a change: its number, the item, and how much there is to
/// load of that, in bytes.
type Numbered = (i64, i64, i64);

/// The columns with that for each of the queries.
const OF_OLD: [&str; 3] = ["modseq", "id", LIST_SIZE];
const OF_GONE: [&str; 3] = ["modseq", "item_id", "0"];
const OF_NEW: [&str; 3] = ["created_modseq", "id", LIST_SIZE];

impl ChangeQueries {
    fn new(folder_id: i64, from: SyncPoint, upto: i64, of: Interest) -> ChangeQueries {
        // Without the filter when there is nothing to leave out. (A sentinel
        // can't be used: PostgreSQL rejects NUL in text, and the empty string
        // is a real writer.)
        let by = if of.not_by.is_some() { " AND writer != ?1" } else { "" };
        let SyncPoint { changed, added } = from;
        let since = of.since.map(|t| format!(" AND (kind = 'mail' AND received >= {t} OR kind = 'event' AND (range_end IS NULL OR range_end >= {t}) OR kind NOT IN ('mail', 'event'))")).unwrap_or_default();
        ChangeQueries {
            old: format!("items WHERE folder_id = {folder_id} AND modseq > {changed} AND modseq <= {upto} AND created_modseq <= {added}{by}"),
            // Not of an item that is back.
            gone: format!("tombstones t WHERE folder_id = {folder_id} AND modseq > {changed} AND modseq <= {upto}{by} AND NOT EXISTS (SELECT 1 FROM items i WHERE i.id = t.item_id AND i.folder_id = t.folder_id)"),
            new: format!("items WHERE folder_id = {folder_id} AND created_modseq > {added} AND created_modseq <= {upto}{by}{since}"),
            writer: of.not_by.map(Into::into).into_iter().collect(),
        }
    }

    /// The first `most` rows in the order of the change number, and the
    /// number up to which there are no others. Those with the same number
    /// stay together, so there can be more of them.
    fn first(&self, db: &Db, from: &str, [key, item, size]: [&str; 3], most: usize, upto: i64) -> Result<(Vec<Numbered>, i64)> {
        let read = |r: &Row| Ok((r.get(0)?, r.get(1)?, r.get(2)?));
        let mut rows: Vec<Numbered> = db.query_all(&format!("SELECT {key}, {item}, {size} FROM {from} ORDER BY {key} LIMIT {}", most + 1), self.writer.clone(), read)?;
        let Some(last) = rows.get(most).map(|r| r.0) else { return Ok((rows, upto)) };
        rows.retain(|r| r.0 < last);
        if rows.is_empty() {
            return Ok((db.query_all(&format!("SELECT {key}, {item}, {size} FROM {from} AND {key} = {last}"), self.writer.clone(), read)?, last));
        }
        Ok((rows, last - 1))
    }
}

/// What of an item is loaded for a list, in bytes (see [`list_columns`]).
const LIST_SIZE: &str = "octet_length(recipients) + CASE WHEN kind = 'mail' THEN 0 ELSE COALESCE(octet_length(data), 0) END";

/// Changes of the folder hierarchy since some modseq.
#[derive(Debug, Clone, Default)]
pub struct HierarchyChanges {
    pub added: Vec<Folder>,
    pub updated: Vec<Folder>,
    pub deleted: Vec<Folder>,
    pub modseq: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Notice {
    pub user_id: i64,
    pub folder_id: i64,
}

#[derive(Debug, Clone)]
pub struct QueuedMessage {
    pub id: i64,
    pub sender: String,
    pub recipients: Vec<String>,
    pub mime: Vec<u8>,
    pub attempts: i64,
    pub next_attempt: i64,
    pub created: i64,
    pub last_error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Device {
    pub user_id: i64,
    pub device_id: String,
    pub device_type: String,
    pub user_agent: String,
    pub info: serde_json::Value,
    pub policy_key: i64,
    pub blocked: bool,
    pub first_seen: i64,
    pub last_seen: i64,
    /// Where it last came from and the ActiveSync version it speaks.
    pub ip: String,
    pub protocol: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DkimKey {
    pub domain: String,
    pub selector: String,
    /// Sealed, see [`crate::secrets`].
    #[serde(skip)]
    pub private_key: String,
    pub public_key: String,
}

/// Fields of a new mail item.
pub struct NewMail<'a> {
    pub user_id: i64,
    pub folder_id: i64,
    pub mime: &'a [u8],
    pub flags: i64,
    pub received: i64,
    pub writer: &'a str,
}

#[derive(Clone)]
pub struct Store {
    /// The connection everything that writes goes through, one at a time.
    conn: Arc<Mutex<Db>>,
    /// Read-only connections (SQLite in WAL mode, or PostgreSQL): reads run
    /// on them in parallel, on as many threads as ask, instead of queueing
    /// behind the writer.
    readers: Arc<Readers>,
    notify: broadcast::Sender<Notice>,
    pub(crate) sums: Arc<crate::drive_view::Kept>,
    /// Where on this machine the database is (see [`Store::room_for`]).
    disk: Arc<std::sync::OnceLock<std::path::PathBuf>>,
    /// Answers of revocation lists (see [`Store::smime_crl_says`]).
    pub(crate) looked: Arc<Mutex<crate::smime::Looked>>,
    /// Who has news in their conversations.
    pub(crate) news: Arc<crate::chat::News>,
    rights: Arc<watch::Sender<u64>>,
    pub(crate) secrets: Arc<crate::secrets::Secrets>,
}

#[derive(Default)]
struct Readers {
    pool: Vec<Mutex<Db>>,
    next: std::sync::atomic::AtomicUsize,
    /// A test database's file, removed when the last clone of the store goes.
    #[cfg(test)]
    temp: Option<std::path::PathBuf>,
}

#[cfg(test)]
impl Drop for Readers {
    fn drop(&mut self) {
        if let Some(p) = &self.temp {
            for ext in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{ext}", p.display()));
            }
        }
    }
}

/// A connection as soon as it is free. While someone else has it, the other
/// tasks of this thread go on elsewhere (see `pg::answer` in db.rs): a long
/// transaction would otherwise stop everything that has nothing to do with it.
fn wait_for(conn: &Mutex<Db>) -> MutexGuard<'_, Db> {
    match conn.try_lock() {
        Ok(g) => g,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => crate::blocking(|| conn.lock().unwrap_or_else(|e| e.into_inner())),
    }
}

/// The connection everything that writes goes through, see [`Store::db`].
pub(crate) struct Writer<'a> {
    db: MutexGuard<'a, Db>,
    rights: &'a watch::Sender<u64>,
}

impl std::ops::Deref for Writer<'_> {
    type Target = Db;
    fn deref(&self) -> &Db {
        &self.db
    }
}

impl std::ops::DerefMut for Writer<'_> {
    fn deref_mut(&mut self) -> &mut Db {
        &mut self.db
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        // By now it is committed.
        if self.db.changed_rights() {
            tell(self.rights);
        }
    }
}

fn tell(rights: &watch::Sender<u64>) {
    rights.send_modify(|n| *n = n.wrapping_add(1));
}

/// The tables of [`SCHEMA`] with their column definitions, in order.
fn schema_tables(schema: &str) -> Vec<(&str, Vec<&str>)> {
    let mut tables = Vec::new();
    for stmt in schema.split(';') {
        // Skip `--` comment lines in front of the statement.
        let mut stmt = stmt.trim();
        while stmt.starts_with("--") {
            stmt = stmt.split_once('\n').map_or("", |(_, r)| r).trim();
        }
        let Some(rest) = stmt.strip_prefix("CREATE TABLE IF NOT EXISTS ") else { continue };
        let (Some(open), Some(close)) = (rest.find('('), rest.rfind(')')) else { continue };
        let name = rest[..open].trim();
        let body = &rest[open + 1..close];
        // Split at commas outside parentheses and quotes.
        let (mut depth, mut quoted, mut start, mut parts) = (0, false, 0, Vec::new());
        for (i, c) in body.char_indices() {
            match c {
                '\'' => quoted = !quoted,
                '(' if !quoted => depth += 1,
                ')' if !quoted => depth -= 1,
                ',' if !quoted && depth == 0 => {
                    parts.push(body[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
        parts.push(body[start..].trim());
        let columns = parts
            .into_iter()
            .filter(|p| !p.is_empty())
            .filter(|p| !["PRIMARY KEY", "UNIQUE", "FOREIGN KEY", "CHECK", "CONSTRAINT"].iter().any(|k| p.to_ascii_uppercase().starts_with(k)))
            .collect();
        tables.push((name, columns));
    }
    tables
}

/// Where the ids of rows deleted by earlier releases may still be named
/// (table, where, column), see [`Db::keep_ids`].
const STILL_NAMED: &[(&str, &str, &str)] = &[
    ("users", "chat_messages", "user_id"),
    ("users", "chat_scheduled", "user_id"),
    ("users", "chat_saved", "user_id"),
    ("users", "chat_reactions", "user_id"),
    ("users", "chat_poll_votes", "user_id"),
    ("users", "chat_push", "user_id"),
    ("users", "chats", "created_by"),
    ("users", "presence", "user_id"),
    ("users", "junk_senders", "user_id"),
    ("users", "user_profiles", "manager_id"),
    ("users", "activity", "actor_id"),
    ("users", "collab_ops", "user_id"),
    ("users", "collab_snapshots", "user_id"),
    ("users", "drive_items", "created_by"),
    ("users", "drive_items", "updated_by"),
    ("users", "drive_links", "created_by"),
    ("users", "library_links", "created_by"),
    ("users", "sites", "created_by"),
    ("users", "site_templates", "created_by"),
    ("users", "site_list_comments", "author_id"),
    ("users", "plans", "created_by"),
    ("users", "plan_tasks", "created_by"),
    ("users", "plan_templates", "created_by"),
    ("users", "notebooks", "created_by"),
    ("users", "notebook_pages", "created_by"),
    ("users", "page_templates", "owner_id"),
    ("chats", "meeting_rooms", "chat_id"),
    ("chats", "chat_notes", "chat_id"),
    ("drive_items", "office_sessions", "item_id"),
    ("drive_items", "drive_text", "item_id"),
    ("drive_items", "item_labels", "item_id"),
    ("collab_docs", "office_sessions", "doc_id"),
    ("collab_docs", "notebook_pages", "doc_id"),
    ("fed_contacts", "fed_messages", "contact_id"),
    ("fed_contacts", "chat_messages", "-user_id"),
];

/// The columns a table has in the database (none when it doesn't exist yet).
fn table_columns(db: &Db, table: &str) -> Result<Vec<String>> {
    let sql = match db.backend() {
        Backend::Sqlite => "SELECT name FROM pragma_table_info(?1)",
        Backend::Postgres => "SELECT column_name::text FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = ?1",
    };
    db.query_all(sql, [table], |r| r.get::<_, String>(0)).map(|v| v.into_iter().map(|c| c.to_ascii_lowercase()).collect())
}

/// How to add a column of the schema to an existing table: SQLite can't add
/// key columns, and a new NOT NULL column needs a default for the rows there.
fn added_column(def: &str, backend: Backend) -> Option<String> {
    let upper = def.to_ascii_uppercase();
    if upper.contains("PRIMARY KEY") || upper.contains("UNIQUE") {
        return None;
    }
    if !upper.contains("NOT NULL") || upper.contains("DEFAULT") {
        return Some(def.to_string());
    }
    if upper.contains("REFERENCES") {
        // A reference can't have a made-up default: rows there get NULL.
        return Some(def.replacen("NOT NULL", "", 1).replace("  ", " "));
    }
    let ty = upper.split_whitespace().nth(1).unwrap_or("");
    let default = match ty {
        "INTEGER" | "REAL" => "0",
        "TEXT" => "''",
        "BLOB" if backend == Backend::Sqlite => "x''",
        "BLOB" => "''",
        _ => return None,
    };
    Some(format!("{def} DEFAULT {default}"))
}

/// Bring tables made by an earlier release up to [`SCHEMA`]: columns added
/// since then are added to the existing table. New tables and indexes come
/// from `SCHEMA` itself; changes beyond added columns need a step of their
/// own keyed to `meta.schema_version`.
fn add_missing_columns(db: &mut Db) -> Result<()> {
    for (table, columns) in schema_tables(SCHEMA) {
        let have = table_columns(db, table)?;
        if have.is_empty() {
            continue;
        }
        for def in columns {
            let name = def.split_whitespace().next().unwrap_or("").trim_matches('"').to_ascii_lowercase();
            if have.contains(&name) {
                continue;
            }
            let Some(add) = added_column(def, db.backend()) else {
                anyhow::bail!("table {table} lacks column {name}, which can't be added to an existing table");
            };
            tracing::info!(%table, column = %name, "adding column to the database");
            db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {add}"))?;
        }
    }
    Ok(())
}

/// How many read connections a store opens: one per core, 3 to 8.
pub(crate) fn reader_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(3, 8)
}

impl Store {
    /// Open the embedded SQLite database at `path` (the default backend).
    pub fn open(path: &Path) -> Result<Store> {
        let db = Db::open_sqlite(path).with_context(|| format!("open database {}", path.display()))?;
        let mut store = Self::init(db)?;
        let pool = (0..reader_count()).map(|_| Db::open_sqlite_reader(path).map(Mutex::new)).collect::<Result<Vec<_>>>().context("open read connections")?;
        store.readers = Arc::new(Readers {
            pool,
            next: Default::default(),
            #[cfg(test)]
            temp: None,
        });
        Ok(store)
    }

    /// Connect to a PostgreSQL server with the given libpq connection string.
    pub fn connect_postgres(url: &str) -> Result<Store> {
        let db = Db::connect_postgres(url).context("connect PostgreSQL")?;
        let mut store = Self::init(db)?;
        let pool = (0..reader_count()).map(|_| Db::connect_postgres_reader(url).map(Mutex::new)).collect::<Result<Vec<_>>>().context("open PostgreSQL read connections")?;
        store.readers = Arc::new(Readers {
            pool,
            next: Default::default(),
            #[cfg(test)]
            temp: None,
        });
        Ok(store)
    }

    /// A fresh database for a test: a temporary file, so that it has read
    /// connections like a real one (and a write through one of them fails).
    #[cfg(test)]
    pub fn open_memory() -> Result<Store> {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // ONDURA_TEST_PG_ALL (a libpq connection string to a throwaway
        // database): every test runs on PostgreSQL instead, in a schema of
        // its own, so the whole suite checks the SQL of both backends.
        if let Ok(base) = std::env::var("ONDURA_TEST_PG_ALL") {
            let schema = format!("t{}_{n}", std::process::id());
            // Through a worker thread like the store's: tokio tests can't block here.
            Db::connect_postgres(&base)?.execute_batch(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}"))?;
            let store = Self::connect_postgres(&format!("{base} options='-c search_path={schema}'"))?;
            store.secrets_of_test();
            return Ok(store);
        }
        let path = std::env::temp_dir().join(format!("ondura-test-{}-{n}.db", std::process::id()));
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
        let mut store = Self::open(&path)?;
        Arc::get_mut(&mut store.readers).expect("new store").temp = Some(path);
        store.secrets_of_test();
        Ok(store)
    }

    fn init(mut db: Db) -> Result<Store> {
        if db.backend() == Backend::Postgres {
            // "relation already exists, skipping" on every start is noise.
            db.execute_batch("SET client_min_messages = warning")?;
        }
        add_missing_columns(&mut db).context("upgrade the database schema")?;
        db.execute_batch(SCHEMA)?;
        let numbered: Vec<&str> = schema_tables(SCHEMA).into_iter().filter(|(_, c)| c.iter().any(|c| c.starts_with("id INTEGER PRIMARY KEY"))).map(|(t, _)| t).collect();
        db.keep_ids(&numbered, STILL_NAMED).context("number new rows")?;
        // Schema version of this release, so later releases know what to upgrade.
        db.execute_batch(&format!(
            "INSERT INTO meta (key, value) VALUES ('schema_version', '{SCHEMA_VERSION}') ON CONFLICT (key) DO NOTHING"
        ))?;
        let (notify, _) = broadcast::channel(1024);
        let store = Store { conn: Arc::new(Mutex::new(db)), readers: Arc::default(), notify, sums: Arc::default(), disk: Arc::default(), looked: Arc::default(), news: Arc::default(), rights: Arc::default(), secrets: Arc::default() };
        // App passwords on their way to an app were kept readable here up to
        // 1.1.100; now they are only in memory (see `login_flows`).
        store.db().execute_batch("DROP TABLE IF EXISTS login_flows")?;
        // Releases up to 1.1.102 could have a phone wipe itself. The server
        // deletes nothing on devices any more: one that was to do so, or has
        // done it, is blocked instead.
        store.db().execute_batch("UPDATE devices SET blocked = 1, wipe = 0 WHERE wipe <> 0")?;
        // Session tokens and app passwords from before they were kept hashed.
        store.hash_kept_tokens().context("hash stored session tokens and app passwords")?;
        // Data from before managers were linked by account: link them now.
        store.link_managers().context("link managers to their accounts")?;
        store.mark_old_push_subscriptions().context("mark older push subscriptions")?;
        store.take_over_booking_teams().context("take over the teams of booking pages")?;
        Ok(store)
    }

    /// Releases up to 1.0.112 kept session tokens and app passwords as they
    /// are: replace each by its hash. The values people hold stay valid.
    fn hash_kept_tokens(&self) -> Result<()> {
        for table in ["sessions", "app_passwords"] {
            let plain: Vec<String> = self.db().query_all(&format!("SELECT token FROM {table} WHERE token NOT LIKE 'h:%'"), params![], |r| r.get(0))?;
            if plain.is_empty() {
                continue;
            }
            tracing::info!(%table, count = plain.len(), "hashing stored tokens");
            for t in plain {
                self.db().execute(&format!("UPDATE {table} SET token = ?1 WHERE token = ?2"), params![kept_token(&t), t])?;
            }
        }
        Ok(())
    }

    pub(crate) fn db(&self) -> Writer<'_> {
        Writer { db: wait_for(&self.conn), rights: &self.rights }
    }

    /// Tells whenever somebody may have lost a right: to the open connections
    /// that rest on one, which look again then.
    pub fn rights(&self) -> watch::Receiver<u64> {
        self.rights.subscribe()
    }

    /// Rights that aren't in the database changed (it tells of its own).
    pub fn rights_changed(&self) {
        tell(&self.rights);
    }

    /// A connection for reading only: a free read connection, else the next
    /// one in turn (the main connection where there are none).
    pub(crate) fn db_read(&self) -> MutexGuard<'_, Db> {
        let pool = &self.readers.pool;
        if pool.is_empty() {
            return wait_for(&self.conn);
        }
        let start = self.readers.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for i in 0..pool.len() {
            if let Ok(g) = pool[(start + i) % pool.len()].try_lock() {
                return g;
            }
        }
        wait_for(&pool[start % pool.len()])
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Notice> {
        self.notify.subscribe()
    }

    /// How many wait for news at the moment.
    #[cfg(test)]
    pub fn listeners(&self) -> usize {
        self.notify.receiver_count()
    }

    /// Says in which directory the database keeps its files.
    pub fn is_in(&self, dir: std::path::PathBuf) {
        let _ = self.disk.set(dir);
    }

    /// Refuses mail there is no room for. On a full disk the database can't
    /// write a thing, PostgreSQL even stops, and then nobody gets in to
    /// delete something.
    pub fn room_for(&self, size: usize) -> Result<()> {
        self.disk.get().map_or(Ok(()), |dir| Ok(crate::filestore::room_for_mail(dir, size as u64)?))
    }

    pub(crate) fn notify(&self, user_id: i64, folder_id: i64) {
        let _ = self.notify.send(Notice { user_id, folder_id });
    }

    fn next_modseq(tx: &crate::db::Tx<'_>, user_id: i64) -> Result<i64> {
        tx.query_row("UPDATE users SET modseq = modseq + 1 WHERE id = ?1 RETURNING modseq", [user_id], |r| r.get(0))
    }

    /// Gives a message that comes into a mailbox its IMAP UID. The last one
    /// given out is kept with the user: the highest there is and one more
    /// would be given out again after the newest message was deleted, and
    /// mail programs show what they have for a UID they know, not the new
    /// message.
    fn number_for_imap(tx: &crate::db::Tx<'_>, user_id: i64, id: i64) -> Result<()> {
        let uid: i64 = tx.query_row(
            "UPDATE users SET last_imap_uid = 1 + (SELECT CASE WHEN COALESCE(MAX(i.imap_uid), 0) > users.last_imap_uid THEN MAX(i.imap_uid) ELSE users.last_imap_uid END FROM items i WHERE i.user_id = users.id) \
             WHERE id = ?1 RETURNING last_imap_uid",
            [user_id],
            |r| r.get(0),
        )?;
        tx.execute("UPDATE items SET imap_uid = ?1 WHERE id = ?2", [uid, id])?;
        Ok(())
    }

    pub fn current_modseq(&self, user_id: i64) -> Result<i64> {
        self.db_read().query_row("SELECT modseq FROM users WHERE id = ?1", [user_id], |r| r.get(0))
    }



    pub fn audit(&self, actor: &str, action: &str, detail: &str) {
        // (Names that people choose are in it, and some have no limit.)
        let detail: String = detail.chars().take(2000).collect();
        let _ = self.db().execute("INSERT INTO audit (time, actor, action, detail) VALUES (?1, ?2, ?3, ?4)", params![now(), actor, action, detail]);
    }


    // ------------------------------------------------------------ domains

    pub fn add_domain(&self, name: &str) -> Result<()> {
        let name = normalize_domain(name)?;
        self.db().execute("INSERT INTO domains (name, created) VALUES (?1, ?2) ON CONFLICT (name) DO NOTHING", params![name, now()])?;
        Ok(())
    }

    pub fn remove_domain(&self, name: &str) -> Result<()> {
        let name = name.trim().to_ascii_lowercase();
        let users: i64 = self.db().query_row("SELECT COUNT(*) FROM users WHERE email LIKE ?1", [format!("%@{name}")], |r| r.get(0))?;
        if users > 0 {
            bail!("domain {name} still has {users} mailbox(es)");
        }
        let db = self.db();
        db.execute("DELETE FROM aliases WHERE address LIKE ?1", [format!("%@{name}")])?;
        db.execute("DELETE FROM domains WHERE name = ?1", [name])?;
        Ok(())
    }

    pub fn domains(&self) -> Result<Vec<String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT name FROM domains ORDER BY name")?;
        let rows = st.query_map(params![], |r| r.get(0))?;
        Ok(rows)
    }

    /// Whether the server takes the mail for a domain. An error when it can't
    /// be told: mail for the domain would be refused for good otherwise, as
    /// mail for somebody else.
    pub fn is_local_domain(&self, domain: &str) -> Result<bool> {
        Ok(self.db_read().query_row("SELECT 1 FROM domains WHERE name = ?1", [domain.trim().trim_end_matches('.').to_ascii_lowercase()], |_| Ok(())).optional()?.is_some())
    }

    /// The server's domains, to look up many addresses in.
    pub fn local_domains(&self) -> Result<LocalDomains> {
        Ok(LocalDomains(self.domains()?.into_iter().collect()))
    }

    // -------------------------------------------------------------- users

    /// Create a mailbox with its default folders.
    pub fn create_user(&self, email: &str, name: &str, password: &str, kind: &str) -> Result<User> {
        let email = normalize_address(email)?;
        let domain = email.rsplit_once('@').map(|(_, d)| d.to_string()).unwrap_or_default();
        if !self.is_local_domain(&domain)? {
            bail!("domain {domain} is not managed by this server (add it first)");
        }
        if self.resolve_address(&email)?.is_some_and(|(_, exact)| exact) {
            bail!("{email} is already in use");
        }
        if self.group_by_address(&email)?.is_some() {
            bail!("{email} is the address of a group");
        }
        let hash = crate::auth::hash_password(password)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        let id: i64 = tx.query_row(
            "INSERT INTO users (email, name, password, kind, created) VALUES (?1, ?2, ?3, ?4, ?5) RETURNING id",
            params![email, shown_name(name), hash, kind, now()],
            |r| r.get(0),
        )?;
        let modseq = Self::next_modseq(&tx, id)?;
        let root: i64 = tx.query_row(
            "INSERT INTO folders (user_id, parent_id, name, class, role, modseq, created_modseq) VALUES (?1, NULL, 'Root', 'root', 'msgfolderroot', ?2, ?2) RETURNING id",
            params![id, modseq],
            |r| r.get(0),
        )?;
        for (role, class, name) in DEFAULT_FOLDERS {
            tx.execute(
                "INSERT INTO folders (user_id, parent_id, name, class, role, modseq, created_modseq) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![id, root, name, class.as_str(), role, modseq],
            )?;
        }
        tx.commit()?;
        drop(db);
        self.user(id)?.ok_or_else(|| anyhow!("user vanished"))
    }

    pub fn user(&self, id: i64) -> Result<Option<User>> {
        self.db_read().query_row(&format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1"), [id], user_from_row).optional()
    }

    pub fn user_by_email(&self, email: &str) -> Result<Option<User>> {
        let email = email.trim().to_ascii_lowercase();
        self.db_read().query_row(&format!("SELECT {USER_COLUMNS} FROM users WHERE email = ?1"), [email], user_from_row).optional()
    }

    /// The account an address belongs to: its primary address or one of its
    /// aliases. [`Store::resolve_address`] says where mail to an address
    /// goes; here a plus address or a catch-all alias, which take mail for
    /// addresses nobody has, name no account.
    pub fn user_of_address(&self, address: &str) -> Result<Option<User>> {
        if address.trim().trim_matches(['<', '>']).starts_with('@') {
            return Ok(None);
        }
        match self.resolve_address(address)? {
            Some((id, true)) => self.user(id),
            _ => Ok(None),
        }
    }

    /// Find the account for a sign-in name: one of its addresses (see
    /// [`Store::user_of_address`]), or a bare local part when it is
    /// unambiguous.
    pub fn user_for_login(&self, login: &str) -> Result<Option<User>> {
        let login = login.trim().to_ascii_lowercase();
        // DOMAIN\user style logins.
        let login = login.rsplit('\\').next().unwrap_or(&login).to_string();
        if login.contains('@') {
            return self.user_of_address(&login);
        }
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {USER_COLUMNS} FROM users WHERE email LIKE ?1 ESCAPE '\\'"))?;
        let found: Vec<User> = st.query_map([format!("{}@%", crate::db::like_literal(&login))], user_from_row)?;
        Ok(if found.len() == 1 { found.into_iter().next() } else { None })
    }

    /// The accounts a condition is true for.
    pub fn users_where(&self, condition: &str, params: impl IntoParams) -> Result<Vec<User>> {
        self.db_read().query_all(&format!("SELECT {USER_COLUMNS} FROM users WHERE {condition}"), params, user_from_row)
    }

    /// The address and the name shown of each of these accounts.
    pub fn names_of(&self, ids: &[i64]) -> Result<HashMap<i64, (String, String)>> {
        let mut names = HashMap::new();
        for some in ids.chunks(500) {
            names.extend(self.users_where(&format!("id IN ({})", sql_list(some)), params![])?.into_iter().map(|u| (u.id, (u.email.clone(), crate::activity::display_name(&u)))));
        }
        Ok(names)
    }

    pub fn users(&self) -> Result<Vec<User>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {USER_COLUMNS} FROM users ORDER BY email"))?;
        let rows = st.query_map(params![], user_from_row)?;
        Ok(rows)
    }

    pub fn set_password(&self, id: i64, password: &str) -> Result<()> {
        let hash = crate::auth::hash_password(password)?;
        self.db().execute("UPDATE users SET password = ?1 WHERE id = ?2", params![hash, id])?;
        crate::auth::forget(id);
        self.totp_unlock(id)
    }

    /// Turn an account's mailbox on or off. With it off the account keeps its
    /// identity and non-mail apps but no longer receives mail or signs in to the
    /// mail protocols.
    pub fn set_mailbox(&self, id: i64, on: bool) -> Result<()> {
        self.db().execute("UPDATE users SET mailbox = ?1 WHERE id = ?2", params![on as i64, id])?;
        crate::auth::forget(id);
        Ok(())
    }

    /// Hide an account from the address list, or show it again.
    pub fn set_hidden(&self, id: i64, hidden: bool) -> Result<()> {
        self.db().execute("UPDATE users SET hidden = ?1 WHERE id = ?2", params![hidden as i64, id])?;
        Ok(())
    }

    pub fn update_user(&self, id: i64, name: Option<&str>, quota: Option<i64>, is_admin: Option<bool>, enabled: Option<bool>) -> Result<()> {
        let db = self.db();
        if let Some(n) = name {
            db.execute("UPDATE users SET name = ?1 WHERE id = ?2", params![shown_name(n), id])?;
        }
        if let Some(q) = quota {
            db.execute("UPDATE users SET quota = ?1 WHERE id = ?2", params![q.max(0), id])?;
        }
        if let Some(a) = is_admin {
            db.execute("UPDATE users SET is_admin = ?1 WHERE id = ?2", params![a as i64, id])?;
        }
        if let Some(e) = enabled {
            db.execute("UPDATE users SET enabled = ?1 WHERE id = ?2", params![e as i64, id])?;
            crate::auth::forget(id);
        }
        drop(db);
        // Turned off, the account is signed out: turned on again, it doesn't
        // find whoever was signed in still there.
        if enabled == Some(false) {
            self.end_other_sessions(id, "")?;
        }
        Ok(())
    }

    /// Whether nobody could administer the server any more if this account
    /// were off. (Nobody switches off their own account in the Admin Center;
    /// a directory or an identity provider doesn't know that rule.)
    pub fn is_last_admin(&self, u: &User) -> Result<bool> {
        Ok(u.is_admin && u.enabled && self.db_read().query_row("SELECT 1 FROM users WHERE is_admin = 1 AND enabled = 1 AND id <> ?1 LIMIT 1", [u.id], |_| Ok(())).optional()?.is_none())
    }

    pub fn delete_user(&self, id: i64) -> Result<()> {
        if self.hold(id)?.is_some() {
            bail!("The mailbox is on litigation hold; end the hold before deleting it.");
        }
        self.hand_over(id)?;
        let mut db = self.db();
        let tx = db.transaction()?;
        // Off the lists it was on: whoever gets one of its addresses later
        // isn't on them.
        tx.execute("DELETE FROM mail_group_members WHERE address IN (SELECT email FROM users WHERE id = ?1) OR address IN (SELECT address FROM aliases WHERE user_id = ?1)", [id])?;
        for table in ["items", "folders", "tombstones", "devices", "sync_keys", "device_state", "aliases", "sessions"] {
            tx.execute(&format!("DELETE FROM {table} WHERE user_id = ?1"), [id])?;
        }
        tx.execute("DELETE FROM permissions WHERE owner_id = ?1 OR grantee_id = ?1", [id])?;
        tx.execute("DELETE FROM page_templates WHERE owner_id = ?1 AND notebook_id = 0", [id])?;
        tx.execute("DELETE FROM form_responses WHERE form_id IN (SELECT id FROM forms WHERE owner_id = ?1)", [id])?;
        tx.execute("DELETE FROM form_files WHERE form_id IN (SELECT id FROM forms WHERE owner_id = ?1)", [id])?;
        // A team group whose mailbox goes, goes too.
        tx.execute("DELETE FROM mail_group_members WHERE group_id IN (SELECT id FROM mail_groups WHERE mailbox_id = ?1)", [id])?;
        tx.execute("DELETE FROM mail_groups WHERE mailbox_id = ?1 AND kind = 'team'", [id])?;
        tx.execute("DELETE FROM quarantine WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM quarantine_notices WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM scim_links WHERE kind IN ('user', 'ended') AND local_id = ?1", [id])?;
        tx.execute("DELETE FROM ldap_links WHERE kind = 'user' AND local_id = ?1", [id])?;
        tx.execute("DELETE FROM signin_rules WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM mdn_answered WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM mail_receipts WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM forms WHERE owner_id = ?1", [id])?;
        tx.execute("DELETE FROM bookings WHERE owner_id = ?1", [id])?;
        tx.execute("DELETE FROM passkeys WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM online_archives WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM online_archive_folders WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM held_items WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM booking_staff WHERE user_id = ?1 OR page_id IN (SELECT id FROM booking_pages WHERE owner_id = ?1)", [id])?;
        tx.execute("DELETE FROM booking_pages WHERE owner_id = ?1", [id])?;
        // What they wrote stays with the others in the conversation; what was
        // only for them, or still to be sent for them, goes.
        for table in ["chat_members", "chat_scheduled", "chat_saved", "chat_push", "presence", "junk_senders"] {
            tx.execute(&format!("DELETE FROM {table} WHERE user_id = ?1"), [id])?;
        }
        // People from other servers in their one-to-one chats.
        tx.execute("DELETE FROM chat_members WHERE user_id IN (SELECT -id FROM fed_contacts WHERE user_id = ?1)", [id])?;
        tx.execute("DELETE FROM fed_outbox WHERE contact_id IN (SELECT id FROM fed_contacts WHERE user_id = ?1)", [id])?;
        tx.execute("DELETE FROM fed_contacts WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM notebook_mirror_items WHERE folder_id IN (SELECT folder_id FROM notebook_mirror_folders WHERE user_id = ?1)", [id])?;
        tx.execute("DELETE FROM notebook_mirror_folders WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM site_calendar_mirror_items WHERE folder_id IN (SELECT folder_id FROM site_calendar_mirror_folders WHERE user_id = ?1)", [id])?;
        tx.execute("DELETE FROM site_calendar_mirror_folders WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM plan_mirror_items WHERE folder_id IN (SELECT folder_id FROM plan_mirror_folders WHERE user_id = ?1)", [id])?;
        tx.execute("DELETE FROM plan_mirror_folders WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM site_digests WHERE user_id = ?1", [id])?;
        tx.execute("DELETE FROM dms_doc_tags WHERE doc_id IN (SELECT id FROM dms_docs WHERE owner_id = ?1)", [id])?;
        tx.execute("DELETE FROM dms_docs WHERE owner_id = ?1", [id])?;
        tx.execute("DELETE FROM dms_labels WHERE owner_id = ?1", [id])?;
        tx.execute("DELETE FROM dms_shares WHERE owner_id = ?1 OR user_id = ?1", [id])?;
        tx.execute("DELETE FROM dms_models WHERE owner_id = ?1", [id])?;
        tx.execute("DELETE FROM dms_seeded WHERE owner_id = ?1", [id])?;
        tx.execute("DELETE FROM users WHERE id = ?1", [id])?;
        tx.commit()?;
        crate::auth::forget(id);
        Ok(())
    }

    /// Before an account goes: what it holds for others passes on, so it
    /// isn't deleted with the account. Sites and libraries nobody else owns
    /// go to another member (an editor first, else a viewer, who becomes owner);
    /// its documents in libraries that stay go to the library's owner; its
    /// site notebooks stay with the site, and its pictures that such content
    /// shows go to that content's owner. A library without other members,
    /// and the personal drive, go with the account.
    pub fn hand_over(&self, user_id: i64) -> Result<()> {
        // Who comes next in a site or library.
        let next = |tx: &crate::db::Tx, members: &str, column: &str, id: i64| -> Result<Option<i64>> {
            tx.query_opt(
                &format!(
                    "SELECT m.user_id FROM {members} m JOIN users u ON u.id = m.user_id WHERE m.{column} = ?1 AND m.user_id <> ?2 \
                     ORDER BY CASE m.role WHEN 'owner' THEN 0 WHEN 'editor' THEN 1 ELSE 2 END, u.enabled DESC, m.user_id LIMIT 1"
                ),
                params![id, user_id],
                |r| r.get(0),
            )
        };
        let mut changed = Vec::new();
        let mut db = self.db();
        let tx = db.transaction()?;
        let sites: Vec<i64> = tx.query_all(
            "SELECT m.site_id FROM site_members m WHERE m.user_id = ?1 AND m.role = 'owner' \
             AND NOT EXISTS (SELECT 1 FROM site_members o WHERE o.site_id = m.site_id AND o.role = 'owner' AND o.user_id <> ?1)",
            [user_id],
            |r| r.get(0),
        )?;
        for site in sites {
            if let Some(heir) = next(&tx, "site_members", "site_id", site)? {
                changed.extend(crate::sites::place_member(&tx, site, heir, crate::cloud::Role::Owner)?);
            }
        }
        let libs: Vec<i64> = tx.query_all(
            "SELECT d.id FROM drives d WHERE d.kind = 'library' AND (d.owner_id = ?1 OR EXISTS (SELECT 1 FROM drive_members m WHERE m.drive_id = d.id AND m.user_id = ?1 AND m.role = 'owner'))",
            [user_id],
            |r| r.get(0),
        )?;
        for lib in libs {
            let Some(heir) = next(&tx, "drive_members", "drive_id", lib)? else { continue };
            tx.execute("UPDATE drives SET owner_id = ?2 WHERE id = ?1 AND owner_id = ?3", params![lib, heir, user_id])?;
            tx.execute("UPDATE drive_members SET role = 'owner' WHERE drive_id = ?1 AND user_id = ?2", params![lib, heir])?;
            changed.push(lib);
        }
        tx.execute(
            "UPDATE collab_docs SET owner_id = (SELECT d.owner_id FROM drive_items i JOIN drives d ON d.id = i.drive_id WHERE i.doc_id = collab_docs.id LIMIT 1)
             WHERE owner_id = ?1 AND EXISTS (SELECT 1 FROM drive_items i JOIN drives d ON d.id = i.drive_id WHERE i.doc_id = collab_docs.id AND d.owner_id <> ?1)",
            [user_id],
        )?;
        tx.commit()?;
        drop(db);
        changed.into_iter().for_each(crate::drive_changes::bump);
        self.hand_over_notebooks(user_id)?;
        self.hand_over_images(user_id)?;
        Ok(())
    }

    pub fn settings(&self, id: i64) -> Result<UserSettings> {
        let s: String = self.db_read().query_row("SELECT settings FROM users WHERE id = ?1", [id], |r| r.get(0))?;
        lenient(&s, "settings of an account")
    }

    // ------------------------------------------------------- server settings

    /// Read a value from the key/value `meta` table.
    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        self.db_read().query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()
    }

    /// Store a value in the `meta` table.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------ avatars

    /// Set (or replace) a user's avatar image.
    pub fn set_avatar(&self, user_id: i64, content_type: &str, data: &[u8]) -> Result<()> {
        self.db().execute(
            "INSERT INTO avatars (user_id, content_type, data, updated) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (user_id) DO UPDATE SET content_type = excluded.content_type, data = excluded.data, updated = excluded.updated",
            params![user_id, content_type, data, now()],
        )?;
        Ok(())
    }

    /// A user's avatar: content type, image bytes and the time it was set.
    pub fn avatar(&self, user_id: i64) -> Result<Option<(String, Vec<u8>, i64)>> {
        self
            .db_read()
            .query_row("SELECT content_type, data, updated FROM avatars WHERE user_id = ?1", [user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
    }

    /// When a user's avatar was last set (for cache-busting), without loading
    /// the image. `None` means no avatar.
    pub fn avatar_updated(&self, user_id: i64) -> Result<Option<i64>> {
        self.db_read().query_row("SELECT updated FROM avatars WHERE user_id = ?1", [user_id], |r| r.get(0)).optional()
    }

    /// The same for every account that has one.
    pub fn avatars_updated(&self) -> Result<HashMap<i64, i64>> {
        let list: Vec<(i64, i64)> = self.db_read().query_all("SELECT user_id, updated FROM avatars", params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(list.into_iter().collect())
    }

    /// The same for all members of a library who have one.
    pub fn member_avatars(&self, drive_id: i64) -> Result<HashMap<i64, i64>> {
        let list = self.db_read().query_all("SELECT a.user_id, a.updated FROM drive_members m JOIN avatars a ON a.user_id = m.user_id WHERE m.drive_id = ?1", [drive_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(list.into_iter().collect())
    }

    pub fn delete_avatar(&self, user_id: i64) -> Result<()> {
        self.db().execute("DELETE FROM avatars WHERE user_id = ?1", [user_id])?;
        Ok(())
    }

    // ------------------------------------------------------------ categories

    /// A user's named colour categories: (id, name, colour), in display order.
    pub fn categories(&self, user_id: i64) -> Result<Vec<(i64, String, String)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, name, color FROM mail_categories WHERE user_id = ?1 ORDER BY sort, id")?;
        st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    }

    /// Create a colour category; returns its id. Names are unique per user
    /// (case-insensitive); an existing name is updated with the new colour.
    pub fn create_category(&self, user_id: i64, name: &str, color: &str) -> Result<i64> {
        check_category(name, color)?;
        let db = self.db();
        if let Some(id) = db
            .query_row("SELECT id FROM mail_categories WHERE user_id = ?1 AND LOWER(name) = LOWER(?2)", params![user_id, name], |r| r.get::<_, i64>(0))
            .optional()?
        {
            db.execute("UPDATE mail_categories SET color = ?1 WHERE id = ?2", params![color, id])?;
            return Ok(id);
        }
        if db.query_row("SELECT COUNT(*) FROM mail_categories WHERE user_id = ?1", [user_id], |r| r.get::<_, i64>(0))? >= MAX_CATEGORIES {
            bail!(Refused("There can't be more categories than you have now. Delete one first."));
        }
        db.query_row(
            "INSERT INTO mail_categories (user_id, name, color, sort) VALUES (?1, ?2, ?3, ?4) RETURNING id",
            params![user_id, name, color, now()],
            |r| r.get(0),
        )
    }

    /// Rename and/or recolour a category, cascading a rename into the items
    /// that carry the old name so their chips keep the right colour.
    pub fn update_category(&self, user_id: i64, id: i64, name: &str, color: &str) -> Result<()> {
        check_category(name, color)?;
        let old: Option<String> = self
            .db()
            .query_row("SELECT name FROM mail_categories WHERE id = ?1 AND user_id = ?2", params![id, user_id], |r| r.get(0))
            .optional()?;
        let Some(old) = old else { return Ok(()) };
        self.db().execute("UPDATE mail_categories SET name = ?1, color = ?2 WHERE id = ?3 AND user_id = ?4", params![name, color, id, user_id])?;
        if old != name {
            self.remap_category_in_items(user_id, &old, Some(name))?;
        }
        Ok(())
    }

    /// Delete a category and strip its name from every item that carries it.
    pub fn delete_category(&self, user_id: i64, id: i64) -> Result<()> {
        let old: Option<String> = self
            .db()
            .query_row("SELECT name FROM mail_categories WHERE id = ?1 AND user_id = ?2", params![id, user_id], |r| r.get(0))
            .optional()?;
        self.db().execute("DELETE FROM mail_categories WHERE id = ?1 AND user_id = ?2", params![id, user_id])?;
        if let Some(old) = old {
            self.remap_category_in_items(user_id, &old, None)?;
        }
        Ok(())
    }

    /// Replace (Some) or remove (None) a category name across all of a user's
    /// items, bumping each changed item's modseq so clients resync.
    fn remap_category_in_items(&self, user_id: i64, old: &str, new: Option<&str>) -> Result<()> {
        let db = self.db_read();
        let pattern = format!("%\"{old}\"%");
        let ids: Vec<i64> = {
            let st = db.prepare("SELECT id FROM items WHERE user_id = ?1 AND categories LIKE ?2")?;
            st.query_map(params![user_id, pattern], |r| r.get::<_, i64>(0))?
        };
        drop(db);
        for id in ids {
            let Some(item) = self.item(id)? else { continue };
            let mut cats: Vec<String> = item.categories.iter().filter(|c| c.as_str() != old).cloned().collect();
            if let Some(n) = new
                && item.categories.iter().any(|c| c == old)
                && !cats.iter().any(|c| c == n)
            {
                cats.push(n.to_string());
            }
            self.update_flags(id, 0, 0, Some(&cats), "system")?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ inbox rules

    /// A user's inbox rules, in evaluation order.
    pub fn rules(&self, user_id: i64) -> Result<Vec<Rule>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, name, enabled, match_all, stop, conditions, actions FROM mail_rules WHERE user_id = ?1 ORDER BY sort, id")?;
        st.query_map([user_id], |r| {
            let conditions: String = r.get(5)?;
            let actions: String = r.get(6)?;
            Ok(Rule {
                id: r.get(0)?,
                name: r.get(1)?,
                enabled: r.get::<_, i64>(2)? != 0,
                match_all: r.get::<_, i64>(3)? != 0,
                stop: r.get::<_, i64>(4)? != 0,
                conditions: serde_json::from_str(&conditions).unwrap_or_default(),
                actions: serde_json::from_str(&actions).unwrap_or_default(),
            })
        })
    }

    /// Create an inbox rule, or update one when `id` is `Some`. Returns its id.
    #[allow(clippy::too_many_arguments)]
    pub fn save_rule(&self, user_id: i64, id: Option<i64>, name: &str, enabled: bool, match_all: bool, stop: bool, conditions: &[RuleCondition], actions: &[RuleAction]) -> Result<i64> {
        if conditions.len() > MAX_RULE_PARTS || actions.len() > MAX_RULE_PARTS {
            bail!(Refused("A rule can have at most 100 conditions and 100 actions."));
        }
        let cond = serde_json::to_string(conditions)?;
        let act = serde_json::to_string(actions)?;
        let db = self.db();
        // All of them are gone through for every message that comes in.
        let others: i64 = db.query_row("SELECT CAST(COALESCE(SUM(LENGTH(name) + LENGTH(conditions) + LENGTH(actions) + 100), 0) AS BIGINT) FROM mail_rules WHERE user_id = ?1 AND id <> ?2", params![user_id, id.unwrap_or(0)], |r| r.get(0))?;
        if others as usize + name.len() + cond.len() + act.len() > MAX_RULES_SIZE {
            bail!(Refused("The rules are too long together. Shorten this one or delete others."));
        }
        if let Some(id) = id {
            db.execute(
                "UPDATE mail_rules SET name = ?1, enabled = ?2, match_all = ?3, stop = ?4, conditions = ?5, actions = ?6 WHERE id = ?7 AND user_id = ?8",
                params![name, enabled as i64, match_all as i64, stop as i64, cond, act, id, user_id],
            )?;
            return Ok(id);
        }
        db.query_row(
            "INSERT INTO mail_rules (user_id, name, enabled, match_all, stop, conditions, actions, sort) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id",
            params![user_id, name, enabled as i64, match_all as i64, stop as i64, cond, act, now()],
            |r| r.get(0),
        )
    }

    pub fn delete_rule(&self, user_id: i64, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM mail_rules WHERE id = ?1 AND user_id = ?2", params![id, user_id])?;
        Ok(())
    }

    /// Apply the user's enabled rules to a just-delivered item. Reloads the
    /// item between rules because a move changes its folder.
    pub fn apply_rules(&self, user_id: i64, item_id: i64) -> Result<()> {
        let rules = self.rules(user_id)?;
        if rules.is_empty() {
            return Ok(());
        }
        let trash = self.folder_by_role(user_id, "deleteditems")?;
        // Looked at again after each rule that did something with it.
        let mut now: Option<(Item, RuleText)> = None;
        for rule in rules.iter().filter(|r| r.enabled && !r.conditions.is_empty()) {
            let (item, text) = match now.take() {
                Some(known) => known,
                None => {
                    let Some(item) = self.item(item_id)? else { return Ok(()) };
                    let text = RuleText::of(&item);
                    (item, text)
                }
            };
            if !text.matches(rule) {
                now = Some((item, text));
                continue;
            }
            let mut terminal = false;
            for a in &rule.actions {
                match a.kind.as_str() {
                    "markRead" => {
                        self.update_flags(item.id, model::flags::READ, 0, None, "rules")?;
                    }
                    "categorize" => {
                        if let Some(cat) = &a.category {
                            let mut cats = item.categories.clone();
                            if !cats.iter().any(|c| c == cat) {
                                cats.push(cat.clone());
                            }
                            self.update_flags(item.id, 0, 0, Some(&cats), "rules")?;
                        }
                    }
                    "move" => {
                        if let Some(f) = a.folder
                            && self.folder(f)?.filter(|x| x.user_id == user_id).is_some()
                        {
                            self.move_item(item.id, f, "rules")?;
                        }
                    }
                    "delete" => {
                        if let Some(tr) = &trash {
                            let _ = self.move_item(item.id, tr.id, "rules");
                            terminal = true;
                        }
                    }
                    _ => {}
                }
            }
            if rule.stop || terminal {
                break;
            }
        }
        Ok(())
    }

    /// Whether the database can't be asked at the moment.
    pub fn is_away(&self) -> bool {
        self.db_read().query_row("SELECT 1", params![], |_| Ok(())).is_err()
    }

    /// Change a person's settings: read, changed and written in one go. A
    /// change made at the same moment elsewhere (the automatic reply notes
    /// whom it answered) would otherwise be undone.
    pub fn change_settings<R>(&self, id: i64, change: impl FnOnce(&mut UserSettings) -> Result<R>) -> Result<R> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let text: String = tx.query_row("SELECT settings FROM users WHERE id = ?1", [id], |r| r.get(0))?;
        let mut settings = lenient(&text, "settings of an account")?;
        let out = change(&mut settings)?;
        tx.execute("UPDATE users SET settings = ?1 WHERE id = ?2", params![serde_json::to_string(&settings)?, id])?;
        tx.commit()?;
        Ok(out)
    }

    #[cfg(test)]
    pub fn set_settings(&self, id: i64, settings: &UserSettings) -> Result<()> {
        self.change_settings(id, |s| {
            *s = settings.clone();
            Ok(())
        })
    }

    /// What counts towards the mailbox quota: not copies for mail apps, not
    /// the online archive.
    pub fn used_bytes(&self, user_id: i64) -> Result<i64> {
        Ok(self.used(user_id)?.1)
    }

    /// The number of items behind `used_bytes`, and their bytes.
    pub fn used(&self, user_id: i64) -> Result<(i64, i64)> {
        self.db_read().query_row(
            &format!("SELECT COUNT(*), CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM items WHERE user_id = ?1 AND folder_id NOT IN ({MIRROR_FOLDERS}) AND folder_id NOT IN ({})", crate::compliance::ARCHIVE_FOLDERS),
            [user_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    pub fn user_stats(&self) -> Result<HashMap<i64, (i64, i64)>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT user_id, COUNT(*), CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM items WHERE folder_id NOT IN ({MIRROR_FOLDERS}) GROUP BY user_id"))?;
        let rows = st.query_map(params![], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?;
        Ok(rows.into_iter().collect())
    }

    // ------------------------------------------------------------ aliases

    pub fn add_alias(&self, address: &str, user_id: i64) -> Result<()> {
        let address = address.trim().to_ascii_lowercase();
        let domain = address.rsplit_once('@').map(|(_, d)| d).ok_or_else(|| anyhow!("invalid address {address}"))?;
        if !self.is_local_domain(domain)? {
            bail!("domain {domain} is not managed by this server");
        }
        if !address.starts_with('@') {
            normalize_address(&address)?;
        }
        if self.user_by_email(&address)?.is_some() {
            bail!("{address} is a mailbox");
        }
        if self.group_by_address(&address)?.is_some() {
            bail!("{address} is the address of a group");
        }
        self.db().execute("INSERT INTO aliases (address, user_id) VALUES (?1, ?2) ON CONFLICT(address) DO UPDATE SET user_id = excluded.user_id", params![address, user_id])?;
        Ok(())
    }

    pub fn remove_alias(&self, address: &str) -> Result<()> {
        self.db().execute("DELETE FROM aliases WHERE address = ?1", [address.trim().to_ascii_lowercase()])?;
        Ok(())
    }

    /// Make `address` the mailbox's primary address. It must currently be one of
    /// the mailbox's aliases; the old primary address becomes an alias, so mail
    /// to it still arrives and the user can still sign in with it.
    pub fn set_primary_address(&self, user_id: i64, address: &str) -> Result<()> {
        let address = address.trim().to_ascii_lowercase();
        if address.starts_with('@') || !address.contains('@') {
            bail!("a catch-all cannot be the primary address");
        }
        let current: String = self.db().query_row("SELECT email FROM users WHERE id = ?1", [user_id], |r| r.get(0))?;
        if current.eq_ignore_ascii_case(&address) {
            return Ok(());
        }
        let owns_alias = self
            .db()
            .query_row("SELECT 1 FROM aliases WHERE address = ?1 AND user_id = ?2", params![&address, user_id], |_| Ok(()))
            .optional()?
            .is_some();
        if !owns_alias {
            bail!("{address} is not an alias of this mailbox");
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM aliases WHERE address = ?1", [&address])?;
        tx.execute("UPDATE users SET email = ?1 WHERE id = ?2", params![&address, user_id])?;
        tx.execute("INSERT INTO aliases (address, user_id) VALUES (?1, ?2) ON CONFLICT(address) DO UPDATE SET user_id = excluded.user_id", params![current, user_id])?;
        tx.commit()?;
        Ok(())
    }

    /// The account that has `address` as an alias.
    pub fn alias_owner(&self, address: &str) -> Result<Option<User>> {
        let id = self.db_read().query_row("SELECT user_id FROM aliases WHERE address = ?1", [address.trim().to_ascii_lowercase()], |r| r.get(0)).optional()?;
        id.map_or(Ok(None), |id| self.user(id))
    }

    pub fn aliases(&self) -> Result<Vec<(String, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT address, user_id FROM aliases ORDER BY address")?;
        let rows = st.query_map(params![], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows)
    }

    pub fn aliases_of(&self, user_id: i64) -> Result<Vec<String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT address FROM aliases WHERE user_id = ?1 ORDER BY address")?;
        let rows = st.query_map([user_id], |r| r.get(0))?;
        Ok(rows)
    }

    /// Mailbox receiving mail for `address`: (user id, exact match).
    /// Plus-addressing (`name+tag@`) and catch-all aliases (`@domain`) are
    /// resolved; `exact` is false for those.
    pub fn resolve_address(&self, address: &str) -> Result<Option<(i64, bool)>> {
        let address = address.trim().trim_matches(['<', '>']).to_ascii_lowercase();
        let Some((local, domain)) = address.rsplit_once('@') else { return Ok(None) };
        let db = self.db_read();
        let lookup = |addr: &str| -> Result<Option<i64>> {
            if let Some(id) = db.query_row("SELECT id FROM users WHERE email = ?1", [addr], |r| r.get(0)).optional()? {
                return Ok(Some(id));
            }
            db.query_row("SELECT user_id FROM aliases WHERE address = ?1", [addr], |r| r.get(0)).optional()
        };
        if let Some(id) = lookup(&address)? {
            return Ok(Some((id, true)));
        }
        // A distribution list isn't an account: its mail goes to its members,
        // not to the one who takes what nobody has.
        if db.query_row("SELECT 1 FROM mail_groups WHERE address = ?1 AND kind = 'list'", [&address], |r| r.get::<_, i64>(0)).optional()?.is_some() {
            return Ok(None);
        }
        if let Some((base, _)) = local.split_once('+')
            && let Some(id) = lookup(&format!("{base}@{domain}"))?
        {
            return Ok(Some((id, false)));
        }
        Ok(lookup(&format!("@{domain}"))?.map(|id| (id, false)))
    }

    /// Whether mail to `address` lands in the user's own mailbox through a
    /// catch-all alias (`@domain`) or plus-addressing: the user may send from
    /// such an address too, without adding it as an alias first. An address
    /// that belongs to someone else never qualifies.
    pub fn delivers_to(&self, user_id: i64, address: &str) -> Result<bool> {
        Ok(matches!(self.resolve_address(address)?, Some((id, _)) if id == user_id))
    }

    /// Domains the user has a catch-all alias (`@domain`) for.
    pub fn catch_all_domains(&self, user_id: i64) -> Result<Vec<String>> {
        Ok(self.aliases_of(user_id)?.into_iter().filter_map(|a| a.strip_prefix('@').map(str::to_string)).collect())
    }

    /// All addresses the user may send from (own, aliases, send-as grants).
    pub fn send_as_addresses(&self, user_id: i64) -> Result<Vec<String>> {
        let mut out = Vec::new();
        if let Some(u) = self.user(user_id)? {
            out.push(u.email);
        }
        out.extend(self.aliases_of(user_id)?.into_iter().filter(|a| !a.starts_with('@')));
        let db = self.db_read();
        let st = db.prepare("SELECT u.email FROM permissions p JOIN users u ON u.id = p.owner_id WHERE p.grantee_id = ?1 AND p.send_as = 1")?;
        let rows = st.query_map([user_id], |r| r.get::<_, String>(0))?;
        for r in rows {
            out.push(r);
        }
        Ok(out)
    }

    // -------------------------------------------------------- permissions

    pub fn grant(&self, owner: i64, grantee: i64, full_access: bool, send_as: bool) -> Result<()> {
        if !full_access && !send_as {
            self.db().execute("DELETE FROM permissions WHERE owner_id = ?1 AND grantee_id = ?2", params![owner, grantee])?;
        } else {
            self.db().execute(
                "INSERT INTO permissions (owner_id, grantee_id, full_access, send_as) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(owner_id, grantee_id) DO UPDATE SET full_access = excluded.full_access, send_as = excluded.send_as",
                params![owner, grantee, full_access as i64, send_as as i64],
            )?;
        }
        Ok(())
    }

    /// (owner id, grantee id, full access, send as)
    pub fn permissions(&self) -> Result<Vec<(i64, i64, bool, bool)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT owner_id, grantee_id, full_access, send_as FROM permissions")?;
        let rows = st.query_map(params![], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0, r.get::<_, i64>(3)? != 0)))?;
        Ok(rows)
    }

    /// Share `owner`'s calendar with `grantee` at `level` (`freebusy`, `read` or
    /// `write`), or stop sharing it with `None`.
    pub fn set_calendar_share(&self, owner: i64, grantee: i64, level: Option<&str>) -> Result<()> {
        match level {
            Some(l) => {
                if !matches!(l, "freebusy" | "read" | "write") {
                    bail!("invalid level {l}");
                }
                self.db().execute(
                    "INSERT INTO calendar_shares (owner_id, grantee_id, level) VALUES (?1, ?2, ?3) ON CONFLICT(owner_id, grantee_id) DO UPDATE SET level = excluded.level",
                    params![owner, grantee, l],
                )?;
            }
            None => {
                self.db().execute("DELETE FROM calendar_shares WHERE owner_id = ?1 AND grantee_id = ?2", params![owner, grantee])?;
            }
        }
        Ok(())
    }

    /// The level at which `owner` shares their calendar with `grantee`, if any.
    pub fn calendar_share_level(&self, owner: i64, grantee: i64) -> Result<Option<String>> {
        self.db_read()
            .query_row("SELECT level FROM calendar_shares WHERE owner_id = ?1 AND grantee_id = ?2", params![owner, grantee], |r| r.get(0))
            .optional()
    }

    /// Who `owner` shares their calendar with: (grantee id, level).
    pub fn calendar_shares_of(&self, owner: i64) -> Result<Vec<(i64, String)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT grantee_id, level FROM calendar_shares WHERE owner_id = ?1")?;
        st.query_map([owner], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Whose calendars are shared with `grantee`: (owner id, level).
    pub fn calendars_shared_with(&self, grantee: i64) -> Result<Vec<(i64, String)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT owner_id, level FROM calendar_shares WHERE grantee_id = ?1")?;
        st.query_map([grantee], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// The mailboxes `user` has full access to (their owners' ids).
    pub fn full_access_owners(&self, user: i64) -> Result<Vec<i64>> {
        let db = self.db_read();
        let st = db.prepare("SELECT owner_id FROM permissions WHERE grantee_id = ?1 AND full_access = 1")?;
        st.query_map([user], |r| r.get(0))
    }

    /// Whether `user` may open the mailbox of `owner`.
    pub fn can_access(&self, user: i64, owner: i64) -> bool {
        user == owner || self.has_full_access(user, owner).unwrap_or(false)
    }

    /// Whether `user` was given full access to the mailbox of `owner`.
    pub fn has_full_access(&self, user: i64, owner: i64) -> Result<bool> {
        let given = self.db_read().query_row("SELECT 1 FROM permissions WHERE owner_id = ?1 AND grantee_id = ?2 AND full_access = 1", params![owner, user], |_| Ok(())).optional()?;
        Ok(given.is_some())
    }

    /// Allow or stop `grantee` sending on behalf of `owner`: the message shows
    /// the owner as From and the grantee as Sender.
    pub fn set_send_on_behalf(&self, owner: i64, grantee: i64, on: bool) -> Result<()> {
        if on {
            self.db().execute(
                "INSERT INTO send_on_behalf (owner_id, grantee_id) VALUES (?1, ?2) ON CONFLICT (owner_id, grantee_id) DO NOTHING",
                params![owner, grantee],
            )?;
        } else {
            self.db().execute("DELETE FROM send_on_behalf WHERE owner_id = ?1 AND grantee_id = ?2", params![owner, grantee])?;
        }
        Ok(())
    }

    /// All on-behalf grants: (owner id, grantee id).
    pub fn send_on_behalf_grants(&self) -> Result<Vec<(i64, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT owner_id, grantee_id FROM send_on_behalf")?;
        st.query_map(params![], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    pub fn can_send_on_behalf(&self, user: i64, owner: i64) -> bool {
        self.db_read()
            .query_row("SELECT 1 FROM send_on_behalf WHERE owner_id = ?1 AND grantee_id = ?2", params![owner, user], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Primary addresses `user_id` may send on behalf of.
    pub fn on_behalf_addresses(&self, user_id: i64) -> Result<Vec<String>> {
        let db = self.db_read();
        let st = db.prepare("SELECT u.email FROM send_on_behalf b JOIN users u ON u.id = b.owner_id WHERE b.grantee_id = ?1 AND u.enabled = 1")?;
        st.query_map([user_id], |r| r.get(0))
    }

    /// Whether `user` may send with `owner`'s address.
    pub fn can_send_as(&self, user: i64, owner: i64) -> bool {
        user == owner
            || self
                .db_read()
                .query_row("SELECT 1 FROM permissions WHERE owner_id = ?1 AND grantee_id = ?2 AND send_as = 1", params![owner, user], |_| Ok(()))
                .optional()
                .ok()
                .flatten()
                .is_some()
    }

    // ------------------------------------------------------------ folders

    pub fn folders(&self, user_id: i64) -> Result<Vec<Folder>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {FOLDER_COLUMNS} FROM folders WHERE user_id = ?1 AND deleted = 0 ORDER BY id"))?;
        let rows = st.query_map([user_id], folder_from_row)?;
        Ok(rows)
    }

    pub fn folder(&self, id: i64) -> Result<Option<Folder>> {
        self
            .db_read()
            .query_row(&format!("SELECT {FOLDER_COLUMNS} FROM folders WHERE id = ?1 AND deleted = 0"), [id], folder_from_row)
            .optional()
    }

    pub fn folder_by_role(&self, user_id: i64, role: &str) -> Result<Option<Folder>> {
        let role = if role == "root" { "msgfolderroot" } else { role };
        self
            .db_read()
            .query_row(&format!("SELECT {FOLDER_COLUMNS} FROM folders WHERE user_id = ?1 AND role = ?2 AND deleted = 0"), params![user_id, role], folder_from_row)
            .optional()
    }

    /// Folder by role, created when missing (e.g. after an upgrade).
    pub fn ensure_folder(&self, user_id: i64, role: &str) -> Result<Folder> {
        if let Some(f) = self.folder_by_role(user_id, role)? {
            return Ok(f);
        }
        let (_, class, name) = DEFAULT_FOLDERS.iter().find(|(r, _, _)| *r == role).ok_or_else(|| anyhow!("unknown folder {role}"))?;
        let root = self.folder_by_role(user_id, "msgfolderroot")?.ok_or_else(|| anyhow!("mailbox without root folder"))?;
        let f = self.create_folder(user_id, Some(root.id), name, *class, "")?;
        self.db().execute("UPDATE folders SET role = ?1 WHERE id = ?2", params![role, f.id])?;
        self.folder(f.id)?.ok_or_else(|| anyhow!("folder vanished"))
    }

    pub fn create_folder(&self, user_id: i64, parent_id: Option<i64>, name: &str, class: FolderClass, _writer: &str) -> Result<Folder> {
        let name = &folder_name(name)?;
        let parent = match parent_id {
            Some(p) => p,
            None => self.folder_by_role(user_id, "msgfolderroot")?.ok_or_else(|| anyhow!("mailbox without root folder"))?.id,
        };
        let id = {
            let mut db = self.db();
            let tx = db.transaction()?;
            Self::check_folder_place(&tx, user_id, None, parent, name)?;
            let modseq = Self::next_modseq(&tx, user_id)?;
            let id: i64 = tx.query_row(
                "INSERT INTO folders (user_id, parent_id, name, class, modseq, created_modseq) VALUES (?1, ?2, ?3, ?4, ?5, ?5) RETURNING id",
                params![user_id, parent, name, class.as_str(), modseq],
                |r| r.get(0),
            )?;
            tx.commit()?;
            id
        };
        self.notify(user_id, 0);
        self.folder(id)?.ok_or_else(|| anyhow!("folder vanished"))
    }

    /// Whether a folder (`id`; a new one: `None`) can be called `name` in
    /// `parent`: a folder of the same mailbox, without another one of that
    /// name, not the folder itself or one in it. Asked in the transaction
    /// that then writes: two people who move two folders into each other at
    /// the same moment would otherwise both be told yes, and what walks from
    /// one folder to the next would never end.
    fn check_folder_place(tx: &crate::db::Tx<'_>, user_id: i64, id: Option<i64>, parent: i64, name: &str) -> Result<()> {
        let rows: Vec<(i64, Option<i64>)> = tx.query_all("SELECT id, parent_id FROM folders WHERE user_id = ?1 AND deleted = 0", [user_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if id.is_none() && rows.len() >= MAX_FOLDERS {
            bail!(FolderRefused::TooMany);
        }
        let up: HashMap<i64, Option<i64>> = rows.into_iter().collect();
        if !up.contains_key(&parent) {
            bail!(FolderRefused::NoParent);
        }
        // Only a new name for it leaves the folder where it is.
        if id.is_none_or(|id| up.get(&id) != Some(&Some(parent))) {
            // The way up from a folder: itself first, the root last.
            let way = |from: i64| std::iter::successors(Some(from), |f| up.get(f).copied().flatten()).take(2 * MAX_FOLDER_DEPTH);
            if id.is_some_and(|id| way(parent).any(|f| f == id)) {
                bail!(FolderRefused::IntoItself);
            }
            // How far the folder reaches down with those in it.
            let below = id.map_or(0, |id| up.keys().filter_map(|f| way(*f).position(|x| x == id)).max().unwrap_or(0));
            if way(parent).count() + below > MAX_FOLDER_DEPTH {
                bail!(FolderRefused::TooDeep);
            }
        }
        let taken: Option<i64> = tx
            .query_row("SELECT id FROM folders WHERE user_id = ?1 AND parent_id = ?2 AND LOWER(name) = LOWER(?3) AND deleted = 0 AND id <> ?4", params![user_id, parent, name, id.unwrap_or(0)], |r| r.get(0))
            .optional()?;
        if taken.is_some() {
            bail!(FolderRefused::Taken(name.to_string()));
        }
        Ok(())
    }

    pub fn update_folder(&self, id: i64, name: Option<&str>, parent_id: Option<i64>) -> Result<Folder> {
        let f = self.folder(id)?.ok_or_else(|| anyhow!("folder not found"))?;
        if f.role.is_some() && (name.is_some_and(|n| n != f.name) || parent_id.is_some_and(|p| Some(p) != f.parent_id)) {
            bail!("default folders cannot be renamed or moved");
        }
        let name = name.map(folder_name).transpose()?.unwrap_or_else(|| f.name.clone());
        let parent = parent_id.or(f.parent_id);
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            if let Some(p) = parent.filter(|p| Some(*p) != f.parent_id || name != f.name) {
                Self::check_folder_place(&tx, f.user_id, Some(id), p, &name)?;
            }
            let modseq = Self::next_modseq(&tx, f.user_id)?;
            tx.execute("UPDATE folders SET name = ?1, parent_id = ?2, modseq = ?3 WHERE id = ?4", params![name, parent, modseq, id])?;
            tx.commit()?;
        }
        self.notify(f.user_id, 0);
        self.folder(id)?.ok_or_else(|| anyhow!("folder vanished"))
    }

    /// Delete a folder with its subfolders and items.
    pub fn delete_folder(&self, id: i64, writer: &str) -> Result<()> {
        let f = self.folder(id)?.ok_or_else(|| anyhow!("folder not found"))?;
        if f.role.is_some() {
            bail!("default folders cannot be deleted");
        }
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let mut inside: HashMap<i64, Vec<i64>> = HashMap::new();
            for (x, parent) in tx.query_all("SELECT id, COALESCE(parent_id, 0) FROM folders WHERE user_id = ?1 AND deleted = 0", [f.user_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
                inside.entry(parent).or_default().push(x);
            }
            let mut ids = vec![id];
            let mut i = 0;
            while i < ids.len() {
                // Taken out, so none is gone through twice.
                ids.extend(inside.remove(&ids[i]).unwrap_or_default());
                i += 1;
            }
            let modseq = Self::next_modseq(&tx, f.user_id)?;
            for fid in &ids {
                tx.execute("UPDATE folders SET deleted = 1, modseq = ?1 WHERE id = ?2", params![modseq, fid])?;
                tx.execute(
                    "INSERT INTO tombstones (user_id, folder_id, item_id, modseq, writer) SELECT user_id, folder_id, id, ?1, ?2 FROM items WHERE folder_id = ?3",
                    params![modseq, writer, fid],
                )?;
                tx.execute(&crate::compliance::hold_copy("i.folder_id"), params![fid, now(), writer])?;
                tx.execute("DELETE FROM items WHERE folder_id = ?1", [fid])?;
            }
            tx.commit()?;
        }
        self.notify(f.user_id, 0);
        Ok(())
    }

    /// Delete all items of a folder (and optionally its subfolders).
    pub fn empty_folder(&self, id: i64, subfolders: bool, writer: &str) -> Result<()> {
        let f = self.folder(id)?.ok_or_else(|| anyhow!("folder not found"))?;
        if subfolders {
            for child in self.folders(f.user_id)?.into_iter().filter(|c| c.parent_id == Some(id)) {
                if child.role.is_none() {
                    self.delete_folder(child.id, writer)?;
                }
            }
        }
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let modseq = Self::next_modseq(&tx, f.user_id)?;
            tx.execute(
                "INSERT INTO tombstones (user_id, folder_id, item_id, modseq, writer) SELECT user_id, folder_id, id, ?1, ?2 FROM items WHERE folder_id = ?3",
                params![modseq, writer, id],
            )?;
            tx.execute(&crate::compliance::hold_copy("i.folder_id"), params![id, now(), writer])?;
            tx.execute("DELETE FROM items WHERE folder_id = ?1", [id])?;
            tx.commit()?;
        }
        self.notify(f.user_id, id);
        Ok(())
    }

    pub fn hierarchy_changes(&self, user_id: i64, since: i64) -> Result<HierarchyChanges> {
        let db = self.db_read();
        let current: i64 = db.query_row("SELECT modseq FROM users WHERE id = ?1", [user_id], |r| r.get(0))?;
        let st = db.prepare(&format!("SELECT {FOLDER_COLUMNS}, created_modseq FROM folders WHERE user_id = ?1 AND modseq > ?2 ORDER BY id"))?;
        let rows: Vec<(Folder, i64)> = st.query_map(params![user_id, since], |r| Ok((folder_from_row(r)?, r.get(8)?)))?;
        let mut out = HierarchyChanges { modseq: current, ..Default::default() };
        for (f, created) in rows {
            if f.deleted {
                // Folders created and deleted after the sync point never reached the client.
                if since > 0 && created <= since {
                    out.deleted.push(f);
                }
            } else if created > since {
                out.added.push(f);
            } else {
                out.updated.push(f);
            }
        }
        Ok(out)
    }

    pub fn unread_count(&self, folder_id: i64) -> Result<(i64, i64)> {
        self.db_read().query_row(
            "SELECT COUNT(*), COALESCE(SUM(CASE WHEN flags & 1 = 0 THEN 1 ELSE 0 END), 0) FROM items WHERE folder_id = ?1",
            [folder_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    pub fn folder_size(&self, folder_id: i64) -> Result<i64> {
        self.db_read().query_row("SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM items WHERE folder_id = ?1", [folder_id], |r| r.get(0))
    }

    // -------------------------------------------------------------- items

    pub fn insert_mail(&self, m: NewMail<'_>) -> Result<i64> {
        self.room_for(m.mime.len())?;
        let meta = mime::parse_meta(m.mime).for_lists();
        let recipients = Recipients { to: meta.to.clone(), cc: meta.cc.clone(), bcc: meta.bcc.clone(), reply_to: meta.reply_to.clone() };
        let id = {
            let mut db = self.db();
            let tx = db.transaction()?;
            let modseq = Self::next_modseq(&tx, m.user_id)?;
            let id: i64 = tx.query_row(
                "INSERT INTO items (user_id, folder_id, kind, modseq, created_modseq, writer, received, size, flags, subject, sender, recipients, preview, has_attachments, importance, message_id, message_class, mime, data, in_reply_to, refs, body_text)
                 VALUES (?1, ?2, 'mail', ?3, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20) RETURNING id",
                params![
                    m.user_id,
                    m.folder_id,
                    modseq,
                    m.writer,
                    m.received,
                    m.mime.len() as i64,
                    m.flags,
                    meta.subject,
                    meta.from.as_ref().map(|p| serde_json::to_string(p).unwrap_or_default()),
                    serde_json::to_string(&recipients)?,
                    meta.preview,
                    meta.has_attachments as i64,
                    format!("{:?}", meta.importance).to_ascii_lowercase(),
                    meta.message_id,
                    meta.message_class,
                    m.mime,
                    meta.calendar,
                    meta.in_reply_to,
                    meta.references,
                    meta.search_text,
                ],
                |r| r.get(0),
            )?;
            Self::number_for_imap(&tx, m.user_id, id)?;
            tx.commit()?;
            id
        };
        self.notify(m.user_id, m.folder_id);
        Ok(id)
    }

    /// Insert a calendar/contact/task/note item.
    pub fn insert_pim(&self, user_id: i64, folder_id: i64, kind: ItemKind, data: &str, uid: Option<&str>, writer: &str) -> Result<i64> {
        self.room_for(data.len())?;
        let new = Pim::of(kind, data, uid, writer);
        let id = {
            let mut db = self.db();
            let tx = db.transaction()?;
            let (id, _) = new.add(&tx, user_id, folder_id)?;
            tx.commit()?;
            id
        };
        self.notify(user_id, folder_id);
        Ok(id)
    }

    pub fn update_pim(&self, id: i64, data: &str, writer: &str) -> Result<()> {
        self.room_for(data.len())?;
        let item = self.item(id)?.ok_or_else(|| anyhow!("item not found"))?;
        let new = Pim::of(item.kind, data, None, writer);
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            new.write_over(&tx, item.user_id, id)?;
            tx.commit()?;
        }
        self.notify(item.user_id, item.folder_id);
        Ok(())
    }

    /// The items of a folder as far as the copies for mail apps compare them:
    /// the numbers of the last change and of when each came.
    pub(crate) fn item_marks(&self, folder_id: i64, kind: ItemKind) -> Result<BTreeMap<i64, (i64, i64)>> {
        let rows = self.db_read().query_all("SELECT id, modseq, created_modseq FROM items WHERE folder_id = ?1 AND kind = ?2", params![folder_id, kind.as_str()], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?;
        Ok(rows.into_iter().collect())
    }

    /// Set flags and/or categories of an item.
    pub fn update_flags(&self, id: i64, set: i64, clear: i64, categories: Option<&[String]>, writer: &str) -> Result<()> {
        let item = self.item(id)?.ok_or_else(|| anyhow!("item not found"))?;
        let flags = (item.flags | set) & !clear;
        // They come with every list the item is in.
        let cats = categories.map(|c| {
            let c: Vec<String> = c.iter().take(MAX_CATEGORIES_EACH).map(|c| c.chars().take(MAX_CATEGORY_NAME).collect()).collect();
            serde_json::to_string(&c).unwrap_or_else(|_| "[]".into())
        });
        if flags == item.flags && cats.as_ref().is_none_or(|c| serde_json::from_str::<Vec<String>>(c).unwrap_or_default() == item.categories) {
            return Ok(());
        }
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let modseq = Self::next_modseq(&tx, item.user_id)?;
            // Drafts are written over without keeping what they said, so what
            // becomes one now is kept as it is (see `replace_mime`).
            if flags & !item.flags & crate::model::flags::DRAFT != 0 {
                tx.execute(&crate::compliance::hold_copy("i.id"), params![id, now(), writer])?;
            }
            tx.execute(
                "UPDATE items SET flags = ?1, categories = COALESCE(?2, categories), modseq = ?3, writer = ?4 WHERE id = ?5",
                params![flags, cats, modseq, writer, id],
            )?;
            tx.commit()?;
        }
        self.notify(item.user_id, item.folder_id);
        Ok(())
    }

    /// Marks all messages of a folder as read or unread; returns how many
    /// weren't. Each is a change with a number of its own, so that clients
    /// can fetch them in portions, and between some hundreds of them others
    /// get to write.
    pub fn mark_folder_read(&self, folder: &Folder, read: bool, writer: &str) -> Result<u64> {
        const BIT: i64 = model::flags::READ;
        let (was, flags) = if read { (0, format!("flags | {BIT}")) } else { (BIT, format!("flags & ~{BIT}")) };
        let ids: Vec<i64> = self.db_read().query_all(&format!("SELECT id FROM items WHERE folder_id = ?1 AND flags & {BIT} = {was} ORDER BY modseq"), [folder.id], |r| r.get(0))?;
        let mut done = 0;
        for some in ids.chunks(500) {
            {
                let mut db = self.db();
                let tx = db.transaction()?;
                let last: i64 = tx.query_row(&format!("UPDATE users SET modseq = modseq + {} WHERE id = ?1 RETURNING modseq", some.len()), [folder.user_id], |r| r.get(0))?;
                let first = last - some.len() as i64;
                done += tx.execute(
                    &format!(
                        "UPDATE items SET flags = {flags}, modseq = n.number, writer = ?1 \
                         FROM (SELECT id, {first} + ROW_NUMBER() OVER (ORDER BY modseq, id) AS number FROM items WHERE id IN ({})) AS n \
                         WHERE items.id = n.id AND items.folder_id = ?2 AND items.flags & {BIT} = {was}",
                        sql_list(some)
                    ),
                    params![writer, folder.id],
                )?;
                tx.commit()?;
            }
            self.notify(folder.user_id, folder.id);
        }
        Ok(done)
    }

    /// Replace the MIME content of a mail item (drafts, attachments taken
    /// out of a message). On litigation hold the message it was is kept,
    /// unless it was a draft.
    pub fn replace_mime(&self, id: i64, raw: &[u8], writer: &str) -> Result<()> {
        let item = self.item(id)?.ok_or_else(|| anyhow!("item not found"))?;
        let meta = mime::parse_meta(raw).for_lists();
        let recipients = Recipients { to: meta.to.clone(), cc: meta.cc.clone(), bcc: meta.bcc.clone(), reply_to: meta.reply_to.clone() };
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let modseq = Self::next_modseq(&tx, item.user_id)?;
            if item.flags & crate::model::flags::DRAFT == 0 {
                tx.execute(&crate::compliance::hold_copy("i.id"), params![id, now(), writer])?;
            }
            tx.execute(
                "UPDATE items SET mime = ?1, size = ?2, subject = ?3, sender = ?4, recipients = ?5, preview = ?6, has_attachments = ?7, message_id = ?8, modseq = ?9, writer = ?10, body_text = ?12 WHERE id = ?11",
                params![
                    raw,
                    raw.len() as i64,
                    meta.subject,
                    meta.from.as_ref().map(|p| serde_json::to_string(p).unwrap_or_default()),
                    serde_json::to_string(&recipients)?,
                    meta.preview,
                    meta.has_attachments as i64,
                    meta.message_id,
                    modseq,
                    writer,
                    id,
                    meta.search_text,
                ],
            )?;
            // What a UID stands for never changes in IMAP: a mail program
            // would go on showing (and sending) the text it has.
            if item.imap_uid.is_some() {
                Self::number_for_imap(&tx, item.user_id, id)?;
            }
            tx.commit()?;
        }
        self.notify(item.user_id, item.folder_id);
        Ok(())
    }

    /// Move an item to another folder of the same mailbox. The item keeps
    /// its id; the old folder gets a tombstone, the new one sees an add.
    pub fn move_item(&self, id: i64, target_folder: i64, writer: &str) -> Result<()> {
        let item = self.item(id)?.ok_or_else(|| anyhow!("item not found"))?;
        if item.folder_id == target_folder {
            return Ok(());
        }
        let target = self.folder(target_folder)?.ok_or_else(|| anyhow!("target folder not found"))?;
        if target.user_id != item.user_id {
            bail!("cannot move items between mailboxes");
        }
        let from = {
            let mut db = self.db();
            let tx = db.transaction()?;
            // Where it is by now: another program may just have moved it.
            let from = tx.query_opt("SELECT folder_id FROM items WHERE id = ?1", [id], |r| r.get::<_, i64>(0))?.ok_or_else(|| anyhow!("item not found"))?;
            if from == target_folder {
                return Ok(());
            }
            let modseq = Self::next_modseq(&tx, item.user_id)?;
            tx.execute(
                "INSERT INTO tombstones (user_id, folder_id, item_id, modseq, writer) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![item.user_id, from, id, modseq, writer],
            )?;
            tx.execute(
                "UPDATE items SET folder_id = ?1, modseq = ?2, created_modseq = ?2, writer = ?3 WHERE id = ?4",
                params![target_folder, modseq, writer, id],
            )?;
            // A message arriving in a mailbox takes the next (highest) IMAP UID,
            // so UIDs stay ascending by arrival within each folder.
            if item.imap_uid.is_some() {
                Self::number_for_imap(&tx, item.user_id, id)?;
            }
            tx.commit()?;
            from
        };
        self.notify(item.user_id, from);
        self.notify(item.user_id, target_folder);
        if item.kind == ItemKind::Mail {
            self.learn_moved(id, from, &target, writer);
        }
        Ok(())
    }

    /// Copy an item into a folder (possibly of another mailbox). Returns the new id.
    pub fn copy_item(&self, id: i64, target_folder: i64, writer: &str) -> Result<i64> {
        let item = self.item(id)?.ok_or_else(|| anyhow!("item not found"))?;
        let target = self.folder(target_folder)?.ok_or_else(|| anyhow!("target folder not found"))?;
        if item.kind == ItemKind::Mail {
            // IMAP programs move by copying and deleting.
            let raw = self.mime(id)?.ok_or_else(|| anyhow!("item not found"))?;
            self.learn_moved(id, item.folder_id, &target, writer);
            self.insert_mail(NewMail { user_id: target.user_id, folder_id: target.id, mime: &raw, flags: item.flags, received: item.received, writer })
        } else {
            let data = item.data.clone().unwrap_or_default();
            self.insert_pim(target.user_id, target.id, item.kind, &data, item.uid.as_deref(), writer)
        }
    }

    pub fn delete_item(&self, id: i64, writer: &str) -> Result<()> {
        self.delete_item_if(id, writer, |_| true).map(|_| ())
    }

    /// Delete an item for good as long as it is still in this folder. Going
    /// through a long list takes time, and somebody may have taken it out of
    /// there meanwhile.
    pub fn delete_item_in(&self, id: i64, folder: i64, writer: &str) -> Result<bool> {
        self.delete_item_if(id, writer, |f| f == folder)
    }

    fn delete_item_if(&self, id: i64, writer: &str, goes: impl Fn(i64) -> bool) -> Result<bool> {
        let (user, folder) = {
            let mut db = self.db();
            let tx = db.transaction()?;
            let Some((user, folder)) = tx.query_opt("SELECT user_id, folder_id FROM items WHERE id = ?1", [id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? else { return Ok(false) };
            if !goes(folder) {
                return Ok(false);
            }
            let modseq = Self::next_modseq(&tx, user)?;
            tx.execute(
                "INSERT INTO tombstones (user_id, folder_id, item_id, modseq, writer) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![user, folder, id, modseq, writer],
            )?;
            tx.execute(&crate::compliance::hold_copy("i.id"), params![id, now(), writer])?;
            tx.execute("DELETE FROM items WHERE id = ?1", [id])?;
            tx.commit()?;
            (user, folder)
        };
        self.notify(user, folder);
        Ok(true)
    }

    pub fn item(&self, id: i64) -> Result<Option<Item>> {
        self.db_read().query_row(&format!("SELECT {ITEM_COLUMNS} FROM items WHERE id = ?1"), [id], item_from_row).optional()
    }

    /// The calendar text of a meeting message, which lists leave out.
    pub fn meeting_text(&self, item: &Item) -> Option<String> {
        item.data.clone().or_else(|| self.item(item.id).ok().flatten()?.data)
    }

    pub fn mime(&self, id: i64) -> Result<Option<Vec<u8>>> {
        Ok(self.db_read().query_row("SELECT mime FROM items WHERE id = ?1", [id], |r| r.get::<_, Option<Vec<u8>>>(0)).optional()?.flatten())
    }

    /// Items of a folder, newest first.
    pub fn items(&self, folder_id: i64, offset: i64, limit: i64) -> Result<Vec<Item>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {} FROM items i WHERE i.folder_id = ?1 ORDER BY i.received DESC, i.id DESC LIMIT ?2 OFFSET ?3", list_columns()))?;
        let rows = st.query_map(params![folder_id, limit, offset], item_from_row)?;
        Ok(rows)
    }

    /// All mail items in a folder, ordered by IMAP UID ascending — the message
    /// sequence an IMAP client sees. (Backs SELECT/FETCH/SEARCH.)
    pub fn mailbox_items(&self, folder_id: i64) -> Result<Vec<Item>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {} FROM items i WHERE i.folder_id = ?1 AND i.kind = 'mail' ORDER BY i.imap_uid", list_columns()))?;
        st.query_map([folder_id], item_from_row)
    }

    /// IMAP's view of a folder without the message data: (UID, item id,
    /// flags) of its mail in UID order (SELECT, STATUS and IDLE ask often).
    pub fn mailbox_uids(&self, folder_id: i64) -> Result<Vec<(i64, i64, i64)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT imap_uid, id, flags FROM items WHERE folder_id = ?1 AND kind = 'mail' AND imap_uid IS NOT NULL ORDER BY imap_uid")?;
        st.query_map([folder_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    }

    /// Message-ID, subject, sender (JSON) and arrival time of the mail in a
    /// folder (what a mailbox import compares against).
    pub fn folder_mail_keys(&self, folder_id: i64) -> Result<Vec<MailKeyRow>> {
        let db = self.db_read();
        let st = db.prepare("SELECT message_id, subject, sender, received FROM items WHERE folder_id = ?1 AND kind = 'mail'")?;
        st.query_map([folder_id], |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default(), r.get(2)?, r.get(3)?)))
    }

    /// The IMAP UID the next message of a mailbox gets.
    pub fn imap_uidnext(&self, user_id: i64) -> Result<i64> {
        let (newest, last): (i64, i64) = self.db_read().query_row("SELECT (SELECT COALESCE(MAX(imap_uid), 0) FROM items WHERE user_id = ?1), last_imap_uid FROM users WHERE id = ?1", [user_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(newest.max(last) + 1)
    }

    /// Items by their numbers, each with its size, loaded while they are
    /// gone through.
    pub fn items_by_number(&self, rows: Vec<(i64, i64)>) -> Portions<'_, Item> {
        Portions::new(rows, |ids| {
            let sql = format!("SELECT {} FROM items i WHERE i.id IN ({})", list_columns(), sql_list(ids));
            let mut found: HashMap<i64, Item> = self.db_read().query_all(&sql, params![], item_from_row)?.into_iter().map(|i| (i.id, i)).collect();
            Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
        })
    }

    /// The same without what only the item itself needs: of contacts, tasks
    /// and notes there is only what every item has. To search and sort by.
    pub fn outlines(&self, rows: Vec<(i64, i64)>) -> Portions<'_, Item> {
        Portions::new(rows, |ids| {
            let column = |c: &str| if c == "data" { "CASE WHEN i.kind = 'event' THEN i.data END".to_string() } else { format!("i.{c}") };
            let sql = format!("SELECT {} FROM items i WHERE i.id IN ({})", ITEM_COLUMNS.split(", ").map(column).collect::<Vec<_>>().join(", "), sql_list(ids));
            let mut found: HashMap<i64, Item> = self.db_read().query_all(&sql, params![], item_from_row)?.into_iter().map(|i| (i.id, i)).collect();
            Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
        })
    }

    /// The items of a folder as [`Store::items`] has them: only their numbers
    /// and sizes.
    pub fn numbers_in(&self, folder_id: i64, limit: i64) -> Result<Vec<(i64, i64)>> {
        self.db_read().query_all(&format!("SELECT id, {LIST_SIZE} FROM items WHERE folder_id = ?1 ORDER BY received DESC, id DESC LIMIT ?2"), params![folder_id, limit], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Calendar items that may have occurrences in `[from, to)`.
    pub fn events_in_range(&self, folder_id: i64, from: i64, to: i64) -> Result<Portions<'_, Item>> {
        let rows = self.db_read().query_all(
            "SELECT id, COALESCE(octet_length(data), 0) FROM items WHERE folder_id = ?1 AND kind = 'event' AND range_start < ?3 AND (range_end IS NULL OR range_end > ?2) ORDER BY id",
            params![folder_id, from, to],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(self.items_by_number(rows))
    }

    /// The contacts, tasks, notes or events of some folders, newest first.
    pub fn items_of_kind(&self, folders: &[i64], kind: ItemKind, limit: i64) -> Result<Portions<'_, Item>> {
        if folders.is_empty() {
            return Ok(self.items_by_number(Vec::new()));
        }
        let rows = self.db_read().query_all(
            &format!("SELECT id, COALESCE(octet_length(data), 0) FROM items WHERE folder_id IN ({}) AND kind = ?1 ORDER BY received DESC, id DESC LIMIT ?2", sql_list(folders)),
            params![kind.as_str(), limit],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(self.items_by_number(rows))
    }

    /// The folders of a mailbox that hold its contacts.
    pub fn contact_folders(&self, user_id: i64) -> Result<Vec<i64>> {
        Ok(self.folders(user_id)?.into_iter().filter(|f| f.class == model::FolderClass::Contacts).map(|f| f.id).collect())
    }

    /// All contacts, tasks, notes or events in these folders, in the order they
    /// came.
    pub fn items_in(&self, folders: &[i64], kind: ItemKind) -> Result<Portions<'_, Item>> {
        if folders.is_empty() {
            return Ok(self.items_by_number(Vec::new()));
        }
        let rows = self.db_read().query_all(
            &format!("SELECT id, COALESCE(octet_length(data), 0) FROM items WHERE folder_id IN ({}) AND kind = ?1 ORDER BY id", sql_list(folders)),
            [kind.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(self.items_by_number(rows))
    }

    /// The messages of a folder from one of `senders` (addresses in lower
    /// case), newest first.
    pub fn mail_from(&self, folder_id: i64, senders: &[String]) -> Result<Vec<i64>> {
        let senders: std::collections::HashSet<&str> = senders.iter().map(String::as_str).collect();
        let is_one = |sender: String| serde_json::from_str::<Person>(&sender).is_ok_and(|p| senders.contains(p.email.trim().to_ascii_lowercase().as_str()));
        let mut found = Vec::new();
        self.db_read().query_all(
            "SELECT id, sender FROM items WHERE folder_id = ?1 AND kind = 'mail' AND sender IS NOT NULL ORDER BY received DESC, id DESC LIMIT 200000",
            [folder_id],
            |r| {
                if is_one(r.get(1)?) {
                    found.push(r.get(0)?);
                }
                Ok(())
            },
        )?;
        Ok(found)
    }

    /// Mail items with this `Message-ID` in every mailbox (for recall).
    pub fn mail_by_message_id(&self, message_id: &str) -> Result<Vec<Item>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {} FROM items i WHERE i.kind = 'mail' AND {SAME_MESSAGE} ORDER BY i.user_id, i.id", list_columns()))?;
        let rows = st.query_map([message_id], item_from_row)?;
        Ok(rows)
    }

    /// Whether this mailbox has a message with this `Message-ID`.
    pub fn has_message(&self, user_id: i64, message_id: &str) -> Result<bool> {
        let found: Option<i64> = self.db_read().query_opt(&format!("SELECT i.id FROM items i WHERE {SAME_MESSAGE} AND i.user_id = ?2 AND i.kind = 'mail' LIMIT 1"), params![message_id, user_id], |r| r.get(0))?;
        Ok(found.is_some())
    }

    pub fn items_by_uid(&self, user_id: i64, uid: &str) -> Result<Vec<Item>> {
        let db = self.db_read();
        let st = db.prepare(&format!("SELECT {ITEM_COLUMNS} FROM items WHERE user_id = ?1 AND uid = ?2"))?;
        let rows = st.query_map(params![user_id, uid], item_from_row)?;
        Ok(rows)
    }


    /// Whether one of the mailbox's contacts has this very address. Mail
    /// from contacts isn't junk, so a piece of an address ("From: <de>") or
    /// a word from a contact's notes must not do.
    pub fn is_contact(&self, user_id: i64, address: &str) -> Result<bool> {
        let address = address.trim();
        if address.len() > 320 || !address.split_once('@').is_some_and(|(l, d)| !l.is_empty() && !d.is_empty()) {
            return Ok(false);
        }
        // Asked for each message that comes in: only these folders are read,
        // not the whole mailbox.
        let folders = self.contact_folders(user_id)?;
        if folders.is_empty() {
            return Ok(false);
        }
        let found = self.db_read().query_all(
            &format!("SELECT data FROM items WHERE folder_id IN ({}) AND kind = 'contact' AND data LIKE ?1 ESCAPE '\\'", sql_list(&folders)),
            [format!("%{}%", crate::db::like_literal(address))],
            |r| r.get::<_, Option<String>>(0),
        )?;
        // Programs also keep them as `"Max" <max@example.com>`.
        let bare = |e: &str| match (e.rfind('<'), e.rfind('>')) {
            (Some(a), Some(b)) if a < b => e[a + 1..b].trim().to_lowercase(),
            _ => e.trim().to_lowercase(),
        };
        let address = address.to_lowercase();
        Ok(found
            .into_iter()
            .filter_map(|data| serde_json::from_str::<model::Contact>(&data?).ok())
            .any(|c| c.emails.iter().any(|e| bare(e) == address)))
    }

    /// Simple full-text search over subject, sender, recipients, preview, the
    /// full body text and attachment names, and (for PIM items) the JSON data.
    /// All words must match (the first 30 are looked for).
    pub fn search(&self, user_id: i64, folder_ids: &[i64], query: &str, limit: i64) -> Result<Vec<Item>> {
        self.items_by_number(self.search_numbers(user_id, folder_ids, None, query, limit)?).collect()
    }

    /// What [`Store::search`] finds, or only what is of one `kind`: the
    /// numbers and sizes.
    pub fn search_numbers(&self, user_id: i64, folder_ids: &[i64], kind: Option<ItemKind>, query: &str, limit: i64) -> Result<Vec<(i64, i64)>> {
        let words: Vec<String> = query.split_whitespace().map(|w| format!("%{}%", w.replace(['%', '_'], ""))).filter(|w| w.len() > 2).take(30).collect();
        let db = self.db_read();
        let mut sql = format!("SELECT i.id, {LIST_SIZE} FROM items i WHERE i.user_id = ?1");
        if !folder_ids.is_empty() {
            sql.push_str(&format!(" AND i.folder_id IN ({})", sql_list(folder_ids)));
        }
        if let Some(kind) = kind {
            sql.push_str(&format!(" AND i.kind = '{}'", kind.as_str()));
        }
        for i in 0..words.len() {
            let p = i + 2;
            sql.push_str(&format!(
                " AND (i.subject LIKE ?{p} OR COALESCE(i.sender, '') LIKE ?{p} OR i.recipients LIKE ?{p} OR i.preview LIKE ?{p} OR COALESCE(i.body_text, '') LIKE ?{p} OR COALESCE(i.data, '') LIKE ?{p})"
            ));
        }
        sql.push_str(&format!(" ORDER BY i.received DESC LIMIT {}", limit.max(1)));
        let mut values: Vec<crate::db::Val> = vec![user_id.into()];
        values.extend(words.into_iter().map(crate::db::Val::from));
        db.query_all(&sql, values, |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// What a client that is at `from` has to be told about a folder: what
    /// was changed or deleted, and when there is no more of that, what is
    /// new. Each in the order it happened, and about `most` of them.
    pub fn changes(&self, folder: &Folder, from: SyncPoint, of: Interest, most: usize) -> Result<Changes> {
        // First: what happens from now on is told next time.
        let current = self.current_modseq(folder.user_id)?;
        let q = ChangeQueries::new(folder.id, from, current, of);
        let db = self.db_read();
        let mut out = Changes { list: Vec::new(), then: SyncPoint { changed: current, added: from.added }, more: false };
        // One that has nothing yet has nothing to change or delete.
        if from.added > 0 {
            let (old, a) = q.first(&db, &q.old, OF_OLD, most, current)?;
            let (gone, b) = q.first(&db, &q.gone, OF_GONE, most, current)?;
            let upto = a.min(b);
            let mut rows: Vec<(ChangeKind, Numbered)> = old.into_iter().map(|r| (ChangeKind::Update, r)).chain(gone.into_iter().map(|r| (ChangeKind::Delete, r))).filter(|(_, r)| r.0 <= upto).collect();
            rows.sort_by_key(|(_, r)| r.0);
            out.then.changed = upto;
            out.more = upto < current;
            let last = rows.last().map(|(_, r)| r.0);
            out.list.extend(rows.into_iter().map(|(kind, (at, item_id, size))| {
                let then = if Some(at) == last { out.then } else { SyncPoint { changed: at, added: from.added } };
                Change { kind, item_id, size, then }
            }));
        }
        if !out.more {
            let (rows, upto) = q.first(&db, &q.new, OF_NEW, most.saturating_sub(out.list.len()).max(1), current)?;
            out.then.added = upto;
            out.more = upto < current;
            let last = rows.last().map(|r| r.0);
            match last {
                // Nothing new: who knows the changes is up to date.
                None => {
                    let done = out.then;
                    let end = SyncPoint { added: from.added, ..done };
                    out.list.iter_mut().filter(|c| c.then == end).for_each(|c| c.then = done);
                }
                Some(last) => out.list.extend(rows.into_iter().map(|(at, item_id, size)| {
                    let then = if at == last { out.then } else { SyncPoint { changed: current, added: at } };
                    Change { kind: ChangeKind::Add, item_id, size, then }
                })),
            }
        }
        Ok(out)
    }

    /// How many changes a client that is at `from` has to be told.
    pub fn count_changes(&self, folder: &Folder, from: SyncPoint, of: Interest) -> Result<i64> {
        let q = ChangeQueries::new(folder.id, from, self.current_modseq(folder.user_id)?, of);
        let db = self.db_read();
        let count = |from: &str| db.query_row(&format!("SELECT COUNT(*) FROM {from}"), q.writer.clone(), |r| r.get::<_, i64>(0));
        Ok(if from.added > 0 { count(&q.old)? + count(&q.gone)? } else { 0 } + count(&q.new)?)
    }

    /// Whether there is something to tell a client that is at `from` (Ping,
    /// notifications). Changes made by `not_by` don't count.
    pub fn has_changes(&self, folder_id: i64, from: SyncPoint, not_by: Option<&str>) -> Result<bool> {
        // One that was still fetching the folder goes on with that.
        if from.added < from.changed {
            return Ok(true);
        }
        let q = ChangeQueries::new(folder_id, from, i64::MAX, Interest { not_by, since: None });
        let db = self.db_read();
        for from in [&q.old, &q.new, &q.gone] {
            if db.query_opt(&format!("SELECT 1 FROM {from} LIMIT 1"), q.writer.clone(), |r| r.get::<_, i64>(0))?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The first `most` changes in all folders of a mailbox after `since`. A
    /// message that was moved is deleted from the old folder first.
    pub fn mailbox_changes(&self, user_id: i64, since: i64, most: usize) -> Result<MailboxChanges> {
        let current = self.current_modseq(user_id)?;
        let folders = format!("folder_id IN (SELECT id FROM folders WHERE user_id = {user_id} AND deleted = 0) AND modseq > {since} AND modseq <= {current}");
        let q = ChangeQueries {
            old: format!("items WHERE {folders} AND created_modseq <= {since}"),
            gone: format!("tombstones t WHERE {folders} AND NOT EXISTS (SELECT 1 FROM items i WHERE i.id = t.item_id AND i.folder_id = t.folder_id)"),
            new: format!("items WHERE {folders} AND created_modseq > {since}"),
            writer: Vec::new(),
        };
        let db = self.db_read();
        let mut list = Vec::new();
        let mut upto = current;
        for (kind, from, columns) in [(ChangeKind::Delete, &q.gone, OF_GONE), (ChangeKind::Update, &q.old, OF_OLD), (ChangeKind::Add, &q.new, OF_OLD)] {
            // One that has nothing yet has nothing to delete.
            if since > 0 || kind != ChangeKind::Delete {
                let (rows, all) = q.first(&db, from, columns, most, current)?;
                upto = upto.min(all);
                list.extend(rows.into_iter().map(|(at, item_id, size)| (at, Change { kind, item_id, size, then: SyncPoint::at(at) })));
            }
        }
        list.retain(|c: &(i64, Change)| c.0 <= upto);
        list.sort_by_key(|c| c.0);
        Ok(MailboxChanges { list, upto, current })
    }

    /// Forgets old deletions, all but the newest [`KEPT_DELETIONS`] of each
    /// mailbox. A client that last asked before that would never hear of
    /// them, so it has to start over (see [`Store::forgotten`]), as a phone
    /// that hasn't been seen for `days`.
    pub fn prune(&self, days: i64) -> Result<()> {
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            let newest: Vec<(i64, i64)> = tx.query_all(
                &format!("SELECT user_id, modseq FROM (SELECT user_id, modseq, ROW_NUMBER() OVER (PARTITION BY user_id ORDER BY modseq DESC) AS n FROM tombstones) AS t WHERE n = {}", KEPT_DELETIONS + 1),
                params![],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            for (user, upto) in newest {
                tx.execute("DELETE FROM tombstones WHERE user_id = ?1 AND modseq <= ?2", [user, upto])?;
                tx.execute("UPDATE users SET forgotten_modseq = ?2 WHERE id = ?1", [user, upto])?;
                tx.execute("DELETE FROM sync_keys WHERE user_id = ?1 AND modseq < ?2 AND collection <> 'hierarchy'", [user, upto])?;
            }
            // A phone in use keeps the ones of folders where nothing happens.
            tx.execute(
                "DELETE FROM sync_keys WHERE created < ?1 AND NOT EXISTS (SELECT 1 FROM devices d WHERE d.user_id = sync_keys.user_id AND d.device_id = sync_keys.device_id AND d.last_seen >= ?1)",
                [now() - days * 86_400],
            )?;
            tx.execute("DELETE FROM sessions WHERE expires < ?1", [now()])?;
            tx.commit()?;
        }
        self.prune_push_subscriptions()
    }

    /// Deletions in this mailbox up to this change number may have been
    /// forgotten: a client that knows only what was before it starts over.
    pub fn forgotten(&self, user_id: i64) -> Result<i64> {
        self.db_read().query_row("SELECT forgotten_modseq FROM users WHERE id = ?1", [user_id], |r| r.get(0))
    }

    // ----------------------------------------------------- sync bookkeeping

    /// Store a sync key of a device and collection (ActiveSync) with the
    /// point it stands for. Older keys than the previous one are dropped.
    pub fn save_sync_key(&self, user_id: i64, device: &str, collection: &str, key: i64, point: SyncPoint) -> Result<()> {
        let db = self.db();
        db.execute(
            "INSERT INTO sync_keys (user_id, device_id, collection, sync_key, modseq, added, created) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT (user_id, device_id, collection, sync_key) DO UPDATE SET modseq = excluded.modseq, added = excluded.added, created = excluded.created",
            params![user_id, device, collection, key, point.changed, point.added, now()],
        )?;
        db.execute(
            "DELETE FROM sync_keys WHERE user_id = ?1 AND device_id = ?2 AND collection = ?3 AND sync_key < CAST(?4 AS BIGINT) - 1",
            params![user_id, device, collection, key],
        )?;
        Ok(())
    }

    pub fn sync_key(&self, user_id: i64, device: &str, collection: &str, key: i64) -> Result<Option<SyncPoint>> {
        self
            .db_read()
            .query_row(
                "SELECT modseq, added FROM sync_keys WHERE user_id = ?1 AND device_id = ?2 AND collection = ?3 AND sync_key = ?4",
                params![user_id, device, collection, key],
                |r| point_from(r, 0),
            )
            .optional()
    }

    pub fn latest_sync_key(&self, user_id: i64, device: &str, collection: &str) -> Result<Option<(i64, SyncPoint)>> {
        self
            .db_read()
            .query_row(
                "SELECT sync_key, modseq, added FROM sync_keys WHERE user_id = ?1 AND device_id = ?2 AND collection = ?3 ORDER BY sync_key DESC LIMIT 1",
                params![user_id, device, collection],
                |r| Ok((r.get(0)?, point_from(r, 1)?)),
            )
            .optional()
    }

    pub fn reset_sync(&self, user_id: i64, device: &str, collection: Option<&str>) -> Result<()> {
        let db = self.db();
        match collection {
            Some(c) => db.execute("DELETE FROM sync_keys WHERE user_id = ?1 AND device_id = ?2 AND collection = ?3", params![user_id, device, c])?,
            None => db.execute("DELETE FROM sync_keys WHERE user_id = ?1 AND device_id = ?2", params![user_id, device])?,
        };
        Ok(())
    }

    pub fn device_state(&self, user_id: i64, device: &str, key: &str) -> Result<Option<String>> {
        self
            .db_read()
            .query_row("SELECT value FROM device_state WHERE user_id = ?1 AND device_id = ?2 AND key = ?3", params![user_id, device, key], |r| r.get(0))
            .optional()
    }

    pub fn set_device_state(&self, user_id: i64, device: &str, key: &str, value: &str) -> Result<()> {
        self.db().execute("INSERT INTO device_state (user_id, device_id, key, value) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (user_id, device_id, key) DO UPDATE SET value = excluded.value", params![user_id, device, key, value])?;
        Ok(())
    }

    // ------------------------------------------------------------ devices

    /// The device a request comes from, noted with when it was last seen (to
    /// the minute, as writing holds up everybody else). When an account has
    /// [`MAX_DEVICES`], a new one takes the place of the one not seen for the
    /// longest; `None` when an administrator has blocked them all.
    pub fn touch_device(&self, user_id: i64, device: &str, device_type: &str, user_agent: &str) -> Result<Option<Device>> {
        let t = now();
        let device_type: String = device_type.chars().take(100).collect();
        let user_agent: String = user_agent.chars().take(300).collect();
        let known = self.device(user_id, device)?;
        if known.as_ref().is_some_and(|d| t - d.last_seen < 60 && d.device_type == device_type && (user_agent.is_empty() || d.user_agent == user_agent)) {
            return Ok(known);
        }
        {
            let mut db = self.db();
            let tx = db.transaction()?;
            if known.is_none() && tx.query_row("SELECT COUNT(*) FROM devices WHERE user_id = ?1", [user_id], |r| r.get::<_, i64>(0))? >= MAX_DEVICES {
                let longest = tx.query_opt("SELECT device_id FROM devices WHERE user_id = ?1 AND blocked = 0 ORDER BY last_seen, device_id LIMIT 1", [user_id], |r| r.get::<_, String>(0))?;
                let Some(longest) = longest else { return Ok(None) };
                Self::forget_device(&tx, user_id, &longest)?;
            }
            tx.execute(
                "INSERT INTO devices (user_id, device_id, device_type, user_agent, first_seen, last_seen) VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(user_id, device_id) DO UPDATE SET last_seen = excluded.last_seen, device_type = excluded.device_type, user_agent = CASE WHEN excluded.user_agent = '' THEN devices.user_agent ELSE excluded.user_agent END",
                params![user_id, device, device_type, user_agent, t],
            )?;
            tx.commit()?;
        }
        self.device(user_id, device)
    }

    pub fn device(&self, user_id: i64, device: &str) -> Result<Option<Device>> {
        self
            .db_read()
            .query_row(
                "SELECT user_id, device_id, device_type, user_agent, info, policy_key, blocked, first_seen, last_seen, ip, protocol FROM devices WHERE user_id = ?1 AND device_id = ?2",
                params![user_id, device],
                device_from_row,
            )
            .optional()
    }

    pub fn devices(&self, user_id: Option<i64>) -> Result<Vec<Device>> {
        let db = self.db_read();
        let st = db.prepare(
            // CAST so PostgreSQL can infer the parameter type (a bare `?1 IS
            // NULL` leaves it undetermined); harmless under SQLite.
            "SELECT user_id, device_id, device_type, user_agent, info, policy_key, blocked, first_seen, last_seen, ip, protocol FROM devices WHERE CAST(?1 AS BIGINT) IS NULL OR user_id = CAST(?1 AS BIGINT) ORDER BY last_seen DESC",
        )?;
        let rows = st.query_map([user_id], device_from_row)?;
        Ok(rows)
    }

    pub fn set_device_info(&self, user_id: i64, device: &str, info: &serde_json::Value) -> Result<()> {
        self.db().execute("UPDATE devices SET info = ?1 WHERE user_id = ?2 AND device_id = ?3", params![info.to_string(), user_id, device])?;
        Ok(())
    }

    pub fn set_policy_key(&self, user_id: i64, device: &str, key: i64) -> Result<()> {
        self.db().execute("UPDATE devices SET policy_key = ?1 WHERE user_id = ?2 AND device_id = ?3", params![key, user_id, device])?;
        Ok(())
    }

    pub fn set_blocked(&self, user_id: i64, device: &str, blocked: bool) -> Result<()> {
        self.db().execute("UPDATE devices SET blocked = ?1 WHERE user_id = ?2 AND device_id = ?3", params![blocked as i64, user_id, device])?;
        Ok(())
    }

    /// Where a device comes from and what it speaks, noted when it changes.
    pub fn device_comes_from(&self, d: &Device, ip: &str, protocol: &str) -> Result<()> {
        if d.ip == ip && d.protocol == protocol {
            return Ok(());
        }
        let protocol: String = protocol.chars().take(20).collect();
        self.db().execute("UPDATE devices SET ip = ?1, protocol = ?2 WHERE user_id = ?3 AND device_id = ?4", params![ip, protocol, d.user_id, &d.device_id])?;
        Ok(())
    }

    pub fn remove_device(&self, user_id: i64, device: &str) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        Self::forget_device(&tx, user_id, device)?;
        tx.commit()
    }

    fn forget_device(tx: &crate::db::Tx<'_>, user_id: i64, device: &str) -> Result<()> {
        for table in ["devices", "sync_keys", "device_state", "device_sign_ins"] {
            tx.execute(&format!("DELETE FROM {table} WHERE user_id = ?1 AND device_id = ?2"), params![user_id, device])?;
        }
        Ok(())
    }

    // -------------------------------------------------------------- queue

    pub fn enqueue(&self, sender: &str, recipients: &[String], raw: &[u8]) -> Result<i64> {
        self.room_for(raw.len())?;
        let db = self.db();
        let id: i64 = db.query_row(
            "INSERT INTO queue (sender, recipients, mime, next_attempt, created) VALUES (?1, ?2, ?3, ?4, ?4) RETURNING id",
            params![sender, serde_json::to_string(recipients)?, raw, now()],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    /// Messages whose next attempt is due, longest waiting first: their ids
    /// and recipients.
    pub fn due_messages(&self, limit: i64) -> Result<Vec<(i64, Vec<String>)>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, recipients FROM queue WHERE next_attempt <= ?1 ORDER BY next_attempt, id LIMIT ?2")?;
        st.query_map(params![now(), limit], |r| {
            let recipients: String = r.get(1)?;
            Ok((r.get(0)?, serde_json::from_str(&recipients).unwrap_or_default()))
        })
    }

    /// A message for an attempt to deliver it. The attempt counts from here
    /// on: one that breaks off, or whose outcome can't be written (a full
    /// disk), comes again after `pause` seconds (told the attempts before),
    /// not at once and over and over.
    pub fn start_attempt(&self, id: i64, pause: impl Fn(i64) -> i64) -> Result<Option<QueuedMessage>> {
        let db = self.db();
        let msg = db.query_row("SELECT id, sender, recipients, mime, attempts, next_attempt, created, last_error FROM queue WHERE id = ?1", [id], queue_from_row).optional()?;
        if let Some(m) = &msg {
            db.execute("UPDATE queue SET attempts = attempts + 1, next_attempt = ?2 WHERE id = ?1", params![id, now() + pause(m.attempts)])?;
        }
        Ok(msg)
    }

    /// The whole queue with all contents.
    #[cfg(test)]
    pub fn queue(&self) -> Result<Vec<QueuedMessage>> {
        let db = self.db_read();
        let st = db.prepare("SELECT id, sender, recipients, mime, attempts, next_attempt, created, last_error FROM queue ORDER BY created")?;
        let rows = st.query_map(params![], queue_from_row)?;
        Ok(rows)
    }

    /// Runs `each` with every message of the queue, oldest first, and its
    /// size, until it returns `false`. Of the message only the beginning is
    /// there, with the header.
    pub fn each_queued(&self, mut each: impl FnMut(QueuedMessage, i64) -> bool) -> Result<()> {
        let ids: Vec<i64> = self.db_read().query_all("SELECT id FROM queue ORDER BY created, id", params![], |r| r.get(0))?;
        for some in ids.chunks(200) {
            let sql = format!(
                "SELECT id, sender, recipients, substr(mime, 1, 16384), attempts, next_attempt, created, last_error, octet_length(mime) FROM queue WHERE id IN ({}) ORDER BY created, id",
                sql_list(some)
            );
            let rows = self.db_read().query_all(&sql, params![], |r| Ok((queue_from_row(r)?, r.get(8)?)))?;
            if !rows.into_iter().all(|(m, size)| each(m, size)) {
                break;
            }
        }
        Ok(())
    }

    /// A message of the queue, without its text.
    pub fn queued(&self, id: i64) -> Result<Option<QueuedMessage>> {
        self.db_read()
            .query_row("SELECT id, sender, recipients, substr(mime, 1, 0), attempts, next_attempt, created, last_error FROM queue WHERE id = ?1", [id], queue_from_row)
            .optional()
    }

    /// How many messages wait, and how many of them were tried before.
    pub fn queue_length(&self) -> Result<(i64, i64)> {
        self.db_read().query_row("SELECT COUNT(*), COUNT(CASE WHEN attempts > 0 THEN 1 END) FROM queue", params![], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    /// Keep only the recipients still to be tried and schedule the next attempt.
    /// An attempt (see [`Store::start_attempt`]) didn't reach `recipients`.
    pub fn defer(&self, id: i64, recipients: &[String], next_attempt: i64, error: &str) -> Result<()> {
        self.db().execute(
            "UPDATE queue SET recipients = ?1, next_attempt = ?2, last_error = ?3 WHERE id = ?4",
            params![serde_json::to_string(recipients)?, next_attempt, error, id],
        )?;
        Ok(())
    }

    pub fn retry_now(&self, id: i64) -> Result<()> {
        self.db().execute("UPDATE queue SET next_attempt = ?1 WHERE id = ?2", params![now(), id])?;
        Ok(())
    }

    pub fn dequeue(&self, id: i64) -> Result<()> {
        self.db().execute("DELETE FROM queue WHERE id = ?1", [id])?;
        Ok(())
    }

    // --------------------------------------------------------------- dkim

    pub fn dkim(&self, domain: &str) -> Result<Option<DkimKey>> {
        self
            .db_read()
            .query_row("SELECT domain, selector, private_key, public_key FROM dkim WHERE domain = ?1", [domain.to_ascii_lowercase()], |r| {
                Ok(DkimKey { domain: r.get(0)?, selector: r.get(1)?, private_key: r.get(2)?, public_key: r.get(3)? })
            })
            .optional()
    }

    pub fn set_dkim(&self, key: &DkimKey) -> Result<()> {
        self.db().execute(
            "INSERT INTO dkim (domain, selector, private_key, public_key, created) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (domain) DO UPDATE SET selector = excluded.selector, private_key = excluded.private_key, public_key = excluded.public_key, created = excluded.created",
            params![&key.domain, &key.selector, &key.private_key, &key.public_key, now()],
        )?;
        Ok(())
    }

    // ----------------------------------------------------------- sessions

    pub fn create_session(&self, user_id: i64, lifetime: i64) -> Result<String> {
        self.create_session_from(user_id, lifetime, &SessionOrigin::default())
    }

    /// A session with where it was started, so the account can see and end
    /// its sign-ins.
    pub fn create_session_from(&self, user_id: i64, lifetime: i64, origin: &SessionOrigin) -> Result<String> {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes);
        let token = hex::encode(bytes);
        let agent: String = origin.agent.chars().take(300).collect();
        self.db().execute(
            "INSERT INTO sessions (token, user_id, created, expires, kind, agent, ip, last_seen) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?3)",
            params![kept_token(&token), user_id, now(), now() + lifetime, origin.kind.clone(), agent, origin.ip.clone()],
        )?;
        Ok(token)
    }

    /// The account's sessions that haven't ended, newest use first.
    pub fn sessions_of(&self, user_id: i64) -> Result<Vec<SessionInfo>> {
        self.db_read().query_all(
            "SELECT token, created, expires, kind, agent, ip, last_seen FROM sessions WHERE user_id = ?1 AND expires > ?2 ORDER BY last_seen DESC, created DESC",
            params![user_id, now()],
            |r| {
                Ok(SessionInfo {
                    id: kept_id(&r.get::<_, String>(0)?, 16),
                    created: r.get(1)?,
                    expires: r.get(2)?,
                    kind: r.get(3)?,
                    agent: r.get(4)?,
                    ip: r.get(5)?,
                    last_seen: r.get(6)?,
                })
            },
        )
    }

    /// End one of the account's sessions by its [`session_id`]; `false` when
    /// there is none.
    pub fn end_session(&self, user_id: i64, id: &str) -> Result<bool> {
        let tokens = self.db_read().query_all("SELECT token FROM sessions WHERE user_id = ?1", params![user_id], |r| r.get::<_, String>(0))?;
        let Some(token) = tokens.into_iter().find(|t| kept_id(t, 16) == id) else { return Ok(false) };
        self.end_kept_session(&token)?;
        Ok(true)
    }

    /// End all of the account's sessions but `keep` (`""` for all of them).
    /// The browsers signed out this way get no notifications any more.
    pub fn end_other_sessions(&self, user_id: i64, keep: &str) -> Result<u64> {
        let keep = kept_token(keep);
        let db = self.db();
        db.execute("DELETE FROM push_subscriptions WHERE user_id = ?1 AND session <> ?2", params![user_id, &keep])?;
        db.execute("DELETE FROM sessions WHERE user_id = ?1 AND token <> ?2", params![user_id, &keep])
    }

    /// End a session, given as it is kept, and the notifications of its browser.
    fn end_kept_session(&self, kept: &str) -> Result<()> {
        let db = self.db();
        db.execute(
            "DELETE FROM push_subscriptions WHERE session = ?1 OR (session = ?2 AND user_id = (SELECT user_id FROM sessions WHERE token = ?1))",
            params![kept, crate::webpush::FROM_BEFORE],
        )?;
        db.execute("DELETE FROM sessions WHERE token = ?1", [kept])?;
        Ok(())
    }

    pub fn session_user(&self, token: &str) -> Result<Option<User>> {
        Ok(self.session(token)?.map(|(u, _)| u))
    }

    /// The account of a session and where it was started (`web`, `admin`).
    fn session(&self, token: &str) -> Result<Option<(User, String)>> {
        let found: Option<(i64, String)> = self
            .db()
            .query_row("SELECT user_id, kind FROM sessions WHERE token = ?1 AND expires > ?2", params![kept_token(token), now()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        match found {
            Some((id, kind)) => Ok(self.user(id)?.map(|u| (u, kind))),
            None => Ok(None),
        }
    }

    /// The account of a session the Admin Center started. A session of the
    /// web app doesn't open it: that one may come from single sign-on, lasts
    /// longer and never asked for what the Admin Center asks for.
    pub fn admin_session_user(&self, token: &str) -> Result<Option<User>> {
        Ok(self.session(token)?.filter(|(_, kind)| kind == ADMIN_SESSION).map(|(u, _)| u))
    }

    /// The account of a session of the web app (not one of the Admin Center,
    /// which ends after hours and stays with the Admin Center).
    pub fn web_session_user(&self, token: &str) -> Result<Option<User>> {
        Ok(self.session(token)?.filter(|(_, kind)| kind != ADMIN_SESSION).map(|(u, _)| u))
    }

    /// Keeps a session in use alive: its end moves to `lifetime` from now
    /// (at most once an hour). `true` when it moved, so the cookie is renewed
    /// too.
    pub fn renew_session(&self, token: &str, lifetime: i64) -> Result<bool> {
        let n = self.db().execute(
            "UPDATE sessions SET expires = ?1, last_seen = ?3 WHERE token = ?2 AND expires > ?3 AND expires < ?4",
            params![now() + lifetime, kept_token(token), now(), now() + lifetime - 3600],
        )?;
        Ok(n > 0)
    }

    pub fn delete_session(&self, token: &str) -> Result<()> {
        self.end_kept_session(&kept_token(token))
    }
}

/// Where a session was started.
#[derive(Debug, Clone, Default)]
pub struct SessionOrigin {
    /// `web` (the web app) or `admin` (the Admin Center).
    pub kind: String,
    /// The browser's User-Agent.
    pub agent: String,
    pub ip: String,
}

/// A session as its account sees it; never the token itself.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: String,
    pub created: i64,
    pub expires: i64,
    pub kind: String,
    pub agent: String,
    pub ip: String,
    pub last_seen: i64,
}

/// A session's public id: the start of the token's SHA-256.
pub fn session_id(token: &str) -> String {
    kept_id(&kept_token(token), 16)
}

/// How a session token or app password is kept in the database: as its
/// SHA-256, so a copy of the database (a backup, a dump) holds nothing that
/// signs in. They are long random values, so a plain hash is enough.
pub(crate) fn kept_token(token: &str) -> String {
    use sha2::Digest;
    format!("h:{}", hex::encode(sha2::Sha256::digest(token.as_bytes())))
}

/// The non-secret id shown for a kept token: the start of its hash.
pub(crate) fn kept_id(kept: &str, len: usize) -> String {
    kept.trim_start_matches("h:").chars().take(len).collect()
}

fn device_from_row(r: &Row) -> Result<Device> {
    let info: String = r.get(4)?;
    Ok(Device {
        user_id: r.get(0)?,
        device_id: r.get(1)?,
        device_type: r.get(2)?,
        user_agent: r.get(3)?,
        info: serde_json::from_str(&info).unwrap_or(serde_json::Value::Null),
        policy_key: r.get(5)?,
        blocked: r.get::<_, i64>(6)? != 0,
        first_seen: r.get(7)?,
        last_seen: r.get(8)?,
        ip: r.get(9)?,
        protocol: r.get(10)?,
    })
}

fn queue_from_row(r: &Row) -> Result<QueuedMessage> {
    let recipients: String = r.get(2)?;
    Ok(QueuedMessage {
        id: r.get(0)?,
        sender: r.get(1)?,
        recipients: serde_json::from_str(&recipients).unwrap_or_default(),
        mime: r.get(3)?,
        attempts: r.get(4)?,
        next_attempt: r.get(5)?,
        created: r.get(6)?,
        last_error: r.get(7)?,
    })
}

/// A calendar, contact, task or note item about to be written.
pub(crate) struct Pim<'a> {
    kind: ItemKind,
    data: &'a str,
    uid: Option<&'a str>,
    writer: &'a str,
    subject: String,
    range: (Option<i64>, Option<i64>),
}

impl<'a> Pim<'a> {
    pub(crate) fn of(kind: ItemKind, data: &'a str, uid: Option<&'a str>, writer: &'a str) -> Pim<'a> {
        let (subject, range) = pim_index(kind, data);
        Pim { kind, data, uid, writer, subject, range }
    }

    fn fits(&self) -> Result<()> {
        if self.data.len() > MAX_PIM {
            bail!(Refused("This is too large to be stored."));
        }
        Ok(())
    }

    /// Adds it to a folder, as part of `tx`: its id and the change's number.
    pub(crate) fn add(&self, tx: &crate::db::Tx, user_id: i64, folder_id: i64) -> Result<(i64, i64)> {
        self.fits()?;
        let modseq = Store::next_modseq(tx, user_id)?;
        let id = tx.query_row(
            "INSERT INTO items (user_id, folder_id, kind, uid, modseq, created_modseq, writer, received, size, subject, data, range_start, range_end, flags)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1) RETURNING id",
            params![user_id, folder_id, self.kind.as_str(), self.uid, modseq, self.writer, now(), self.data.len() as i64, &self.subject, self.data, self.range.0, self.range.1],
            |r| r.get(0),
        )?;
        Ok((id, modseq))
    }

    /// Writes it over an item there is, as part of `tx`: the change's number.
    pub(crate) fn write_over(&self, tx: &crate::db::Tx, user_id: i64, id: i64) -> Result<i64> {
        self.fits()?;
        let modseq = Store::next_modseq(tx, user_id)?;
        tx.execute(
            "UPDATE items SET data = ?1, subject = ?2, range_start = ?3, range_end = ?4, modseq = ?5, writer = ?6, size = ?7 WHERE id = ?8",
            params![self.data, &self.subject, self.range.0, self.range.1, modseq, self.writer, self.data.len() as i64, id],
        )?;
        Ok(modseq)
    }
}

/// Subject and time range of a PIM item for the index columns.
fn pim_index(kind: ItemKind, data: &str) -> (String, (Option<i64>, Option<i64>)) {
    match kind {
        ItemKind::Event => match serde_json::from_str::<model::Event>(data) {
            Ok(e) => (e.subject.clone(), (Some(e.start), e.last_end())),
            Err(_) => (String::new(), (None, None)),
        },
        ItemKind::Contact => (serde_json::from_str::<model::Contact>(data).map(|c| c.effective_name()).unwrap_or_default(), (None, None)),
        ItemKind::Task => (serde_json::from_str::<model::Task>(data).map(|t| t.subject).unwrap_or_default(), (None, None)),
        ItemKind::Note => (serde_json::from_str::<model::Note>(data).map(|t| t.subject).unwrap_or_default(), (None, None)),
        ItemKind::Mail => (String::new(), (None, None)),
    }
}

/// Settings kept as a JSON object. A part that can't be read (another version
/// wrote it) is left out instead of taking all the others with it: among them
/// are the ones that keep somebody out. An error when none can be read, for
/// the same reason.
pub(crate) fn lenient<T: serde::de::DeserializeOwned>(text: &str, what: &str) -> Result<T> {
    use serde_json::Value;
    let e = match serde_json::from_str(text) {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    let Ok(Value::Object(parts)) = serde_json::from_str(text) else { return Err(crate::db::Failure(format!("the {what} can't be read: {e}")).into()) };
    // Said once: some are read with every request.
    static SAID: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() < 1000 && said.insert(format!("{what}: {e}")) {
        tracing::error!("a part of the {what} can't be read and is left out: {e}");
    }
    drop(said);
    let readable: Value = parts.into_iter().filter(|(k, v)| serde_json::from_value::<T>(Value::from_iter([(k.clone(), v.clone())])).is_ok()).collect();
    Ok(serde_json::from_value(readable)?)
}

/// A table that is away (see [`Store::take_away`]); it is back when this goes.
#[cfg(test)]
pub(crate) struct Away(Store, &'static str);

#[cfg(test)]
impl Drop for Away {
    fn drop(&mut self) {
        self.0.db().execute_batch(&format!("ALTER TABLE away RENAME TO {}", self.1)).unwrap();
    }
}

#[cfg(test)]
impl Store {
    /// Take a table away for a moment. Whoever asks for it gets an error, as
    /// when the database can't be reached.
    pub(crate) fn take_away(&self, table: &'static str) -> Away {
        assert!(crate::db::TAKEN_AWAY.contains(&table), "add {table} to db::TAKEN_AWAY");
        self.db().execute_batch(&format!("ALTER TABLE {table} RENAME TO away")).unwrap();
        Away(self.clone(), table)
    }
}

/// The domains the server takes mail for (see [`Store::local_domains`]).
pub struct LocalDomains(std::collections::HashSet<String>);

impl LocalDomains {
    pub fn has(&self, domain: &str) -> bool {
        self.0.contains(&domain.trim().trim_end_matches('.').to_ascii_lowercase())
    }

    /// Whether an address belongs to one of them.
    pub fn has_address(&self, address: &str) -> bool {
        address.rsplit_once('@').is_some_and(|(_, d)| self.has(d))
    }
}

pub fn normalize_domain(name: &str) -> Result<String> {
    let name = name.trim().trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty() || !name.contains('.') || name.chars().any(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '.')) {
        bail!("invalid domain name {name:?}");
    }
    Ok(name)
}

/// The name of an account or a list the way it is stored: one line without
/// characters that turn the text around them, at most 200 characters.
pub fn shown_name(name: &str) -> String {
    let odd = |c: char| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    name.trim().chars().map(|c| if odd(c) { ' ' } else { c }).take(200).collect::<String>().trim().to_string()
}

pub fn normalize_address(address: &str) -> Result<String> {
    // (No longer than SMTP can carry.)
    if address.trim().len() > 254 {
        bail!("the address is too long");
    }
    let a = address.trim().to_ascii_lowercase();
    let Some((local, domain)) = a.rsplit_once('@') else { bail!("invalid address {address:?}") };
    if local.is_empty() || local.contains(['<', '>', '"', ',', ';', '@', '\\']) || local.contains(|c: char| c.is_whitespace() || c.is_control()) {
        bail!("invalid address {address:?}");
    }
    normalize_domain(domain)?;
    Ok(a)
}

#[cfg(test)]
pub(crate) fn test_store() -> (Store, User) {
    let s = Store::open_memory().unwrap();
    s.add_domain("example.com").unwrap();
    let u = s.create_user("niklas@example.com", "Niklas Linz", "secret", "user").unwrap();
    (s, u)
}

/// Two mail folders moved into each other at the same moment (see the drive's
/// test of the same kind).
#[cfg(test)]
#[test]
fn folders_moved_at_the_same_time_dont_hold_each_other() {
    let (s, u) = test_store();
    for i in 0..60 {
        let a = s.create_folder(u.id, None, &format!("a{i}"), FolderClass::Mail, "t").unwrap().id;
        let b = s.create_folder(u.id, None, &format!("b{i}"), FolderClass::Mail, "t").unwrap().id;
        let start = std::sync::Barrier::new(2);
        let into = |x: i64, y: i64| {
            start.wait();
            s.update_folder(x, None, Some(y)).is_ok()
        };
        let moved = std::thread::scope(|t| {
            let (one, two) = (t.spawn(|| into(a, b)), t.spawn(|| into(b, a)));
            (one.join().unwrap(), two.join().unwrap())
        });
        assert!(moved.0 != moved.1, "round {i}: {moved:?}");
    }
}

/// How deep mail folders go, and what they may be called.
#[cfg(test)]
#[test]
fn folders_have_an_end() {
    let (s, u) = test_store();
    let why = |r: Result<Folder>| r.unwrap_err().downcast::<FolderRefused>().unwrap();
    let new = |parent, name: &str| s.create_folder(u.id, parent, name, FolderClass::Mail, "t");
    let mut way = Vec::new();
    while let Ok(f) = new(way.last().copied(), "a") {
        way.push(f.id);
    }
    assert_eq!(way.len(), MAX_FOLDER_DEPTH);
    assert_eq!(why(new(way.last().copied(), "b")), FolderRefused::TooDeep);
    // A folder counts with those in it.
    let b = new(None, "b").unwrap().id;
    new(Some(b), "c").unwrap();
    assert_eq!(why(s.update_folder(b, None, Some(way[way.len() - 2]))), FolderRefused::TooDeep);
    s.update_folder(b, None, Some(way[way.len() - 3])).unwrap();
    assert_eq!(why(s.update_folder(way[0], None, Some(b))), FolderRefused::IntoItself);
    assert_eq!(why(s.update_folder(b, None, Some(b))), FolderRefused::IntoItself);
    // Names: one of a kind in a folder, in upper or lower case.
    assert_eq!(why(new(None, "A")), FolderRefused::Taken("A".into()));
    let d = new(None, "d").unwrap().id;
    assert_eq!(why(s.update_folder(d, Some("A"), None)), FolderRefused::Taken("A".into()));
    assert_eq!(s.update_folder(d, Some("D"), None).unwrap().name, "D");
    assert_eq!(why(s.update_folder(d, Some(" \r\n"), None)), FolderRefused::NoName);
    assert_eq!(s.update_folder(d, Some("x\r\n* BYE"), None).unwrap().name, "x* BYE");
    assert_eq!(why(new(None, &"ä".repeat(256))), FolderRefused::LongName);
    new(None, &"ä".repeat(255)).unwrap();
    assert_eq!(why(new(Some(987_654), "e")), FolderRefused::NoParent);
    // All of them go at once.
    s.delete_folder(way[0], "t").unwrap();
    assert!(s.folders(u.id).unwrap().iter().all(|f| f.name != "a" && f.name != "b" && f.name != "c"));
}

/// A zero byte in a text (a mail's subject or body, a file's text) is data
/// like any other; PostgreSQL knows none in a text and would refuse the row.
#[cfg(test)]
#[test]
fn text_with_zero_bytes_is_kept() {
    let (s, u) = test_store();
    let inbox = s.folder_by_role(u.id, "inbox").unwrap().unwrap();
    let raw = b"From: =?utf-8?Q?A=00B?= <a@b.de>\r\nSubject: =?utf-8?Q?Pro=00jekt?=\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHal\0lo Welt\r\n";
    let id = s.insert_mail(NewMail { user_id: u.id, folder_id: inbox.id, mime: raw, flags: 0, received: now(), writer: "smtp" }).unwrap();
    let item = s.item(id).unwrap().unwrap();
    assert!(item.subject.starts_with("Pro") && item.subject.ends_with("jekt"), "{:?}", item.subject);
    assert_eq!(s.mime(id).unwrap().as_deref(), Some(&raw[..]), "the message itself stays as it came");
    let doc = s.dms_add(u.id, u.id, "a.txt", "text/plain", 3, "00", "upload").unwrap();
    s.dms_set_text(doc, "eins\0zwei", "ready").unwrap();
    assert!(s.dms_pending(10).unwrap().is_empty());
}

/// Run the full store smoke test against a real PostgreSQL server when the
/// `ONDURA_TEST_PG` environment variable holds a libpq connection string, e.g.
/// `host=/var/run/postgresql user=ondura dbname=ondura`. The test resets the
/// `public` schema first, so point it only at a throwaway database.
#[cfg(test)]
#[test]
fn postgres_backend_smoke() {
    let Ok(url) = std::env::var("ONDURA_TEST_PG") else {
        eprintln!("skipping: set ONDURA_TEST_PG to a libpq connection string to run");
        return;
    };
    // Clean slate: drop and recreate the public schema.
    {
        let mut admin = postgres::Client::connect(&url, postgres::NoTls).expect("connect to reset schema");
        admin.batch_execute("DROP SCHEMA public CASCADE; CREATE SCHEMA public;").expect("reset schema");
    }

    let s = Store::connect_postgres(&url).expect("connect_postgres");
    s.add_domain("example.com").unwrap();
    // ON CONFLICT DO NOTHING: adding the same domain twice must not error.
    s.add_domain("example.com").unwrap();
    let u = s.create_user("niklas@example.com", "Niklas Linz", "secret", "user").unwrap();
    assert!(u.id > 0, "RETURNING id yielded a real id");

    // find_user exercises LIKE -> ILIKE (case-insensitive local part).
    let found = s.user_for_login("NIKLAS").unwrap().expect("user found case-insensitively");
    assert_eq!(found.id, u.id);

    // Mail insert (RETURNING + transaction + next_modseq) and change feed.
    let inbox = s.folder_by_role(u.id, "inbox").unwrap().unwrap();
    let start = s.current_modseq(u.id).unwrap();
    let raw = b"From: a@b.de\r\nSubject: Projektplan\r\n\r\nHallo Welt";
    let id = s.insert_mail(NewMail { user_id: u.id, folder_id: inbox.id, mime: raw, flags: 0, received: now(), writer: "smtp" }).unwrap();
    let told = |folder: &Folder, from| s.changes(folder, SyncPoint::at(from), Interest::default(), 100).unwrap().list.iter().map(|c| (c.kind, c.item_id)).collect::<Vec<_>>();
    assert_eq!(told(&inbox, start), [(ChangeKind::Add, id)]);

    // Full-text search (dynamic params + ILIKE).
    let hits = s.search(u.id, &[inbox.id], "projektplan", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, id);

    // Flags, move, tombstones.
    let mid = s.current_modseq(u.id).unwrap();
    s.update_flags(id, model::flags::READ, 0, None, "eas:dev1").unwrap();
    let trash = s.folder_by_role(u.id, "deleteditems").unwrap().unwrap();
    s.move_item(id, trash.id, "ews").unwrap();
    assert_eq!(told(&inbox, mid), [(ChangeKind::Delete, id)]);

    // Mime round-trip through BYTEA.
    assert_eq!(s.mime(id).unwrap().as_deref(), Some(&raw[..]));

    // Collaborative document: create + server-side OT apply (transaction,
    // RETURNING, op log).
    let doc = s.create_doc(u.id, "Notes").unwrap();
    let op = serde_json::json!(["Hallo"]);
    let (rev, _) = s.apply_op(doc, u.id, 0, &op).unwrap();
    assert_eq!(rev, 1);
    assert_eq!(s.doc(doc).unwrap().unwrap().content, "Hallo");

    // Sessions and DKIM upsert.
    let token = s.create_session(u.id, 3600).unwrap();
    assert_eq!(s.session_user(&token).unwrap().unwrap().id, u.id);
    let key = DkimKey { domain: "example.com".into(), selector: "s1".into(), private_key: "priv".into(), public_key: "pub".into() };
    s.set_dkim(&key).unwrap();
    s.set_dkim(&DkimKey { selector: "s2".into(), ..key.clone() }).unwrap(); // ON CONFLICT DO UPDATE
    assert_eq!(s.dkim("example.com").unwrap().unwrap().selector, "s2");

    // Device listing: the optional-filter query (CAST so PostgreSQL can infer
    // the parameter type) must work both ways.
    assert!(s.devices(None).unwrap().is_empty());
    assert!(s.devices(Some(u.id)).unwrap().is_empty());

    // Admin Center queries, including aggregates — SUM over a BIGINT column
    // returns `numeric` in PostgreSQL, so these must be cast to BIGINT.
    s.used_bytes(u.id).unwrap();
    s.user_stats().unwrap();
    s.unread_count(trash.id).unwrap();
    s.audit_search(&crate::audit::Filter { q: "x".into(), action: "admin".into(), from: Some(0), to: Some(1), before: Some(5), limit: 10 }).unwrap();
    s.audit_actions().unwrap();
    s.purge_audit(1).unwrap();
    let rid = s.save_transport_rule(None, "Tag", true, false, &crate::transport::Conditions::default(), &crate::transport::Actions { subject_prefix: "[X]".into(), ..Default::default() }).unwrap();
    s.apply_transport_rules(crate::transport::Direction::Incoming, "a@b.de", &["c@d.de".into()], b"Subject: x\r\n\r\n.").unwrap();
    s.move_transport_rule(rid, 0).unwrap();
    s.delete_transport_rule(rid).unwrap();
    s.storage_usage(u.id, 0).unwrap();
    s.drive_usage_by_owner().unwrap();
    s.profiles().unwrap();
    s.sender_rules(u.id).unwrap();
    s.quick_steps(u.id).unwrap();
    let img = s.add_image(u.id, b"\x89PNG\r\n\x1a\nxx").unwrap();
    assert_eq!(s.image(&img).unwrap().unwrap().1, b"\x89PNG\r\n\x1a\nxx".to_vec());
    assert_eq!(s.images_size(u.id).unwrap(), 10);
    assert_eq!(s.purge_unused_images(-10).unwrap(), 1);
    s.set_signature(u.id, "", "<b>Sig</b>").unwrap();
    s.set_signature(u.id, "", "<i>Sig</i>").unwrap();
    assert_eq!(s.signatures(u.id).unwrap()[""], "<i>Sig</i>");
    s.set_room_info(u.id, &crate::rooms::RoomInfo { capacity: 6, ..Default::default() }).unwrap();
    s.set_room_info(u.id, &crate::rooms::RoomInfo { capacity: 8, ..Default::default() }).unwrap();
    assert_eq!(s.room_info(u.id).unwrap().capacity, 8);
    assert_eq!(s.room_infos().unwrap().len(), 1);
    let ev = s.insert_pim(u.id, s.folder_by_role(u.id, "calendar").unwrap().map(|f| f.id).unwrap_or(1), crate::model::ItemKind::Event, "{}", Some("pg-room"), "test").unwrap();
    s.add_room_request(u.id, ev, "a@b.c").unwrap();
    s.add_room_request(u.id, ev, "a@b.c").unwrap();
    assert_eq!(s.room_requests(&[u.id]).unwrap().len(), 1);
    s.remove_room_request(ev).unwrap();
    let sub = crate::webpush::Subscription { endpoint: "https://push.example.org/pg".into(), p256dh: "k".into(), auth: "a".into(), lang: "de".into() };
    let browser = s.create_session(u.id, 3600).unwrap();
    s.add_push_subscription(u.id, &sub, &browser).unwrap();
    s.add_push_subscription(u.id, &sub, &browser).unwrap();
    s.prune_push_subscriptions().unwrap();
    assert_eq!(s.push_subscriptions(u.id).unwrap().len(), 1);
    assert!(s.push_users().unwrap().contains(&u.id));
    s.remove_push_subscription(u.id, &sub.endpoint).unwrap();
    let lib = s.create_library(u.id, "PG views").unwrap();
    let spec = crate::views::ViewSpec { sort: "size".into(), ..Default::default() };
    let v1 = s.save_library_view(None, lib, u.id, crate::views::ViewMeta { name: "A", shared: true, is_default: true }, &spec).unwrap();
    let v2 = s.save_library_view(None, lib, u.id, crate::views::ViewMeta { name: "B", shared: true, is_default: true }, &spec).unwrap();
    let list = s.library_views(lib, u.id).unwrap();
    assert_eq!(list.iter().filter(|v| v.is_default).map(|v| v.id).collect::<Vec<_>>(), vec![v2]);
    s.delete_library_view(v1).unwrap();
    let site = s.create_site(u.id, "PG site", "").unwrap();
    s.add_site_drive(site, lib).unwrap();
    s.set_site_member(site, u.id, crate::cloud::Role::Owner).unwrap();
    let list = s.save_site_list(site, None, "L", vec![crate::sites::ListColumn { name: "N".into(), kind: "number".into(), ..Default::default() }]).unwrap();
    let l = s.site_list(list).unwrap().unwrap();
    let mut vals = std::collections::BTreeMap::new();
    vals.insert("c1".to_string(), serde_json::json!(5));
    let it = s.save_list_item(&l, None, "Eins", vals, "pg").unwrap();
    assert_eq!(s.list_items(list).unwrap()[0].values["c1"], 5.0);
    assert_eq!(s.list_item_list(it).unwrap(), Some(list));
    assert_eq!(s.sites_for(u.id).unwrap().len(), 1);
    let it = s.save_list_item(&s.site_list(list).unwrap().unwrap(), None, "Row", Default::default(), "PG").unwrap();
    s.save_list_item(&s.site_list(list).unwrap().unwrap(), Some(it), "Row 2", Default::default(), "PG").unwrap();
    assert_eq!(s.item_history(it).unwrap().len(), 2);
    let c = s.add_item_comment(it, u.id, "PG", "Hi").unwrap();
    assert_eq!(s.list_item(it).unwrap().unwrap().comments, 1);
    assert_eq!(s.item_comment_owner(c).unwrap(), Some((it, u.id)));
    s.delete_item_comment(c).unwrap();
    let it_f = s.save_list_item(&s.site_list(list).unwrap().unwrap(), None, "With file", Default::default(), "PG").unwrap();
    let fid = s.add_item_file(it_f, site, "a.txt", "text/plain", 3, "PG").unwrap();
    assert_eq!(s.item_files(it_f).unwrap()[0].id, fid);
    assert_eq!(s.files_below(None, Some(list), None).unwrap().len(), 1);
    s.delete_item_file(fid, "PG").unwrap();
    let lv = s.save_list_view(None, list, u.id, ("V", true, true), &crate::sites::ListViewSpec { sort: "title".into(), ..Default::default() }).unwrap();
    assert!(s.list_views(list, u.id).unwrap()[0].is_default);
    s.delete_list_view(lv).unwrap();
    let tpl = crate::plans::Template { labels: vec![], buckets: vec![crate::plans::TemplateBucket { name: "B".into(), cards: vec![crate::plans::TemplateCard { title: "C".into(), due_day: Some(2), ..Default::default() }] }] };
    let tid = s.save_plan_template(lib, "T", &tpl, u.id).unwrap();
    assert_eq!(s.plan_template(tid).unwrap().unwrap().template, tpl);
    assert_eq!(s.plan_templates(u.id).unwrap()[0].counts, crate::plans::TemplateCounts { buckets: 1, tasks: 1, has_dates: true });
    let tp = s.create_plan_from_template(lib, "P", &tpl, 1000, u.id).unwrap();
    assert_eq!(s.cards(tp).unwrap()[0].due, Some(1000 + 2 * 86_400));
    assert_eq!(s.plan_as_template(tp).unwrap().buckets[0].cards[0].due_day, Some(0));
    assert_eq!(s.plans_for(u.id).unwrap().iter().map(|p| (p.plan.name.as_str(), p.total, p.open, p.late)).collect::<Vec<_>>(), [("P", 1, 1, 1)]);
    s.delete_plan_template(tid).unwrap();
    let pc = s.cards(tp).unwrap()[0].clone();
    let pc2 = s.save_card(&crate::plans::Card { id: 0, title: "D".into(), depends_on: vec![pc.id], ..pc.clone() }, u.id).unwrap();
    assert_eq!(s.card(pc2).unwrap().unwrap().depends_on, vec![pc.id]);
    s.delete_card(pc.id).unwrap();
    assert!(s.card(pc2).unwrap().unwrap().depends_on.is_empty());
    let smdir = std::env::temp_dir().join(format!("ondura-pg-smime-{}", uuid::Uuid::new_v4().simple()));
    let ident = crate::smime::Identity { cert: crate::smime::Cert::parse(&crate::smime::testdata::cert_der()).unwrap(), chain: vec![], key_der: crate::smime::testdata::key_der() };
    let smid = s.add_smime_identity(&smdir, u.id, &ident).unwrap();
    assert_eq!(s.smime_certs_own(u.id).unwrap()[0].id, smid);
    assert_eq!(s.smime_identities(&smdir, u.id).unwrap()[0].key_der, crate::smime::testdata::key_der());
    let anna_cert = crate::smime::Cert::parse(&crate::smime::testdata::cert2_der()).unwrap();
    let mut from_anna = crate::smime::SenderCert { cert: anna_cert, email: "anna@example.com".into(), trusted: false, revoked: false };
    s.remember_smime_cert(u.id, &from_anna).unwrap();
    from_anna.trusted = true;
    s.remember_smime_cert(u.id, &from_anna).unwrap();
    assert!(s.smime_recipient_cert(u.id, "anna@example.com").unwrap().is_some());
    s.delete_smime_identity(u.id, smid).unwrap();
    assert_eq!(s.add_smime_roots(&crate::smime::testdata::root_der()).unwrap(), 1);
    assert_eq!(s.add_smime_roots(&crate::smime::testdata::root_der()).unwrap(), 0);
    let rid = s.smime_roots().unwrap()[0].0.id;
    assert_eq!(s.smime_root_certs().len(), 1);
    s.delete_smime_root(rid).unwrap();
    let _ = std::fs::remove_dir_all(&smdir);
    let crl_url = "http://crl.example.com/int.crl".to_string();
    s.want_smime_crls(std::slice::from_ref(&crl_url)).unwrap();
    s.want_smime_crls(std::slice::from_ref(&crl_url)).unwrap();
    assert_eq!(s.smime_crls_due(now()).unwrap(), vec![crl_url.clone()]);
    let der = crate::smime::testdata::crl_good();
    s.save_smime_crl(&crl_url, &der, &crate::smime::crl::Crl::parse(&der).unwrap()).unwrap();
    assert_eq!(s.smime_crl(&crl_url), Some(der));
    let ocsp_url = "http://ocsp.example.com/MEMw".to_string();
    s.want_smime_ocsp(&[(ocsp_url.clone(), "PG".into())]).unwrap();
    s.want_smime_ocsp(&[(ocsp_url.clone(), "PG".into())]).unwrap();
    assert_eq!(s.smime_ocsp_due(crate::store::now()).unwrap(), vec![ocsp_url.clone()]);
    s.save_smime_ocsp(&ocsp_url, b"der", "good", 1000, None).unwrap();
    assert_eq!(s.smime_ocsp(&ocsp_url), Some(b"der".to_vec()));
    assert_eq!(s.smime_ocsp_list().unwrap()[0].next_update, 1000 + 86_400);
    assert!(s.smime_crls_due(now()).unwrap().is_empty());
    s.smime_crl_failed(&crl_url, "timeout").unwrap();
    assert_eq!(s.smime_crl_list().unwrap()[0].entries, Some(1));
    let other = s.create_user("anna@example.com", "Anna", "secret", "user").unwrap();
    let book = s.create_notebook(u.id, "PG notebook", 0).unwrap();
    s.set_notebook_member(book, other.id, true).unwrap();
    s.set_notebook_member(book, other.id, false).unwrap();
    let page = s.add_notebook_page(book, "S", "Seite", "Inhalt", other.id).unwrap();
    s.update_notebook_page(page.id, Some("Seite 1"), Some("T"), Some(true), None).unwrap();
    assert_eq!(s.rename_notebook_section(book, "T", "U").unwrap(), 1);
    assert_eq!(s.notebooks_for(other.id).unwrap()[0].pages, 1);
    assert!(s.doc_access(other.id, page.doc_id).unwrap().is_some_and(|a| a.read && !a.write));
    let site_book = s.create_notebook(u.id, "Site book", site).unwrap();
    assert_eq!(s.notebooks_for(u.id).unwrap().len(), 2);
    s.delete_notebook(site_book).unwrap();
    s.delete_notebook(book).unwrap();
    let lib = s.create_library(other.id, "Weitergabe").unwrap();
    s.set_drive_member(lib, u.id, crate::cloud::Role::Viewer).unwrap();
    let (_, kept) = s.create_drive_doc(lib, None, "Bleibt", other.id).unwrap();
    s.delete_user(other.id).unwrap();
    assert_eq!(s.doc(kept).unwrap().unwrap().owner_id, u.id);
    let site_ev = crate::sites::SiteEvent { id: 0, site_id: 0, title: "Kickoff".into(), location: String::new(), notes: String::new(), start: 1000, end: 4600, all_day: true, created_by: String::new(), updated: 0, updated_by: String::new(), recurrence: None, series_start: None, series_end: None, occurrence_start: None, exceptions: vec![], attendees: vec![], organizer: None };
    let evid = s.save_site_event(site, &site_ev, "PG").unwrap();
    assert_eq!(s.site_events(site, 0, 2000).unwrap().len(), 1);
    assert!(s.site_event(evid).unwrap().unwrap().all_day);
    let rule = crate::model::Recurrence { freq: crate::model::Frequency::Daily, interval: 1, days: 0, day_of_month: 0, week_of_month: 0, month: 0, until: None, count: Some(3), first_day_of_week: 1 };
    let long = crate::model::Recurrence { count: Some(60), ..rule.clone() };
    let sid2 = s.save_site_event(site, &crate::sites::SiteEvent { recurrence: Some(rule), ..site_ev.clone() }, "PG").unwrap();
    let invite = crate::sites::SiteInvite { organizer: crate::model::Person::new("PG", "pg@example.com"), attendees: vec![crate::model::Attendee { person: crate::model::Person::new("", "gast@other.org"), kind: Default::default(), status: crate::model::Response::NotResponded }], sequence: 0 };
    s.set_site_invite(sid2, Some(&invite)).unwrap();
    assert!(s.site_invite_reply(sid2, "GAST@other.org", crate::model::Response::Accepted).unwrap());
    assert_eq!(s.site_event(sid2).unwrap().unwrap().attendees[0].status, crate::model::Response::Accepted);
    s.set_site_occurrence(sid2, 1000 + 86_400, Some(crate::model::Exception { deleted: true, ..Default::default() })).unwrap();
    // The single event from above plus two of the three occurrences.
    assert_eq!(s.site_events(site, 0, 10 * 86_400).unwrap().len(), 3);
    // Several at once: what can't be done is left out, and there is an end.
    let day = |n: i64, body: String| (1000 + n * 86_400, Some(crate::model::Exception { body: Some(body), ..Default::default() }));
    s.set_site_occurrences(sid2, vec![(1000 + 86_400, None), day(2, "Later".into()), day(9, "Never".into())]).unwrap();
    let kept = s.site_event(sid2).unwrap().unwrap().exceptions;
    assert_eq!((kept.len(), kept[0].original_start), (1, 1000 + 2 * 86_400));
    assert!(s.set_site_occurrences(sid2, vec![day(9, "Never".into())]).is_err());
    s.save_site_event(site, &crate::sites::SiteEvent { id: sid2, recurrence: Some(long), ..site_ev.clone() }, "PG").unwrap();
    assert!(s.set_site_occurrences(sid2, (0..60).map(|n| day(n, "ä".repeat(10_000))).collect()).is_err());
    s.set_site_occurrences(sid2, (0..40).map(|n| day(n, "ä".repeat(10_000))).collect()).unwrap();
    s.delete_site_event(sid2).unwrap();
    s.delete_site_event(evid).unwrap();
    let tsite = crate::site_templates::create(&s, u.id, "PG", "project", "Vorlage", "", true).unwrap();
    let bp = s.site_blueprint(tsite, u.id, true).unwrap();
    let tid = s.save_site_template("Projekt", "", &bp, u.id).unwrap();
    assert_eq!(s.saved_site_templates().unwrap()[0].counts[0], bp.libraries.len());
    let (_, bp) = s.saved_site_template(tid).unwrap().unwrap();
    let tcopy = crate::site_templates::create_from_blueprint(&s, u.id, "PG", &bp, "Kopie", "").unwrap();
    assert_eq!(s.site_pages(tcopy).unwrap().len(), bp.pages.len());
    s.delete_site_template(tid).unwrap();
    let ptid = s.add_page_template(u.id, 0, "Vorlage", "# {date}").unwrap();
    assert_eq!(s.personal_page_templates(u.id).unwrap()[0].id, ptid);
    assert!(s.notebook_page_templates(9999).unwrap().is_empty());
    s.delete_page_template(ptid).unwrap();
    s.set_caldav_name(777, 5, "a.ics", "uid-a").unwrap();
    s.set_caldav_name(777, 5, "b.ics", "uid-b").unwrap();
    assert_eq!(s.caldav_event_by_name(5, "b.ics").unwrap(), Some(777));
    assert_eq!(s.caldav_event_by_uid(5, "uid-b").unwrap(), Some(777));
    s.delete_caldav_name(777).unwrap();
    let r = crate::retention::Retention { deleted_days: 1, junk_days: 1, mail_days: 36_500, ..Default::default() };
    s.apply_retention(&r, crate::store::now()).unwrap();
    s.apply_retention(&r, crate::store::now() + 3 * 86_400).unwrap();
    assert_eq!(s.apply_retention(&r, crate::store::now() + 3 * 86_400).unwrap(), 0);
    assert_eq!([vec![9 << 20, 1], vec![3 << 20; 9], vec![1; 900], vec![]].map(|sizes| at_once(sizes.into_iter())), [1, 2, 500, 1]);
    s.set_dav_name(901, 7, "x.ics").unwrap();
    s.set_dav_name(901, 7, "y.ics").unwrap();
    assert_eq!(s.dav_item_by_name(7, "y.ics").unwrap(), Some(901));
    assert_eq!(s.dav_item_by_name(7, "x.ics").unwrap(), None);
    s.delete_dav_name(901).unwrap();
    let chat_peer = s.create_user("chat@example.com", "Chat", "pw", "user").unwrap();
    let dc = s.direct_chat(u.id, chat_peer.id).unwrap();
    assert_eq!(s.direct_chat(chat_peer.id, u.id).unwrap(), dc);
    s.post_chat_message(dc, chat_peer.id, "Hallo").unwrap();
    assert_eq!(s.chat_unread(u.id).unwrap(), 1);
    let gc = s.group_chat("G", u.id, &[chat_peer.id]).unwrap();
    s.add_chat_member(gc, chat_peer.id).unwrap();
    assert_eq!(s.chats_for(u.id).unwrap().len(), 2);
    s.mark_chat_read(dc, u.id).unwrap();
    let rq = s.post_chat_message(gc, u.id, "Frage").unwrap();
    let ra = s.post_chat_reply(gc, chat_peer.id, "Antwort", Some(rq.id)).unwrap();
    assert_eq!(ra.reply.map(|q| q.id), Some(rq.id));
    assert!(s.toggle_chat_reaction(rq.id, chat_peer.id, "👍").unwrap());
    assert_eq!(s.chat_messages(gc, 0, 0, 50).unwrap().iter().find(|m| m.id == rq.id).map(|m| m.reactions.len()), Some(1));
    assert!(!s.toggle_chat_reaction(rq.id, chat_peer.id, "👍").unwrap());
    let (fm, fid) = s.post_chat_file(gc, chat_peer.id, "a.pdf", "application/pdf", 3, "@niklas").unwrap();
    assert_eq!(s.chat_file(fid).unwrap().map(|f| f.1), Some(fm.id));
    assert_eq!(s.chat_messages(gc, 0, 0, 10).unwrap().iter().find(|m| m.id == fm.id).and_then(|m| m.file.as_ref()).map(|f| f.size), Some(3));
    assert_eq!(s.chat_to_notify(u.id, 0).unwrap().iter().filter(|x| x.chat == gc).count(), 2);
    assert_eq!(s.chat_message_files(fm.id).unwrap(), [fid]);
    s.set_chat_push_mark(u.id, 1).unwrap();
    s.set_chat_push_mark(u.id, s.chat_last_id().unwrap()).unwrap();
    assert!(s.chat_push_mark(u.id).unwrap().unwrap() >= fm.id);
    s.leave_chat(gc, u.id).unwrap();
    s.leave_chat(gc, chat_peer.id).unwrap();
    let fr_drive = s.ensure_personal_drive(u.id).unwrap();
    let fr_file = s.create_drive_file(fr_drive, None, "alt.txt", 1, "text/plain", u.id).unwrap();
    let fr_v = s.snapshot_file_version(fr_file, u.id).unwrap().unwrap();
    s.trash_item(fr_file, u.id).unwrap();
    let fr = s.apply_file_retention(&crate::retention::Retention { bin_days: 1, version_days: 1, ..Default::default() }, now() + 2 * 86_400).unwrap();
    assert!(fr.files.contains(&(fr_drive, fr_file)) && fr.versions.contains(&(fr_drive, fr_file, fr_v)));
    let mr = s.create_meeting_room(u.id, "PG").unwrap();
    assert_eq!(s.meeting_room(&mr.token).unwrap().map(|r| r.id), Some(mr.id));
    s.rename_meeting_room(mr.id, "PG 2").unwrap();
    s.delete_meeting_room(mr.id).unwrap();
    let ch_site = s.create_site(u.id, "PG Kanal", "").unwrap();
    let ch = s.create_site_channel(ch_site, u.id, "Allgemein").unwrap();
    assert_eq!(s.site_channels(ch_site).unwrap().len(), 1);
    s.set_site_member(ch_site, chat_peer.id, crate::cloud::Role::Viewer).unwrap();
    assert!(s.chat_joined(ch, chat_peer.id).unwrap().is_some());
    s.remove_site_member(ch_site, chat_peer.id).unwrap();
    assert!(s.chat_to_notify(chat_peer.id, 0).unwrap().iter().all(|x| x.chat != ch));
    s.delete_site(ch_site).unwrap();
    let mirror_nb = s.create_notebook(u.id, "PG Mirror", 0).unwrap();
    s.add_notebook_page(mirror_nb, "A", "Seite", "Text", u.id).unwrap();
    futures::executor::block_on(s.mirror_notebooks(&u)).unwrap();
    let mf = s.notebook_mirror_folders(u.id).unwrap().into_iter().find(|x| x.0 == mirror_nb).unwrap().1;
    assert_eq!(s.items(mf, 0, 10).unwrap().len(), 1);
    assert!(s.is_mirror_folder(mf).unwrap());
    assert!(s.site_calendar_mirror_folders(u.id).unwrap().is_empty());
    let _ = s.cards_assigned_to(u.id, Some(0)).unwrap();
    assert!(s.plan_mirror_folder(u.id).unwrap().is_none());
    s.set_digest_sent(u.id, 100).unwrap();
    s.set_digest_sent(u.id, 200).unwrap();
    assert_eq!(s.digest_sent(u.id).unwrap(), Some(200));
    let pd = s.ensure_personal_drive(u.id).unwrap();
    let px = s.create_drive_file(pd, None, "pg.xlsx", 1, "application/octet-stream", u.id).unwrap();
    let od = s.start_office_session(px, u.id, "pg.xlsx", "S\t1\tA\n", "1-0").unwrap();
    assert_eq!(s.office_item_for_doc(od).unwrap(), Some(px));
    s.office_saved(px, "2-0", 1).unwrap();
    assert_eq!(s.office_session(px).unwrap().unwrap().saved_rev, 1);
    assert!(s.doc_access(u.id, od).unwrap().unwrap().write);
    assert!(s.prune_office_sessions().unwrap().is_empty());
    assert_eq!(s.office_sessions().unwrap().len(), 1);
    // File text for search: read, kept, found.
    let waits = || s.files_to_read(500).unwrap().into_iter().find(|f| f.id == px).map(|f| f.mark);
    let mark = waits().unwrap();
    s.set_file_text(px, mark + 1, "Angebot  MESSESTAND").unwrap();
    assert_eq!(waits(), Some(mark), "that was the text of other contents");
    s.set_file_text(px, mark, "Angebot  MESSESTAND Köln").unwrap();
    assert_eq!(waits(), None);
    assert_eq!(s.file_text(px).unwrap().as_deref(), Some("angebot messestand köln"));
    assert!(s.search_items(u.id, "Messestand", 10).unwrap().iter().any(|r| r.item.id == px));
    s.prune_file_text().unwrap();
    s.set_proposal_answer(4242, "declined").unwrap();
    s.set_proposal_answer(4242, "accepted").unwrap();
    assert_eq!(s.proposal_answer(4242).unwrap().as_deref(), Some("accepted"));
    let pdf_folder = s.create_drive_folder(lib, None, "Pläne", u.id).unwrap();
    s.create_drive_file(lib, Some(pdf_folder), "Lageplan.PDF", 3, "application/octet-stream", u.id).unwrap();
    let page = s.save_site_page(site, None, &crate::sites::PageInput { title: "News", body: "Hello", news: true, layout: None }, "PG").unwrap();
    s.save_site_page(site, Some(page), &crate::sites::PageInput { title: "News 2", body: "Hello again", news: true, layout: None }, "PG").unwrap();
    let mut part = crate::sites::WebPart { kind: "text".into(), text: "Laid out".into(), ..Default::default() };
    part.title = "Intro".into();
    let layout = crate::sites::PageLayout { sections: vec![crate::sites::PageSection { kind: "one".into(), columns: vec![vec![part]], ..Default::default() }] };
    s.save_site_page(site, Some(page), &crate::sites::PageInput { title: "News 2", body: "", news: true, layout: Some(&layout) }, "PG").unwrap();
    let saved = s.site_page(page).unwrap().unwrap();
    assert_eq!((saved.body.as_str(), saved.layout.as_ref()), ("Laid out", Some(&layout)));
    s.save_site_page(site, Some(page), &crate::sites::PageInput { title: "News 2", body: "Plain again", news: true, layout: None }, "PG").unwrap();
    assert!(s.site_page(page).unwrap().unwrap().layout.is_none());
    assert_eq!(s.site_page(page).unwrap().unwrap().title, "News 2");
    assert_eq!(s.site_pages(site).unwrap().len(), 1);
    s.delete_site_page(page).unwrap();
    s.delete_site(site).unwrap();
    assert!(s.room_request(ev).unwrap().is_none());
    s.domains().unwrap();
    s.users().unwrap();
    s.permissions().unwrap();
    s.aliases().unwrap();

    // Avatars round-trip through a BYTEA column.
    assert!(s.avatar_updated(u.id).unwrap().is_none());
    s.set_avatar(u.id, "image/png", b"\x89PNG fake").unwrap();
    assert!(s.avatar_updated(u.id).unwrap().is_some());
    let (ct, data, _) = s.avatar(u.id).unwrap().unwrap();
    assert_eq!(ct, "image/png");
    assert_eq!(data, b"\x89PNG fake");
    s.delete_avatar(u.id).unwrap();
    assert!(s.avatar(u.id).unwrap().is_none());

    // Queue enqueue/dequeue (RETURNING id).
    let qid = s.enqueue("a@example.com", &["b@x.de".into()], b"raw").unwrap();
    assert_eq!(s.queue().unwrap().len(), 1);
    s.dequeue(qid).unwrap();
    assert!(s.queue().unwrap().is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_one_plain_word() {
        assert_eq!(normalize_address(" Jörg.O'Neil+x@Example.com ").unwrap(), "jörg.o'neil+x@example.com");
        for a in ["a\r\nb@example.com", "a\tb@example.com", "a\u{a0}b@example.com", "anna@example.com@other.org", "a;b@example.com", "a\\b@example.com", "@example.com", "a@b", "a@exa mple.com"] {
            assert!(normalize_address(a).is_err(), "{a:?}");
        }
    }

    /// Deleting a row looks for the rows that point to it. Without an index
    /// that reads their whole table, for each row deleted.
    #[test]
    fn every_reference_has_an_index() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        let db = s.db();
        let list = |sql: &str, of: &str| db.query_all(&sql.replace("{}", of), params![], |r| r.get::<_, String>(0)).unwrap();
        let mut missing = Vec::new();
        for (table, _) in schema_tables(SCHEMA) {
            // The first column of the primary key and of each index.
            let mut first = list("SELECT name FROM pragma_table_info('{}') WHERE pk = 1", table);
            for index in list("SELECT name FROM pragma_index_list('{}')", table) {
                first.extend(list("SELECT name FROM pragma_index_info('{}') WHERE seqno = 0 AND name IS NOT NULL", &index));
            }
            let points = list("SELECT \"from\" FROM pragma_foreign_key_list('{}')", table);
            missing.extend(points.into_iter().filter(|c| !first.contains(c)).map(|c| format!("{table}.{c}")));
        }
        assert!(missing.is_empty(), "no index for {missing:?}");
    }

    #[test]
    fn a_message_is_found_through_an_index() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        let plan = |sql: &str| s.db().query_all(&format!("EXPLAIN QUERY PLAN {sql}"), params!["<x@example.com>"], |r| r.get::<_, String>(3)).unwrap().join("; ");
        let of = plan(&format!("SELECT i.id FROM items i WHERE i.kind = 'mail' AND {SAME_MESSAGE} ORDER BY i.user_id, i.id"));
        assert!(of.contains("items_message") && !of.contains("SCAN"), "{of}");
    }

    #[test]
    fn only_as_many_as_fit() {
        let (s, u) = test_store();
        let folder = s.folder_by_role(u.id, "notes").unwrap().unwrap().id;
        let note = |n: usize| serde_json::to_string(&model::Note { body: "x".repeat(n), ..Default::default() }).unwrap();
        let ids: Vec<i64> = (0..3).map(|_| s.insert_pim(u.id, folder, ItemKind::Note, &note(1_000), None, "test").unwrap()).collect();
        let size = note(1_000).len() as i64;
        for (most, n) in [(0, 0), (size - 1, 0), (size, 1), (3 * size - 1, 2), (3 * size, 3), (i64::MAX, 3)] {
            let (items, told) = s.items_of_kind(&[folder], ItemKind::Note, 10).unwrap().up_to(most);
            assert_eq!(told, n as i64 * size);
            assert_eq!(items.map(|i| i.unwrap().id).collect::<Vec<_>>(), ids.iter().rev().take(n).copied().collect::<Vec<_>>());
        }
        assert_eq!(s.items_of_kind(&[], ItemKind::Note, 10).unwrap().count(), 0);
        // One of any size would be read for every list.
        let e = s.insert_pim(u.id, folder, ItemKind::Note, &note(MAX_PIM), None, "test").unwrap_err();
        assert!(e.is::<Refused>());
        assert!(s.update_pim(ids[0], &note(MAX_PIM), "test").unwrap_err().is::<Refused>());
        assert_eq!(s.item(ids[0]).unwrap().unwrap().note().unwrap().body.len(), 1_000);
    }

    #[test]
    fn schema_columns_can_be_added_later() {
        let tables = schema_tables(SCHEMA);
        assert_eq!(tables.len(), SCHEMA.matches("CREATE TABLE IF NOT EXISTS").count());
        let users = tables.iter().find(|(t, _)| *t == "users").unwrap();
        assert!(users.1.iter().any(|c| c.starts_with("mailbox ")));
        // Every column but a key one can be added to an existing table.
        for (table, columns) in &tables {
            for c in columns {
                let key = c.contains("PRIMARY KEY") || c.contains("UNIQUE");
                for backend in [Backend::Sqlite, Backend::Postgres] {
                    assert!(key || added_column(c, backend).is_some(), "{table}: {c}");
                }
            }
        }
        assert_eq!(added_column("n INTEGER NOT NULL", Backend::Sqlite).as_deref(), Some("n INTEGER NOT NULL DEFAULT 0"));
        assert_eq!(added_column("n TEXT NOT NULL DEFAULT 'x'", Backend::Postgres).as_deref(), Some("n TEXT NOT NULL DEFAULT 'x'"));
    }

    #[test]
    fn database_of_an_earlier_release_is_upgraded() {
        let path = std::env::temp_dir().join(format!("ondura-upgrade-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            // `users` as it was before the mailbox and settings columns.
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, name TEXT NOT NULL DEFAULT '', password TEXT NOT NULL,
                 is_admin INTEGER NOT NULL DEFAULT 0, enabled INTEGER NOT NULL DEFAULT 1, quota INTEGER NOT NULL DEFAULT 0, kind TEXT NOT NULL DEFAULT 'user', created INTEGER NOT NULL);
                 INSERT INTO users (email, name, password, created) VALUES ('anna@example.com', 'Anna', 'x', 1);
                 CREATE TABLE chat_messages (id INTEGER PRIMARY KEY, chat_id INTEGER NOT NULL, user_id INTEGER NOT NULL, body TEXT NOT NULL, created INTEGER NOT NULL, edited INTEGER NOT NULL DEFAULT 0, deleted INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO chat_messages (chat_id, user_id, body, created) VALUES (1, 7, 'Tschüss', 1);",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let anna = s.user_by_email("anna@example.com").unwrap().unwrap();
        assert_eq!(anna.name, "Anna");
        // Account 7 is gone, its message is still there: the next account
        // isn't taken for it.
        s.add_domain("example.com").unwrap();
        assert_eq!(s.create_user("neu@example.com", "Neu", "pw", "user").unwrap().id, 8);
        assert!(anna.mailbox);
        assert_eq!(s.get_meta("schema_version").unwrap().as_deref(), Some("1"));
        drop(s);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    /// What a client is told that was there at `from`.
    fn told(s: &Store, folder: &Folder, from: i64, not_by: Option<&str>) -> Vec<(ChangeKind, i64)> {
        s.changes(folder, SyncPoint::at(from), Interest { not_by, since: None }, 100).unwrap().list.iter().map(|c| (c.kind, c.item_id)).collect()
    }

    fn mails(s: &Store, folder: &Folder, n: usize) -> Vec<i64> {
        let new = |i| NewMail { user_id: folder.user_id, folder_id: folder.id, mime: b"From: a@b.de\r\nSubject: Hi\r\n\r\nHallo", flags: 0, received: now() + i as i64, writer: "smtp" };
        (0..n).map(|i| s.insert_mail(new(i)).unwrap()).collect()
    }

    #[test]
    fn changes_in_portions_leave_nothing_out() {
        let (s, u) = test_store();
        let inbox = s.folder_by_role(u.id, "inbox").unwrap().unwrap();
        let ids = mails(&s, &inbox, 7);
        // How a client gets on that is told about `most` at a time.
        let follow = |mut from: SyncPoint, most: usize, between: &dyn Fn(usize)| {
            let mut all = Vec::new();
            for round in 0.. {
                let c = s.changes(&inbox, from, Interest::default(), most).unwrap();
                // It can stop after each of them and go on from there.
                for one in &c.list {
                    let rest = s.changes(&inbox, one.then, Interest::default(), 100).unwrap();
                    let own: Vec<i64> = c.list.iter().filter(|x| x.then == one.then).map(|x| x.item_id).collect();
                    assert!(rest.list.iter().all(|x| !own.contains(&x.item_id)), "{one:?} {rest:?}");
                }
                all.push(c.list.iter().map(|x| (x.kind, x.item_id)).collect::<Vec<_>>());
                from = c.then;
                between(round);
                if !c.more && !s.has_changes(inbox.id, from, None).unwrap() {
                    return (all, from);
                }
            }
            unreachable!()
        };
        use ChangeKind::*;
        // Meanwhile the first, which the client has, and one it doesn't
        // have yet are read.
        let read = |round: usize| {
            if round == 0 {
                s.update_flags(ids[0], model::flags::READ, 0, None, "web").unwrap();
                s.update_flags(ids[5], model::flags::READ, 0, None, "web").unwrap();
            }
        };
        let (all, at) = follow(SyncPoint::default(), 2, &read);
        assert_eq!(all, [vec![(Add, ids[0]), (Add, ids[1])], vec![(Update, ids[0]), (Add, ids[2])], vec![(Add, ids[3]), (Add, ids[4])], vec![(Add, ids[5]), (Add, ids[6])]]);
        assert_eq!(at, SyncPoint::at(s.current_modseq(u.id).unwrap()));
        assert_eq!(s.count_changes(&inbox, SyncPoint::default(), Interest::default()).unwrap(), 7);
        // Emptied at once: told at once.
        s.empty_folder(inbox.id, false, "web").unwrap();
        let (new, _) = (mails(&s, &inbox, 1), ());
        let (all, at) = follow(at, 2, &|_| {});
        assert_eq!(all.iter().map(Vec::len).collect::<Vec<_>>(), [7, 1]);
        assert!(all[0].iter().all(|(k, id)| *k == Delete && ids.contains(id)));
        assert_eq!(all[1], [(Add, new[0])]);
        assert_eq!(s.count_changes(&inbox, at, Interest::default()).unwrap(), 0);
        // One that starts then hears nothing of them.
        assert_eq!(follow(SyncPoint::default(), 2, &|_| {}).0, [vec![(Add, new[0])]]);
    }

    #[test]
    fn deletions_long_ago_are_forgotten_openly() {
        let (s, u) = test_store();
        let inbox = s.folder_by_role(u.id, "inbox").unwrap().unwrap();
        s.touch_device(u.id, "phone", "iPhone", "").unwrap().unwrap();
        for id in mails(&s, &inbox, KEPT_DELETIONS) {
            s.delete_item(id, "web").unwrap();
        }
        s.prune(60).unwrap();
        assert_eq!(s.forgotten(u.id).unwrap(), 0);
        let (first, second) = (mails(&s, &inbox, 1)[0], mails(&s, &inbox, 1)[0]);
        let before = s.current_modseq(u.id).unwrap();
        for key in [(1, before - KEPT_DELETIONS as i64), (2, before)] {
            s.save_sync_key(u.id, "phone", &inbox.id.to_string(), key.0, SyncPoint::at(key.1)).unwrap();
        }
        s.save_sync_key(u.id, "phone", "hierarchy", 1, SyncPoint::at(1)).unwrap();
        s.delete_item(first, "web").unwrap();
        s.delete_item(second, "web").unwrap();
        s.prune(60).unwrap();
        // The two oldest are gone: who doesn't know them starts over.
        let forgotten = s.forgotten(u.id).unwrap();
        assert!(0 < forgotten && forgotten < before);
        let key = |collection: &str, key| s.sync_key(u.id, "phone", collection, key).unwrap();
        assert_eq!(key(&inbox.id.to_string(), 1).is_some(), before - KEPT_DELETIONS as i64 >= forgotten);
        assert_eq!(key(&inbox.id.to_string(), 2), Some(SyncPoint::at(before)));
        assert!(key("hierarchy", 1).is_some());
        assert_eq!(s.changes(&inbox, SyncPoint::at(forgotten), Interest::default(), 100).unwrap().list.len(), KEPT_DELETIONS);
        // What a phone in use knows stays, however long nothing happened in
        // the folder.
        let age = |days: i64| {
            s.db().execute("UPDATE sync_keys SET created = ?1", [now() - days * 86_400]).unwrap();
            s.prune(60).unwrap();
            key(&inbox.id.to_string(), 2).is_some()
        };
        assert!(age(100));
        s.db().execute("UPDATE devices SET last_seen = ?1", [now() - 70 * 86_400]).unwrap();
        assert!(age(50));
        assert!(!age(100));
    }

    #[test]
    fn an_account_has_so_many_devices() {
        let (s, u) = test_store();
        let seen = |id: &str, at: i64| s.db().execute("UPDATE devices SET last_seen = ?1 WHERE device_id = ?2", params![now() - at, id]).unwrap();
        let has = |id: &str| s.device(u.id, id).unwrap().is_some();
        for i in 0..MAX_DEVICES {
            assert!(s.touch_device(u.id, &format!("d{i}"), "iPhone", "").unwrap().is_some());
            seen(&format!("d{i}"), 1000 - i);
        }
        // An administrator doesn't want the two that were quiet for longest.
        s.set_blocked(u.id, "d0", true).unwrap();
        s.set_blocked(u.id, "d1", true).unwrap();
        s.set_device_state(u.id, "d2", "ping", "x").unwrap();
        assert!(s.touch_device(u.id, "new", "iPhone", "").unwrap().is_some());
        assert_eq!(s.devices(Some(u.id)).unwrap().len(), MAX_DEVICES as usize);
        assert!(has("d0") && has("d1") && !has("d2") && has("d3") && has("new"));
        assert_eq!(s.device_state(u.id, "d2", "ping").unwrap(), None);
        for d in s.devices(Some(u.id)).unwrap() {
            s.set_blocked(u.id, &d.device_id, true).unwrap();
        }
        assert!(s.touch_device(u.id, "another", "iPhone", "").unwrap().is_none());
        // The ones it has are noted as before.
        seen("d3", 500);
        assert!(now() - s.touch_device(u.id, "d3", "iPhone", "").unwrap().unwrap().last_seen < 5);
    }

    #[test]
    fn a_folder_is_marked_read_as_many_changes() {
        let (s, u) = test_store();
        let inbox = s.folder_by_role(u.id, "inbox").unwrap().unwrap();
        let ids = mails(&s, &inbox, 6);
        s.update_flags(ids[1], model::flags::READ | model::flags::FLAGGED, 0, None, "web").unwrap();
        let before = s.current_modseq(u.id).unwrap();
        assert_eq!(s.mark_folder_read(&inbox, true, "web").unwrap(), 5);
        assert_eq!(s.current_modseq(u.id).unwrap(), before + 5);
        // Each with a number of its own, so they can be told in portions.
        let c = s.changes(&inbox, SyncPoint::at(before), Interest::default(), 2).unwrap();
        assert!(c.more && c.list.len() == 2);
        let mut numbers: Vec<i64> = ids.iter().map(|id| s.item(*id).unwrap().unwrap().modseq).filter(|n| *n > before).collect();
        numbers.sort_unstable();
        assert_eq!(numbers, (before + 1..=before + 5).collect::<Vec<_>>());
        assert_eq!(s.unread_count(inbox.id).unwrap(), (6, 0));
        assert_eq!(s.mark_folder_read(&inbox, true, "web").unwrap(), 0);
        assert_eq!(s.mark_folder_read(&inbox, false, "web").unwrap(), 6);
        assert_eq!(s.item(ids[1]).unwrap().unwrap().flags, model::flags::FLAGGED);
        assert_eq!(s.unread_count(inbox.id).unwrap(), (6, 6));
    }

    #[test]
    fn rules_categories_and_replies_have_limits() {
        let (s, u) = test_store();
        let why = |e: anyhow::Error| e.downcast_ref::<Refused>().map(|r| r.0);
        let condition = |v: &str| RuleCondition { field: "subject".into(), value: v.into() };
        let save = |conditions: &[RuleCondition]| s.save_rule(u.id, None, "Regel", true, false, false, conditions, &[]).map_err(why);
        assert!(save(&[condition("x")]).is_ok());
        assert!(matches!(save(&vec![condition("x"); MAX_RULE_PARTS + 1]), Err(Some(_))));
        // All rules together: this one fits once.
        let long = [condition(&"x".repeat(MAX_RULES_SIZE * 2 / 3))];
        let id = save(&long).unwrap();
        assert!(matches!(save(&long), Err(Some(_))));
        // In its own place it still does.
        assert!(s.save_rule(u.id, Some(id), "Anders", true, false, false, &long, &[]).is_ok());

        for i in s.categories(u.id).unwrap().len()..MAX_CATEGORIES as usize {
            s.create_category(u.id, &format!("Kategorie {i}"), "blue").unwrap();
        }
        assert!(matches!(s.create_category(u.id, "Eine mehr", "blue").map_err(why), Err(Some(_))));
        let one = s.categories(u.id).unwrap()[0].0;
        assert!(matches!(s.update_category(u.id, one, &"ü".repeat(MAX_CATEGORY_NAME + 1), "blue").map_err(why), Err(Some(_))));
        assert!(s.update_category(u.id, one, &"ü".repeat(MAX_CATEGORY_NAME), "blue").is_ok());
        let inbox = s.folder_by_role(u.id, "inbox").unwrap().unwrap();
        let id = mails(&s, &inbox, 1)[0];
        let many: Vec<String> = (0..MAX_CATEGORIES_EACH + 5).map(|i| format!("{i}{}", "ü".repeat(MAX_CATEGORY_NAME))).collect();
        s.update_flags(id, 0, 0, Some(&many), "web").unwrap();
        let kept = s.item(id).unwrap().unwrap().categories;
        assert!(kept.len() <= MAX_CATEGORIES_EACH && kept.iter().all(|c| c.chars().count() <= MAX_CATEGORY_NAME));

        let oof = |state: &str, audience: &str, len: usize| OofSettings { state: state.into(), external_audience: audience.into(), internal_reply: "x".repeat(len), ..Default::default() }.checked();
        assert!(oof("Enabled", "Known", MAX_REPLY).is_ok());
        assert!(oof("Enabled", "Known", MAX_REPLY + 1).is_err() && oof("<x/>", "All", 1).is_err() && oof("Disabled", "<x/>", 1).is_err());
    }

    #[test]
    fn mailbox_and_changes() {
        let (s, u) = test_store();
        let inbox = s.folder_by_role(u.id, "inbox").unwrap().unwrap();
        let start = s.current_modseq(u.id).unwrap();
        let raw = b"From: a@b.de\r\nSubject: Hi\r\n\r\nHallo";
        let id = s.insert_mail(NewMail { user_id: u.id, folder_id: inbox.id, mime: raw, flags: 0, received: now(), writer: "smtp" }).unwrap();
        assert_eq!(told(&s, &inbox, start, None), [(ChangeKind::Add, id)]);
        let mid = s.current_modseq(u.id).unwrap();
        s.update_flags(id, model::flags::READ, 0, None, "eas:dev1").unwrap();
        assert!(told(&s, &inbox, mid, Some("eas:dev1")).is_empty());
        assert_eq!(told(&s, &inbox, mid, Some("ews")), [(ChangeKind::Update, id)]);
        let trash = s.folder_by_role(u.id, "deleteditems").unwrap().unwrap();
        s.move_item(id, trash.id, "ews").unwrap();
        assert_eq!(told(&s, &inbox, mid, None), [(ChangeKind::Delete, id)]);
        assert_eq!(told(&s, &trash, mid, None), [(ChangeKind::Add, id)]);
        // Of the whole mailbox: it leaves the old folder first.
        let all = s.mailbox_changes(u.id, mid, 100).unwrap();
        assert_eq!(all.list.iter().map(|(_, c)| c.kind).collect::<Vec<_>>(), [ChangeKind::Delete, ChangeKind::Add]);
        assert_eq!((all.upto, all.current), (s.current_modseq(u.id).unwrap(), s.current_modseq(u.id).unwrap()));
        assert_eq!(s.unread_count(trash.id).unwrap(), (1, 0));
    }

    #[test]
    fn addresses_and_aliases() {
        let (s, u) = test_store();
        s.add_alias("info@example.com", u.id).unwrap();
        assert_eq!(s.resolve_address("Info@Example.com").unwrap(), Some((u.id, true)));
        assert_eq!(s.resolve_address("niklas+news@example.com").unwrap(), Some((u.id, false)));
        assert_eq!(s.resolve_address("nobody@example.com").unwrap(), None);
        s.add_alias("@example.com", u.id).unwrap();
        assert_eq!(s.resolve_address("nobody@example.com").unwrap(), Some((u.id, false)));
        assert!(s.create_user("x@other.org", "", "pw", "user").is_err());
        assert_eq!(s.user_for_login("niklas").unwrap().unwrap().id, u.id);
        assert_eq!(s.user_for_login("CORP\\niklas@example.com").unwrap().unwrap().id, u.id);
        assert_eq!(s.user_for_login("info@example.com").unwrap().unwrap().id, u.id);
        // Addresses that only take mail for the account are no sign-in
        // names, and a wildcard is a character like any other.
        for no in ["nobody@example.com", "niklas+news@example.com", "@example.com", "<@example.com>", "nikl_s", "n%", "%", ""] {
            assert!(s.user_for_login(no).unwrap().is_none(), "{no}");
        }
    }

    #[test]
    fn catch_all_lets_the_owner_send_from_any_free_address() {
        let (s, u) = test_store();
        s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
        assert!(!s.delivers_to(u.id, "shop@example.com").unwrap());
        assert!(s.delivers_to(u.id, "niklas+news@example.com").unwrap());
        s.add_alias("@example.com", u.id).unwrap();
        assert_eq!(s.catch_all_domains(u.id).unwrap(), vec!["example.com".to_string()]);
        assert!(s.delivers_to(u.id, "Shop@Example.com").unwrap());
        // Someone else's address stays theirs.
        assert!(!s.delivers_to(u.id, "anna@example.com").unwrap());
        assert!(!s.delivers_to(u.id, "anna+x@example.com").unwrap());
        assert!(!s.delivers_to(u.id, "x@foreign.org").unwrap());
        // The catch-all is not listed as a send-as address itself.
        assert!(!s.send_as_addresses(u.id).unwrap().iter().any(|a| a.starts_with('@')));
    }

    #[test]
    fn accounts_can_exist_without_a_mailbox() {
        let (s, u) = test_store();
        // New accounts come with a mailbox by default.
        assert!(u.mailbox);
        // Turning it off keeps the account and its login, just no mail.
        s.set_mailbox(u.id, false).unwrap();
        let u = s.user(u.id).unwrap().unwrap();
        assert!(!u.mailbox);
        assert_eq!(s.user_for_login("niklas").unwrap().unwrap().id, u.id);
        // The address still resolves to the account (so it isn't reusable).
        assert_eq!(s.resolve_address("niklas@example.com").unwrap(), Some((u.id, true)));
        // And it can be given a mailbox again.
        s.set_mailbox(u.id, true).unwrap();
        assert!(s.user(u.id).unwrap().unwrap().mailbox);
    }

    #[test]
    fn switch_primary_address() {
        let (s, u) = test_store();
        s.add_alias("sales@example.com", u.id).unwrap();
        s.set_primary_address(u.id, "sales@example.com").unwrap();
        // The new address is primary, the old one is now an alias.
        assert_eq!(s.user(u.id).unwrap().unwrap().email, "sales@example.com");
        assert!(s.aliases_of(u.id).unwrap().iter().any(|a| a == "niklas@example.com"));
        // Both addresses still resolve to the same mailbox, so neither sign-in breaks.
        assert_eq!(s.resolve_address("niklas@example.com").unwrap(), Some((u.id, true)));
        assert_eq!(s.resolve_address("sales@example.com").unwrap(), Some((u.id, true)));
        // A catch-all or a non-alias cannot become primary.
        s.add_alias("@example.com", u.id).unwrap();
        assert!(s.set_primary_address(u.id, "@example.com").is_err());
        assert!(s.set_primary_address(u.id, "stranger@example.com").is_err());
    }

    #[test]
    fn folders_hierarchy() {
        let (s, u) = test_store();
        let base = s.current_modseq(u.id).unwrap();
        let all = s.hierarchy_changes(u.id, 0).unwrap();
        assert_eq!(all.added.len(), DEFAULT_FOLDERS.len() + 1);
        let f = s.create_folder(u.id, None, "Projekte", FolderClass::Mail, "ews").unwrap();
        let ch = s.hierarchy_changes(u.id, base).unwrap();
        assert_eq!(ch.added.len(), 1);
        s.delete_folder(f.id, "ews").unwrap();
        let ch = s.hierarchy_changes(u.id, ch.modseq).unwrap();
        assert_eq!(ch.deleted.len(), 1);
    }
}

#[cfg(test)]
mod session_tests {
    #[test]
    fn sessions_in_use_stay_alive() {
        let (s, u) = crate::store::test_store();
        let t = s.create_session(u.id, 3600).unwrap();
        // Fresh with the full lifetime: nothing to move yet.
        assert!(!s.renew_session(&t, 3600).unwrap());
        // A longer lifetime (or an end coming close) moves the end on.
        assert!(s.renew_session(&t, 14 * 24 * 3600).unwrap());
        assert!(!s.renew_session(&t, 14 * 24 * 3600).unwrap());
        assert!(s.session_user(&t).unwrap().is_some());
        // An ended session isn't brought back.
        s.db().execute("UPDATE sessions SET expires = 1 WHERE token = ?1", [super::kept_token(&t)]).unwrap();
        assert!(!s.renew_session(&t, 3600).unwrap());
        assert!(s.session_user(&t).unwrap().is_none());
    }
}

#[cfg(test)]
mod account_settings_tests {
    use super::{UserSettings, test_store};
    use crate::db::params;

    /// Several at once, as when a mail is answered automatically while
    /// somebody changes their settings.
    #[test]
    fn changes_at_the_same_moment_are_all_kept() {
        let (s, u) = test_store();
        std::thread::scope(|t| {
            for i in 0..4 {
                let s = &s;
                t.spawn(move || {
                    for n in 0..10 {
                        s.change_settings(u.id, |x| {
                            x.oof_sent.insert(format!("{i}-{n}@example.com"), 1);
                            Ok(())
                        })
                        .unwrap();
                    }
                });
            }
            t.spawn(|| {
                s.change_settings(u.id, |x| {
                    x.app_passwords_only = true;
                    Ok(())
                })
                .unwrap()
            });
        });
        let now = s.settings(u.id).unwrap();
        assert_eq!((now.oof_sent.len(), now.app_passwords_only), (40, true));
        // A change that isn't accepted changes nothing.
        let refused: anyhow::Result<()> = s.change_settings(u.id, |x| {
            x.app_passwords_only = false;
            anyhow::bail!("no")
        });
        assert!(refused.is_err() && s.settings(u.id).unwrap().app_passwords_only);
    }

    /// One part another version wrote differently doesn't take the others
    /// with it: "only app passwords" would be off.
    #[test]
    fn a_part_that_cannot_be_read_is_left_out() {
        let (s, u) = test_store();
        let mut v = serde_json::to_value(UserSettings { app_passwords_only: true, forward_to: Some("anna@example.com".into()), ..Default::default() }).unwrap();
        v["signature"] = 7.into();
        s.db().execute("UPDATE users SET settings = ?1 WHERE id = ?2", params![v.to_string(), u.id]).unwrap();
        let now = s.settings(u.id).unwrap();
        assert!(now.app_passwords_only && now.forward_to.is_some() && now.signature.is_empty());
        // Nothing to go by at all.
        s.db().execute("UPDATE users SET settings = '{' WHERE id = ?1", [u.id]).unwrap();
        assert!(s.settings(u.id).is_err());
        assert!(s.change_settings(u.id, |_| Ok(())).is_err());
    }
}

#[test]
fn sessions_are_listed_and_ended_by_their_account() {
    let (s, u) = test_store();
    let other = s.create_user("anna@example.com", "Anna", "pw", "user").unwrap();
    let origin = SessionOrigin { kind: "web".into(), agent: "Mozilla/5.0 (Windows NT 10.0) Chrome/130".into(), ip: "203.0.113.7".into() };
    let a = s.create_session_from(u.id, 3600, &origin).unwrap();
    let b = s.create_session_from(u.id, 3600, &SessionOrigin { kind: "admin".into(), ..origin.clone() }).unwrap();
    let c = s.create_session(other.id, 3600).unwrap();
    let list = s.sessions_of(u.id).unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().all(|x| x.ip == "203.0.113.7" && x.id.len() == 16 && x.id != a && x.id != b));
    // Someone else's session can't be ended by its id.
    assert!(!s.end_session(u.id, &session_id(&c)).unwrap());
    assert!(s.end_session(u.id, &session_id(&b)).unwrap());
    assert!(s.session_user(&b).unwrap().is_none());
    s.create_session(u.id, 3600).unwrap();
    assert_eq!(s.end_other_sessions(u.id, &a).unwrap(), 1);
    // Nothing in the database signs in: tokens are kept as their hashes,
    // and rows from before that are hashed when the database is opened.
    let kept: Vec<String> = s.db().query_all("SELECT token FROM sessions", params![], |r| r.get(0)).unwrap();
    assert!(!kept.is_empty() && kept.iter().all(|t| t.starts_with("h:") && *t != a));
    s.db().execute("INSERT INTO sessions (token, user_id, created, expires) VALUES ('oldplaintoken', ?1, ?2, ?3)", params![u.id, now(), now() + 3600]).unwrap();
    s.db().execute("INSERT INTO app_passwords (token, user_id, name, created) VALUES ('abcdefghijklmnop', ?1, 'Phone', ?2)", params![u.id, now()]).unwrap();
    assert!(s.session_user("oldplaintoken").unwrap().is_none());
    s.hash_kept_tokens().unwrap();
    assert_eq!(s.session_user("oldplaintoken").unwrap().unwrap().id, u.id);
    assert_eq!(s.app_password_user("abcdefghijklmnop").unwrap(), Some(u.id));
    assert!(s.session_user(&a).unwrap().is_some());
    assert!(s.session_user(&a).unwrap().is_some());
    assert!(s.session_user(&c).unwrap().is_some());
}

/// Message-ID, subject, sender (JSON) and received time of one mail.
pub type MailKeyRow = (Option<String>, String, Option<String>, i64);
