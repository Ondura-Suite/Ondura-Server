# Ondura client API

The native API an Ondura client uses to talk to an Ondura server, instead of
EWS or ActiveSync. It is a thin JSON/REST surface over the same mailbox the
other protocols serve, plus incremental sync and a push WebSocket. Other
clients keep using EWS/ActiveSync, which are unchanged.

Everything lives under `/api/v1`.

## Discovery

A client first confirms it is talking to an Ondura server and learns the
endpoints from the identity document (no authentication needed):

```
GET https://<host>/.well-known/ondura-server
```

The response lists `protocols` (includes `"OnduraClient"`) and `endpoints`,
including `clientApi` (`https://<host>/api/v1`) and `clientApiWebsocket`
(`wss://<host>/api/v1/ws`). Every response from the server also carries an
`X-Ondura-Server: Ondura-Server/<version>` header. `GET /api/v1/identity`
returns the same information scoped to the API, plus `features`: additions to v1 a
client checks for before relying on them (`"sendAt"`: `/submit` takes
`sendAt`, see below).

Which apps the administrator switched on is in `features.apps` of
`/.well-known/ondura-server` and in `features` of `GET /api/v1/me`, e.g.
`{"files": true, "sites": true, "meet": false, …}`. A request to an app that is
off answers `403` with `{"error": "…", "feature": "meet"}`; hide the app rather
than show the error.

## Authentication

HTTP Basic (email address and password) on every request, like EWS/ActiveSync —
no cookie needed. Every request must also carry an `X-Ondura-Client` header
(any value, e.g. the client name and version). Without it the API returns `400`
with a hint to use EWS/ActiveSync, so the native surface stays reserved for
Ondura clients.

```
Authorization: Basic base64(email:password)
X-Ondura-Client: Ondura-Mail/1.0
```

The Ondura client also says which installation a request comes from, for the
Admin Center's list of clients (all optional; on every request and on the
`/ws` upgrade):

| Header | Value |
|---|---|
| `X-Ondura-Client` | `Ondura/<version>`; the version after the slash is shown |
| `X-Ondura-Device` | random id of the installation, shared by all its apps |
| `X-Ondura-Device-Name` | the computer's name, percent-encoded (UTF-8) |
| `X-Ondura-Platform` | operating system and architecture, e.g. `windows x86_64` |
| `X-Ondura-Main-Account` | `1` for the client's main (first) Ondura account, `0` for others; left out when the request doesn't know |
| `X-Ondura-Updates` | `allow` / `deny`: whether the person let this server manage updates; `ask` (not answered yet, or an admin ended the management), `store` (Microsoft Store app), `manual` (can't update itself) |

An answer may carry `X-Ondura-Update: <version>`: an admin asked this client
to update to that release. It is only sent to a client that says `allow`;
the client fetches the release from GitHub itself. `GET /api/v1/client/updates`
returns `{ "organization", "host", "agent": true }` for the client's one-time
question; `agent` says that the server knows the Ondura agent.

### The agent

Where the person agreed, a service of the operating system (the Ondura agent)
keeps a line of its own to the server. The client enrolls the computer with
the account's sign-in and hands the agent an id and a secret, which reach
nothing but the agent's WebSocket:

| Request | |
|---|---|
| `POST /api/v1/device/enroll` | → `{ "id", "secret" }`; needs `X-Ondura-Device` |
| `POST /api/v1/device/check` `{ "id" }` | → `{ "managed" }`: `false` after an admin removed the computer |
| `POST /api/v1/device/withdraw` `{ "id" }` | the person took it back |
| `GET /api/v1/agent/ws` | WebSocket with `Authorization: Bearer <id>.<secret>`; `410` with `X-Ondura-Agent: gone` when the computer isn't managed any more |

The messages are JSON. From the server: `{"type":"update","version":"1.2.3"}`
(empty: taken back), `{"type":"report"}` (send the data again) and
`{"type":"gone"}` (an admin removed the computer, or its account was deleted:
the agent forgets this server). While the account is only switched off, the line
is closed and refused with `403`; the agent tries again and is let in when the
account is back. From the agent: `{"type":"report","report":{…}}` with the
computer's data and `{"type":"state","state":…}` about an update, `waiting`
(an Ondura app is open and installs it), `loading`, `installing` or `failed`
with a `text`. Unknown types are ignored.

A refused sign-in is `401`, except when the password is right but the client
can't go on with it: `403` with `"appPassword": true` when the account signs
in to apps with app passwords only (two-step sign-in turned on or required
by a sign-in rule, or chosen by the account), and when the account has two-step sign-in
turned on: this API reaches everything the web app does, account security
included, so there the account password alone is not enough — the client then signs in through the
browser (below), which gives it an app password — and `403` with
`"network": true` when a sign-in rule doesn't allow the network.

## Mailbox endpoints

These mirror the web front end exactly (same request and response shapes):

| Method & path | Purpose |
| --- | --- |
| `GET /api/v1/me` | Account and folder list (with unread counts) |
| `GET /api/v1/messages?folder=<id>&limit=&offset=` | List messages in a folder |
| `GET /api/v1/message/<id>` | Full message (headers, body, flags) |
| `POST /api/v1/send` | Send a message |
| `POST /api/v1/draft` | Save a draft |
| `POST /api/v1/flag` | Set read/flagged state |
| `POST /api/v1/move` | Move a message to another folder |
| `POST /api/v1/delete` | Delete a message |
| `POST /api/v1/bulk` | Bulk mark/move/delete |
| `GET /api/v1/calendar?…`, `POST /api/v1/event[/delete|/respond]` | Calendar |
| `GET /api/v1/contacts`, `POST /api/v1/contact[/delete]` | Contacts |
| `GET /api/v1/tasks`, `POST /api/v1/task[/delete]` | Tasks |
| `GET /api/v1/notes`, `POST /api/v1/note[/delete]` | Notes |
| `POST /api/v1/folder[/rename|/delete|/read]` | Folders |
| `GET/POST /api/v1/settings`, `POST /api/v1/password` | Settings |
| `GET /api/v1/look` | The account's colours and accent colour (`theme`, `accent`, `look` = the organization's default); changed with `POST /api/v1/settings { theme?, accent? }` |
| `GET /api/v1/avatar/<id-or-email>` | Fetch a user's avatar image |
| `POST /api/v1/avatar` (raw image body, `Content-Type`) | Set the caller's avatar |
| `DELETE /api/v1/avatar` | Remove the caller's avatar |
| `GET /api/v1/bimi/<domain>` | BIMI logo of a sender domain (clean SVG Tiny PS), for messages whose flags have `SENDER_VERIFIED` (65536: DMARC passed under quarantine/reject); 404 without one |

