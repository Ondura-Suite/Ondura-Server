# Nextcloud-compatible access

The Ondura cloud (see `cloud.md`) speaks enough of the Nextcloud protocol that
the official **Nextcloud mobile and desktop clients** can connect to a user's
personal drive and the shared libraries they belong to. The main uses are
**automatic photo upload** from a phone and syncing files with the desktop client.

Besides syncing, the apps' other file views work too: thumbnails and the
photo grid, *Favorites*, search and the media view, *Deleted files* and
*Versions* (see *What is implemented*).

The **Nextcloud Notes** apps (Android, iOS, and desktop programs that speak
the Notes API, such as QOwnNotes) work with the account's personal notes; see
*Nextcloud Notes* below.

The file access (WebDAV, previews, sharing) belongs to the Files app and the
Notes API to the Notes app (see *Apps* in `admin.md`): each is only there
while its app is on.
Discovery, the login flow and OCS serve both and are there while either is
on; with both off the whole surface answers `404`.

## Per-user, off by default

The interface is **disabled per account by default**. A user turns it on under
**Settings → Apps and connections → Files in other apps (WebDAV, Nextcloud)**
in the web app, which also shows the addresses; until then every WebDAV and
OCS request for that account is rejected (the Notes API included) and the
login flow refuses to grant an app password. The administrator can also turn
the apps off for everyone (Files, Notes).

## Connecting the Nextcloud app

1. In the Nextcloud app, enter the server address — your Ondura host, e.g.
   `https://mail.mirranet.de`. The app detects the server via `/status.php`.
2. The app opens a browser page (Login Flow v2). Sign in with the account
   e-mail and password (and the code of two-step sign-in), or with an app
   password, and press **Grant access**. The page is good for 20 minutes.
3. The app receives an **app password** (signed in with an app password,
   that same one) and connects. On Android the page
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

## Other WebDAV programs

Windows Explorer, Finder, file managers, `rclone`, `davfs2` and backup programs
use the same files under

    https://<host>/remote.php/webdav/

with the account's address as user name and an app password (*Settings →
Devices and sign-ins*); the account password works too unless the account may
use only app passwords in apps. The switch above has to be on.

These programs send a file in one piece. A file that is larger than what the
server takes into memory (twice `max_message_size`, some 100 MB), or that
comes without its size, is written to the disk while it arrives, so there is
no limit but the account's storage and the disk. Sign-in, rights and storage
are checked before the first byte is read, the storage of a file without a
size also while it comes; what is being received counts as stored, and an
account can have 16 of these uploads at a time (`503`). Broken off uploads
leave nothing behind. A reverse proxy in front needs to let large requests
through (see *Behind a reverse proxy* in `admin.md`).

