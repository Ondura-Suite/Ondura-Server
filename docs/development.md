# Ondura Server – development

## Layout

```
crates/
  wbxml/            WBXML codec with the ActiveSync code pages (MS-ASWBXML)
  server/
    src/
      main.rs       command line, `serve`
      config.rs     config.toml
      app.rs        shared state (store, TLS, DNS)
      store.rs      SQLite: domains, mailboxes, folders, items, sync state, queue
      model.rs      calendar/contact/task/note model, expansion of recurring series
      mime.rs       reading and building MIME messages
      ical.rs       iCalendar (iTIP) reading and writing
      tzinfo.rs     Windows time zone rules from IANA zones (ActiveSync, EWS, VTIMEZONE)
      calendar.rs   meeting requests/replies/cancellations, rooms, free/busy
      smtp/         SMTP server, submission, local delivery, outbound queue, DKIM, DANE, rspamd
      dnssec/       DNSSEC for DANE: what a reply proves (proof.rs), a signed DNS for tests (testzone.rs)
      antispam/     built-in spam checks: blocklists, reverse DNS, headers, Bayes, safe/blocked senders, greylisting
      http.rs       HTTPS front end and routing
      eas/          Exchange ActiveSync
      ews/          Exchange Web Services
      autodiscover.rs
      admin/        Admin Center (JSON API + single-page UI in index.html)
packaging/          systemd unit, Debian maintainer scripts, certbot hook
scripts/            release and third-party notices
```

## Data model and synchronisation

Everything lives in one SQLite database (WAL mode). Each mailbox has a **modseq** counter; every change to a folder or item stores the next value, and deleted items leave a **tombstone** with the modseq of the deletion. How far a client is, is therefore two numbers (`SyncPoint`): up to which modseq it was told what was *changed or deleted*, and up to which what was *added*. They differ while it is told of a large folder in portions. With one number for both, a message that was read long after it came would be missing on the device: it is neither new after that number nor changed before it.

- What to tell comes from `Store::changes` (one folder) and `Store::mailbox_changes` (`GET /api/v1/sync`, all folders). Both cut only between different modseqs, so what happened at once (a folder was emptied) is told at once, and the deletion of a moved message comes before its arrival elsewhere.
- ActiveSync `SyncKey`s map to a `SyncPoint` per device and collection (`sync_keys` table). Changes made by a device are tagged with its writer id (`eas:<device>`) and not echoed back to it.
- EWS `SyncState` is `S<folder>:<changed>:<added>` for items and `H<modseq>` for the hierarchy.
- ActiveSync Ping, Sync with `Wait` and EWS streaming notifications wait on an in-process broadcast channel that the store fires on every change. They subscribe before they look the first time, or what happens in between is never told, and see from time to time whether the sign-in is still good.
- Old tombstones are forgotten (`Store::prune`): `forgotten_modseq` of the account says up to where. A client that is not that far starts over (`reset`, `ErrorInvalidSyncStateData`, `Status` 3).
- A database error is an error for the client as well. An empty answer would tell it that everything is gone.
- Shared notebooks, site calendars and assigned plan tasks appear in mailboxes as folders with copies (`copies.rs`; what each kind shows and what a change in an app does in `notebook_mirror.rs`, `calendar_mirror.rs`, `plan_mirror.rs`). A copy an app deleted is deleted for everybody, so nothing may look deleted because a query failed or a list was cut: errors end the run. Whatever changes a site event raises its `version`, or the copies don't follow.

Files are kept in the file store (`cloud.rs`, `library.rs`; what users see of it is in `docs/cloud.md`). Three things in it are easy to get wrong, because sync clients repeat on every device what they are told:

- **Contents** (`filestore.rs`). A stored file is never written into: other files and versions can share its data on the disk (hard links). New contents are a `New`, which is written beside and put in its place inside the transaction that records it (`Store::add_drive_file`, `Store::set_contents`); both also set whether the file waits for approval, by its `Author` (a guest on a link is never taken for an owner). Request handlers use `drive_api::{store_over, store_as, store_under, store_beside}`, which keep a version, check the quota, take the file's `turn` and tell the owners (`ask_for_approval`).
- **What changed.** Every change gives an item a new mark (`Item::mark`, column `stamp`), always a higher one. `updated` is the date the file has on the device it comes from, which can be any, so nothing is compared with it. A drive's change number (`drive_changes::bump`) moves after the change is written, never before, and also when someone may see more or less than before.
- **Who sees what** (`drive_view.rs`). Lists of a folder or drive come from `Store::{view, seen_in, below, bin}`, which read the closed folders and the waiting files once for all items; a single item is checked with `drive_api::{role_at, visible}`. Read in this order: the change number, the items, then the access. The sums of a drive are kept until its change number moves, so a write that doesn't announce itself is never told.

