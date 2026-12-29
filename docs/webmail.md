# Webmail

Ondura Server includes browser webmail at `/mail`, so a mailbox can be used
without setting up a mail program. It offers mail, calendar and contacts and
uses the same storage as ActiveSync and EWS — anything changed in webmail shows
up in connected clients and vice versa.

Signing in lands on a **home dashboard** with a tile for each app, and each app
has its own URL:

| App | URL | Contents |
| --- | --- | --- |
| Mail | `/mail` | Mail, calendar and contacts, switched from the app's own left navigation. Present only for accounts with a mailbox. |
| Files | `/files` | The personal drive, with a Recent list, previews, share links and version history. |
| Sites | `/sites`, `/sites/<id>`, `/sites/<id>/<folder>` (before 1.0.112 `/sharepoint…`, still accepted) | Shared libraries with members, folder permissions, check-out, columns and guest links; each library and folder has its own link, so it can be shared or bookmarked. |
| Tasks | `/tasks` | Tasks (My Day, board) and plans (boards with schedule and timeline). |
| Notes | `/notes` | Notebooks with sections, drawings and attachments; shared notebooks. |
| Meet | `/meet` | Chats, site channels, calls and meetings (Ondura Meet). |
| Forms | `/forms`, `/forms/<id>`, `/forms/f/<link>` | Forms and surveys: made here, answered through a link, answers summarised and exported. |
| Bookings | `/bookings`, `/book/<link>`, `/book/c/<link>` | Booking pages: others pick a free time in your calendar and book it (accounts with a mailbox). |
| Archive | `/dms`, `/dms?doc=<id>`, `/dms?archive=<owner>` | Document archive (DMS): documents with correspondent, type, tags and date, assigned by rules or learned from what you filed; shareable as a whole or one by one. |
| Home | `/` | The dashboard: the apps, and below them the files and documents used last (as on the start page of the Ondura apps). |

Word, Excel, PowerPoint and PDF files open in the browser editors from Files
and Sites (see [Cloud storage](cloud.md)).

Each app is its own space with its own left navigation. Switch apps from the
home tiles or the app launcher (the grid button, top left); the Ondura logo
returns to the dashboard. Below the tiles, *Recently used* lists the eight
files and documents worked on last, in My Files and the libraries; a click
opens them in their editor. Admins also get an **Admin Center** tile linking to
`/admin`. The Compose button and mail search appear only inside the Mail app.

An account does not have to be a mailbox (see `admin.md`). An account without a
mailbox signs in and uses Files, Sites, Tasks and Notes as usual, but the
Mail, Calendar and Contacts app is not shown.

![Home](screenshots/home.png)

![Webmail](screenshots/webmail.png)

![Calendar](screenshots/calendar.png)

![Tasks](screenshots/tasks.png)

![Meet](screenshots/meet.png)

## My account

The gear in the top bar, *Edit profile* in the account menu and
`/#settings` (the Admin Center links there) open **My account**, a page of
its own with one section per topic, each saved on its own:

| Section | Contents |
| --- | --- |
| Profile | Display name, title, department, office, phones (directory); the picture is changed by clicking it |
| Appearance | Theme, accent colour, language (apply at once) |
| Mail | Signatures per address, read receipts, undo send, Focused/Other, safe and blocked senders |
| Out of office | Automatic replies inside and outside the organization |
| Notifications | Push notifications on this device, the weekly site digest |
| Security | Change password (own form; optionally signs out everywhere else), two-step sign-in, passkeys |
| Devices and sign-ins | Browsers signed in to the web app or Admin Center (browser, system, address, last use; sign out one or all others), phones and tablets syncing with ActiveSync (remove), app passwords |
| Apps and connections | CalDAV/CardDAV addresses, files over WebDAV and in the Nextcloud apps (switch and addresses), S/MIME |
| Storage | What mail and files use |

Sessions keep where they were started (`kind`, User-Agent, address) and
when they were last used (moved on with the session, at most hourly).
`GET /security/sessions` lists them with the account's devices;
`POST /security/session/end { id }`, `POST /security/sessions/end-others` and
`POST /security/device/remove { deviceId }` end or forget them. A session's
`id` is the start of its token's SHA-256, never the token itself.

## Installing the apps

Every app – Mail (with calendar and contacts), Files, Sites, Tasks, Notes,
Meet, Forms, Bookings, the hub with all of them and the Admin Center – can be
installed as an app of its own (a progressive web app), with its own icon
and window and without the browser's address bar:

- **iPhone and iPad (Safari):** open the app, tap *Share* and then *Add to
  Home Screen*. Notifications work in the installed app (iOS 16.4 or later;
  turn them on in the settings there).
- **Android (Chrome, Edge, Samsung Internet):** menu → *Install app* (or *Add
  to Home screen*). A long press on the hub's icon offers the other apps.
- **Windows, macOS, Linux (Chrome, Edge):** the install icon in the address
  bar, or menu → *Install*.

The page links the manifest of the app it shows – already as served, since
Safari takes the name and icon from the page as it loaded –
(`/mail/pwa/<app>.webmanifest`, the Admin Center's at
`/admin/pwa/admin.webmanifest`; `?l=` the language of the names), with the
home screen icons beside it; the name is "<brand> <app>" ("Ondura Mail") in
the language chosen in the apps, else the browser's (icons rendered from the app logos by
`scripts/pwa-icons.js`). On an app's own host name the manifest's start is
`/` there. The installed app shows the whole site, so signing in and the links
between apps stay in its window. Installed apps on iPhone and iPad keep their
own sign-in, apart from Safari's. The service worker (`/mail/sw.js`, scope
`/`) caches nothing; without a connection it shows a page that loads the app
again once the connection is back.

## Signing in

Open `https://<your host name>/mail` and sign in with any enabled Ondura
account: its user name (`name@domain`, like a UPN) and password, the same as
for a mail client when the account has a mailbox. The root URL `/` redirects here. Room and shared mailboxes cannot sign
in interactively.

When the administrator has set up single sign-on (OpenID Connect or SAML 2.0, each with a button of its own), the
sign-in page also offers *Sign in with …*: the browser goes to the sign-in
provider and comes back signed in, provided the provider vouches for a
verified e-mail address that belongs to an account here (aliases count; no
accounts are created). Two-step sign-in is then the provider's job; the
account's own code isn't asked. A failed attempt returns to the sign-in page
with the reason (cancelled, no such account, provider unreachable). The
server uses the authorization code flow with PKCE, `state` bound to the
browser by a short-lived cookie and a `nonce`, and checks the ID token itself
(signature RS256/384/512 or ES256/384 against the provider's JWKS, issuer,
audience, expiry, nonce). Sign-ins are recorded as `webmail.login.sso`.
Endpoints (no sign-in): `GET /mail/api/oidc` (`enabled`, `label`), `GET
/mail/api/oidc/start`, `GET /mail/api/oidc/callback`.

With a passkey added in *Settings → Passkeys* (Windows Hello, Touch ID,
Android, a security key), *Sign in with a passkey* signs in without address
and password; the device checks fingerprint, face or PIN, so no two-step code
is asked. The button shows where the browser supports passkeys and the page
was opened by a host name (see the Admin Center guide). Endpoints: `GET
/mail/api/passkeys`, `POST …/passkeys/begin` (`{ "password" }`, returns the
creation options), `POST …/passkeys/finish` (`{ "name", "clientData",
"attestation" }`, base64url), `POST …/passkeys/rename` (`{ "id", "name" }`),
`POST …/passkeys/delete` (`{ "id" }`); without sign-in `POST
/mail/api/passkey/begin` and `POST /mail/api/passkey/finish` (`{ "id",
"clientData", "authData", "signature", "userHandle"? }`).

The interface language is picked with the globe icon (also on the sign-in
page and under *Settings → Appearance*); it starts in the browser's language
when there is a translation for it. Available: English, German, French,
Spanish, Italian, Dutch, Portuguese (Portugal), Polish, Czech, Russian,
Ukrainian, Turkish, Swedish, Danish, Norwegian (Bokmål) and Finnish. English
and German are part
of the page; the other languages are fetched as a language pack
(`/mail/i18n/<code>.json`, `/admin/i18n/<code>.json`, kept in
`crates/server/src/i18n/`), and a text a pack lacks shows in English. Built-in
templates (e.g. plan and list templates) and texts the server writes itself
come in English for languages other than English and German. Dates and numbers follow the language's conventions. The choice is
kept with the account (`language` in `POST /settings`) and applies after
sign-in on every device and host; a language only detected from the browser is
stored while the account has none, so it never replaces a chosen one.

The web app shows the organization's default look (set in the Admin Center
under *Settings → Branding*; without one: as the system, Blue) until *Settings
→ Appearance* says otherwise: *As the system*, *Light* or *Dark*, and an
**accent colour**: Blue, Teal, Violet, Green, Orange or Graphite. *Organization
default* goes back to following the default. Both are kept with the account
(`theme`: `""` = the default, `system`, `light`, `dark`; `accent`: `""` = the
default, `blue`, `teal`, `violet`, `green`, `orange`, `graphite` in `POST
/settings`; `look` in `/settings` and the session says what the default is)
and apply on every device after sign-in. They are also the look of the
Ondura desktop apps signed in to the account: the web app asks `GET /look`
when it comes back to the front and every minute while it is shown, and
follows a change made in the desktop apps (which do the same and send their
own changes with `POST /settings`). The Admin Center has the light/dark buttons and the language
in its account menu and uses the same choices as the web app in the same
browser.

Language, theme and accent colour are also kept in cookies (`ondura_lang`,
`ondura_theme`, `ondura_accent`) on the widest domain the browser accepts, so
every Ondura host under one domain (`mail.`, `admin.`, the bare name, …) opens
in the same look and language, already on the sign-in page. On `localhost` or an
IP address they stay with that host.

The icons are one line set (24 px grid, 1.5 px stroke) in
`webmail/icons.js`, which the server puts into the web app and the Admin
Center.

Menus, dialogs, panels and pages open and close with a short movement, and
lists show what came, what went and what changed places. Whoever has told
their system to do without (*Reduce motion*, on Windows *Animation effects*)
gets none of it.

## What it does

**Mail** — folders with unread counts, message list with search across all mail
folders, reading pane, compose with attachments and signature, reply, reply all
and forward, Bcc, flag, mark read/unread, archive, move between folders, print,
and delete (to Deleted Items, then permanently). The reading pane carries a full
command bar and every message row has a right-click context menu with the same
actions. Inside a message's text the browser's own menu only opens on links,
pictures and selected text. Select several messages at once to categorize, flag, archive, move,
delete or mark them read/unread in one go, and empty Deleted Items or mark a
whole folder read. Drag messages onto a folder in the folder list to move them
there: a message, all selected messages (when the dragged one is selected) or
a whole conversation (its header row in conversation view); the folder lights
up while you hover over it, and moving into Junk Email trains the spam filter
like the Junk button does. Create your own folders; their three dots (or a
right-click) open a menu to rename or delete them and to mark them read.
HTML messages are
shown in a sandboxed frame so message content cannot run scripts; printing
uses a sandboxed frame too, without remote content. Drafts and templates
reopen in the composer with script, frames, forms and event handlers removed,
and are kept up to date automatically while you write. A filter
bar above the list narrows it to Unread, Flagged or messages with attachments,
and a select-all box picks every message currently shown. A conversation-view
toggle in the list header groups a folder's messages into conversations by the
Message-ID / In-Reply-To / References chain (with a shared-subject fallback),
newest first, that expand and collapse; the choice is remembered. ActiveSync
derives its conversation id from the same thread root, so phones group the same
conversations.

**Attach from Files** — **From Files** in the composer opens a picker over
your personal drive and the libraries you belong to. Ticked files are either
attached as a copy (files only, up to 25 MB together) or added to the message
as view links (files and documents), the same links **Share** creates in Files.