Windows sets limits of its own: Explorer opens files of up to 50 MB unless
`FileSizeLimitInBytes` under
`HKLM\SYSTEM\CurrentControlSet\Services\WebClient\Parameters` is raised (4 GB
at most).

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
  link rules). The capabilities list `dav`, `files` (with `undelete` and
  `versioning`, so the apps offer *Deleted files* and *Versions*) and
  `files_sharing` while Files is on, and `notes` (API versions 1.3 and 1.4;
  1.4 only with Files) while Notes is on.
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
  `MOVE`, `COPY`, `PROPPATCH`, `LOCK`/`UNLOCK`, `REPORT` and `SEARCH`.
  `X-OC-Mtime` is honoured so an uploaded photo keeps its original timestamp
  (from 1970 to 9999; others are ignored); uploads answer with `ETag`,
  `OC-ETag` and `OC-FileId`.
  - `PUT` heeds `If-Match` and `If-None-Match`, and the `MOVE` that ends a
    chunked upload the `If` header the desktop client sends: a file someone
    else changed meanwhile isn't replaced (`412`), the client then asks which
    of the two to keep.
  - `PROPFIND` answers carry, besides the WebDAV properties, the Nextcloud
    ones the apps read: `oc:id` and `oc:fileid`, `oc:permissions`, `oc:size`
    (for folders the size of everything in them), `oc:favorite`,
    `nc:has-preview`, `oc:owner-id`, `oc:owner-display-name`,
    `oc:share-types`, `nc:system-tags` (only on profile folders, see *Folder
    layout*), `d:displayname`, and `d:quota-used-bytes` /
    `d:quota-available-bytes` on folders (the free space of the personal
    drive, `-3` for no limit). Files a client stored without a type are
    reported with the type their name gives, so the apps know a photo is a
    photo.
  - `PROPPATCH` keeps `oc:favorite` (the star in the apps, the same
    favorites as in the web app) and `d:lastmodified`; other properties are
    accepted and not kept.
  - `GET` takes a `Range` header (one range), so videos play and seek in the
    apps and interrupted downloads resume. When `If-Range` names an older
    version, the whole file comes, so a download is never put together from
    two versions. `If-None-Match` gives `304` for a version the client has
    already; `If-Modified-Since` isn't heeded, because a newer version may
    have an earlier date.
  - `COPY` copies a file, or a folder with everything in it (up to 10,000
    items), within a drive or to another one (`Overwrite: F` is respected; a
    replaced item goes to the recycle bin). Online documents aren't copied.
    When something of it doesn't work out, nothing is copied and what would
    have been replaced comes back.
  - `LOCK` is pretended, as Nextcloud does: the answer has a lock token, but
    nothing is held. It is there for clients that only write with a lock,
    such as Finder. A lock that is refreshed keeps its token. Ondura's own lock is the check-out in the web app.
  - `REPORT` with `oc:filter-files` and the `oc:favorite` rule lists the
    favorites below a folder (the apps' *Favorites* view). Tag rules find
    nothing.
- **Search** — `SEARCH /remote.php/dav/` with a `d:basicsearch` body, as the
  apps send it for search, the media/photo view and recent files. The scope
  is a folder under `/files/<user>/` (with `infinity` depth everything below
  it, from the home also the libraries); conditions are `and`, `or`, `not`,
  `eq`, `lt`, `lte`, `gt`, `gte`, `like` and `is-collection` over the name
  (`d:displayname`), type (`d:getcontenttype`), size, modification time
  (`d:getlastmodified`), `oc:favorite` and `oc:fileid`; `orderby` and
  `limit` (`nresults`, `firstresult`) are honoured. Conditions on other
  properties don't narrow the result. A search takes at most 250 conditions
  (`400`), ten seconds and 200,000 items (`507`).
- **Previews** — `GET /index.php/core/preview?fileId=<id>&x=<w>&y=<h>`,
  `/index.php/core/preview.png?file=<path>&x=…&y=…` and the older
  `/index.php/apps/files/api/v1/thumbnail/<w>/<h>/<path>`. Pictures (JPEG,
  PNG, GIF, WebP, BMP) are scaled down by the server, turned upright by
  their EXIF orientation, in two sizes (256 and 1024 pixels on the longer
  side, the next one up from what is asked) and cached under
  `<data_dir>/thumbs`. HEIC/HEIF photos (as iPhones take them) and AVIF are
  decoded with libheif's `heif-dec` (or `heif-convert`), and videos show a
  frame from one second in, taken with `ffmpeg`, turned upright by the
  video's rotation; both programs are optional (the Debian package
  recommends `ffmpeg`, `libheif-examples` and `libheif-plugin-libde265`),
  and without them those files have no preview. PDF and Office files get
  the preview the web app shows. Other files answer `404`, and the apps
  show an icon. `nc:has-preview` tells the apps which files have one.
- **Recycle bin** — `/remote.php/dav/trashbin/<user>/trash` lists what was
  deleted in the personal drive and in the libraries the account may change
  (`nc:trashbin-filename`, `nc:trashbin-original-location`,
  `nc:trashbin-deletion-time`); entries are named `<name>.d<id>`. `MOVE` of
  an entry to `/remote.php/dav/trashbin/<user>/restore/<name>` restores it,
  `DELETE` of an entry deletes it for good, `DELETE` of `trash` empties
  everything listed. The contents of a deleted folder aren't listed, and of
  very many items only the newest 10,000. It is the same recycle bin as in the
  web app (see `cloud.md`), with the same retention and the same rules: what
  someone else has checked out stays, and a restored item whose name is taken
  gets a number.
- **Versions** — `/remote.php/dav/versions/<user>/versions/<fileid>` lists a
  file's earlier versions (newest first, with `nc:version-author`), `GET` of
  one downloads it, and `MOVE` of one to
  `/remote.php/dav/versions/<user>/restore/target` makes it the current
  contents (the replaced contents become a version, so a restore can be
  undone). Versions can't be deleted or named over WebDAV.
- **Avatars** — `GET /index.php/avatar/<account>/<size>` answers the
  account's picture from the web app (`404` when there is none; the apps
  then draw initials).