The WebDAV handlers (`nextcloud/`) return `webdav::Answer`: `?` on a database or disk error becomes `503`, and nothing may turn one into "not found" or an empty list (`.ok()`, `unwrap_or_default()`).

The `id` of a row is used once: PostgreSQL never gives it out again, and with SQLite (which would, for the newest row of a table) triggers note the highest id deleted in `used_ids`, and new rows go on after it (`Db::keep_ids`). So what still names a deleted account, conversation or file never means the next one. For this an `INSERT` into a table with an `id` names its columns and adds one row (`INSERT INTO t (a, b) VALUES (…)`).

Changes in a conversation are told with `Store::chat_changed` (or `chats_changed_for` one person) after they are written; only those in it are woken. Notices to many people go through `add_activity_for`, which writes them at once. The list of conversations is put together from a handful of queries whatever its length, so nothing in it may ask once per conversation.

What runs for each message, each request or every few minutes needs an index for what it looks up: a query that reads all messages or all files is fine on a test server and stops a large one. On PostgreSQL that includes `NOT IN (SELECT …)` over a long list, which compares every row with every other; write `NOT EXISTS`. Longer reads use `db_read()`, since there is only one connection that writes. An item that is deleted for good after a list was read is deleted with `delete_item_in` or `delete_from_bin`, which look again where it is.

Mail is stored as raw MIME plus index columns (subject, sender, recipients, preview, flags). Whatever writes a message asks `Store::room_for` first, so that a full disk doesn't stop the database. Calendar items, contacts, tasks and notes are JSON documents of the types in `model.rs`; both protocols convert from and to them. Recurring series are expanded on the server (`Event::occurrences`) in the event's IANA time zone, so local times survive DST changes. Changed and deleted occurrences are exceptions keyed by their original start.

## Protocols

All protocol work follows Microsoft's Open Specifications:

| Area | Specifications |
| --- | --- |
| ActiveSync | MS-ASHTTP, MS-ASCMD, MS-ASWBXML, MS-ASAIRS, MS-ASEMAIL, MS-ASCAL, MS-ASCNTC, MS-ASTASK, MS-ASNOTE, MS-ASPROV, MS-ASDTYPE |
| EWS | MS-OXWSCORE, MS-OXWSFOLD, MS-OXWSSYNC, MS-OXWSMSG, MS-OXWSCONT, MS-OXWSTASK, MS-OXWSATT, MS-OXWSRSLNM, MS-OXWSOOF, MS-OXWSAVLS, MS-OXWSNTIF, MS-OXWSMTGS |
| Autodiscover | MS-OXDISCO, MS-OXDSCLI, MS-ASCMD (Autodiscover) |
| Mail | RFC 5321, 5322, 2045–2049, 3207, 4954, 6376 (DKIM), 7208 (SPF), 7489 (DMARC), 3834, 3464 |
| Calendar | RFC 5545, 5546 (iTIP), 6047 (iMIP) |

The EWS implementation is tested with the exact requests Ondura Mail (Ondura-Core, `crates/mail-ews`) sends, see `src/ews/tests.rs`.

## Server identification

So the Ondura Mail app can tell it is talking to an Ondura Server (rather than
Exchange), the server identifies itself two ways:

- **Response header** — every HTTP response carries
  `X-Ondura-Server: Ondura-Server/<version>` (e.g. `Ondura-Server/1.0.0`). It is
  present on any request, including unauthenticated ones such as the `401` from
  `EWS/Exchange.asmx`, so the app can detect the server on first contact without
  signing in. The value is `http::SERVER_ID`.