**Shared mailboxes** — mailboxes you have full access to (shared mailboxes
such as info@, or a colleague's) are listed under *Mailboxes* at the top of
the folder list. Picking one shows its folders and messages; reading, replying,
moving, deleting, flagging and categorising then happen in that mailbox, and
the composer sends from its address (its sent copy lands in its Sent Items).
Sending needs the *send-as* or the *send-on-behalf* permission as well;
with only send-on-behalf the message goes out from you on behalf of the
mailbox (the composer says so), and without either the composer says that
sending isn't possible. Messages sent on behalf of someone show "X on behalf
of Y" in the reading pane. Only the mailbox's own addresses can be used
there (and those you may use anyway), not those its owner may send as.
Calendar, contacts and settings stay your own. Sending, deleting and moving
there are recorded in the audit log under your name. Technically, mail calls
carry `X-Ondura-Mailbox: <account id>` (attachment links `?mailbox=<id>`);
`GET /mail/api/me` lists the mailboxes under `mailboxes` (with `sendAs` and
the inbox's unread count).

**Export and import a mailbox** — under *Settings → Mail → Export and import
mailbox* (kept out of the folder list on purpose), *Export mailbox* downloads
your mailbox or, picked there, a shared one you have full access to as a ZIP
archive: one folder per mail folder, sub-folders nested, every message as its
original `.eml` file dated with its arrival time, and `ondura-mailbox.json`
with the arrival times, flags (read, flagged, answered, forwarded, draft,
complete), categories and folder roles. The archive is streamed, so large
mailboxes need no memory or temporary space on the server (ZIP64 past 4 GB or
65 535 entries). Other programs open the `.eml` files, or import the unpacked
folder tree (Thunderbird with ImportExportTools NG, Apple Mail, Outlook by
drag and drop).

*Import into mailbox* takes such an archive into the mailbox picked there
(sign in as another account to import into that one): folders are created where missing,
Inbox/Sent Items/… go to the mailbox's own system folders by their role, and
dates, flags and categories come back as they were. It also takes `.mbox`
files (Thunderbird, Apple Mail, Google Takeout and others; folder named after
the file, flags from `Status`/`X-Status`/`X-Mozilla-Status`, arrival time from
the `From ` line), ZIP files of `.mbox` or `.eml` files (folder names such as
*Sent* or *Trash* map to the system folders) and single `.eml` files (into the
open folder); without a recorded arrival time a message gets the time in its
`Date:` header. The browser reads the files and sends them in batches
(`POST /mail/api/mailbox/import`: `{ folder: [names], roles, folderId,
messages: [{ mime (base64), received, flags, categories }] }`), so no request
comes near the upload limit. Messages whose Message-ID is already in the
target folder are skipped, so an import that was stopped can simply be run
again. Every message is virus-checked like delivered mail. Export and import
are recorded in the audit log (`mailbox.export`, `mailbox.import`; in a shared
mailbox also `delegate.mailbox.*` under your name).

**Focused Inbox** — with *Settings → Focused / Other* turned on, the inbox has
two tabs: **Focused** and **Other** (with Other's unread count). Every message
is sorted when it arrives: a sender rule of yours decides first; mail from the
organization's domains and from your contacts is Focused; newsletters, mailing
lists, automatic messages and no-reply senders are Other; everything else is
Focused. **Move to Other / Move to Focused** (reading pane or selection bar)
moves a message once, or always for its sender — which also moves that
sender's other inbox messages. Sender rules are listed in Settings and can be
removed. Mail is sorted whether or not the split is shown, so turning it on
later works right away. Endpoints: `GET /mail/api/messages?folder=&view=focused|other`
(the reply carries `otherUnread`), `POST /mail/api/focused/move` (`{ "ids",
"other", "always" }`), `GET /mail/api/focused/senders`, `POST
/mail/api/focused/sender` (`{ "sender", "focused": true | false | null }`).
Mail apps that speak EWS see the same sorting: `item:InferenceClassification`
(`Focused` / `Other`, sent only when a client asks for it by name) can be
read, used in FindItem restrictions and sort orders, and set with UpdateItem
(moves the message once, like *Move to Other*).

**Quick Steps** — named lists of actions run with one click from the reading
pane, the selection bar or the message's context menu: mark read or unread,
flag or unflag, categorize, move to a folder, archive, delete, and open a
reply, reply all or forward (optionally to a fixed address; only for a single
message). Create and edit them under **Quick Steps → Manage Quick Steps**; at
most 20, with up to ten actions each. Endpoints: `GET /mail/api/quick-steps`,
`POST /mail/api/quick-step` (`{ "id"?, "name", "actions": [{ "type": "markRead"
| "markUnread" | "flag" | "unflag" | "categorize" (+ "category") | "move" (+
"folder") | "archive" | "delete" | "reply" | "replyAll" | "forward" (+ "to")
}] }`), `POST /mail/api/quick-step/delete`.

**Send later** — the composer's **Send later** button sends the message at a
chosen time (later today, tomorrow morning, Monday morning, or any time up to a
year ahead). Waiting messages are listed under **Scheduled** in the folder list;
editing one stops it and opens it as a draft. The server sends them when due,
even with the browser closed; a message that can't be sent goes back to Drafts
with its files, and a notice says why. If the server stops in the middle of
sending one, nobody knows whether it went out: it isn't sent again but is put
into Drafts half an hour later, with the notice to look into *Sent Items*
first. Endpoints: `POST /mail/api/send` with `"sendAt"`, `GET
/mail/api/scheduled`, `POST /mail/api/scheduled/cancel`.

**Mail merge** — *Mail merge* in a new message sends every address in *To*
its own copy (contact groups can be used; Cc and Bcc are not available).
Placeholders such as `{{Vorname}}`/`{{First name}}`, `{{Nachname}}`/`{{Last
name}}`, `{{Name}}`, `{{Firma}}`/`{{Company}}`, `{{Position}}` and
`{{E-Mail}}` are filled from the recipient's contact, otherwise from the
directory, otherwise from the name typed in *To*; in the formatted message the
values are escaped. *Preview* shows the message for the first recipient, *Test
to me* sends that message to yourself. The messages go through the
scheduled-mail queue two seconds apart (with *Send later*, starting then) and
show under *Scheduled* until they are out; at most 500 recipients, and at most
2 GB for all messages together, attachments included. Either all of them are
put into the queue or none. Endpoint: `POST /mail/api/merge` (the fields of
`/send` plus `preview` or `test`).

**Undo send** — with *Undo send* set in Settings (5, 10 or 30 seconds), a sent
message is held on the server for that long and a "Sending… Undo" notice
appears; **Undo** turns it back into an open draft. The hold is a scheduled
message (`POST /mail/api/send` with `"hold": <seconds>`, at most 30), so a
server restart during the hold still sends it.

**Recall** — **Recall** in the reading pane of a message in *Sent Items*
takes it back from every mailbox on this server where it is still unread
(also copies that reached people through a distribution list, and Bcc
recipients); copies that were already read stay. Mail that went to other
servers can't be recalled. A panel and a report in your inbox list each
recipient as removed, already read or on another server, and *Edit and send
again* opens the message as a new draft. Only messages sent from one of your
own or send-as addresses can be recalled; copies under a hold are kept for
compliance. Endpoint: `POST /mail/api/message/recall` (`{ "id" }` →
`{ "results": [{ "email", "name", "status": "removed"|"read"|"outside" }] }`);
audited as `mail.recall`.

**Read receipts** — *Read receipt* in the composer asks for one
(`Disposition-Notification-To` with the sending address; `"readReceipt": true`
in `POST /mail/api/send`). A message that asks for one shows a bar with *Send
receipt* and *Don't send*; Settings → *Read receipt requests* can instead
always send one (only when it goes back to the sender) or never. A receipt
is a standard `multipart/report` (RFC 8098, `displayed`) and works with other
mail programs both ways; every request is answered at most once (table
`mdn_answered`). Receipts that come back are recorded on the sent message and
listed above it with who and when (table `mail_receipts`, at most 5,000 per
message). Endpoint: `POST /mail/api/message/receipt` (`{ "id", "send":
true|false }`); `receipt` in `GET /mail/api/message/<id>` holds the request
(`asked`, `toSender`, `mode`) or the `receipts`.

**S/MIME** — Settings → *S/MIME* imports your certificate with its private
key, as a PKCS#12 file (`.p12`/`.pfx`, protected with AES/PBKDF2 or the older
3DES scheme; the RC2 scheme of old exports is refused with a hint) or as PEM
with an unencrypted key. RSA keys and EC keys on P-256 or P-384 are supported
(EC keys sign with ECDSA, SHA-384 on P-384, and receive mail by key
agreement); the certificate must be
for one of your addresses and not expired, and up to 10 can be kept (renewals
included); each can be downloaded as a `.cer` file to hand to others.

- **Sending:** the composer shows **Sign** and **Encrypt** when the From address
  has a certificate; *Sign new messages* and *Encrypt new messages* in Settings
  turn them on by default. Signing creates a `multipart/signed` message with a
  detached SHA-256 signature, the certificate and the sender's capabilities.
  Encryption uses AES-256-CBC for every recipient and the sender (so Sent Items
  stays readable). An encrypted message lists the certificates it can be
  opened with, so hidden (Bcc) recipients aren't in the one the others get:
  each of them gets a copy of their own (RFC 9787, 9.4.1), all copies of a
  message together at most 500 MB. The rules for outgoing mail and the virus
  scanner see the message before it is encrypted. A recipient on this server
  uses the certificate they
  imported. For others one from correctly signed mail of theirs is used: the
  newest from a trusted issuer, otherwise the first one seen that is still
  valid (to take a newer one, remove the old one in Settings). If a recipient
  has none, the composer asks whether to send unencrypted. A reply to an
  encrypted message, and forwarding one, starts with **Encrypt** on, as it
  quotes what was encrypted.
- **Reading:** signed and encrypted messages (multipart/signed, opaque signed
  and enveloped data with AES or 3DES) are opened when shown, with a line above
  the message: *Encrypted*, *Signed by …* (green when the issuer is trusted,
  grey when nothing says who issues certificates here, see below), with a
  doubt such as a certificate for another address or one that wasn't valid
  when signing (amber), or *Signature not valid* (red). That includes
  signatures over a SHA-1 or MD5 hash, as very old programs make them: they
  can be forged. Clicking it shows signer, issuer,
  validity, signing time, fingerprint and trust. When the administrator has
  added trusted root certificates (Admin Center → *S/MIME trust*), a signature
  shows as *verified* if the signer's certificate leads to one of them —
  directly or through intermediate certificates that came with the message —
  and every certificate on the way was valid at signing time, is meant for
  e-mail (no extended key usage, or e-mail protection) and isn't signed with
  SHA-1. The intermediates have to be CA certificates that may issue others
  (basic constraints with the path length, key usage) and vouch for the
  signer's addresses and name (name constraints); a certificate with a
  critical rule the server doesn't know doesn't count. Otherwise it shows
  *issuer not trusted* in amber. Without trusted roots nothing is checked: a
  valid signature then proves the message is unchanged and was made with that
  certificate, not who owns it, so the line stays grey and says *issuer not
  checked* or *self-made certificate*. Of the signed part only the headers about its
  content are used; a second From or Subject in it is left out.
- **Certificates of others** from valid signatures whose address matches the
  sender are remembered per account (Settings, where they can be removed).
  Anybody can make a certificate that names somebody else, so one without a
  trusted issuer is kept for the sender's address alone, doesn't take the
  place of one that is still valid, and isn't kept at all from mail in Junk
  or mail that failed the DMARC check. One that turns out to be revoked is
  removed.
- **Revocation**: with trusted roots set up, the signer's certificate and
  its intermediates are checked against the revocation lists (CRLs) their
  certificates name (http/https addresses on the internet). A list is fetched
  the first time a message needs it, kept up to date by the server (again
  when it runs out or after a day; a failed fetch is retried after 15
  minutes) and dropped after 60 days without use. A list counts only when the
  issuer signed it, it is current and it is the one for this certificate: a
  list that says it is published at another address, for certification
  authorities only, or only about changes or some reasons, answers nothing.
  The details show *not revoked*,
  *revoked on …* (the message no longer counts as verified and the status
  line turns red), *not checked yet* (the list is still loading or out of
  date) or that the certificate names neither a list nor a responder. A
  certificate that names no list but an OCSP responder (authority
  information access) is checked there instead: the server asks with an HTTP
  GET request (SHA-1 certificate ID, no nonce, so answers can be cached),
  fetched, refreshed and dropped like lists (answers without a next update
  count for a day). An answer counts only when it is current and signed by
  the issuer or by a responder certificate the issuer gave the OCSPSigning
  purpose; *unknown* decides nothing. The Admin Center lists the stored
  lists and OCSP answers under *S/MIME trust*.
- **Keys** are stored sealed with the server key `<data_dir>/smime.key`
  (AES-256-GCM, bound to the account). Keys are only used in your own mailbox:
  people with full access to it see encrypted messages as closed.
- Mail apps (Outlook, Thunderbird, phones) do S/MIME themselves; the server
  keeps their messages unchanged.
- Encrypted messages can use AES-CBC, 3DES or AES-GCM (`AuthEnvelopedData`,
  as sent by newer Outlook versions); the tag is checked before anything is
  shown. Signatures advertise AES-256-GCM first, so senders that support it
  pick it. Sending encrypts with AES-256-CBC, which every client reads.
- EC certificates (own and others') work for encryption: messages to them use
  key agreement (ECDH with an ephemeral key, the X9.63 KDF with SHA-256 and
  AES-256 key wrap, RFC 5753); messages from other programs are read with the
  SHA-1, SHA-256, SHA-384 or SHA-512 KDF and AES key wrap. The ECDH
  arithmetic is our own (constant-time ladder, peer points checked to lie on
  the curve), tested against `ring` and OpenSSL. One message can go to RSA
  and EC recipients together.
- **Shared mailboxes** have their own certificate, imported by an
  administrator (Admin Center → the mailbox → *Signature*, section S/MIME).
  People with full access read the mailbox's encrypted mail with it in the
  web app; people who send as the mailbox (from it, or as its address from
  their own mailbox) sign with it, and its certificate is added when they
  encrypt, so the shared Sent Items stay readable. Personal keys are still
  never used in another person's mailbox: a message sent from there with
  `sign` is refused.

Endpoints: `GET /mail/api/smime`, `POST /mail/api/smime/import` (`{ "data":
<base64 of the file>, "password" }`), `POST /mail/api/smime/delete`, `POST
/mail/api/smime/forget` (`{ "email", "fingerprint" }`), `POST
/mail/api/smime/settings` (`{ "signDefault"?, "encryptDefault"? }`), `POST
/mail/api/smime/check` (`{ "addresses": [...] }` → `missing`), `GET
/mail/api/smime/cert/<id>` (PEM); `/send` takes `"sign"` and `"encrypt"`, and
`GET /mail/api/message/<id>` returns `smime` (`encrypted`, `signed`, `valid`,
`signer` with `trusted`, `problem`, `rootsChecked`).

**Signatures** — Settings has a formatted signature editor (bold, italic,
underline, colour, links, pictures). Each sending address can have its own
signature; for a shared mailbox's address without one of your own, the
shared mailbox's signature is used, and otherwise your default. The shared
mailbox's signature is set in the Admin Center or, by anyone who may send as or
on behalf of the mailbox, in Settings (the mailbox appears in the address list
under *Shared mailboxes*). The composer inserts the
signature for the selected From address, above the quoted text in replies and
forwards, and swaps it when the From address changes; *Only add the signature
to new messages* leaves it out of replies and forwards. Signature HTML is
cleaned on the server (a fixed set of formatting tags; links only to `http`,
`https`, `mailto` and `tel`; pictures only from the picture store, `https:` or
inline data). Pictures from the picture store are sent as inline parts of the
message, so recipients see them without access to the server. Endpoint: `POST
/mail/api/signature` (`{ "address", "html" }`, `""` for the default, empty
`html` removes it); `GET /mail/api/me` returns `signatures`,
`mailboxSignatures` (by address), `undoSend` and `signatureNewOnly`; `GET
/mail/api/mailbox-signatures` and `POST /mail/api/mailbox-signature` (`{ "id",
"html" }`) read and change the shared mailboxes' signatures. An account can
have 100 of them, one for each address and use.

**E-mail to task** — **Task** in the reading pane (or the message's context
menu) opens a new task with the subject, the sender and the start of the text,
due tomorrow; the message is flagged, and the task links back to it.

**Snooze** — **Snooze** in the reading pane (or the context menu) moves a
message to the *Snoozed* folder until a chosen time; then it returns to its
folder, unread. In the Snoozed folder the message shows when it comes back and
can be brought back at once. Endpoints: `POST /mail/api/snooze` (`{ "id",
"until" }`), `POST /mail/api/unsnooze`, `GET /mail/api/snoozed`.

**Templates** — **Templates** in the composer inserts a saved message (its
subject is used if the subject is still empty), saves the current message as a
template, or deletes templates. Endpoints: `GET /mail/api/templates`, `POST
/mail/api/template` (`{ "id"?, "name", "subject", "html" }`), `POST
/mail/api/template/delete`.

**Keyboard shortcuts** — the mail view is fully keyboard-drivable: arrow keys or
`j`/`k` move through the list, `Enter` opens, `c`/`n` compose, `r` reply,
`Shift+R` reply all, `f` forward, `e` archive, `Delete` delete, `u` toggle
read/unread, `m` move, `/` focuses search and `Esc` steps back out. Press `?`
for the full list.

**Categories** — colour-coded labels you define once and assign to messages from
the reading pane, the context menu or a multi-selection. Click a category chip
to filter the current folder to it. Manage categories (create, rename, recolour,
delete) from the account menu; deleting or renaming a category updates every
message that carried it. Category names travel with the message over EWS and
ActiveSync, so a category set in webmail also shows in Outlook and on phones.
Outlook also reads the colours: the server serves the webmail categories as the
Exchange master category list (EWS GetUserConfiguration "CategoryList"), and a
category created or recoloured in Outlook is merged back into the registry.
There can be 1,000 of them, with names of up to 255 characters, and up to 100
on one message.

**Rules** — inbox rules run automatically on newly delivered mail. Each rule
matches on From, To or Subject (all or any conditions) and can move the message
to a folder, mark it read, categorize it or send it to Deleted Items, optionally
stopping further rules. Manage rules from the account menu. Because rules run on
the server at delivery, they apply to every client; Outlook can also display
them, and create or edit them over EWS (UpdateInboxRules). A rule has up to 100
conditions and 100 actions, and all rules of a mailbox together up to 256 KB,
because each new message is held against all of them.

**Sweep** — right-click a message and choose Sweep to act on every message from
that sender in the current folder at once: delete them all, keep only the newest,
or move them all to another folder.

**Calendar** — month, week and day views (the choice is remembered); week and
day show a time grid with overlapping events side by side, all-day events in a
strip above it and a line at the current time. Click a day number to open that
day, or an empty slot to create an event there. Drag an event to move it (in
the week view also to another day), drag its bottom edge to change its end
(both in 15-minute steps), or drag it to another day in the month view; for a
recurring event this moves only that occurrence. Only the organizer can move a
meeting. Series are expanded by the
server. Create and edit events with a description, attendees, a reminder, a
free/busy status, a private flag and a repeat pattern (daily, weekdays, weekly,
monthly, yearly, with an optional end date). Opening an occurrence of a series
asks whether to work on that occurrence or on the whole series: an occurrence can
be moved, renamed or deleted on its own, and the rest of the series stays as it
is. Accept, decline or tentatively answer meeting invitations, for one occurrence
or the whole series.

**Meeting messages** — an invitation in the mail shows a bar above the text
with the date, place and organizer and the buttons *Accept*, *Tentative* and
*Decline*; ⋯ answers with a comment or without sending a reply, and
*Calendar* opens the day. The bar says how you answered, and when a newer
version of the meeting has arrived it points to that one instead. ⋯ → *Propose a new time*
sends the organizer another start and end with a comment (iTIP `COUNTER`);
the meeting stays at its time in your calendar and you count as tentative.
The organizer sees the proposal next to the current time and can *Move the
meeting to this time*: everyone gets the update and is asked again. Or
*Decline* (with a comment) keeps the meeting's time and sends the proposer
an iTIP `DECLINECOUNTER`; their bar says the proposal was turned down and
shows the time that stays. The proposal message remembers how it was
answered. A
cancellation offers *Remove from calendar*; an answer to your own meeting
says who answered how. In a mailbox opened with full access the bar only
shows the meeting; its owner answers.

Knowing a meeting is not enough to change it: everyone invited, also from
outside, knows its id. A meeting already in the calendar changes by itself
only on mail from its organizer: an account here that the organizer lets
send for them (*send on behalf*) or change their calendar counts as the
organizer, and so do the editors of a site for its events. The same goes for
whoever sent the first invitation, when that wasn't the organizer it names
(calendars that send from an address of their own do that). An update or a
cancellation from anyone else stays an ordinary message, the calendar keeps
what it has; answering such an update takes it over. An answer counts for
the person who sent it, whoever it names. Mail from outside that claims the
address of an account here counts as nobody's unless the domain vouches for
it (DMARC with `p=quarantine` or `p=reject`).

Endpoints: `POST
/mail/api/message/meeting` (`{ "id", "response": "accepted" | "tentative" |
"declined", "comment"?, "send"? }`), `POST /mail/api/message/meeting/remove`
(`{ "id" }`), `POST /mail/api/message/meeting/propose` (`{ "id", "start",
"end", "comment"? }`), `POST /mail/api/message/meeting/accept-proposal`
(`{ "id" }` of the proposal), `POST
/mail/api/message/meeting/decline-proposal` (`{ "id", "comment"? }` of the
proposal); `GET /mail/api/message/<id>` carries `meeting`
(`method`, `subject`, `location`, `start`, `end`, `allDay`, `recurring`,
`organizer`, `eventId`, `response`, `cancelled`, `outdated`, `answer`, and
for proposals `current`, `comment` and `proposalAnswer`: `accepted`,
`declined` or null; a `DECLINECOUNTER` carries the organizer's `comment`).

**Rooms** — room accounts (`--kind room`) show up in the event editor's
**Room** list, each with its building, floor and seats and marked free or
booked for the chosen time. Below the list, filters narrow it to one building,
a number of people and the equipment needed (the choices come from the room
details set in the Admin Center). With rooms in several buildings the list is
grouped by building. Rooms whose booking policy doesn't allow the meeting (too
long, too far ahead, or not for you) are shown as not bookable. Picking a room
adds it to the attendees and fills in the location; when the invitation goes
out, the room accepts it if it is free and within its policy and declines it
otherwise. Endpoint: `GET
/mail/api/calendar/rooms?from=&to=[&uid=][&building=][&seats=][&needs=a,b]`
(returns `rooms`, each with `bookable` and `refusal`, plus all `buildings` and
`equipment`).

**People view** — the calendar's *People* view shows the free/busy of several
people (and rooms) for one day side by side, from 7:00 to 20:00, with a row
*Everyone free* that marks the times nobody is busy. People are added by name
or address (the list is remembered in the browser) and removed with ✕. Under
the grid, start times every half hour that suit everyone for the chosen length
(30 to 120 minutes) are offered; clicking one, or any time in a row, opens a
new meeting at that time with these people invited. Times of people whose
free/busy can't be seen are left out.

**Room requests** — booking delegates of a room see *Room requests* in the
calendar's side bar when requests wait for them, and approve or decline each
with an optional comment; the organizer gets the room's answer. Endpoints:
`GET /mail/api/calendar/room-requests`, `POST /mail/api/calendar/room-request`
(`{ "item", "approve", "comment" }`).

**Shared calendars** — **Share calendar** in the calendar's left navigation lets
other accounts on the server see when you are busy, see all details, or edit
your calendar. Calendars shared with you (and those of mailboxes you have full
access to) are listed there with a colour and a checkbox to overlay them on your
own; the choice is remembered in the browser. With free/busy access you only see
blocked time; private events stay blocks unless you may edit. With edit access
you can add and change events in that calendar — the event editor then offers
it as a target — but meetings with attendees stay read-only there, so no
invitation goes out in someone else's name. Calendar and contacts have their own
addresses (`/mail/calendar`, `/mail/contacts`).

**Reminders** — while webmail is open it checks once a minute for events whose
reminder time has come and announces each occurrence once, as a browser
notification after **Turn on reminders** in the calendar (or as a message in the
page otherwise). Declined and cancelled events are skipped.

**Subscriptions** — **Subscribe to a calendar** adds a published calendar by
its address (`https://…/…ics` or `webcal://…`), e.g. public holidays or a team
calendar from another service. The server fetches it right away and then every
hour, and it shows read-only in its own colour, with a checkbox to show or hide
it. Only addresses on the internet can be subscribed (no local or private
network addresses), files up to 5 MB, at most 20 per account. Endpoints: `GET
/mail/api/calendar/subscriptions`, `POST /mail/api/calendar/subscription`
(`{ "url", "name"? }`), `POST /mail/api/calendar/subscription/delete`, `GET
/mail/api/calendar/subscription/events?id=&from=&to=`.

**Site calendars** — the calendars of the sites you belong to are
listed under *Sites* in the side bar and show in each site's colour; untick a
site to hide its events. Clicking an event opens it for reading, or for
changing if you edit that site (see [cloud.md](cloud.md)). Site events can't be
dragged.

**Import and export** — **Export (.ics)** downloads the whole calendar as an
iCalendar file that other calendar programs open; **Import .ics file** adds the
events of such a file to your calendar, including recurring series and changed
occurrences. Events already there (same UID) are replaced, so importing a file
twice does not duplicate them, and no invitations are sent on import. Another
person's calendar shared with you for reading can be exported with
`/mail/api/calendar/export.ics?owner=<id>`; their private events are left out
unless you may edit it.

**Adjusting a picture.** A picture that is shown in a fixed frame (profile
picture, contact photo, group picture in Ondura Meet, one's own background in a
call, and the profile picture in the Admin Center) opens in *Adjust picture*
before it is uploaded: drag it into place, resize it with the mouse wheel, two
fingers or the slider, turn it by 90°. The arrow keys move it, `+` and `-`
resize it. The browser cuts and shrinks it, so the original can be of any size
and isn't uploaded. The dialog is `cropPicture()` in `webmail/crop.js`, which
the server puts into both pages like the icon set.

**Contacts** — list, create, edit and delete contacts with the common fields
and a photo (cropped to a square and stored with the contact, so it also
reaches phones over ActiveSync and vCard exports; a contact without one shows
the picture of the account with its address, if there is one).
The **⋯** menu imports a vCard file (`.vcf`, versions 2.1 to 4.0, several
contacts per file; cards whose address is already in the address book are
skipped) and exports all contacts as one vCard file. **Groups** are named lists
of addresses: typing a group's name in To, Cc or Bcc offers it, and picking it
adds every member; a group's page also starts a new message to all of them.
Endpoints: `GET /mail/api/contacts/export.vcf`, `POST /mail/api/contacts/import`
(`{ "vcf": "…" }`), `GET /mail/api/contact-groups`, `POST
/mail/api/contact-group` (`{ "id"?, "name", "members": [{ "name", "email" }] }`),
`POST /mail/api/contact-group/delete`.

**Directory** — the **Directory** tab in Contacts lists everyone with an
account on the server (rooms and shared mailboxes included), searchable by
name, title, department or office. A person's profile shows their picture,
title, department and office, with buttons to send an e-mail, start a chat in
Meet, plan a meeting with them or add them to your contacts; below, their
contact details and their place in the organisation (manager and direct
reports, each a click away) side by side, and an organization chart of the
managers above them and their direct reports. Your own profile (*My profile*
in the account menu) has *Edit profile* instead.

**On a phone** — the web app and the Admin Center fit small screens: one
pane at a time (the list, or the message, contact, note or conversation
opened from it, with a back arrow at the top left), folders, calendars,
sites and libraries in a menu that slides in from the left, the calendar
starting on the day view, and panels over the whole screen.

**Search in the top bar** — the search field at the top is
there in every app. As you type it lists people of the organisation and your
contacts (name, address, title or department); choosing one opens their
profile right where you are: in Meet in place of the conversation (with
Chat, Call, Meeting and E-mail), in Contacts in the directory, elsewhere in a
panel. At the same time it searches what the open app has: mail in Mail,
files in Files and Sites, conversations in Meet.

**Person card** — a name in a message header (sender, To, Cc) opens a card
with the person's picture, title, department, office, phones and manager,
and buttons for e-mail, chat and a meeting; *Show profile* opens the full
profile. People outside the organisation get *Add to contacts* instead.

**Suggestions for people** — every field that takes people (recipients,
meeting attendees, a new chat in Meet, webinar presenters, sharing, members of
libraries, sites, notebooks and calendars) suggests matching contacts, contact
groups, distribution lists and accounts of the organisation after the first
letter, best match first (start of the name or address, then a word of the
name), with their picture. Contacts whose address belongs to an account on the server show that
account's picture. Everyone keeps their own details under **Settings → Profile**
(title, department, office, work and mobile phone, manager); administrators can
edit them in the Admin Center. Directory entries are also offered when typing
recipients, and so are the distribution lists and team groups of the
organisation (`GET /mail/api/directory/groups`; see Groups in the admin
guide). Endpoints: `GET /mail/api/directory`, `GET /mail/api/profile`,
`POST /mail/api/profile` (`{ "title", "department", "office", "phone",
"mobile", "manager" }`).

**Documents** — collaborative documents are created and opened from Files (see
`collab.md`). The editor has a formatting toolbar (headings, bold, italic,
strikethrough, code, link, lists, task lists, quote), a **Preview** that shows
the formatted document, a **Comments** pane for comments on selected text with
replies, resolve and `@user@example.com` mentions, a revision history, and a
download menu for Markdown, plain text, HTML and Word (.docx). A document has
its own address (`/files#doc=<id>`), which mention e-mails link to.

**Notifications** — the bell in the top bar collects notices about what other
people did that concerns you: a mention in a document comment, a document,
folder, library or calendar shared with you, a file submitted for your approval
and the decision on a file you submitted, a task assigned to you and the
completion of a task you assigned. Unread notices are counted on the
bell; clicking one opens what it is about. The newest 200 per account are kept.
The list is `GET /mail/api/activity` (`items`, `unread`); `POST
/mail/api/activity/read` with `{ "id": N }` marks one as read, with `{}` all.

**Weekly site digest** — on Monday morning (07:00–12:00 in the person's time
zone, or the server's) everyone with a mailbox who belongs to sites gets one
mail "What's new in your sites": per site the news pages of the past week
(title, author, start of the text, link), the events of the coming seven days
and unread posts in its channels. Without anything new no mail is sent. It is
delivered like other mail (inbox rules apply), in the web app's language
(the web app tells the server when it changes), and turned off in Settings
(*Weekly summary of my sites by e-mail*; `siteDigest` in `/mail/api/settings`).

**Push notifications** — Settings → *Push notifications* → *Turn on for this
device* lets the browser show notices from the bell, chat messages and calendar and task
reminders as system notifications, also when no Ondura tab is open (Web Push;
the page must be served over HTTPS). Each browser is turned on separately and
receives messages in the web app's language; clicking a notification opens the
page it is about. A service worker (`/mail/sw.js`, scope `/`) only shows the
notifications and caches nothing. The server checks every 30 seconds for new
notices and for reminders that are due (events with a reminder, tasks with a
reminder time; at most 500 an hour) and sends them to the browser's push
service, signed with the
server's VAPID key and encrypted for the browser (RFC 8291); subscriptions the
push service reports as gone are removed. They belong to the sign-in of the
browser that asked for them: signing out, ending its session from another
device, a new password or turning the account off stop them, and signing in
there again brings them back (the web app registers its browser each time it is
opened; after 60 days without that they stop too). Endpoints: `GET
/mail/api/push/key`,
`POST /mail/api/push/subscribe` (`{ "endpoint", "keys": { "p256dh", "auth" },
"lang" }`), `POST /mail/api/push/unsubscribe` (`{ "endpoint" }`).

**Notes** — a list with search on the left and the note on the right; changes
are saved as you type. Notes can be filed in **notebooks** and, within a
notebook, in **sections** (chips above the list filter by notebook, then by
section) and pinned to the top. **Attach file** (paperclip, with Files
enabled) uploads files to the *Notes* folder of My Files — a file of the same
name there gets a new name — or links files and documents picked from Files;
they are listed under the note and open in the viewer (or as a document).
Files can also be dropped on that list. A note only keeps attachments its
owner can open; names and sizes are taken from Files. A note is written in the same
Markdown dialect as documents and can be shown formatted (**Preview**). **Share
as a document** turns a note into a collaborative document in Files, where it
can be shared and edited together (the note is removed). Pictures are pasted,
dropped or added with the picture button; they are stored on the server and
written into the note as `![name](/mail/api/image/<token>)`, which the preview
shows. Documents take pictures the same way (toolbar button, paste or drop). **Drawings**
(✎ in notes, notebook pages and documents) are made on a drawing pad (pens
in six colours and four widths, a highlighter, an eraser that removes whole
strokes, undo/redo) and stored as pictures like the others: a PNG cut to
what was drawn, carrying its strokes in a `tEXt` chunk (`ondura-ink`), so
✎ with the cursor on a drawing's link opens it again for changes (the link
then points at the new picture).
Only pictures stored on this server are shown (PNG, JPEG, GIF, WebP, up to
5 MB each, 1000 per account); they are visible to signed-in accounts that know
the address, not to guests on share links. Pictures that no note, document
(including its history), signature or scheduled message mentions any more are
removed after 30 days. Endpoints: `POST /mail/api/image`
(the picture as the request body; returns `url`), `GET /mail/api/image/<token>`,
`POST /mail/api/note/to-document` (`{ "id" }`), `POST
/mail/api/note/upload?id=<note>&name=<file>` (the file as the request body;
returns the attachment). A note's JSON carries `notebook`, `section` and
`attachments` (`[{ "item", "name", "size", "contentType", "kind", "doc"? }]`).

**Shared notebooks** — notebooks several people write in together. *＋ Shared*
above the note list makes one: shared with chosen people (the members button
adds them by address as editors or viewers; they get a notice) or belonging
to a site the caller can write in (its members get their site role; site
owners and the person who made it rename and delete it). Sites also list
their notebooks on their home page. A personal notebook moves into a shared
one with *Share notebook* (a new one for people or a site, or an existing
one): its notes become pages, keeping title, section and pin; attached files
stay in the owner's Files and are linked at the end of the page. A single
note moves with *Move to a shared notebook* in its ⋯ menu.

Each page is a collaborative document: it opens in the document editor, where
everyone edits at the same time and sees the others' cursors, with comments,
history and export; the back button returns to the notebook. Pages are
grouped in sections (renamed for all pages at once), can be pinned, renamed,
moved to another section or another shared notebook and deleted by editors;
viewers only read. Pages are shared, renamed and deleted through their
notebook, not as separate documents. Members can leave a shared notebook;
removing someone (or them leaving a site) closes its pages to them right
away. At most 2000 pages per notebook, 200 members and 200 notebooks per
person. Mail apps (Outlook over EWS, phones over ActiveSync) see each shared
notebook as a notes folder under *Notes* (named after the notebook, with the
site's name for site notebooks), one note per page with its title, text and
section; see [admin.md](admin.md). Endpoints: `GET /mail/api/notebooks`, `GET
/mail/api/notebook?id=` (with pages and members), `POST /mail/api/notebook`
(`{ "id"?, "name", "site"? }`), `POST /mail/api/notebook/delete`, `POST
/mail/api/notebook/member` (`{ "notebook", "email", "role" }`), `POST
/mail/api/notebook/member/delete` (`{ "notebook", "user" }`), `POST
/mail/api/notebook/page` (`{ "notebook", "id"?, "title"?, "section"?,
"pinned"?, "body"?, "moveTo"? }`), `POST /mail/api/notebook/page/delete`,
`POST /mail/api/notebook/section` (`{ "notebook", "from", "to" }`), `POST
/mail/api/notebook/from-notes` (`{ "notebook", "name"?, "site"?, "into"? }`),
`POST /mail/api/note/to-notebook` (`{ "id", "notebook", "section"? }`). A page
is opened with `/collab/api/docs/<docId>`.

**Ondura Meet** (`/meet`, the tile *Meet* on the home page; `/chat` still
opens it) — chat and calls, laid out like a team chat app: a narrow bar on
the left switches between *Chat* and *Calendar* and carries one's own
picture with the presence status (a click sets it). The chat list has
search, *Meet now* (with *New meeting* and webinars) and *New conversation*
at the top, the quick filters *Unread* and *Meeting chats* (more behind the
arrow: one-to-one, group chats, muted), then the sections
*Favorites* (pinned) and *Chats*. A conversation's head shows the picture,
name and address, the tabs *Chat*, *Files*, *Photos* (and *People* in
groups), and on the right video call, call (or *Join* in a meeting chat),
*Add people* (in a one-to-one chat this starts a new group with everyone),
search in the conversation and *More options*. *Files* and *Photos* list
everything ever sent in the conversation, not only the messages loaded
(`GET /mail/api/chat/files?chat=&pictures=1&before=`, 100 at a time, newest
first; pictures and GIFs under *Photos*, everything else under *Files*); a
picture opens over the page. The conversation and *Photos* load pictures as
small versions (`GET /mail/api/chat/thumb/<id>`, at most 640 px, kept next to
the file; files up to 64 KB and animated pictures come as they are), the
original only when a picture is opened or saved. The message box has emoji, file, picture, GIF
and *+* (poll, meet now, new meeting) beside the text, and the send button.
**Meeting chats**: the first person with an account who joins a meeting link
makes its conversation (kind `meeting`, named after the meeting, column
`meeting_rooms.chat_id`); everyone with an account who joins is added, so the
chat stays in their list after the call (`meeting` with `url` in `/chats` and
`/chat`). **Calendar** shows one's own calendar as a week or a day; events
with a Meet link have *Join* right on them, *New meeting* opens the event
editor with the Meet link switched on. **GIFs** come from GIPHY through the
server when the administrator has entered a GIPHY API key (Admin Center →
Settings → *Meet*): `GET /mail/api/chat/gif/search?q=&offset=` (trending
without a search), previews from `GET …/chat/gif/preview/<id>` and `POST
…/chat/gif` (`{ "chat", "id", "title", "text" }`), which fetches the GIF and
sends it as a picture; the apps never connect to GIPHY. Without a key people
send GIF files of their own and the GIFs already sent in the conversation.
Conversations with other people
on the server: one-to-one (one address; the same two people always share one
conversation) or groups (several addresses or a name; anyone in a group can
add people, rename it or leave; people see messages from when they joined, or
as much of the earlier ones as whoever adds them lets them see and sees
themselves). The list has the newest 2,000 conversations and all pinned ones.
Messages are plain text with links, up to 8000 characters; Enter sends,
Shift+Enter starts a new line; authors can edit or delete their own
messages. The list shows the newest message and unread counts; new messages
arrive right away (a long poll, `/mail/api/chat/wait`), and unread ones show
as a dot on the app launcher, a badge on the Meet tile and in the window
title while the web app is open. With push notifications turned on, unread
messages also arrive as system notifications, one per conversation (it
replaces the previous one and counts the further messages). The paperclip
sends a file of up to 25 MB with the text typed so far: pictures show in
the conversation, other files as a download card. Files are kept under
`chat-files/` in the files directory and go with their message; only people
in the conversation can open them. `@` and a first name, the part of an
address before the `@` or a whole address mentions someone in a group: the
mention is highlighted, put in their notification bell and marks the push
notification with `@`. Hovering a message shows reactions (👍 ❤️ 😂 😮 😢 🙏,
others from the list, up to 20 per person;
counts under the message, names on hover, clicking again takes one back),
*Reply* (the answer quotes the start of the message; clicking the quote jumps
to it) and, for one's own, edit and delete. While someone writes, the others
see "… is typing"; under one's newest message *Seen* (one-to-one) or *Seen by
n* (groups) shows who has read it. Typing and reading go only to the people
in the conversation, over the same per-person message queue as calls.
**Polls** (📊 beside the message box): a question with 2–12 options, one or
several answers allowed, optionally anonymous; it is a message whose card
shows the options with bars and counts, updated live for everyone, names on
hover (not for anonymous polls). A click votes, another click takes it back
(or, with several answers, toggles); its asker can end it. Tables
`chat_polls` and `chat_poll_votes` (`polls.rs`); `POST /mail/api/chat/poll`
(`{ "chat", "question", "options", "multi"?, "anon"? }`), `POST …/chat/vote`
(`{ "id", "choices": [index…] }`), `POST …/chat/poll/close` (`{ "id" }`);
messages carry `poll` (question, options, counts, own choices, voters, and
who chose what unless anonymous).
**Presence**: a dot on people's pictures (conversation list, header, people
tab) and a word under a one-to-one conversation's name show whether someone
is *Available* (green), *Busy* (red), *Away* (yellow) or *Offline* (grey
ring). Clients that are signed in report every minute: the web app while it
is open (idle after five minutes without input), the desktop client's Ondura
Meet also without a window (the computer's idle time). No report for 150 s
is offline; idle on every client for five minutes is away; in a call is
busy. The dot beside *Chat* picks one's own status: *Available* (automatic),
*Busy*, *Away* or *Appear offline*; the choice is kept (table `presence`),
the reports only in memory (`presence.rs`). `POST /mail/api/presence`
(`{ "idle"?, "status"?: "auto"|"busy"|"away"|"offline", "leave"?, "users"?:
[id…] }`: a report, a choice or signing off) and `GET
/mail/api/presence?users=1,2` answer `{ "me": { "status", "choice" },
"people": { "<id>": status } }`; signing out is offline at once.
`/call/wait?watch=1` asks for calls without counting as being in one (the
desktop client watching for calls in the background). Shared
and room accounts can't be chatted with. Endpoints: `GET /mail/api/chats`, `GET /mail/api/chat/unread`, `GET
/mail/api/chat/wait?seq=`, `GET /mail/api/chat?id=&before=`, `POST
/mail/api/chat` (`{ "email" }` or `{ "emails", "name" }`), `POST
/mail/api/chat/message` (`{ "chat", "body", "reply_to"? }`), `POST
/mail/api/chat/react` (`{ "id", "emoji" }`, toggles), `POST
/mail/api/chat/typing` (`{ "chat" }`), `POST
/mail/api/chat/file?chat=&name=&text=` (the file as request body, its type
as `Content-Type`), `GET /mail/api/chat/file/<id>`, `GET /mail/api/chat/thumb/<id>`, `POST
/mail/api/chat/message/edit` / `…/delete` (`{ "id", "body"? }`), `POST
/mail/api/chat/read`, `…/member` (`{ "chat", "email" }`), `…/rename`,
`…/leave` (`{ "chat" }`), `…/settings` (`{ "chat", "pinned"?, "muted"?,
"unread"?, "hidden"? }`), `…/clear` (`{ "chat" }`). At most 250 people per
group and 2000 conversations per person.

**Right-click menus** (like Teams) — a conversation in the list offers open,
mark as read/unread, pin (pinned ones sit in their own section at the top;
kept per person on the server, older per-browser favorites still count),
mute (no push or desktop notifications, a crossed-out bell in the list),
hide (until someone writes again or it is opened), leave (groups) and
*Delete chat*: the messages so far disappear for that person only (their
`joined` moves to now) and the conversation leaves their list until someone
writes again; the others keep everything. A conversation marked unread counts
as one unread message and opening it clears the mark. A message offers
reactions, reply, copy (the selection, or the whole text), copy link,
download, and edit or delete for one's own. Channels can't be hidden or
deleted this way.

**Chat rules** (Admin Center → Settings → *Meet*) — editing and deleting
one's own messages (each on/off with a time limit in minutes after sending;
by default deleting is possible for 120 minutes, editing always), sending
files and their largest size (up to 25 MB), polls, read receipts, the typing
indicator and the largest group (up to 250); GIFs on or off, the GIPHY API
key (kept on the server, never sent back) and the highest content rating of
GIFs (G, PG, PG-13, R). The server refuses what the
rules don't allow (403), whatever the client; `GET /mail/api/chats` carries
them as `rules` so clients can hide what would be refused. Deleting or
editing asks in a dialog of the app's own.

**People from other organisations** — with federation on (see the admin
guide, *Federation*), a full address of someone on another Ondura server
starts a one-to-one conversation with them (`POST /mail/api/chat` with
`{ "email" }`); text only (no files, polls, reactions or calls), marked
*External*. The first contact is a request: they see *Accept* / *Block*, the
asker sees that it is waiting; messages written meanwhile are delivered with
it. Writing back accepts. Members from outside have a negative `userId` and
`external: true`; `GET /mail/api/chat` and the entries of `GET
/mail/api/chats` carry `external` (`address`, `name`, `domain`, `state`:
`pending_out`, `pending_in`, `accepted`, `declined`, `blocked`). Endpoints:
`GET /mail/api/federation/lookup?address=` (`found`, `name`, `allowed`,
`trusted`, `state`), `GET /mail/api/federation/contacts`, `POST
/mail/api/federation/contact` (`{ "address", "action": "accept"|"block"|"unblock" }`;
unblocking forgets the person, so their next message is a new request).
The scheduling assistant (`GET /mail/api/calendar/freebusy`) also shows the
free/busy times of people of trusted partner domains and accepted contacts
(`external: true`, times only).

**Channels** — sites have channels in Ondura Meet: conversations of everyone
in the site, shown with `#` and the site's name. Editors of the site add them
(*Channels → New channel* on the site's home page, which also lists them with
unread counts), editors rename them, owners delete them. Joining a site adds
its channels with their whole history (all marked read); leaving it takes
them away; channels can't be left or have people added on their own. Posts
work like other messages (files, reactions, @mentions); replies form
threads: a post shows *n replies* below it and opens its thread beside the
channel, where the answers are read and written (the newest 500 of a post).
Channel
posts reach phones as push notifications only when they mention someone; a
call in a channel rings nobody — the others join from the channel.
Endpoints: `GET /mail/api/site/channels?site=`, `POST /mail/api/site/channel`
(`{ "site", "name" }`), `POST /mail/api/site/channel/delete` (`{ "chat" }`);
everything else through the chat endpoints.

**Teams** — the bar's *Teams* (Ctrl+3, between *Chat* and *Calendar*) lists
the sites the person is in that have channels, each with its channels (the
first one, *General*, on top); channels no longer show in the chat list. A
team is its site: its members and owners are the site's (*Manage team*
opens the site's member list), its files the site's libraries, and *Open the
team's site* goes to its pages. *+* creates a team (a site from the *Team*
template with documents, task list, notes and home page, plus a *General*
channel) or turns a site one owns into a team. A channel shows its posts as
cards with the two newest replies under each; posts with new replies move to
the bottom, like in Teams, and the page loads 20 posts at a time with all
their replies. Its tabs are *Posts*, *Files* — the channel's folder of the
same name in the team's first library, made the first time someone who may
edit opens the tab (upload, new folder, files open in a new tab) — and
*People*. The menu of a team offers add channel, manage, open site, edit,
leave and (owners) delete; that of a channel mute, read/unread, files,
rename and delete (not for *General*).
Endpoints: `GET /mail/api/teams` (teams with channels and unread counts,
plus `sites` that can become teams), `POST /mail/api/team` (`{ "name",
"description", "lang" }` → `{ "id", "chat" }`), `POST /mail/api/team/enable`
(`{ "site", "lang" }`), `POST /mail/api/team/leave` (`{ "site" }`),
`GET /mail/api/team/files?chat=` (`{ "drive", "folder", "role" }`). `GET
/mail/api/chat?id=` of a channel pages by posts: it returns `cursor`, to be
passed back as `&cursor=` for older posts.

**New messages** — while the web app is open, a new message in another
conversation shows a card in the bottom right corner (picture, name, the
start of the text; a click opens the conversation, *Reply* answers right
there; it goes after eight seconds unless the pointer is on it) and plays a
short soft sound (`message.wav`). While the tab is in the background the
browser's notification shows instead (with the same tag as the web push, so
a message never shows twice). The rules are the desktop app's: nothing for
one's own messages, muted conversations or the conversation one is reading;
channels, conversations set to *Only @mentions* and message notifications
turned off in Meet → Settings bring only mentions and urgent messages;
*Do not disturb* lets only urgent messages through; the *Sound* switch there
silences it.

**Calls** — the phone and camera buttons above a conversation start an audio
or video call with its people (groups of up to 8 ring everyone; in larger
groups people join from the conversation). It rings in every open Ondura window
of the others, with *Answer*, *Answer with video* and *Decline*, and on their
phones and closed tabs through push notifications; after 45 seconds it stops
ringing, and a call nobody answered shows as a missed call in the bell.
Somebody who blocked the caller isn't rung, neither by a group's call nor by
being added to a running one; a group's call they can still join. An
incoming call plays a ring tone, and the caller hears a quiet ringback until
someone answers; entering a meeting or a running call plays a short chime,
and in meetings and group calls soft tones say when someone comes or goes;
a short falling tone says that a call is over
(our own sounds, served from `/mail/sounds/` as `ring.wav`, `ringback.wav`,
`join.wav`, `joined.wav`, `left.wav`, `hangup.wav`, `message.wav`; made by `scripts/meet-sounds.py` in Ondura Core;
played through Web Audio, which browsers allow only after the page has been
used: the first click or key press in the tab unlocks it for later calls). A
conversation with a call running shows *Join*. In the call people can mute
themselves, turn the camera on and off, share their screen, raise their hand
(✋ on their picture, a notice for the others), see who is speaking (a green
ring, from the audio level in the browser), blur the background behind
themselves (◌: where the browser and camera offer background blur
themselves, as Chrome does with the system's camera effects, that is used;
elsewhere the web app blurs on its own, without a model or outside service:
the picture is blurred except a soft oval around the face with the
shoulders below it, which follows the face where the browser finds faces
(FaceDetector) and otherwise where the picture moves — less exact than real
segmentation at the edges of hair and hands, but in every browser; the
blurred picture is what everyone sees and what recordings show; it is
remembered and put back when the camera comes on again or in the next
call), choose the noise suppression of their microphone like in Teams
(right-click on the microphone button, or on the meeting's start page:
*Automatic*, *Off*, *Low*, *High*, kept in the browser and applied at
once; *Off* sends the microphone as it is, *Low* uses the browser's own
suppression of steady noise, *Automatic* and *High* run DeepFilterNet3
on the device as WebAssembly in an AudioWorklet — limited to 30 dB in
*Automatic* so a little room sound stays, without a limit in *High* —
and devices without WebAssembly SIMD, with fewer than four cores or that
fall behind during a call get RNNoise instead, the next week too; nothing
leaves the device. The files are served from `/mail/denoise/` (about
10 MB, loaded on the first call), built by `scripts/denoise-build.sh` in
Ondura Core; their licenses are in `/mail/denoise/LICENSES.txt`), ask quick polls in the call chat (📊; votes and results live for everyone in
the call, anonymous if chosen, ended by the asker; like the chat they are
only passed along the connections, handed to latecomers, and gone when the
call ends — guests in meetings vote too), write in a chat beside the
call (only for those in the call, gone when it ends; sent along with the
connection messages, and those already in the call hand what was said so
far to anyone who joins later), record it (⏺, accounts only: the
recording browser draws everyone's video in a grid with names and mixes
everyone's sound, and writes it as WebM into the person's own files under
*Recordings*/*Aufzeichnungen* while it runs — pieces of a few seconds go up
with `POST /mail/api/cloud/upload?drive=&append=<item>`, which adds to the
end of one's own file — and everyone in the call sees "● Recording" while
it runs), shrink the call to a small window while they keep working, and
leave; it ends when the last one
leaves.

**Live captions** — **CC** in a call (also for guests in meetings) turns on
captions for oneself: the browser's own speech recognition turns what one
says into text (on the device where the browser offers that; otherwise
Chrome sends the sound to its maker's speech service — that is the
browser's doing, not the server's), and the text goes along the call's connections to everyone, shown
under the pictures with the speaker's name for a few seconds. Everyone
turns CC on for themselves — the others get a notice when someone does.
The final lines make up the call's transcript, kept in each browser (and
handed to latecomers); 📄 beside the call chat downloads it as text. A
recording also draws the captions into the video and, when it ends, saves
them beside it as a WebVTT file of the same name (`.vtt`, timed to the
video, with the speakers as voices). Nothing is kept on the server apart
from that file. In browsers without speech recognition (Firefox), CC shows the
others' captions but can't caption oneself.

**Whiteboards** — *New whiteboard* in Files makes a `.whiteboard` file that
opens in a drawing board several people use at once: pen and highlighter,
eraser (removes whole strokes), sticky notes and text (double-click to
change), rectangles, ellipses and arrows, seven colours and four widths,
select and move (Delete removes), undo/redo, an endless canvas moved with ✋,
the middle mouse button, Space or the wheel and zoomed with Ctrl+wheel, *Show
everything*, and *Download as picture* (SVG). The file is plain text, one
line per thing on the board (`whiteboard.rs`), so edits by different people
merge line by line through the same collaborative documents as the Office
editors, and it is written back a moment after each change (versions, share
links and guests work as for other files; Files shows a preview). In a call
or meeting, ✎ in the call's header opens a board beside the call: the first
person to open it gets a new board in their own files under *Whiteboards*,
shared with an edit link (30 days) that goes along the call's connections to
everyone, latecomers included; the video moves into a strip at the side.
Guests in meetings can draw on a board someone opened. The browsers connect directly to each other (WebRTC, one connection
between every two people, so up to 16 people); everyone sends their
picture to everyone, so above three people the picture each sends gets
smaller: whoever spoke in the last few seconds sends a sharper one (about
2.5 Mbit/s shared out, at most 1.2 Mbit/s), the others a small one (above
eight people at a quarter of the size); a shared screen stays sharp. When
two people join at the same moment and both start the connection, the one
with the lower account number keeps its own and the other answers. The
server only rings and passes
the connection messages along, and media never goes through it. Across
routers and firewalls a STUN and possibly a TURN server is needed, set in the
Admin Center (see [admin.md](admin.md)). Calls live in the server's memory: a
restart ends them, and someone whose window stops asking for news for 60
seconds is taken out. Endpoints: `POST /mail/api/call/start` (`{ "chat",
"video" }`; joins a running call), `POST /mail/api/call/join`, `…/decline`,
`…/leave` (`{ "call" }`), `POST /mail/api/call/signal` (`{ "call", "to",
"data" }`, up to 64 KB, only between people in the call), `GET
/mail/api/call/wait?after=` (long poll for `ring`, `ring-end`, `joined`,
`left`, `declined`, `ended` and `signal` messages; `after=-1` returns the
counter and calls ringing now), `GET /mail/api/call?chat=`, `GET
/mail/api/call/ice`.

**Meetings** — *Ondura Meet meeting* in the event editor creates a meeting
link (`https://<host>/meet/join/<token>`) and puts it in the description, so
everyone invited gets it, also people outside the server and those using
other mail apps; *Join meeting* opens it. The video button next to *New
conversation* in Ondura Meet starts a meeting right away (link copied). The
link opens a join page with a camera preview and microphone/camera switches.
People signed in to the server join the meeting's call directly. Guests enter
their name and wait in the lobby; anyone signed in who is in the meeting lets
them in or declines (the lobby shows in the call). Admissions last as long as
the meeting runs; a guest the organizer takes out waits in the lobby again.
Guests see the names of the others, not their addresses, and not who else
waits. In the call the link can be copied for others. Ondura Meet lists
the meetings with a link in its *Calendar*, with *Join* on them (the
calendar list carries the link as `meetUrl`).
A connection that drops (new network, laptop waking up) is reconnected with
fresh network paths without leaving the call. Meetings are
calls like those in conversations (same limits, up to 16 people); guests are
known only while they are there, up to 400 per meeting. The addresses and
credentials of the relay (`…/ice`) go to a guest once they are in the call.
Endpoints: `POST /mail/api/meet` (`{ "title"
}` → `{ "token", "url" }`), and for accounts and guests (header
`X-Ondura-Guest` with the key from `…/guest`, valid only for that meeting):
`GET /mail/api/meet/<token>`, `POST …/guest` (`{ "name" }`), `POST …/join`
(`{ "video" }` → the call, or `{ "waiting": true }` for guests not let in
yet), `POST …/admit` (`{ "guest", "admit" }`), `GET …/wait?after=`, `POST
…/signal`, `POST …/leave`, `GET …/ice`, `GET …/rooms`, `POST …/move` (`{ "to"
}`).

**Webinars and town halls** — the calendar button beside *Meet now* in
Ondura Meet makes a webinar (`webinars.rs`): a meeting link with title,
start and end, description, further presenters (addresses), registration
and Q&A. The owner and the presenters join as usual and speak, show camera
and screen, record, caption and open a whiteboard. Everyone else joins as
an attendee: no camera or microphone is asked for, they watch and listen,
and they connect to the presenters only, never to each other (so up to 100
attendees beside up to 16 presenters; presenters' upload grows with the
audience). Attendees come in without the lobby once a presenter is there
(before, they wait on the page and are let in when it starts); presenters
see "n watching" instead of a picture per attendee, attendees don't learn who
else watches, and one a presenter took out stays out until the webinar is
over. With registration on,
people outside give name (at most 80 characters, no web address, since it
stands in the mail) and address on the webinar's page and get a
personal link by mail from the organiser (`?r=<token>`; joining without one
isn't possible); people with an account here join without registering.
Registering an address that is registered already doesn't show its link on
the page: the mail with it goes out again (at most every ten minutes).
The owner's list of webinars has the link and the registrations as CSV.
**Q&A** (questions kept on the server, refreshed every few seconds while
open): everyone asks (at most 50 questions each) and votes (up to 1,000
votes a question); presenters mark
questions as answered or
hide them (hidden ones stay visible to the asker). Endpoints: `POST
/mail/api/meet/webinar` (`{ title, start, end, description, presenters,
registration, qa }`), `GET /mail/api/meet/webinars`, and under
`/mail/api/meet/<token>/`: `register` (`{ name, email }`),
`registrations` (owner), `qa` (GET, POST `{ text }`), `qa/vote` (`{ id }`),
`qa/mark` (`{ id, answered, hidden }`, presenters).

**Breakout rooms** — in meetings and group calls (▦ in the call's header) the
host — the meeting link's owner, or whoever started the call — splits the
call into rooms: how many (up to 20), who goes where (chosen per person, or
*Mix*; people can also stay in the main call) and optionally after how many
minutes the rooms close by themselves. Opening them moves everyone to their
room: each room is a call of its own (people connect anew to the others in
it), with a bar showing the room's name, the time left and *Back to the main
call*. The host stays in the main call, can visit every room (*Go there*),
send a message to all rooms (shown as a notice and in the call chat) and
*Close rooms – everyone back*, which brings everyone into the main call again.
Others in the call see that rooms are open and can switch between them too.
Guests take part like everyone else. The main call stays while people are in
rooms; when everyone has left all rooms, the meeting ends. Endpoints
(accounts): `GET /mail/api/call/rooms?call=` (main call, rooms with people,
closing time, whether one is the host), `POST …/call/rooms` (`{ "call",
"rooms": [{ "name", "members" }], "minutes" }`), `POST …/call/rooms/close`,
`POST …/call/rooms/announce` (`{ "call", "text" }`), `POST …/call/move` (`{
"call", "to" }`); people moved get a `moved` message with the new call, the
people already there and the room's name.

**Calendars and contacts in other apps (CalDAV, CardDAV)** — besides
ActiveSync and EWS, calendar and contacts apps can use the open standards:
Thunderbird, iPhone/iPad (*Other → CalDAV / CardDAV account*) and Android
with DAVx⁵. Most find everything from the server name through
`/.well-known/caldav` and `/.well-known/carddav`; otherwise the addresses
are `https://<host>/caldav/` and `https://<host>/carddav/`, with the account's
address and its password or an app password. The calendar home lists the
person's own calendar folders (`/caldav/sites/me-<folder>/`), the calendars
others share with them (`/caldav/sites/of-<folder>/`, named "<calendar> –
<owner>") and the calendars of their sites (see [cloud.md](cloud.md)). A
calendar shared for reading is read-only and leaves out private events; one
shared for editing (or of a mailbox with full access) shows everything and
takes new and changed events, except meetings, which stay with their owner.
Free/busy sharing doesn't show a calendar. The person's task folders are
task lists in the same home (`/caldav/sites/tasks-<folder>/`, `VTODO`), for
Thunderbird, Apple Reminders and Tasks.org with DAVx⁵: title, notes, start
and due (dates at local midnight as dates), status and percent complete,
completion time, priority (1–4 high, 5 normal, 6–9 low), private, categories,
repetition and a reminder (an absolute or relative alarm). Steps, assignment
and *My Day* stay with the task when an app changes it. The plan tasks
assigned to the person (*Assigned to me*, see Plans) are a task list too;
completing or changing one there goes back to the plan. The address book home
`/carddav/books/` lists the contact folders. Events and contacts can be
read, created, changed and deleted (ETags with `If-Match`/`If-None-Match`);
an object created by an app keeps the name it was given, and changes show up
everywhere else (web app, ActiveSync, EWS). Meetings are scheduled by the
server (RFC 6638, `calendar-auto-schedule`, so Apple Calendar, Thunderbird
and DAVx⁵ leave it to the server): a meeting the person organizes, put into
one of their own calendars, sends its invitations — again only when time,
place, title, description, repetition or the people changed (the sequence
goes up), with cancellations for people taken off; deleting it cancels it.
As an attendee, a changed answer (accepted, tentative, declined) or
deleting the meeting sends the reply to the organizer, unless the app asks
otherwise (`Schedule-Reply: F`). The principal names `schedule-inbox-URL`
(`/caldav/inbox/`, empty: invitations arrive by mail and in the calendar)
and `schedule-outbox-URL` (`/caldav/outbox/`), and the person's addresses
(`calendar-user-address-set`); a `VFREEBUSY` request `POST`ed to the outbox
answers with the busy times of people on this server (`schedule-response`).
Contact groups and the directory stay in the web app. Settings
shows the addresses. Supported: `PROPFIND` (depth 0 and 1, `getctag`,
`getetag`), `REPORT` (`calendar-multiget`, `calendar-query` with time
ranges, `addressbook-multiget`, `addressbook-query`), `GET`, `PUT`,
`DELETE`; vCard 3.0. Accounts without a mailbox only see site calendars.
A collection lists up to 10,000 objects (a site calendar 5,000), a `PUT`
takes 2 MB (site calendars 512 KB) and any other request 4 MB. An answer has
at most 64 MB: when that isn't enough, it ends with a `507` for the
collection (RFC 6352, 8.6.2) and the app has to ask for less at a time. What
can't be looked up right now is answered `503`.

**Page templates** — ＋ in Notes (for a note or a shared notebook page)
first offers templates: a blank page, *Meeting notes* (attendees, agenda,
notes, decisions, action items), *Project page* (goal, scope, milestones,
risks, contacts), *To-do list* and *Daily log*, in the web app's language.
Any note or page can be kept as a template with ⋯ → *Save as my template*;
shared notebook pages can also be saved *for this notebook*, where every
member sees them (editors add them; their creator or the notebook's owner
deletes them). `{date}`, `{time}` and `{weekday}` in a template are filled
in when a page starts from it. Personal templates go with the account,
notebook templates with the notebook; at most 100 personal templates, 200 per
notebook, 100 KB each. Endpoints: `GET /mail/api/page-templates?notebook=`
(`mine`, `notebook`, `canAddToNotebook`), `POST /mail/api/page-template`
(`{ "name", "body", "notebook"? }`), `POST /mail/api/page-template/delete`
(`{ "id" }`).

**Tasks** — a task has a due
date, an importance, a reminder (announced like event reminders while the web
app is open), a list of steps to tick off, and can repeat daily, on weekdays,
weekly, monthly or yearly: completing a repeating task starts the next one with
the next due date. A task can be **assigned** to another account on the server:
it appears in their task list (marked with who assigned it), changes to title,
due date and steps follow it there, and their progress and completion show on
the original; both sides get a notice. Deleting the original removes the copy.
Three views sit above the list: **My Day** holds the tasks picked for today
with the sun button (and suggests open tasks that are due today or overdue);
it starts empty again the next day. **All** is the full list. **Board** shows
the tasks in columns *Not started*, *In progress* and *Completed*; dragging a
card to another column sets its progress (a card moved to *In progress* gets
50 % unless it already had some). The day a task was added to My Day is stored
in the task as `my_day` (`YYYY-MM-DD`).

**Plans** — team boards that belong to a library (the **Plans**
view in Tasks, or **Plans** in the library's toolbar). Every member of the
library sees its plans; editors and owners change them, and only owners delete
a plan. A plan has buckets (columns, added, renamed, reordered by dragging
their header, or deleted with their tasks) holding tasks. A task has a title,
up to six coloured labels (named per plan under **⋯ → Labels**), a priority
(urgent, important, medium, low), a progress (not started, in progress,
completed), a start and a due date (a start after the due date moves to it),
the tasks of the same plan it waits for (*Waits for*; at most 20, no loops),
assignees from the library's members, a checklist,
notes, attachments and comments. Attachments are files and documents of the
plan's library (picked in the task) or web links; files in folders a person may
not open are not shown to them. Every member of the library can comment, also
viewers; the assignees and the task's creator get a notice, and authors and
library owners delete comments. The card shows how many attachments and
comments a task has. New tasks are typed straight into a bucket; tasks are dragged within and
between buckets; the circle on a card completes it. Completed tasks are listed
at the end of their bucket. **Only mine** narrows the board to your tasks. **Schedule** shows the tasks on a month
grid, from start to due date as a bar in a lane of its own (the title repeats
at the start of each week), with the open tasks without dates beside it; drag a
task onto a day to make that its due date — a task with a start date keeps its
length. **Timeline** lists the tasks by bucket with a bar from start to due
date over six weeks (weekends shaded, today marked, tasks outside the window
show their date with an arrow); dragging a bar moves the task, dragging its
ends changes the start or the due date, and a task with only a due date is a
diamond that can be moved. Arrows lead from a task to the tasks waiting for
it, red when a waiting task starts before the other is due. On the board a
task that still waits for open tasks shows ⛓ with their number. Clicking a task opens it. **Charts** shows the plan's tasks by status
(not started, in progress, late, completed), per bucket, per person and by
priority. Plan tasks assigned to you that are due today or overdue also appear
in **My Day** under *From plans*, where they can be completed or opened. The
plan overview shows each plan's open and late tasks and what is assigned to
you (up to 1,000 tasks, the ones due first); a person gets a notice when
assigned. Somebody who has left the library drops out of a task the next time
it is saved. At most 200 plans per library, 5,000 tasks with 20 MB of text per
plan and 500 comments per task.

*New plan* can start from a template: three come with the server (project,
event, onboarding, in the language of the web app) and editors save any plan
under **⋯ → Save as template** in its library, where every member of the
library can use it (editors delete it). A template keeps buckets, labels and
tasks with title, notes, labels, priority, checklist, dates and what they wait for — not people,
progress, comments or attachments. Dates count in days from the plan's earliest
date and are moved to the start day chosen for the new plan. At most 30 buckets,
300 tasks, 2 MB, dates up to three years ahead and 100 templates per library.

A plan has its own address
(`/tasks#plan=<id>`). Endpoints: `GET /mail/api/plans`, `GET
/mail/api/plan?id=`, `POST /mail/api/plan` (`{ "drive", "name", "bucket" }`, or with `"template":
<id>` or `"spec": { "labels", "buckets": [{ "name", "cards": [{ "title",
"notes", "labels", "checklist", "priority", "startDay", "dueDay", "after" }] }] }`
— `after` lists positions of other tasks in the template — and
`"start"`), `GET /mail/api/plan/templates`, `POST /mail/api/plan/template`
(`{ "plan", "name" }`), `POST /mail/api/plan/template/delete`,
`POST /mail/api/plan/update` (`{ "id", "name"?, "labels"? }`), `POST
/mail/api/plan/delete`, `POST /mail/api/plan/bucket` (`{ "plan", "id"?, "name"
}`), `POST /mail/api/plan/bucket/move` (`{ "id", "index" }`), `POST
/mail/api/plan/bucket/delete`, `POST /mail/api/plan/card` (`{ "card": {
"id"?, "planId", "bucketId", "title", "notes", "assignees", "labels",
"checklist", "priority", "progress", "start", "due", "dependsOn" } }`), `POST
/mail/api/plan/card/move` (`{ "id", "bucket", "index" }`), `POST
/mail/api/plan/card/delete`, `GET /mail/api/plan/card/detail?id=` (comments
and attachments), `POST /mail/api/plan/card/comment` (`{ "id", "body" }`),
`POST /mail/api/plan/card/comment/delete`, `POST /mail/api/plan/card/attach`
(`{ "id", "item" }` or `{ "id", "url", "name" }`), `POST
/mail/api/plan/card/attach/delete`.

**Settings** (gear icon) — change your display name, directory details,
signatures and undo-send time, see your storage (mail by folder and files, each against the quota,
with the recycle bin, older file versions and the largest files listed), set an
out-of-office auto-reply (with separate texts for internal and external
senders), change your password, turn on two-step sign-in with an
authenticator app, and manage app passwords for mail apps (see `admin.md`;
with two-step sign-in on, mail and sync apps take app passwords only).
With two-step sign-in on, the sign-in page asks for the code after the
password. The storage overview is `GET /mail/api/storage`.

**Multiple addresses** — a mailbox can have several e-mail addresses
(aliases); mail to any of them arrives in the one inbox. An administrator
assigns aliases in the Admin Center or with `ondura-server alias add`. When a
mailbox has more than one address, the composer shows a **From** picker so you
can choose which address a message is sent from. Any address that arrives in
your own inbox may be the sender as well, without adding it as an alias:
plus addresses (`name+news@example.com`) and, with a catch-all alias
(`@example.com`), every address of that domain that belongs to nobody else.
This holds for the web app, the client API (`/submit`) and SMTP submission;
`GET /api/v1/me` lists the domains under `catchAll`.

## Forms and surveys

*Forms* (`/forms`) puts questions together — short and long text, choice
(optionally shown as a drop-down list), multiple choice, rating (3–10 stars,
default 5), **scale** (a row of numbers from 0 up to 1–10 with labels at its
ends; the answers show the average and, for 0–10, the Net Promoter Score),
number, date, **Likert scale**
(statements rated on a scale of 2–10 levels; required means every line),
**ranking** (put 2–50 options in order with arrows; answered once moved, or
always when required) and **file upload** (one file per question, up to a
chosen 1–25 MB) — each optionally required, with a title and description,
and answers them through a link (`/forms/f/<32 hex>`). Choice and multiple
choice can allow an answer of one's own (*Other*, up to 300 characters, one
per answer); the answers list those texts besides the counts. A form can
carry an accent colour (`color`, `#rrggbb`), shown as a band on its page.
The Ondura client's *Forms* app edits the same forms (see
`docs/client-api.md`).

**Sections and branching:** a *section* starts a new page with a title and
text. Answering goes page by page (*Next* / *Back*; *Send* on the last
page of the person's path). A choice question can send each answer on to a
later section or to the end of the form (*Branching*); a section can say
where to go after it (*Then*). Only forward jumps are kept, so every path
ends. The server follows the same path (`forms::path`): questions off a
person's path are neither required nor kept.

**Quizzes:** with *Quiz* on, choice, multiple-choice, number and short-text
questions get a right answer (the option, the set of options, the number,
or accepted texts — spaces and case don't matter), points (default 1) and
an optional explanation. People answering never see them (`forms::public_spec`
strips `ans` and `why`); the server scores each answer (`forms::score`).
After sending, people see their points and — unless *Show people their
result* is off (`reveal`) — which questions were right, the right answers
and the explanations. *Answers* shows the average points, per question the
right answer and how many got it right, and ✓/✗ and points per answer; the
CSV gets a points column.

**Uploads** go up as soon as a file is chosen (`POST
/mail/api/form/<link>/upload?q=<question>&name=&type=`, the file as the
body, same rules as answering: open form, sign-in when needed; size checked,
scanned for viruses when scanning is set up) and are kept under
`<files>/form-files/<form>/` (table `form_files`); the answer names the
upload and it becomes part of it. Uploads never sent are removed after a
day (daily job, which also removes files of forms that are gone); at most
200 waiting uploads per form. The owner downloads them from the answers
(`GET …/forms/<id>/file/<token>`, as an attachment in a sandbox); deleting
answers or the form deletes their files.

Settings: who may answer (people of the organisation, signed in — before that
the link shows the title only, not the questions — or anyone
with the link; then a name is asked optionally), one answer per signed-in
person, taking answers or not, no more answers after a day, a bell notice
for each answer (`act_form_response`, opening the answers) and the text
shown after sending. *Answers* shows per question the counts of each option
(per statement for Likert scales), the average place of ranked options,
the average of ratings and numbers, the uploaded files and the latest
texts, grouped by section, then every answer in a table (each can be
deleted, or all); *Export (CSV)* gives them as a file (UTF-8, `;` in
German, formula-like cells neutralised; rankings as `A > B > C`, Likert as
`statement: level; …`, files by name). Answers are checked on the server
against the questions (options, ranges, dates, rankings complete, uploads
of this form and question, required ones on the path). Up to 500 forms per
person, 100 questions per form, 20,000 answers per form (an answer up to
256 KB, all answers of a form up to 50 MB, their files up to 20 GB; after
that the form takes no more until some are deleted); a person's forms
go with the account. Tables `forms` (spec as JSON), `form_responses` and
`form_files` (`forms.rs`). Endpoints: `GET /mail/api/forms`, `POST
/mail/api/forms` (`{ "id"?, "title", "spec" }`), `POST …/forms/delete` (`{
"id" }`), `GET …/forms/<id>/responses`, `GET …/forms/<id>/csv?lang=`, `GET
…/forms/<id>/file/<token>`, `POST …/forms/responses/delete` (`{ "form",
"id"? }`); through the link, signed in or not: `GET /mail/api/form/<link>`,
`POST /mail/api/form/<link>` (`{ "answers": { "<question id>": … }, "name"?
}`; a file question's answer is `{ "f": "<upload token>" }`) and the upload
above.

## Booking pages

*Bookings* (`/bookings`, for accounts with a mailbox) makes pages like
Microsoft Bookings: anyone with the link (`/book/<32 hex>`) picks a free time
and books it. A page has a title, a description, the length of an
appointment (5–480 minutes), how often one may start (every n minutes), time
kept free before and after other appointments, a place, optionally an Ondura
Meet link, and weekly bookable hours (several ranges per weekday) in the
owner's time zone (the account's, else the server's). It also says how many
hours ahead at least and how many days ahead at most one can book, at most
how many bookings a day (0 = any) and whether it takes bookings at all.

**Teams and services:** a page can list the people who take its bookings
(accounts with a calendar here; empty: the owner alone) and offer several
services, each with its own name, length, description and the people who
give it (none ticked: everyone). Visitors choose the service and — when
*People choose whom they book* is on — a person or *Anyone*. Free times are
those when at least one of them is free; *Anyone* gives the booking to the
free person with the fewest bookings that day. The meeting then goes into
that person's calendar with them as organizer (the per-day limit counts per
person), they and the page's owner get a bell notice, and both see it under
the page (with service and person) and can cancel it. The service of a
booking is kept in `booking_services`; `GET /book/<link>` takes
`service=` and `staff=` and answers `services` and `staff`, `POST` takes
`service` and `staff`.

**Colleagues are asked first.** A page shows anyone with the link when its
people are free and sends invitations in their name, so whoever is named in
the team of somebody else's page gets a bell notice (`act_booking_ask`) and
the question at the top of their *Bookings*: *Agree*, *Decline*, and later
*Leave*. Until they agree nothing of theirs shows on the page and nobody can
book them. The page's owner sees who hasn't answered and gets a notice with
the answer (`act_booking_yes`, `act_booking_no`). A no stays when the owner
takes the person out and in again; the person can still agree later.
Bookings made before somebody left stay in the calendar. Shared mailboxes
and rooms, where nobody signs in, can be named by who has full access to
them and may send as them, and take bookings as long as that is so. Teams of
pages made up to 1.1.100 count as agreed. Table `booking_staff` (page,
account, `asked`/`yes`/`no`); `GET /mail/api/bookings` answers `teams` (pages
of colleagues that name this account: `state`, own `bookings`) and `team` in
each page (`email`, `name`, `state`, `gone` without a calendar here), `POST
…/bookings/team` (`{ "id", "join" }`) answers.

Free times are the bookable hours minus everything busy in all of the
owner's calendars (free and cancelled items left out, with the buffer) and
minus days that are full; the page loads 14 days at a time (*Later* for
more) and shows them in the visitor's own time zone. Booking asks for a name
and email address (filled in when signed in) and an optional note; the
server checks the time is still free under a lock (otherwise 409), makes a
meeting in the owner's default calendar (organizer the owner, the person who
booked as accepted attendee, the note and a cancel link in the description,
the Meet link as place and online-meeting link when wanted), sends the
invitation by mail and leaves a bell notice (`act_booking`). Nobody checks
whether the address belongs to whoever typed it, and the mail goes out in the
owner's name. So it says what was booked and under which name (at most 100
characters, no web address), but not the note: that stands only in the
owner's calendar. The cancel link
(`/book/c/<32 hex>`) shows the appointment and cancels it: the meeting goes,
its Meet link too, a cancellation is mailed and the owner gets a notice
(`act_booking_cancel`). The owner sees the upcoming bookings under each page
and can cancel them too. One address can hold three open bookings per page;
a page takes up to 1,000 open bookings, a person up to 50 pages. Deleting a
page leaves booked meetings in the calendar; an account's pages go with it,
and while an account is turned off nobody can book a time with it.
Tables `booking_pages` (spec as JSON) and `bookings` (`bookings.rs`).
Endpoints: `GET /mail/api/bookings`, `POST /mail/api/bookings` (`{ "id"?,
"title", "spec" }`), `POST …/bookings/delete` (`{ "id" }`), `POST
…/bookings/cancel` (`{ "id" }`); through the link, signed in or not: `GET
/mail/api/book/<link>?from=` and `POST /mail/api/book/<link>` (`{ "start",
"name", "email", "note"? }`), `GET`/`POST /mail/api/book/c/<cancel link>`.

## Document archive

*Archive* (`/dms`) keeps documents such as letters, invoices and contracts
apart from Files: each one gets a title, a date, a correspondent (who it is
from), a document type, tags, an archive number and a note, and the archive
reads its text so that it can be searched. Every account has its own archive.

**Getting documents in:** drag files into the app or use *Add documents*;
in Files, *Move to archive* in the menu of a file, a folder or a selection
moves them over (folder names can become tags, and a copy can stay in Files;
otherwise they go to the Files recycle bin), up to 5,000 files and folders at
once; in Mail, the archive button next
to an attachment files it. A file the archive already has (same SHA-256) is filed
too but marked as a duplicate; the "Duplicates" view lists them, and "Delete
duplicates" moves them to the bin while the oldest copy of each file stays.
Selected documents can be marked done, assigned again, given a correspondent,
type, tag or date, taken out of a tag, put back into the inbox, deleted,
restored or deleted for good in one go.
Text comes from the file itself (PDF via `pdftotext`, Word, Excel,
PowerPoint, OpenDocument, RTF, text); scans and photos are read with
Tesseract OCR when the server has it (`tesseract-ocr` plus language packs
such as `tesseract-ocr-deu`; the Debian package recommends them), in the
background. The date of the document is taken from the first date in the
text (`12.03.2024`, `2024-03-12`, `12. März 2024`, `March 12, 2024`, …).

**Starter set:** the first time an owner opens the archive (or files
something), it gets the inbox tag and common document types (invoice,
payment reminder, quote, contract, termination, official notice, bank
statement, payslip, insurance policy, receipt, certificate, letter) and tags
(tax, important, home, car, health, insurance, finance, work, utilities,
phone & internet, warranty), named in German for German apps and in English
otherwise (`dms/defaults.rs`, table `dms_seeded`). They are learned labels
with *start words*: until the archive has learned a label from at least two
checked documents, it is assigned when one of its start words occurs (the
label whose words fit most often, then earliest, wins); learned predictions
come first. *Add common types and tags* in the label dialog (`POST
/mail/api/dms/defaults`, `{ "archive"?, "lang" }`) adds what is missing.

**Inbox and learning (as in Paperless-ngx):** new documents get the inbox
tag and wait in *Inbox*. Each correspondent, type and tag has a matching
mode: *Auto* (learned), *Any*/*All of these words*, *Exactly this text*,
*Regular expression*, *Similar text* or *Never*. Rules are applied first;
everything on *Auto* is then predicted from the documents that have left the
inbox, that is, the ones a person checked. The model (TF-IDF over words and
word pairs, nearest centroid per label, a "none" class for correspondent and
type, one-against-the-rest for tags) is trained per archive in the
background when something changed and kept in `dms_models`; it starts once
three documents are checked, and a label needs two documents before it is
assigned. It learns from the beginning of the newest 5,000 checked documents
and then rests for twenty times as long as that took, unless somebody presses
*Learn now*. *What the archive has learned* shows the leave-one-out hit rate
and how many automatic assignments people kept. Assignments made
automatically are marked *auto* until the document is confirmed with *Done*;
they never change what a person has set, also when both happen at the same
moment.

**Limits:** 200,000 documents and 2,000 labels of each kind per archive, 100
tags per document, the first million characters of its text. The rules have
three seconds for a document: *Regular expression* and *Similar text* look at
its first 100,000 characters, and in an archive with a great many of them the
last ones may not get their turn. *Assign again* for a selection works for a
minute; the answer says how many documents it got to. OCR reads a document
for at most ten minutes, and the archives take turns, so somebody's thousand
scans don't keep others waiting.

**Sharing:** *Share archive* gives others the whole archive, to read or to
file (add, assign, delete); documents can also be shared one by one (read or
edit title, date and note). People get a notification. Shared archives show
up in the archive picker, single documents under *Shared with me*.

Deleted documents stay in the archive's recycle bin for 30 days. Files live
under `<data_dir>/dms/<owner>/` and count towards the account's quota
together with its drive. Tables: `dms_docs`, `dms_labels`, `dms_doc_tags`,
`dms_shares`, `dms_models` (`dms/`). Endpoints under `/mail/api/dms/…`:
`archives`, `docs`, `doc` (GET/POST), `doc/delete|restore|purge|reassign`,
`bulk`, `labels`, `label`, `label/delete`, `defaults`, `shares`, `share`, `share/delete`,
`learning`, `learn`, `next-asn`, `upload`, `from-drive`, `from-mail`,
`file/<id>`, `thumb/<id>`.

### Paperless apps

The archive also answers the REST API of **Paperless-ngx**, so the Paperless
apps work with it: Swift Paperless (iPhone, iPad), Paperless Mobile
(Android), Paperparrot and other programs written for Paperless-ngx. In the
app, enter the server's address (for example `https://mail.example.com`,
without a path) and sign in with the account's address and password, or with
an app password. Accounts that may use only app passwords in apps (or that
need two-step sign-in) sign in with an app password; in Swift Paperless the
*Token* sign-in takes one directly.

The app sees what the web app shows: its own archive, archives shared with it
(their correspondents, types and tags carry the owner's name, for example
*Invoice (Anna Berg)*) and documents shared one by one. It can search and
filter, view, download and upload documents, change title, date,
correspondent, type, tags and archive number, take documents out of the inbox
(the archive learns from that as in the web app), add and remove notes, move
documents to the recycle bin and restore them, and create, change and delete
correspondents, types and tags. Rights are those of the web app: an archive
shared to read stays read-only in the app. Uploads and new labels go into
the person's own archive; uploaded documents are assigned and wait in the
inbox like any other. The note of a document appears as one note; new notes
are added below it.

Not there (empty lists): storage paths, saved views, custom fields, share
links, mail rules and workflows. What the archive doesn't do (setting
permissions, rotating pages) is refused rather than answered with "OK".
Thumbnails need `pdftoppm` for PDFs, as in the web app.

A list tells at most 1,000 documents at a time (`next` leads to the others,
and with `fields=id` it is 100,000) and at most 16 MB of their texts: the
texts that don't fit are shortened, as with `truncate_content`. A request can
name 5,000 documents; all of them are changed, or none when one isn't there
or not the person's to change. Whom an archive or a document is shared with
is told to its owner; others find only themselves in the list.

How it works: every path under `/api/` except Ondura's own `/api/v1/…` is
this API (`dms/paperless.rs`), while the Archive feature is on. The server
says it is Paperless-ngx 2.20 with API version 9 (`X-Version`,
`X-Api-Version`) and refuses newer API versions with `406`, so the apps fall
back to version 9. `POST /api/token/` (`{ username, password }`) answers with
an app password of the account (named *Paperless app*, listed and revocable
under *Devices and sign-ins*), which the app then sends as `Authorization:
Token …`; signing in with an app password gives back that same one. HTTP
Basic works too. Upload status (`/api/tasks/`) is kept in memory for a day.
Behind a reverse proxy, `/api/` has to reach Ondura like the rest.

## Turning it off

Webmail is on by default. To disable it, set `webmail = false` in the `[http]`
section of the configuration and restart the service; `/mail` then returns
404 and `/` redirects to the Admin Center instead.

```toml
[http]
webmail = true   # set to false to disable browser webmail
```

## Security notes

- The session cookie is `HttpOnly`, `SameSite=Strict` and (over HTTPS)
  `Secure`, scoped to `/mail`. Mutating requests require an `X-Ondura-Mail`
  header, which blocks cross-site requests.
- Each mailbox only ever sees its own items; every lookup is checked against the
  signed-in user.
- A contact, task, note or event has at most 16 MB. Lists of contacts, tasks and
  notes show the newest 20,000 with up to 48 MB together, so a mailbox somebody
  has filled still opens; mail apps get everything, in portions.
- Serve webmail over HTTPS only. Behind a TLS-terminating reverse proxy, set
  `behind_proxy = true`.

**Meetings** — adding attendees to a calendar event turns it into a meeting:
saving it sends an iCalendar invitation (iMIP `METHOD:REQUEST`) to each
attendee, an update raises the meeting's sequence so clients accept it, an
attendee taken off the list gets a cancellation, and deleting the meeting — or a
single occurrence of it — sends a cancellation, as ActiveSync clients expect.
The editor lists each attendee's response. Below the attendees an availability view
shows everyone's busy times for the meeting day next to the chosen slot, and
**Next free time** moves the meeting to the first weekday slot within working
hours (07:00–20:00) when everybody with known availability is free. Accounts on
the same server always share their free/busy times; event titles appear only
for calendars shared at least for reading.
Attendees accept, decline or tentatively accept from the invitation, which
sends a reply back to the organizer; incoming invitations and replies update
the calendar automatically on delivery, changes and cancellations when they
come from the organizer (see *Meeting messages*).