- **Chunked uploads (v2)** at `/remote.php/dav/uploads/<user>/<transfer>/…`:
  `MKCOL` opens a transfer, `PUT` stores numbered chunks (`DELETE` takes one
  back, `PROPFIND` lists them, for clients that go on after a break), and
  `MOVE …/.file` to a destination assembles them, in the order of their
  numbers, into the final file (its type taken from the name). With
  `OC-Total-Length`, which the apps send, chunks that don't add up to that are
  refused (`400`) instead of becoming a damaged file. Unfinished uploads count
  toward the quota and are removed after two days without a new chunk; an
  account can have 200 of them with 20,000 chunks in all, 10,000 in one.

## Folder layout

- The WebDAV home is the personal drive.
- `Ondura Sites/` is a virtual folder with one folder per library the user is a
  member of (libraries with the same name get their number appended, `Team (12)`;
  one that is itself called that gets its own behind it). A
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
  deleted. The folder above one that the account can't change isn't deleted
  or moved out of the library either (`403`), and a copy leaves out what the
  account can't see.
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
- Folder ETags change whenever anything inside the folder changes that the
  account can see, so the desktop client finds changes in subfolders. That
  includes a folder that is opened or closed to the account and a file that is
  approved, and doesn't depend on the dates of the files.
- Files that wait for approval (see `cloud.md`) aren't there for accounts that
  may only read the library. What is moved or copied into such a library waits
  like an upload.
- Online documents have no contents a file could have and aren't listed. Of
  several items with one name in a folder, which the web app allows, the oldest
  is listed.
- The backup of a computer's own folders (*Profile folders* in `cloud.md`)
  can't be deleted, renamed or moved (`403`): that would empty them on the
  computer. What is inside is changed as usual. The apps see it: the folder's
  `oc:permissions` are `RGCK`, so they don't offer those actions, and the
  desktop client brings the folder back with everything in it when it was
  deleted on the device. The folder also has a coloured tag, *Profile
  folder* in the account's language (`nc:system-tags`), which the apps show in
  their file lists and nobody can take off. The colour of the folder symbol
  itself is a matter of each app, a server can't set it. Locking and
  releasing changes the ETag of the home, so the clients notice.
- Personal-drive uploads are checked against the account's quota; libraries are
  not metered.

## When something doesn't work

A sync client makes the device look like what the server tells it, so it is
never told that something is gone when the server only couldn't find out:

- When the database or the disk doesn't answer, every request gets `503` with
  `Retry-After`, never `404` and never a list with something missing. The
  client leaves its files alone and tries again. The same goes for a file
  whose contents are missing on the server's disk; the log names it.
- A list is complete or there is none: one that would be longer than 64 MB
  (some 50,000 files right in one folder) is refused with `507`.
- `507` is also the answer when the quota is used up or less than 5 % of the
  disk (at most 1 GB) would stay free.
- The log has the reason (`a request to the Nextcloud interface failed`).

## Nextcloud Notes

The server answers the **Nextcloud Notes API, version 1.4** (1.3 while Files
is off), at `/index.php/apps/notes/api/v1/` (also `…/v1.4/`), so the Nextcloud Notes apps read and write
the account's personal notes, the same ones as in Notes in the web app and in
mail apps.

**Connecting.** On **Android** the Notes app signs in through the Nextcloud
Files app: add the server there first (see above), then pick that account in
the Notes app. The **iOS** app and desktop programs sign in by themselves with
the server address (login flow or e-mail and app password). The account needs
*Files in other apps (WebDAV, Nextcloud)* turned on, as for files.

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
  answer (no `X-Notes-Chunk-Cursor`), however many there are. The apps delete
  their copies of notes that aren't in it: when some can't be read, the answer
  is an error.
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

- Of sharing, only public links are offered; sharing with other accounts
  (and the apps' list of people to share with) isn't there.
- Not offered: tags, comments, activity, notifications, the user status,
  direct download links (`/ocs/…/apps/dav/api/v1/direct`), bulk upload,
  end-to-end encryption and file checksums (`OC-Checksum` is accepted but
  not kept). The apps leave out what the capabilities don't list.
- The WebDAV recycle bin, versions, favorites and search need no database
  changes: they use what the web app already stores.
- The server identifies itself with a recent Nextcloud version string so that
  the client enables modern login and chunking; it is a compatibility shim, not
  a full Nextcloud server.
