# Security

This document describes Ondura Server's security model, the hardening that is
in place and the known limitations, so operators can judge the server's
posture before deploying it.

## Reporting a vulnerability

Please report suspected vulnerabilities privately to
`niklas.linz@mirranet.de` rather than opening a public issue. Include the
affected version, a description, and a reproduction if possible.

## Security model

Ondura Server is a single multi-tenant daemon. The trust boundaries are:

- **Anonymous network peers** on port 25 (inbound SMTP). These are untrusted.
  They may submit mail for local recipients only; relaying to foreign domains
  is refused.
- **Authenticated mailbox users** over EWS, ActiveSync, Autodiscover and SMTP
  submission (587/465). Authenticated, but each user is confined to their own
  mailbox and to mailboxes explicitly shared with them.
- **Administrators** over the Admin Center (`/admin`). A mailbox flagged
  `is_admin` may manage the whole deployment.

All request bodies — WBXML, SOAP XML, MIME, iCalendar — are parsed from
untrusted input and are treated as hostile. These parsers are exercised by
randomised smoke tests on every CI run and by coverage-guided fuzzers; see
[docs/fuzzing.md](docs/fuzzing.md).

## Hardening in place

- **Memory safety.** Written in Rust. Whole classes of buffer-overflow bugs
  typical of C mail servers do not apply. The only `unsafe` code are the calls
  to the system for the user id, free disk space, the machine's own network
  addresses and the box for outside tools; none of them is given anything
  from outside.
- **Transport.** TLS via rustls with safe default protocol versions (TLS 1.2
  and 1.3) on every listener. The certificate is reloaded automatically when it
  changes on disk (certbot-friendly), and only together with its own key: a
  half-finished renewal doesn't end up in front of every connection.
- **Passwords.** Hashed with Argon2id, verified with constant work for unknown
  users so accounts can't be probed by timing. A short-lived in-memory login
  cache is keyed by a salted hash of the password and dropped on a password
  change. Password checks run off the async workers, so they can't stall other
  requests. Generated passwords draw every character with equal probability.
- **Login throttling.** Ten failures per account and address in fifteen
  minutes (whichever of its names is used),
  and fifty per address across all accounts (against password spraying). Every
  mail protocol and the web app pass the client address. An IPv6 address
  counts as its /64 network, which one host can send from.
  `X-Forwarded-For` is only honoured from configured trusted proxies, so the
  address can't be spoofed.
- **Sessions.** 256-bit random tokens; the server keeps only their SHA-256
  (app passwords likewise), so a copy of the database holds nothing that
  signs in. The cookie is
  `HttpOnly`, `SameSite=Strict` and `Secure` (when served over HTTPS). Mutating
  web and collaboration calls also need a custom header and a matching
  `Origin`, against cross-site request forgery. A password change or reset
  (also `user passwd`) ends the account's other sessions, and turning an
  account off ends all of them. Notifications belong to the session of the
  browser that asked for them; ending it ends them.
- **Open connections.** What stays open doesn't outlive the sign-in it was
  opened with: IMAP, POP3 and the clients' push socket look every half minute
  or minute whether the password, app password, session and account still
  stand, submission does for every message, and a shared document whether the
  share or link still does. Otherwise they are closed.
- **Sign-ins under way.** A passkey challenge, the way out to a single
  sign-on provider and an app's request to sign in through the browser are
  signed by the server and not stored (`tickets.rs`): strangers can start as
  many as they like without filling anything or pushing out others. Allowing
  an app takes the confirmation page itself, a form on another site can't do
  it. The app password is made when the app fetches it and is never written
  down readable.
- **Logs.** Text from outside is written on one line with control
  characters shown as `\n` and the like, so nobody can add lines of their
  own.
