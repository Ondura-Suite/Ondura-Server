# Collaborative documents

Ondura Server can be a collaboration server, not only a mail server: several
people signed in with their accounts can edit the same document at the same
time. This is an optional feature — set `enabled = false` under `[collab]` to run
a mail-only server, in which case every endpoint below returns `404`.

Documents live inside the cloud storage (see `cloud.md`): each is an item in a
drive, created and opened from the **Files** area, not a separate list.

A document is text written in a small Markdown dialect (headings, bold, italic,
strikethrough, inline code, links, bullet and numbered lists, task lists, quotes,
code blocks and horizontal rules). The server stores the text as typed; the
formatting is applied when the document is previewed or exported. Whoever may
open the drive or library it is in opens the document there, with the role they
have; beyond that it can be shared two ways —
with other Ondura accounts (read-only or read-write), or by a share link that
anyone can open, signed in or as a guest, with the view or edit permission the
link carries. Editing is real-time over a WebSocket; the server reconciles
concurrent edits with Operational Transform, so no edit is lost and every
participant converges on the same text.

Its owner is whoever made it, as long as they may still change it where it is
kept; in a library the library's owners count as well. Someone who leaves a
library leaves their documents there: they no longer open, share or delete
them, and the links they made are for the library's owners to see and revoke.

In the webmail/desktop editor, the owner's **Share** dialog creates and copies
share links (view or edit), changes a link's permission or revokes it, and
invites accounts by e-mail. A link looks like `https://host/mail#link=<token>`;
opening it signs-in users straight into the document and lets guests edit it
without an account under a "Guest" identity. Guests also get a formatted view
(*Preview*; read-only links open in it), in which the document's pictures
load through the link (`/mail/api/image/<token>?link=<link>`, only for
pictures the document's current text shows, and only while the link is
valid).

The rules of the Admin Center for public links (*Settings → Public share
links*, see `cloud.md`) hold for these links too: turned off, none opens; with
view links only, none can be made that edits; a longest expiry is set on every
new link; and where links need a password none can be made, since links to
documents have none. A document in the recycle bin, or one labelled to stay
inside the organisation (also through a folder above it), doesn't open through
its links.

## Authentication

Every endpoint uses the account. Two ways:

- **HTTP Basic** (`Authorization: Basic …` with the e-mail address and
  password) — for native clients such as the Ondura Mail app.
- **Webmail session cookie** — used automatically by the browser webmail.

Mutating REST calls must also send the header `X-Ondura-Collab: 1` (a CSRF
guard; native clients using Basic auth can simply always send it).

## REST API

Base path `…/collab/api`. Bodies and responses are JSON.

Documents are created and listed through the cloud API (`cloud.md`): a document
is an item in a drive, made with `POST /mail/api/cloud/doc` and found by browsing
its drive. The endpoints here operate on an existing document by id.