`GET /api/v1/me` includes the caller's own numeric `id` and an `avatar` field
(the time the avatar was last set, or `null`), so the client can build avatar
URLs and cache-bust them. Avatars are PNG/JPEG/WebP/GIF up to 1 MiB.

On top, for a client that renders and composes messages itself:

| Method & path | Purpose |
| --- | --- |
| `GET /api/v1/message/<id>/raw` | Message source (RFC 5322, `message/rfc822`) |
| `GET /api/v1/message/<id>/attachment/<index>` | One attachment (binary) |
| `POST /api/v1/submit` | Send a message built by the client: `{ "mime": base64, "recipients": [..], "saveCopy": true }`. `recipients` is the envelope (include Bcc there; it is not in the message). The From address must be one the user may send as. A copy goes to Sent Items unless `saveCopy` is `false`. With `"sendAt"` (Unix seconds, more than half a minute ahead, at most a year) the server keeps the message and sends it then, also while the client is off (`{ "scheduled": id }`); `GET /api/v1/scheduled` lists such messages and `POST /api/v1/scheduled/cancel` `{ id }` files one back into Drafts. |
| `POST /api/v1/import` | File a message into a folder: `{ "folder": id, "mime": base64, "read", "flagged", "draft", "received": unix }` → `{ "id" }` (drafts, imports) |
| `POST /api/v1/categories` | `{ "id", "categories": [..] }` |
| `POST /api/v1/destroy` | `{ "id" }` — delete permanently (`/delete` moves to Deleted Items) |

## Everything else