- **Discovery document** — `GET /.well-known/ondura-server` (also
  `GET /ondura-server`), unauthenticated, returns JSON:

  ```json
  {
    "product": "Ondura Server",
    "vendor": "Ondura",
    "identifier": "ondura-server",
    "version": "1.0.0",
    "hostname": "mail.example.com",
    "protocols": ["EWS", "ActiveSync", "Autodiscover", "SMTP"],
    "endpoints": {
      "ews": "https://mail.example.com/EWS/Exchange.asmx",
      "activesync": "https://mail.example.com/Microsoft-Server-ActiveSync",
      "autodiscover": "https://mail.example.com/autodiscover/autodiscover.xml",
      "webmail": "https://mail.example.com/mail"
    }
  }
  ```

  The stable field to match on is `identifier: "ondura-server"`. For a quick
  check the `X-Ondura-Server` header is enough; the document is there when the
  app wants the version or the endpoint URLs.

## Building and testing

```sh
cargo build
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

The tests use SQLite. To run the whole suite on PostgreSQL as well – each test
in a schema of its own, so SQL that only SQLite accepts shows up – point
`ONDURA_TEST_PG_ALL` at a throwaway database; `ONDURA_TEST_PG_ERRORS` lists
every statement PostgreSQL refused, also those the code shrugs off (CI requires
the list to be empty):

```sh
ONDURA_TEST_PG_ALL="host=/var/run/postgresql dbname=ondura_test" \
ONDURA_TEST_PG_ERRORS=/tmp/pg-errors.log \
cargo test -p ondura-server --lib -- --test-threads 4
```

The DNSSEC checks are tried out with random zones (`any_zone`) and with replies
that somebody has put together from signed parts of them (`made_up_replies`);
`SEED` and `ROUNDS` in the environment make them go further than usual. How they
do with real domains takes the internet and an Unbound on `127.0.0.1` that
checks signatures too, so those tests run only when asked for, or on GitHub (see
below). They ask the DNS servers of the machine, or the one in `DNS_SERVER`:

```sh
cargo test -p ondura-server --lib -- --ignored --nocapture live_
```

The web app's editors run in the browser, as parts of its page. The formulas and
charts of spreadsheets, the lines of presentations, PDFs and boards and the
searches in text from elsewhere (addresses, links, the pictures of a mail) have a
test of their own, with nothing to install:

```sh
node scripts/web-editors-test.cjs
```

A workbook can come from anybody, so in that editor every loop, array and text
whose size comes from the file or from a cell is limited: formulas pay for each
step with `pay` (`shCalc`; a formula that wants too much shows `#CALC!`), places
are checked with `shPlaces`/`shSpot`, areas are gone through with `eachFilled`
or `areaCells`, long lists of areas with `ofRow`, and what is drawn is worked
out `once` per change.

While a document is open, everybody who may edit it can put any line into its
shared text. So the lines of a presentation, a PDF or a board go through
`PS_KINDS`, `PD_KINDS` and `WB_KIND` (`kObj`, `kList`, `kNum`, `kText`): what has
the wrong kind is left out, and one odd line doesn't keep the rest from being
shown. A new field gets its kind there.

A local instance without TLS, for clients on the same machine:

```toml
# dev.toml
hostname = "mail.example.com"
data_dir = "./data"
[http]
https = []
http = ["127.0.0.1:8080"]
behind_proxy = true
[smtp]
inbound = ["127.0.0.1:2525"]
submission = ["127.0.0.1:2587"]
submissions = []
verify_incoming = false
```

```sh
cargo run -- -c dev.toml domain add example.com
cargo run -- -c dev.toml user add you@example.com --password secret --admin
ONDURA_LOG=debug cargo run -- -c dev.toml serve
# Admin Center: http://127.0.0.1:8080/admin
# EWS:          http://127.0.0.1:8080/EWS/Exchange.asmx
```

`ONDURA_LOG=debug` logs ActiveSync requests and responses as readable XML.

**Line endings.** `.gitattributes` keeps every text file at LF and marks
documents, pictures and sounds as binary, on Windows too: the pages, the
default BIMI logo and the test documents are read byte for byte, and Git
for Windows would otherwise check them out with CRLF (three tests fail
then, and `testdata/forms.pdf`, which has no binary bytes, gets damaged).
A clone made on Windows before that file existed keeps its CRLF files
until they are checked out again; with nothing uncommitted:

```sh
git rm --cached -r -q .
git reset --hard
```

