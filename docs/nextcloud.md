# Nextcloud-compatible access

The Ondura cloud (see `cloud.md`) speaks enough of the Nextcloud protocol that
the official **Nextcloud mobile and desktop clients** can connect to a user's
personal drive and the shared libraries they belong to. The main uses are
**automatic photo upload** from a phone and syncing files with the desktop client.

The **Nextcloud Notes** apps (Android, iOS, and desktop programs that speak
the Notes API, such as QOwnNotes) work with the account's personal notes; see
*Nextcloud Notes* below.

The file access belongs to the Files app and the Notes API to the Notes app
(see *Apps* in `admin.md`): each is only there while its app is on.
Discovery, the login flow and OCS serve both and are there while either is
on; with both off the whole surface answers `404`.

## Per-user, off by default

The interface is **disabled per account by default**. A user turns it on under
**Settings → Mobile app (Nextcloud)** in webmail; until then every WebDAV and
OCS request for that account is rejected (the Notes API included) and the
login flow refuses to grant an app password. The administrator can also turn
the apps off for everyone (Files, Notes).

## Connecting the Nextcloud app

1. In the Nextcloud app, enter the server address — your Ondura host, e.g.
   `https://mail.mirranet.de`. The app detects the server via `/status.php`.
2. The app opens a browser page (Login Flow v2). Sign in with the account
   e-mail and password and press **Grant access**.
3. The app receives an **app password** and connects. On Android the page
   then opens the app again by itself (a `nc://login/…` link with the
   sign-in); the desktop client and the iPhone app pick the account up on
   their own, the page only says that the window can be closed. The home folder is the
   user's personal drive (**My Files**); the shared libraries appear inside it in
   an **Ondura Sites** folder (called **SharePoint** before 1.0.112; a client
   shows the renamed folder and syncs it again under the new name).
4. Turn on **Auto upload** for the camera folder in the app; photos and videos
   are uploaded into the chosen folder in the personal drive.

Auto-upload uses WebDAV, with chunked uploads for large media, so big videos
upload reliably.

## What is implemented

- `GET /status.php` — server discovery (reports a Nextcloud-compatible version).
- **Login Flow v2** — `POST /index.php/login/v2`, the browser grant page at
  `/index.php/login/v2/flow/<token>`, and `POST /index.php/login/v2/poll`
  (the poll token is read from the form body or, as the iOS app sends it, from
  the query string). It issues an app password stored per account. The Android app only polls once
  it is in front again, so on Android the grant page hands the sign-in back
  through `nc://login/server:…&user:…&password:…` instead, and the poll then
  answers nothing (the app would add the account twice).
- **OCS API** — `GET /ocs/v{1,2}.php/cloud/capabilities` and `.../cloud/user`
  (JSON), enough for the client to learn chunking support, the user's quota
  and what public links may do (`files_sharing`, from the Admin Center's
  link rules). The capabilities list `dav`, `files` and `files_sharing`
  while Files is on, and `notes` (API versions 1.3 and 1.4; 1.4 only with Files) while Notes is on.
- **Share API** — `/ocs/v{1,2}.php/apps/files_sharing/api/v1/shares` for
  public links (share type 3), so *Share link* in the apps works: `GET` lists
  the account's links (`?path=` for one item, with `&subfiles=true` for the
  items in a folder), `POST` makes one (`path`, `shareType=3`, `permissions`
  1 = view, 15 = edit a folder, 3 = edit a file, 4 = file drop, or
  `publicUpload`; `password`, `expireDate` as `YYYY-MM-DD`, `label`, `note`,
  `hideDownload`), `GET`/`PUT`/`DELETE .../shares/<id>` reads, changes or
  revokes one. These are the same links as in the web app, with the same
  rules; sharing with other accounts is done in the web app.
- **WebDAV** at `/remote.php/dav/files/<user>/…` and `/remote.php/webdav/…`:
  `OPTIONS`, `PROPFIND` (Depth 0/1), `GET`, `HEAD`, `PUT`, `MKCOL`, `DELETE`,
  `MOVE`, `PROPPATCH`. `X-OC-Mtime` is honoured so an uploaded photo keeps its
  original timestamp.
- **Chunked uploads (v2)** at `/remote.php/dav/uploads/<user>/<transfer>/…`:
  `MKCOL` opens a transfer, `PUT` stores numbered chunks, and `MOVE …/.file`
  to a destination assembles them into the final file.

## Folder layout

- The WebDAV home is the personal drive.
- `Ondura Sites/` is a virtual folder with one folder per library the user is a
  member of (two libraries with the same name get the library id appended). A
  personal item named `Ondura Sites` (or `SharePoint`, the folder's name before
  1.0.112, which requests may still use) at the root of the personal drive is not
  reachable over WebDAV.
- Library members with the **viewer** role get read-only access: the folders
  report read-only permissions and writes are refused with `403`.
- Folders with their own permissions (see `cloud.md`) follow their access list:
  a folder the account isn't on is not listed and can't be reached, and a
  read-only entry makes it read-only. Accounts that only have access to such a
  folder, without being library members, find it in `Ondura Sites/` as a folder
  of its own named `<folder> (<library>)`: its contents can be read (and, with
  an editor entry, changed) as in the library, while the rest of the library
  stays out of reach and the folder itself can't be renamed, moved or
  deleted.