| Method & path | Purpose |
| --- | --- |
| `GET /docs/{id}` | Full document: `name`, `revision`, `content`, `owned`, `canWrite`, `shares`, and for the owner `links` (`token`, `canWrite`, `expires`). |
| `POST /docs/{id}/rename` | Owner only. Body `{ "name": "…" }`. |
| `DELETE /docs/{id}` | Owner only. |
| `POST /docs/{id}/share` | Owner only. Body `{ "email": "…", "canWrite": true }`. |
| `POST /docs/{id}/unshare` | Owner only. Body `{ "email": "…" }`. |
| `POST /docs/{id}/link` | Owner only. Create a share link. Body `{ "canWrite": true }`. Returns `{ "token": "…" }`. |
| `POST /docs/{id}/link/update` | Owner only. Change a link's permission. Body `{ "token": "…", "canWrite": false }`. |
| `POST /docs/{id}/link/revoke` | Owner only. Body `{ "token": "…" }`. |
| `GET /link/{token}` | **Public, no auth.** Resolve a share link to `{ "docId": N, "title": "…", "canWrite": … }`. |
| `GET /docs/{id}/ops?since=R` | Operations committed after revision `R` (for reconnect/catch-up), oldest first and at most 1,000 at a time: ask again with the last revision until none come. |
| `GET /docs/{id}/history` | The versions, newest first: each entry stands for what one person changed within ten minutes and has the last `rev` of it, editor `email`/`name`, `ts`, and `added`/`removed` unit counts. At most 200: the newest 100 as they are, and of those before some from all of the time since the beginning. |
| `GET /docs/{id}/at/{rev}` | The document content as it stood at revision `rev` (replayed from the log). Works for every entry of the history, and for any other revision as long as it is [kept](#limits). |
| `GET /docs/{id}/comments` | All comments, oldest first: `id`, `parentId` (replies), `author`, `email`, `start`/`end` (anchored range), `quote`, `body`, `created`, `resolved`. |
| `POST /docs/{id}/comments` | Add a comment or reply. Body `{ "body": "…", "start": N, "end": M, "parent": null }`. Returns `{ "id": N, "noAccess": ["…"] }`. Needs read access. |
| `POST /docs/{id}/comments/{cid}/resolve` | Body `{ "resolved": true }`. The comment's author or anyone who can edit. |
| `DELETE /docs/{id}/comments/{cid}` | The comment's author or anyone who can edit; replies go with it. |
| `GET /docs/{id}/export?format=md\|txt\|html\|docx` | Download the document. `html` is a standalone page, `docx` a Word document; both carry the formatting. |
| `POST /render` | Body `{ "text": "…" }`. Returns `{ "html": "…" }`, the preview rendering. Signed-in users, or a guest passing `?link={token}` with a valid share link (picture addresses then carry `?link=` too). |

### Comments

A comment is anchored to a range of the text (`start`/`end`, UTF-16 offsets,
like operations). As the document is edited, the server moves every anchor
along with the text it was attached to, so a comment stays on its passage; if
the passage is deleted entirely, the anchor collapses to where it stood.
Replies reference their parent with `parent` and are not anchored themselves.

A comment body may mention accounts as `@user@example.com`. Each mentioned
account that can open the document gets a notice in the web app (see
`webmail.md`) and, if it has a mailbox, an e-mail with the comment and a link
to the document. Mentioned accounts without access are not notified; their
addresses come back in `noAccess`, so the client can offer to share the
document with them.

The preview HTML escapes all text and only produces links with `http`, `https`
or `mailto` targets.

## Real-time editing (WebSocket)

Connect to `…/collab/ws?doc={id}` (use `wss://` behind TLS). The same account
authentication applies. A guest connects with `…/collab/ws?link={token}` and no
credentials; the link's permission decides whether they may edit. The connection
speaks JSON text frames.

Access holds only as long as it is there. Whoever is taken off the document,
its library or folder, whose link is revoked or whose account is locked is
disconnected at once: nothing more is taken from them or shown to them, and who
may only read from now on can't change anything any more. A link or a session
that runs out, and what the command line changes, shows within half a minute.

An **operation** is the compact array form: a positive number *retains* that
many UTF-16 units, a negative number *deletes* that many, and a string is
*inserted*. Example: `[5, " world", -3]` keeps 5 units, inserts `" world"`,
deletes 3. Positions are UTF-16 code units, matching JavaScript string offsets.

**Server → client**

- `{"type":"init","rev":R,"content":"…","write":bool,"name":…,"color":…}` — sent
  once on connect: the current revision and full text.
- `{"type":"ack","rev":R,"op":[…]}` — your submitted operation was committed as
  revision `R`; `op` is the (possibly transformed) operation that was actually
  applied. Advance your base revision to `R`.
- `{"type":"op","rev":R,"op":[…],"by":"name"}` — another participant's operation,
  now committed at revision `R`. Apply it (transforming it against any of your
  own not-yet-acknowledged operations).
- `{"type":"presence","users":[{"name","color"}]}` — who is in the document.
- `{"type":"cursor","by":id,"name","color","pos","anchor"}` — another
  participant's caret (optional to display).
- `{"type":"comments"}` — the comments changed (added, resolved or deleted);
  fetch them again.
- `{"type":"error","message":"…","rev":R}` — a rejected operation; `rev` is the
  current server revision. A `reset` follows, since the client's text has a
  change in it that the document doesn't have.
- `{"type":"reset"}` — the client's text can no longer be brought up to date
  message by message: it fell too far behind, or a change of its own was
  rejected. Load the document again (connect anew) before editing further.

**Client → server**

- `{"type":"op","rev":R,"op":[…]}` — submit an operation made against the
  revision `R` you last knew. The server transforms it over anything committed
  since and replies with `ack`.
- `{"type":"cursor","pos":N,"anchor":M}` — report your caret (broadcast to
  others). The webmail shows each remote caret as a coloured marker with the
  participant's name.

### Limits

A guest with a link that allows editing can do all of this too, so a document
takes only so much of the server:

- A message may have 1 MiB, a document 2,000,000 units and 5,000 comments. An
  operation has at most 10,000 parts and is made against one of the last 500
  revisions; otherwise it is rejected.
- Changes of one document are made one after the other. After one that took
  long (each stores the whole text) the next waits for twice that time.
- 300 people can be in a document at once, and an account can have 100 open
  (guests: 100 from one address). Beyond that the connection is answered
  `503`; try again after the time in `Retry-After`.
- What waits for a client that doesn't fetch it is dropped beyond 4 MB or 1,024
  messages, and a `reset` takes its place.
- Of a caret's places only the last within 30 ms is passed on, and none longer
  than 4,096 characters. A comment can mention 200 people.
- The server sends a ping every minute (browsers answer it by themselves) and
  closes the connection when a message isn't fetched within a minute, large
  ones within a little more.
- The log of changes keeps at least the last 32 MB of a document, each change
  counted with 100 bytes more. Whatever is older is cut off when twice that
  has come together. The texts that the history shows of that time are kept
  instead, up to 200 or about 64 MB. When there are more, those go that are
  close to others in time, large ones first; the first stays. So nobody can
  push out what was there before by changing much, only their own versions.
  (An opened Office or text file keeps none: files have versions of their
  own.)

### Client algorithm

The standard OT client keeps three states — *synchronised*, *awaiting ack*, and
*awaiting ack with a buffer* — and transforms incoming operations against its
own pending and buffered operations. The browser webmail implements exactly this
(`crates/server/src/webmail/index.html`, the collab section) and is a working
reference. The server-side transform is in
`crates/server/src/collab/` (`ot.rs` and `docstore::apply_op`).

## Discovery

The identity document at `/.well-known/ondura-server` reports whether collab is
enabled and its endpoints:

```json
{
  "features": { "collab": true, "webmail": true, "adminCenter": true },
  "endpoints": {
    "collab": "https://mail.example.com/collab",
    "collabWebsocket": "wss://mail.example.com/collab/ws"
  }
}
```