## External programs

A program that reads what people upload (previews, OCR, text extraction)
is started with `sandbox::command(tool, read, write)` instead of
`Command::new(tool)`: it names the files the tool may read and the
directories it may write to, and the tool sees nothing else (see
`sandbox.rs`). Give it a new empty directory for its output, never one that
holds other people's files too, and take no more of its answer than fits
its purpose. The server starts itself as `ondura-server run-tool …` for
that, so the sub-command must stay. `tests/tool_box.rs` checks the box from
the inside.

The server's own readers and writers of Office files and PDFs run in a
process too, `ondura-server office-job`. The rest of the server uses them
only through `officejob` (`open`, `write`, `preview` …), which starts it,
hands the file over and waits; a new kind of job is a variant of `Job` there.
The process sees no files (`sandbox::shut_in`), so a job is given everything
it needs. Under `cargo test`, and where the system has no `/proc`, the same
code runs in the server itself. ZIP archives are read only through
`zipread::Archive`, which counts what it unpacks, and XML through
`xml::Node::parse_within` or with a `xml::Room`, which counts elements.

Session tokens and app passwords are in the database as
`store::kept_token(value)` (their SHA-256); look them up through the store's
functions, never by the value itself. Rows from releases up to 1.0.112 are
hashed when the database is opened.

A secret the server has to use again (a private key, a password for another
system) goes into the database as `Store::seal(about, plain)` and comes back
through `Store::unseal` (`secrets.rs`). `about` names what it is and whose; it
is part of the seal, so it must never change. One in the settings of the Admin
Center needs only a line in `SEALED` of `app.rs`. A new kind has to be taken
care of in `Store::reset_secrets` too.

A connection that stays open rests on a right that can be taken away in the
meantime. `Store::rights` tells whenever somebody may have lost one: when a
statement deletes or changes something in a table of `db::RIGHTS`, once it is
committed. A new table that decides who may open something belongs into that
list; the test `all_that_decides_about_access_is_told` finds one that is
missing.

## Script in the pages

The web app and the Admin Center are single pages with their script inline
(`webmail/index.html`, `admin/index.html`). Their `<script>` tags get a
nonce when a page is sent (`i18n::Page::answer`), and the
Content-Security-Policy allows nothing else. So in those pages:

- no `on…` attributes in markup (`onclick="…"`) and no `javascript:` links:
  attach handlers in script (`el.onclick = …`, `addEventListener`);
- no script built at run time (`eval`, `new Function`, a `<script>` put in
  with `innerHTML`);
- a new script file the server serves has to be named in
  `http::own_script`, or browsers that say what they fetch it for get `403`.

Values from a document's lines go through `docSafe` when they are read;
its text is escaped with `esc` where it is shown. Inside a `style` escaping
isn't enough, since a `;` starts a further rule: a colour goes in through
`cssColor`, a font name through `cssFont`, a number as a number
(`+v || 0`). Colours the server reads from a file are checked to be six hex
digits (`sheetlook.rs`, `docxfile.rs`, `pptxfile.rs`). Code that draws text of
others doesn't call itself once per nesting level of that text: a limit
belongs there (`CHAT_QUOTES`, `chat::MAX_QUOTES`).

## Look of the pages

The pages look like the app logos: frosted panes in front of a ground that
glows in the accent colour. The web app and the Admin Center define this
once, as custom properties at the top of their style sheets, for the light
and the dark theme:

- `--light`, `--accent-solid` and `--deep` are the three tones of the accent
  colour. `--light` and `--accent-solid` light the ground (`--ground`),
  `--accent-solid` fills buttons (white text on it has a contrast of at least
  4.5:1), gradients end in `--deep`. The values are those of the desktop
  apps (`apps/ondura/src/shell/tones.ts` in Ondura Core); an editor
  sets the tones of its app for the whole window.
- `--surface` is a pane, `--surface-solid` one with nothing shining through
  (menus, dialogs), `--surface-sunk` a field in it. `--shadow` and `--chip`
  carry the bright rim that makes a pane of them, so panes have no border.
- Text in a tint of the accent uses `--tint`, not `--accent-solid`, which is
  too dark on the panes of the dark theme.