- A file checked out by someone else can't be overwritten, moved or deleted;
  those requests get `423 Locked`, as does deleting or moving a folder that
  contains one.
- Nothing can be created directly in `Ondura Sites/`, and a library folder cannot
  be renamed, moved or deleted over WebDAV.
- `MOVE` works within a drive and between drives (personal drive ↔ library, or
  library ↔ library); the contents and version history follow the item.
- `DELETE` moves the item to that drive's recycle bin, and an item replaced by a
  `MOVE` goes there too, so nothing removed from a synced device is lost.
- Overwriting a file keeps the previous contents as a version (see `cloud.md`).
- Folder ETags change whenever anything inside the folder changes, so the
  desktop client finds changes in subfolders.
- Personal-drive uploads are checked against the account's quota; libraries are
  not metered.

## Nextcloud Notes

The server answers the **Nextcloud Notes API, version 1.4** (1.3 while Files
is off), at `/index.php/apps/notes/api/v1/` (also `…/v1.4/`), so the Nextcloud Notes apps read and write
the account's personal notes, the same ones as in Notes in the web app and in
mail apps.

**Connecting.** On **Android** the Notes app signs in through the Nextcloud
Files app: add the server there first (see above), then pick that account in
the Notes app. The **iOS** app and desktop programs sign in by themselves with
the server address (login flow or e-mail and app password). The account needs
*Settings → Mobile app (Nextcloud)* turned on, as for files.

**How notes map.**

| Nextcloud Notes | Ondura |
|---|---|
| title | the note's title |
| content | the note's text (Markdown in both) |
| category | the notebook; `Notebook/Section` for a note in a section. Deeper sub-categories (`A/B/C`) become the section `B / C` |
| favorite | pinned |
| modified | when the note last changed |

- All notes in the account's Notes folders are listed; the copies of shared
  notebooks that mail apps get stay out, as in the web app. New notes go to
  the Notes folder.
- Ondura keeps no change time on notes, which the apps need to sync only
  what changed. The server remembers, per note, a fingerprint of what it last
  served (table `nc_notes`); a note changed elsewhere (web app, ActiveSync,
  EWS) gets the time of the next request as its change time. A new table, so
  no data migration is needed: existing notes start with their creation time.
- Attachments of a note are its attachments in Ondura (see below); labels
  are kept as they are and are not shown to the apps.

**Endpoints.**

- `GET /notes` — all notes. `category` filters (exact match), `exclude`
  leaves fields out, `pruneBefore` sends notes not changed since then as bare
  `{"id"}`. The answer carries `ETag` (`If-None-Match` gives `304`) and
  `Last-Modified`. `chunkSize` is accepted, but everything comes in one
  answer (no `X-Notes-Chunk-Cursor`).
- `GET /notes/<id>` — one note, with `ETag` (`If-None-Match` gives `304`).
- `POST /notes` — create from `title`, `content`, `category`, `favorite`,
  `modified` (JSON, form or query). Without a title the first line of the
  text becomes the title.
- `PUT /notes/<id>` — change some or all of those fields. With `If-Match`
  and a note changed in the meantime the answer is `412` with the current
  note. A category sent back unchanged leaves notebook and section as they
  are.
- `DELETE /notes/<id>` — delete the note.
- `GET/PUT /settings` — fixed: `notesPath` `Notes`, `fileSuffix` `.md`,
  `noteMode` `edit`; changes are ignored.

**Attachments** (API 1.4, only while Files is on). The apps put pictures and
files into a note and link them in the text as
`.attachments.<note id>/<file name>`. In Ondura they are ordinary note
attachments: files in the *Notes* folder of the personal drive, shown with the
note in the web app. Only the file name of a path is used to find one.

- `POST /attachment/<id>` — upload (multipart form, field `file`). The file
  goes into *Notes* in the personal drive, with the usual checks (size,
  quota, virus scan), and is attached to the note. A name the note already
  has gets a number (`photo (2).jpg`). The answer is
  `{"filename": ".attachments.<id>/<name>"}`. The note's ETag and change
  time stay as they are.
- `GET /attachment/<id>?path=…` — the file; `404` for any error.
- `DELETE /attachment/<id>?path=…` — detaches the file and moves it to the
  recycle bin of the personal drive (a linked file from somewhere else is
  only detached).

With Files off the capabilities list only API 1.3; uploads answer `405`,
downloads `404`.

Every answer has `X-Notes-API-Versions` (`1.3, 1.4`, or `1.3` while Files is
off). Notes are never read-only (`readonly: false`). The old API 0.2 is not
offered.

## Authentication

Clients use HTTP Basic auth with the account e-mail and **either** the account
password **or** an app password obtained through the login flow. App passwords
are long-lived tokens; each is stored and can be used until removed.

## Notes and limits

- Versions and the recycle bin are managed in webmail; the OCS capabilities
  report them as unsupported, so the client does not offer them. Of sharing,
  only public links are offered.
- `COPY` is not implemented and answers `501 Not Implemented`.
- The server identifies itself with a recent Nextcloud version string so that
  the client enables modern login and chunking; it is a compatibility shim, not
  a full Nextcloud server.