- **SMTP.** No open relay: port 25 takes mail for local domains only, relaying
  needs authentication on the submission ports, and submission refuses a
  spoofed `From`, also a second address or a second `From` line next to an
  allowed one. SPF, DKIM and DMARC are evaluated on inbound mail (DMARC
  optionally enforced). The domain in `From` is read in every way that a mail
  program might read it, so an odd spelling doesn't get around its policy; a
  message that names several domains there, or one that can't exist, or that
  has a second `From`, is refused like one that fails. A DKIM signature counts
  only if it covers `From`. A message that can't be
  checked, since the DNS has no answer for a record, isn't let through on
  that account: with `p=reject` it has to come again later, with
  `p=quarantine` it goes to Junk Email. Outbound mail is
  DKIM-signed, and every signed header name is covered once more than the
  message has it: whoever passes a message on can't put a second `Subject`,
  `From` or `Content-Type` in front of it under a signature that stays valid
  (RFC 6376, 8.15). Header values with
  control characters are encoded, so a display name can't inject headers.
  Per-command and TLS-handshake timeouts bound slow-loris behaviour; size and
  line limits bound memory per connection. From other servers a message ends
  only at `<CRLF>.<CRLF>`, and outgoing mail is sent with CRLF line ends
  throughout, so a second message can't be smuggled in behind a bare line
  feed (SMTP smuggling). Line ends are settled before anything is checked, on
  the way in and out: a lone carriage return becomes a space in the header
  and a line end in the text, so the sender check, the virus scanner and the
  transport rules read the same message as the one who gets it. Only the
  signature checks of incoming mail see its bytes as they came.
  `Authentication-Results` lines that a message brings along under this
  server's name are removed.
- **Outbound TLS.** Domains that publish DANE records (TLSA) get their mail
  only through a server with one of the certificates named there, and domains
  with an MTA-STS policy in `enforce` mode only with verified TLS to a listed
  MX; else the message waits. Other domains get opportunistic TLS, as is
  usual between mail servers. A policy holds for the time it names (at most a
  year), also over a restart and when it can't be fetched again: whoever
  could tamper with a delivery could block that request too. Domains that get
  mail are asked again once an hour, so a changed policy counts soon.
- **DNSSEC.** What DANE goes by is signed, and the server checks that itself,
  from the root keys it brings along down to the record (`dnssec/proof.rs`):
  the DNS server in between can't make anything up, nor hide that a record or
  a signature is there. An answer that isn't proven to be right or to be
  unsigned is no answer, and the mail waits. Proofs that the machine's DNS
  servers lose are asked for once more at those of the domain itself, on
  public addresses only. Only if no DNS server of the machine passes
  signatures on, which is tried out with names that are known to be signed,
  mail goes without DANE; if they did before, that takes an hour. The tests
  make up answers out of all signed parts that zones of every kind have to
  offer and compare what is believed with the truth. The work for one answer
  is bounded: 64 signatures, and names hashed at most 100 times (RFC 9276).