Every other path under `/api/v1` is the web app's API (`/mail/api`, see
`webmail.md`, `cloud.md` and `collab.md`) with HTTP Basic instead of the
session cookie: files and libraries (`/api/v1/cloud/…`, including the binary
`/cloud/upload` and `/cloud/download/<id>`), sites, plans, notebooks, Ondura
Meet (`/api/v1/chats`, `/chat/…`, `/chat/file`, `/chat/wait`, presence
`/presence`), calls
(`/api/v1/call/…`), meetings (`/api/v1/meet/<token>/…`) and forms
(`/api/v1/forms`, `/forms/<id>/responses`, `/forms/<id>/csv`,
`/forms/<id>/file/<token>`; the client's Forms app keeps every form on the
server and people answer through the form's link). Mutating calls
need no `X-Ondura-Mail` header here; `X-Ondura-Client` serves the same purpose.
App passwords work like the account password, so accounts with two-step
sign-in use an app password. Some things a client signed in with one can't
do, or not alone:

- `POST /api/v1/security/app-password` takes the account password as
  `password` beside `name` (`403` without it or with a wrong one, counted
  like a failed sign-in). Listing and revoking app passwords stay as they
  are.
- `POST /api/v1/security/2fa/disable` takes `password` and `code`: a code
  from the authenticator app or a recovery code (`403` without it, with a
  wrong one or one used before, `429` after too many wrong ones).
- `POST /api/v1/passkeys/begin`, `/finish` and `/delete` answer `403`:
  passkeys are added and removed in the web app. Listing and renaming them
  work.

## Sign-in through the browser

Like Office's "sign in with your browser", so single sign-on and two-step
sign-in work without typing an app password into the app:

| Request | Meaning |
| --- | --- |
| `POST /api/v1/login/start` (no authentication) | `{ "path": "/app-login/<token>", "poll": "<token>" }`; the app opens `<server><path>` in the browser |
| `POST /api/v1/login/poll` `{ "poll": "<token>" }` | `404` while waiting; `{ "email", "appPassword" }` once the person allowed it (one time) |

The page confirms with the web session (*Allow*) or asks for e-mail,
password and code. It is good for 20 minutes, or until the server is
restarted. An account that must use
two-step sign-in and has not set it up, or whose second step is a passkey,
is asked to sign in to the web app first. The app gets an app password of its own, named
"Ondura (browser sign-in)" in the account's list of app passwords.

## App password of the device

`POST /api/v1/app-password` `{ "name": "Ondura (PC-NAME)" }`, signed in
with the account password, makes an app password for the device and answers
`{ "password", "name" }`; the client keeps that instead of the account
password, so it goes on working when the account password changes or failed
guesses by others lock password sign-ins. Signed in with an app password
already, the answer is `{ "password": null }` and nothing is made.

`POST /api/v1/app-password/revoke`, signed in with an app password, ends
that app password (`{ "revoked": true }`; `false` when the request came
with the account password). A client that signed in again and holds a new
app password calls it once with the old one, so the account's list doesn't
collect an entry per sign-in. Servers before this answer `404` or `405`.

## File sync (Ondura Drive)

Sync clients don't poll folder by folder:

| Request | Meaning |
| --- | --- |
| `GET /api/v1/cloud/tree?drive=<id>` | Every item of the drive the caller can see (`items`, each with `parent`; trashed ones left out), the drive's change number `seq` and a `mark`: whatever is changed later has a higher one (for `known` of `/cloud/delete`, see [cloud.md](cloud.md)) |
| `POST /api/v1/cloud/dates` | Gives files and folders their original date: `{ "drive", "items": [[id, contents, time], …] }`, see [cloud.md](cloud.md) |
| `GET /api/v1/cloud/digest/<item>` | The SHA-256 of a file's contents, see [cloud.md](cloud.md) |
| `GET /api/v1/cloud/wait?drives=1,2&known=1:<seq>,2:<seq>` | Waits up to 50 s until one of the drives changes, then answers `{ "seq": { "1": n, "2": n } }`. A number that differs from the known one means: fetch the tree again |

Every change to a drive item (upload, folder, rename, move, delete,
restore, version restore, WebDAV, office editing) raises the drive's number.
The numbers are kept in memory and start from a new base after a restart,
so clients sync once after it.

## Incremental sync

The mailbox uses a per-user monotonic change counter (*modseq*). The client
keeps the last modseq it has seen and asks for everything newer:

```
GET /api/v1/sync?since=<modseq>
```

```json
{
  "modseq": 412,
  "more": false,
  "reset": false,
  "changes": [
    { "type": "add",    "folder": 3, "item": { "id": 91, "kind": "mail", "subject": "…", "flags": 0, "received": 1764000000, "from": {…}, "preview": "…", "hasAttachments": false } },
    { "type": "update", "folder": 3, "item": { "id": 74, "flags": 1, … } },
    { "type": "delete", "id": 70, "modseq": 410 }
  ]
}
```

Feed items carry `id`, `folderId`, `kind`, `subject`, `from`, `to`, `cc`,
`received`, `flags` (bits: 1 read, 2 flagged, 4 answered, 8 forwarded, 16
draft, 32 complete), `categories`, `importance`, `messageId`, `preview`,
`hasAttachments` and, for PIM items, `data`. A moved item appears as an
`add` with its new folder (after a `delete` for the old one): the last entry
of an item is the one that counts.

One answer holds up to 5,000 changes and about 8 MB. With `"more": true` there
are others: ask again right away with the `modseq` of this answer.

`"reset": true` means that the client has been away for so long that the
server no longer knows everything that was deleted since (it keeps the newest
50,000 deletions of a mailbox), or that the server was set back to a backup.
Start over then, as with an empty mailbox, or deleted messages stay on the
device.

`GET /api/v1/sync?since=9223372036854775807` returns only the current modseq,
which a client takes before listing a folder for the first time.

Apply the changes, then store the returned `modseq` as the next `since`. Start
a fresh client at `since=0` to get the current state as a series of `add`s. PIM
items (calendar, contacts, tasks, notes) carry their payload in the item's
`data` field.

## Push

Open the WebSocket to be told when to sync, instead of polling:

```
wss://<host>/api/v1/ws        (Authorization + X-Ondura-Client on the upgrade)
```

The server sends a ping every minute; WebSocket libraries answer it by
themselves. `503` to the upgrade means that too many connections are open at
the moment: try again after the time in `Retry-After`.

Messages are small JSON notifications:

- `{"type":"sync"}` — do a full `/sync` (sent on connect and after the server
  falls behind).
- `{"type":"changed","folder":<id>}` — something changed; call `/sync` to fetch
  the delta.

The client never needs to send anything; it reacts to these by calling
`/api/v1/sync`.

The server closes the socket within a minute once the sign-in it was opened
with no longer stands (password changed, app password revoked, account turned
off). Connecting again then answers `401`.