Files and folders have symbols in the style of the logos
(`webmail/symbols`, in the page `fileIcon(item)` or `symbol(name)`). They are
drawn by Ondura Core: `python3 scripts/logos.py --server <this repository>`
writes them together with the app logos. A new one also needs its name in
`symbols!` (`webmail/mod.rs`).

Pages outside the two apps, such as signing in the desktop app or releasing a
quarantined message, have no script and are built with `cardpage::html`.

## Movement in the pages

Menus, dialogs, side panels and notices open from where they were asked for
and leave again, lists show what came, what went and what changed places, and
the sign of the chosen entry glides to the next one. The code of the pages
needs nothing for it: it puts things into the page and takes them out as if
nothing moved. `webmail/motion.js` watches the page and adds the movement;
`webmail/motion.css` has the curves and what answers the pointer. The server
puts both into the web app and the Admin Center.

What moves is listed once per page, in `motion.watch({…})` at the end of its
script. Something new only needs an entry there:

- a menu, dialog, panel or notice: its class under `surfaces`, with the kind
  it belongs to (`menu`, `card`, `dialog`, `side`, `veil`, `full`, `sheet`,
  `note`);
- a list: its container, its rows, what names a row (`key`, never the place in
  the list) and what the list shows (`show`: another folder comes in row by
  row, the same one moves);
- the chosen entry of a navigation or a row of tabs: a mark, drawn with
  `::before` or `::after` so that it can glide while the text stays;
- a part of the page whose content is replaced as a whole: a frame.

Rules for it:

- What closes is out of the page at once. What is seen leaving is a copy
  (`data-ghost`) that can't be clicked and has no ids. So surfaces are styled
  by class, not by id, and code that looks for one that may still be leaving
  asks for `:not([data-ghost])`.
- Drawn again isn't opened: what refreshes itself every few seconds stays
  still, and nothing moves while nobody does anything.
- Only `transform` and `opacity` move. Inside something that scrolls nothing
  reaches beyond the right or the lower edge, or a scroll bar flashes up.
  Hovering uses `translate` and `scale`, since `transform` belongs to
  `motion.js`.
- Who has told their system to show less movement gets none.

When another app is opened, the side bar changes at once while the content is
still on its way from the server. `render()` lets what was shown fade where it
stood (`motion.recede`), and the new content comes in when it is there. Code
that draws a view after waiting for the server asks `leaving()` first: whoever
has gone on to another app meanwhile must not get the last one drawn over it.

## Documentation

The guides in `docs/` (and the README as the overview) are the documentation
in both forms: Markdown in the repository and HTML served by every server at
`/docs/` (`docs.rs`: the files are built into the program with `include_str!`
and rendered by its own small Markdown renderer; pictures from
`docs/screenshots/`; a search index per section at `/docs/search.json`).
`ondura-server docs --out <folder>` writes the same pages as static files.
Change the Markdown with every change in behaviour; the HTML follows by
itself. A test fails when a guide or picture in `docs/` isn't listed in
`docs::PAGES`/`docs::PICTURES`, when a link between guides points at a
missing page or section, or when the admin guide's contents miss a section.


The pictures in `docs/screenshots/` are taken from a development server with
demo accounts: create the six accounts listed in `scripts/demo-data.py`,
start the server, run `python3 scripts/demo-data.py <url> <password>` (mails,
calendar, tasks, office files, a site and Meet chats) and then
`node scripts/docs-screenshots.cjs` (Playwright).

## Continuous integration

Builds run only on GitHub Actions.

- **GitHub Actions** (`.github/workflows/build.yml`, always the newest stable Rust, so its clippy may know lints a local toolchain doesn't): clippy, tests and the third-party notices check on every push; Debian packages and tarballs for x86_64 and ARM64 (built on Ubuntu 22.04 for a low glibc requirement). Tags `v*` publish a GitHub release.
- **Release** (`.github/workflows/release.yml`): *Actions › Release › Run workflow* with the version (`X.Y.Z`, empty = next patch version) sets the version, commits, tags and starts the build.
- **DNSSEC** (`.github/workflows/dnssec.yml`): *Actions › DNSSEC › Run workflow* compares the DNSSEC checks with Unbound's for some hundred real domains, after changes to them or to hickory.

After dependency changes, regenerate the license file:

```sh
python3 scripts/third-party-notices.py
```