- **Untrusted input.** WBXML, SOAP XML, MIME, iCalendar and office files are
  parsed as hostile input: the WBXML decoder rejects nesting deeper than 100
  levels, the XML reader is a patched quick-xml that is not quadratic on
  duplicate attributes, IMAP lines and literals are capped (64 KiB / 64 MiB;
  8 KiB and 64 KiB before sign-in), and so is a whole IMAP command, which
  literals can carry on over any number of lines. Asking for a message, or a
  part of it, many times in one command is answered once.
  Nothing a request or a file nests is followed without end, because a
  stack that runs out ends the whole server and not only the request:
  XML trees (EWS, CalDAV, CardDAV, WebDAV searches, SAML answers, Word,
  Excel, PowerPoint and OpenDocument files) stop at 200 levels, a message
  attached to a message stays a closed file until somebody opens it (transport
  rules look into three, one in the other), and wildcard patterns (IMAP
  `LIST`, WebDAV search) are matched without recursion.
  Numbers a file or the browser names (column spans, merged areas,
  digits of a number format, a PDF's object numbers and row lengths, a
  picture's size) never decide how much memory is set aside: running out
  of it ends the server as well. `office_robustness.rs` makes every number
  in sample files and editor text huge, one name at a time, and a picture
  that would take more than 512 MB to decode gets no preview; what is packed
  inside a picture, such as its colour profile, is limited as well. Should a
  file end the server all the same while its preview is made or its text is
  read, it counts as unreadable after the third time instead of doing it
  again after every start.
  Text is never cut at a byte that may lie inside a character, and dates
  outside the years 1 to 9999 aren't accepted: `hostile_text.rs` puts odd
  characters and numbers at every position of invitations, contacts, mail,
  certificates and documents.
  The parsers run in randomised smoke tests on every CI run and in
  coverage-guided fuzzers; see [docs/fuzzing.md](docs/fuzzing.md).
- **Large invitations and headers.** What anyone can send by mail costs the
  server about as much as it is long. Of a calendar text at most 50,000
  events are read, with 5,000 people and 10,000 changed dates each; the
  dates of a series are calculated and not counted up from its start, so one
  that began in the year 1 opens as fast as a new one. A message brings at
  most 100 meetings into the calendar, a room answers ten and looks at its
  calendar once for each. Lists of messages carry the subject, recipients and
  references shortened (2,000 characters, 5,000 people), as they are loaded
  for every row; the message itself keeps everything. `hostile_text.rs` tries
  such texts with a limit on the time. Free/busy times and calendars are given
  for at most two years at once.
- **Taking messages apart.** Messages are read by `mimeparts.rs` only, which
  uses the pieces of the mail library but not its loop: that one follows
  whatever a message asks for. A separator that never comes is looked for
  once, and one with more than 10,000 parts, over 5,000 lines of header or
  more than 1 MB of it isn't read at all: from other servers and from mail
  programs it is refused (`554 5.6.0`). After a hundred servers a message is
  taken to go round in a circle (`554 5.4.6`). Ten DKIM signatures are looked
  at. What is long to read doesn't hold up the other connections.
- **Files.** Who may see a file is decided in one place for the web app,
  the sync clients, links and the browser editors, with the permissions of the
  folders above it and whether it waits for approval. In a library that
  requires approval a file waits from the moment its contents are there, however
  it got there; what a guest sends through a link counts as the guest's, also
  when an owner made the link. New contents take the place of the old ones as a
  whole and are scanned for viruses before that. Nothing is stored that would
  leave the disk, on which the database and the mail often are too, without
  room. Deleting for good works only on what is in the recycle bin, so it
  can't be used to go past a colleague's check-out.
- **Sync clients** make a device look like what they are told. A failure of
  the database or the disk is therefore an error for them and never a missing
  file or a shorter list, an upload in pieces that isn't complete becomes no
  file, and a file that someone else changed meanwhile isn't replaced when the
  client says which one it knows. Lists, searches, copies and unfinished
  uploads have limits, and a search ends after ten seconds.
- **What an error says.** Whoever asked is told why something wasn't done only
  when the reason is the server's own ("The name is taken."). What the
  database, the disk or a library says names statements, paths and addresses.
  It goes to the log, and the answer is that something went wrong here. The
  log names the database without the password its connection string can have.
- **Whom the spam filter trusts.** Mail from a contact goes past the filter,
  so a contact counts only with its complete address.
- **Text from senders in what the server writes.** A subject, a name or
  an address can decode to anything, line breaks and zero bytes included,
  and a message's bytes need not be text at all. None of it can end the
  place it is written into: addresses with control characters, spaces or
  angle brackets never reach an SMTP command (refused at `MAIL`/`RCPT`,
  at submission and again before sending on), header text is kept as one
  line when a message is stored, IMAP quoted strings carry no line breaks
  and literals are written as bytes of exactly the announced length,
  ActiveSync text carries no zero byte (which ends a WBXML string),
  iCalendar and vCard lines carry no control characters, and PostgreSQL,
  which has no zero byte in a text, gets a replacement character, so a mail
  with one is stored and not turned away.
- **S/MIME work.** What a signed or encrypted message makes the server
  compute is bounded, because its sender picks the certificates and key
  blocks in it: RSA keys over 16,384 bits or with a public exponent over
  64 bits are refused, the search for a path to a trusted root looks at
  the first 32 CA certificates, goes six intermediates deep and checks each
  pair's signature once, at most eight key blocks addressed to the reader
  are opened, and a structure with more elements than a message of its size
  can need is refused (each takes many times its own size in memory). The
  parts of a key file (PKCS#12) share 20 million rounds of key derivation.
- **SHA-1 and MD5 prove nothing.** Two texts, certificates or PDF files with
  the same SHA-1 hash can be made, so a signature over one doesn't count:
  not for a message or a PDF, not for a certificate, a revocation list or a
  SAML answer.
- **The right revocation list.** An issuer with many certificates splits its
  list and signs every part, and lists come without encryption. So a list
  counts only for the certificates it says it is about; otherwise somebody on
  the way could hide a revocation behind another genuine list.
- **Key files.** `smime.key`, `secrets.key` and `vapid.key` are made once. If
  one can't be read, the server says so and doesn't write a new one over it,
  which would lose everything sealed with the old one.
- **Secrets in the database.** What the server has to use again can't be kept
  as a hash: the private keys for DKIM and federation, the keys of two-step
  sign-in, its passwords for the directory, single sign-on, the TURN server
  and GIPHY. They are sealed (AES-256-GCM, each for its own place) with
  `secrets.key` in the data directory, so a copy of the database alone, like a
  dump, doesn't give them away. Passwords, session tokens, app passwords and
  recovery codes are hashes. Whoever can read the data directory as well can
  open what is sealed, since the server has to do so by itself; keep it private,
  and on an encrypted disk if others get at the machine. The database has the
  mail and everything else people keep here in readable form.
- **What encrypted mail gives away.** Hidden (Bcc) recipients of a message
  the web app encrypts get a copy of their own, as the certificates a
  message is encrypted for can be read by everybody who gets it. Transport
  rules and the virus scanner look at it before it is encrypted.
- **Redacted PDFs.** Redacting a PDF and removing pages from one take the
  content out of the file, not only out of view: text, pictures, forms,
  drawings, field values, and copies of them in previews, bookmarks and texts
  for screen readers. What can't be read isn't redacted halfway but refused
  (see [docs/cloud.md](docs/cloud.md)).
- **Password hashing.** Argon2id; no more passwords are hashed at once
  than there are processors (at most 16), so sign-in attempts from many
  addresses can't take memory by the gigabyte.
- **Connection limits.** Every listener has a limit in total, per address
  and per account ([docs/admin.md](docs/admin.md#connections-and-memory)
  has the numbers; addresses of the own network have none, a reverse proxy
  or a gateway may stand there for everyone). When all connections are in
  use the next one still gets in: it takes the place of one without a
  sign-in from the network that holds most of them, so a few hosts can't
  shut out everybody else. And a connection has to be for something. Mail
  programs have three minutes to sign in, browsers one to send a request;
  a line, a reply and an upload have to arrive in time as a whole, not only
  byte by byte; an SMTP connection ends after 100 commands or refused
  recipients that led to no message. WebSockets count like any connection,
  are asked every minute whether anybody is still there, and make room for
  others when nobody is signed in on them.
- **What is on its way.** Requests, messages and IMAP literals being
  received and answers being sent stay in memory until they are through.
  They count from the first byte, per network and in total (at most a
  quarter of the machine's memory for mail and as much for the web), also
  over HTTP/2, where one connection has up to 100 requests. When it gets
  tight, whoever holds most has to give way; what then doesn't fit is
  answered `503` or `452` and comes again later. Pages that are the same for
  everyone are kept once, however many people load them at the same time.
  Unfinished chunked uploads count against the account's storage and are
  removed after two days.
- **Requests in JSON.** Small values take up to a hundred times their text
  in memory, and some requests are read before anybody has signed in. What a
  request is going to take is worked out before it is taken apart, refused
  above 64 MB, and counted in the same pool as uploads.
- **Everybody's turn.** An account, or an address without a sign-in, has only
  a few of its requests worked on at the same time (one less than there are
  connections for reading from the database), so somebody who sends hundreds
  of heavy ones at once waits for them alone. Requests that wait for news or
  for another program don't count.
- **Long lists.** Calendars, address books, tasks and notes are read from
  the database a few megabytes at a time, also where a request needs all of
  them. A calendar app that asks what is there gets the list without the
  contents being read, everything once however often its request names it,
  and at most 64 MB in one answer. When the database can't answer, the app
  hears "later" and never "nothing there", which would make it delete its
  copies. The Paperless apps are treated the same way.
- **Phones and Outlook.** One request can ask for hundreds of messages, for
  the same thing any number of times, and in a few bytes for a lot of text
  (WBXML's string table is refused for that reason). So each request has an
  allowance of what it may read and be told, counted in the same pool as
  uploads, and the rest comes with the next one. Requests that wait for
  news end when the password changes, access to the mailbox is withdrawn or
  the phone is blocked.
- **The document archive.** The database finds, sorts and counts, and an
  answer describes one page of what it found. A document has three seconds
  for all rules of its archive, whatever expressions people write (they are
  also matched without backtracking), and learning takes the beginning of the
  newest 5,000 documents, one archive at a time. Scans of all accounts take
  turns. Forms are taken apart in one pass over them, with a bound on their
  parts, since that happens before anybody has signed in.
- **What strangers leave behind.** Booking a time, answering a form and
  registering for a webinar without signing in are limited per address and
  hour, and a form takes only so much text and so many files in all, however
  many addresses they come from. So are the lines that refused mail, failed sign-ins and greylisting
  write into logs and tables, so nobody can fill the disk with them.
- **A disk that fills up.** Mail comes from anybody, and a database without
  room stops for everybody. So mail is put off while there is still enough
  left for the database to go on and for somebody to clean up, and files are
  refused before that.
- **Large messages.** Opening, answering and forwarding a stored message
  counts in the same pool as uploads, and so does what a message being
  written takes with it.
- **Downloads.** Stored files and folder archives are read from disk while
  they are sent, one piece at a time: a download costs the same little
  memory whether the file has a kilobyte or four gigabytes and however
  slowly it is read, also through a share link without an account. (Read
  whole first, six downloads of a 512 MB file held 3 GB.) Handlers that
  must have a whole file in memory (editors, signature check, filing into
  the archive) look at its size first.
- **Lists people fill.** Lists of a site, plans, notebooks, templates and
  signatures have a limit for their number and for the text in them, and what
  an overview shows is counted by the database instead of being loaded. Every
  reference between tables has an index (a test checks it): without one,
  deleting a list with thousands of entries reads the whole table for each of
  them, and nobody can write meanwhile.
- **What a message sets off.** What the server looks up for each message that
  comes in goes through an index: whether its sender is a contact, or which
  message a read receipt is about (at most 5,000 are kept for one). Otherwise
  anybody could make it read whole mailboxes with a few short mails. A search
  in Files reads the texts of one's own files and libraries only.
- **Gone for good.** The retention rules, *Empty Trash* and the like go through
  long lists one item after the other. Each is looked at again in the
  transaction that deletes it, so what somebody brought back meanwhile stays.
- **What the server remembers.** Lists that grow with what clients ask for
  have a bound: EWS notification subscriptions (32 per account, forgotten
  after six idle hours), app passwords (the 100 most recently used per
  account), remembered MTA-STS policies, time zone rules and per-domain
  federation counters. The single sign-on provider's discovery document is
  kept for ten minutes instead of being fetched for every sign-in someone
  starts.
- **Requests to other servers.** Addresses that people enter or that come
  with a mail (calendar feeds, link previews, push services, revocation
  lists, sender logos, MTA-STS policies, other Ondura servers) are only
  fetched from public addresses, which is checked after the name lookup and
  again for every redirect. The machine's own public addresses count as
  public on the web ports only: what else listens there is often meant to be
  shut off by a firewall, which doesn't see what the machine asks itself. A
  request has a deadline as a whole, not only for each read. Mail isn't
  delivered to a server that the recipient's domain places at a loopback,
  link-local, multicast or broadcast address.
- **Other people's pace.** A slow server or a broken message holds up only
  itself. Up to 20 messages are delivered at once, at most three of them to
  one domain and for at most 20 minutes per domain; other Ondura servers,
  push services and calendar feeds are served side by side. What makes a
  background job break off is noted in the log and left out, and the job
  goes on with the rest. A delivery attempt counts from its start, so a
  message isn't sent over and over when the result can't be written (a full
  disk).
- **Folders.** Mail folders and folders in Files are checked in the same
  transaction that moves them, so two people can't put two folders into each
  other at the same moment (whatever went from one to the next would never
  have come to an end). A mailbox has at most 10,000 folders, 50 levels deep;
  in Files it is 100 levels. Permissions and labels are looked up over all of
  them.
- **Waiting for the database.** A request that waits for a slow query or for
  someone else's change gives its thread to others, so a few heavy searches
  don't stop mail, calls and sign-ins.
- **While the database can't answer** (PostgreSQL starts again, or its machine
  can't be reached) nobody gets in, nobody is signed out, and nothing counts
  as missing. Other mail servers get a `451`, mail programs `NO [UNAVAILABLE]`
  or `-ERR [SYS/TEMP]`, everything on the web a `503`: "later", and never a
  wrong password, an unknown mailbox or an empty folder. Programs answer
  those by asking for the password, giving the message back or deleting their
  copies. A guard that can't ask (two-step sign-in, sign-in rules, app
  passwords, who is blocked, whether somebody has left the directory) stays
  shut. What waits to be sent or brought back leaves its queue only when that
  is done. A transaction with a refused statement in it is given up as a
  whole and says so, and settings that can't be read are not the same as
  none: without those of the Admin Center the server doesn't start.
- **Copies for mail apps.** Shared notebooks, site calendars and assigned plan
  tasks appear in phones and Outlook as copies, and deleting one there deletes
  the page or event for everyone. So a copy counts as deleted only when it is
  known to be gone, never because a query failed or a list was too long. What
  someone adds without the right to is moved to their own notes or calendar.
- **Script in the web app.** The web app and the Admin Center run only their
  own script: each response names it with a fresh nonce in the
  Content-Security-Policy, so markup that reaches a page some other way (a
  prepared office file, a name, a mail) can't run script, `on…` attributes or
  `javascript:` links. The other pages with a script (the guides, the page
  after connecting a Nextcloud app) name it by its hash. Stored files are
  never handed out as script (requests with `Sec-Fetch-Dest: script` and the
  like get `403`). The editors also take quotes and angle brackets out of a
  document's look values (fonts, colours, ids) when they read it, and use a
  colour only when it is one, so a prepared document can't lay something over
  the page or load a picture from elsewhere. A mail draft of someone else
  stays inside the message field, whatever its styles say.
- **HTML mail.** Shown in a sandboxed frame whose Content-Security-Policy
  blocks scripts and, until the reader allows it, remote pictures, styles and
  fonts (no tracking pixels).
- **Database.** Every query is parameterised; there is no SQL built from
  request data. Read connections are read-only, so a read path can never write.
  The id of a deleted account, conversation or file is never given to a new
  one, with either database, so nothing left behind opens the wrong thing.
- **Managed computers.** The Ondura agent runs only where the person agreed.
  It has an id and a secret of its own (stored as a hash), never a password,
  and reaches nothing but its WebSocket. The server can ask for two things: a
  version of Ondura, which comes from Ondura's releases and is installed only
  with a valid signature, and the computer's data. There is no way to run
  programs, read files or delete anything on a device, and phones are never
  sent the order to wipe themselves. What a computer reports is untrusted
  text with fixed limits.
- **Access control.** Mailbox isolation is enforced at the store layer: EWS
  checks access before touching an item or folder, every ActiveSync lookup is
  filtered by the signed-in user, so a guessed id of someone else's item is
  rejected (no IDOR). Only an administrator can take back a block, also for
  the person's own phone. When a phone asks whether an S/MIME certificate is valid, the
  answer is that of a real check, with revocation, and never a courtesy. Admin endpoints require an administrator. A typed
  address gives access only to the account it belongs to, never to the one
  that takes mail for addresses nobody has. A library folder with its own
  permissions can't be read or deleted through the folder above it.
- **Meetings.** Everyone invited knows a meeting's id, so the id alone
  changes nothing: updates and cancellations are sent for nobody else and
  count only from the organizer (or someone acting for them), an answer for
  the person who sent it, and a room goes by who really asks for it, not by
  the organizer the mail names.
- **Conversations.** Whoever joins sees the messages from then on, or as much
  of the earlier ones as whoever adds them sees, and nobody can pass on more
  than that. The same goes for the message an answer quotes and for notices
  about answers and reactions, which end when somebody leaves. A new message
  wakes only the apps of those in the conversation, not everybody's.
- **Links for people without an account.** The Admin Center's rules for
  public links hold for every kind of link, to files, libraries and
  documents. What such a link shows is checked at each request, and when the
  check itself fails (a busy database) the answer is no. A label that keeps
  something inside and the recycle bin count for everything below a folder.
  Meeting guests get names, no addresses, and no list of who waits outside.
- **Collaborative documents.** Every REST call and the WebSocket check access;
  changes need write access, renaming, deleting and sharing the owner. A
  document in a library belongs to the library: having made it gives nobody
  access after they left. Someone who has a document open loses it the moment
  they may no longer read it: every change of a table that decides about
  access (`RIGHTS` in `db.rs`, wherever in the program it is made) has the open
  connections look again before they take or pass on anything more. Frames
  are capped at 1 MiB and documents at 2,000,000 units; operation counts
  outside the `u32` range are rejected, one by one and added up; a client
  that falls behind gets a `reset` and reloads instead of drifting apart.
  Whoever may change a document, a guest with a link too, can't hold up
  the server with it: only one change of a document is made at a time, with
  a pause after one that took long; a change has to be based on one of the
  last 500 versions; and what waits for a slow reader, the cursors, the
  people in a document and the kept versions have limits
  ([docs/collab.md](docs/collab.md#limits)).
  The WebSocket is refused for a page of another origin: the session
  cookie is `SameSite=Strict`, but a page on another port or sub-domain of
  the server's site counts as the same site and would get it sent along.
- **Calls.** The built-in TURN relay sends only where a call can be: never
  to the server itself (loopback, or its own addresses other than the
  relay ports), nor to link-local, multicast or broadcast addresses, and
  to private networks only while `[turn] private_peers` is on (the
  default, for people in the server's network). Credentials come with
  every call, a meeting guest's too (once they are let in), so without the
  rule the relay would be a way to the UDP services the server can reach.
  A guest's relay port sends to a private address only where somebody
  signed in waits in a call (their browser named the address and the port),
  so guests reach the person they talk to and not the devices around them.
  What strangers send is answered without keeping anything (the nonce is
  worked out from their address, not remembered) and at most 500 times a
  second per address. One person gets a third of the relay ports and all
  guests together two thirds; a port has at most 100 peers in ten minutes.
  What browsers send each other to set a call up waits in memory: at most
  4 MB for one person, counted as what it takes there, and for a short time.
- **Federation.** A call from another server is checked against the key
  its domain publishes, so naming a domain makes this server look it up.
  What was found is kept for an hour, "nothing there" for five minutes
  (a forced new look waits as long), for at most 2,000 domains. Calls of
  strangers get 16 lookups at a time of their own, three of them per
  address, so they can't keep people here from finding a server; a call
  whose sender can't be looked up just then is answered `503` and comes
  again. A discovery document names a plain host and nothing else, and of
  an answer only the fields asked for go on to the browser. The other
  server speaks for its own people only: it can't accept a contact request
  it sent itself, nor change what someone here wrote, and requests waiting
  for an answer are bounded per person and domain. Where a domain's server
  is comes from its DNS records, as with mail: the target of the SRV record
  is believed without DNSSEC. For a partner domain, enter the server's name
  as well; then only that host with a valid certificate counts.
- **Full calendars.** Invitations and subscribed feeds let others put
  entries into a view, and a daily series comes once for every day shown.
  One view (web app, Exchange, free/busy) holds at most 20,000 entries and
  five million characters of descriptions.
- **Admin Center.** Mutating requests need the `X-Ondura-Admin` header; all
  server-supplied values are escaped, including in attributes; a
  Content-Security-Policy and the usual security headers are sent; every
  administrative action goes into an audit log. It takes only sessions it
  started itself: a session of the web app (which may come from single
  sign-on and lasts two weeks) doesn't open it, and its own session doesn't
  open the web app.
  A role that only reads mailboxes doesn't read held mail (litigation
  hold): that takes the right to change the mailbox, which no role has for
  an administrator's. A stored directory password or single sign-on client
  secret is used on only for the server it was entered for: saving or
  testing with another address asks for it again instead of sending it
  there.
- **Administrators.** Every account with administrator rights needs
  two-step sign-in (authenticator app or passkey); without it the Admin
  Center stays closed and mail apps take app passwords only.
- **Guessing codes.** Whoever is asked for a two-step code has given the
  right password. Five wrong codes end that for 15 minutes, and from the
  fourth time in a row on for twice as long each time, up to a day; with the
  same short break every time, one of a million codes would fit after some
  months. Every wrong code is in the audit log.
- **Mail apps and the second step.** IMAP, POP3, SMTP, ActiveSync, EWS
  and the Nextcloud surface can't ask for a code. An account whose
  password alone no longer opens the web app (authenticator app set up,
  or two-step sign-in asked for by a rule) is therefore refused there
  with its account password and signs in with app passwords. A sign-in
  rule can ask for app passwords without two-step sign-in as well.
- **App passwords don't multiply.** An app password reaches what its app
  needs (over `/api/v1` nearly all of the web app), but it can't change
  the password or make another app password without the account password.
  It does without the second step itself, so it can't take that away
  either: switching two-step sign-in off takes the account password and a
  code, and passkeys are added and removed in the web app only. A stolen
  one ends when it is revoked.
- **Accounts from a directory or an identity provider.** LDAP and SCIM may
  make, change and switch off accounts, but not take over what isn't theirs:
  an administrator's account made here stays with its password, the last
  administrator stays on, and an address given to a new person doesn't bring
  the mailbox of the one before. Names of groups are often chosen by
  anybody, so a list never gets an address such as `postmaster@` or
  `admin@` by its group's name: with the mail sent there, certificates for
  the domain can be ordered. Somebody who left is switched off first,
  whatever else in the request fails, and what isn't understood or can't be
  looked up is an error, never "nobody" or "everybody". The provider's token
  has 256 random bits, and only its SHA-256 is stored.
- **Members of lists and teams.** Who is on a list and what a team's member
  may open change in one transaction, so nobody who was taken out keeps the
  team's mailbox. A deleted account's addresses leave all lists with it.
- **Members of sites and libraries.** Whoever is taken out of a site leaves
  its libraries, its channels and the lists of folders with their own
  permissions in the same transaction, an owner like everybody else. (Such a
  list begins as a copy of the members; up to 1.1.100 people stayed on it, and
  owners stayed owners of the site's libraries.) The rule that a site and a
  library keep at least one owner is checked in that transaction too, so two
  owners can't take each other out at the same moment.
- **What strangers type isn't mailed.** Booking pages and webinars send mail
  to whatever address somebody enters, in the name of the page's owner. It
  holds what was booked and the name given (short, one line, no web address)
  and nothing else they typed; a note stands only in the owner's calendar.
- **Booking pages of a team.** Such a page shows anyone with its link when
  the people in the team are free, puts meetings into their calendars and
  sends the invitations in their name. Who makes the page can name a
  colleague, but the colleague has to agree first (`booking_staff`) and can
  leave again; until then nothing of theirs shows. A shared mailbox or a
  room, where nobody signs in to agree, can be named only by somebody with
  full access to it who may send as it.
- **External tools.** `ffmpeg`, `pdftoppm`, `pdftotext`, `tesseract` and
  `heif-convert` read uploaded files in a box of their own (`sandbox.rs`,
  Landlock and seccomp): the file system is read-only, only the system's
  directories, a few files of `/etc` and the one file being read are
  visible, never the data directory, the configuration or the TLS key; what
  they make goes to a directory of its own. They get no sockets, so neither
  the network nor PostgreSQL, which lets the server's user in without a
  password, and nothing of the server's environment but the search path,
  language and the like. CPU time, memory (4 GB) and output size are
  limited, and when the machine runs out of memory a tool is ended before
  the server is. On kernels without Landlock (before 5.13) they see the
  files the server's user sees; the rest holds there too. `tool_box.rs`
  starts a program in the box and has it try all of this.
- **Office files and PDFs.** The editors and previews read whatever people
  upload or share with a link, so each file is read and written in a process
  of its own (`officejob.rs`) that gets it through a pipe and can reach
  nothing else: no file at all, no sockets, no environment. It has a minute
  of processor time and 2 GB of memory; a file made to take more ends that
  one request, not the server. At most four such jobs run at a time, two of
  one account or share link, and what a file unpacks to and consists of has
  a limit too (`zipread.rs`, `xml.rs`). Reading the text of attachments for
  mail rules stops after 256 MB or a minute for the whole message, archives
  in archives included. In the browser the spreadsheet editor limits what
  formulas, conditional formats, filters and charts of a file may take, so
  that it can't freeze the tab of whoever opens it.
- **Process.** Runs as a dedicated unprivileged `ondura` user under a hardened
  systemd unit; binds the low ports through `CAP_NET_BIND_SERVICE` rather than
  running as root. The unit also keeps it to internet and local sockets,
  without new namespaces, realtime scheduling, the clock, the host name or
  the kernel log, and new files are not readable by other users
  (`UMask=0027`). `ondura-server certificate` and the certbot hook, which
  run as root, write the certificate files as files whatever the service
  left in that directory: they open nothing there through a link, and set
  owner and mode on the file they have open.

## Dependency advisories (`cargo audit`)

No known vulnerability applies (December 2026). `chrono` and `chrono-tz` are
flagged *unmaintained*, without a problem in them.

`mail-auth` is built without its report reader and its key generation, which
would bring `zip` and `rsa` along: DKIM keys are made and used with
`aws-lc-rs`, archives are read by Ondura's own `zipread.rs`.

## Deployment hardening checklist

- Serve the Admin Center over HTTPS only; never expose port 80 directly except
  as a redirect, or set `behind_proxy = true` when a TLS-terminating proxy sits
  in front.
- Keep the data directory private (`0700`, owned by `ondura`), and back up the
  database (mail, PIM data) together with that directory (the contents of
  files, the archive, the keys that open what is sealed in the database); see
  [Backup and restore](docs/admin.md#backup-and-restore). Keep the backups as
  private as the server.
- Publish SPF, DKIM and DMARC records for every hosted domain (`ondura-server
  dns`).
- Put the public listeners behind a firewall that permits only the mail and
  HTTPS ports; restrict the Admin Center to trusted networks where possible.
- On a server with no people in its own network, set `[turn] private_peers =
  false` so the call relay can't be pointed at internal addresses.
- Run the latest release; subscribe to this repository for security updates.
