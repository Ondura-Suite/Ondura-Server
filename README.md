<p align="center">
  <img src="crates/server/src/admin/logo.svg" alt="Ondura" width="96">
</p>

<h1 align="center">Ondura Server</h1>

<p align="center"><b>Mail · Calendar · Contacts · Tasks · Files · Sites · Meet · Office</b> – one server for your domain</p>

<p align="center"><a href="https://ondura.mirranet.de">ondura.mirranet.de</a></p>

**Ondura Server** is a complete mail and collaboration server for small and medium organisations. It receives and sends e-mail for your domains, keeps calendars, contacts and tasks, stores files in personal drives and shared libraries, runs intranet **sites**, chat, calls and meetings, and edits Word, Excel, PowerPoint and PDF files in the browser. Every person has an account; a mailbox is an optional capability of that account, so an account can use files and collaboration without being a mailbox. Phones, tablets and desktop apps connect with the protocols they already speak, so people just enter their e-mail address and password:

- **Ondura** on Windows, macOS and Linux – Mail, the office apps, Notes, Planner, Meet, Sites and the **Ondura Drive** sync client ([Ondura Core](https://github.com/Ondura-Suite/Ondura-Core))
- **Outlook for iOS and Android**, the built-in mail, calendar and contacts apps of **iPhone, iPad** and **Android** (Exchange ActiveSync)
- Desktop clients with **Exchange Web Services** (EWS)
- **Thunderbird**, Apple Mail and every other mail program via **IMAP**, **POP3** and **SMTP**; calendars and contacts via **CalDAV** and **CardDAV**
- The **Nextcloud** desktop and mobile apps for files, and the **Nextcloud Notes** apps for notes
- Any **browser**: the Ondura web app at `/mail`

Everything runs as one program with one database: no separate mail transfer agent, no extra calendar, chat or office server, no web server in front.

![Home](docs/screenshots/home.png)

## Features

**Mail**

- Receiving mail for any number of domains, aliases and catch-all addresses, plus addressing (`name+tag@`)
- Sending with automatic DKIM signatures, a delivery queue with retries and clear non-delivery reports; DANE and MTA-STS are honoured for outgoing mail
- SPF, DKIM and DMARC checks on incoming mail; **built-in spam filtering** (DNS blocklists, reverse DNS and HELO checks, header heuristics, a Bayesian filter trained by the users' Junk Email folders, safe and blocked senders per mailbox, greylisting) or rspamd, and a **spam quarantine** that people and admins review and release
- **Distribution lists** (also nested, with outside members and a rule for who may send) and **team groups** with a shared mailbox, calendar and library
- **Message recall** inside the organisation, and **read receipts** asked for, answered and listed on the sent message
- Automatic replies (out of office) with separate texts for colleagues and external senders
- Forwarding, shared mailboxes with full access, send-as and send-on-behalf rights, opened side by side with your own in the web app
- **S/MIME**: signing, encryption and checking signatures in the web app, with certificates per person and per shared mailbox, trusted roots and revocation lists
- Full-text search over all mail folders; IMAP (with IDLE) and POP3 on the usual ports — see [IMAP and POP3](docs/imap.md)

**Calendar, contacts, tasks**

- Calendars with recurring series, changed and cancelled occurrences and reminders – series are expanded on the server, so every client shows the same dates
- Meeting invitations, replies, cancellations and proposed new times between mailboxes and with other mail systems (iCalendar)
- **Rooms** and room lists that accept bookings when free and decline conflicts, or wait for a room manager's approval
- Free/busy lookups for scheduling assistants, shared calendars with permissions, ICS subscriptions
- Contacts with all common fields and groups, tasks with steps and assignment, and notes
- Company directory (address book of all mailboxes) with title, department, office, phone, manager and direct reports
- **CalDAV and CardDAV** for calendars, site calendars, tasks and address books in other apps

![Calendar](docs/screenshots/calendar.png)

**Phones and tablets**

- Push e-mail and calendar updates
- Device overview: computers with their hardware, phones and tablets; push updates, sign out, block, remove
- Automatic setup through Autodiscover

**Cloud storage**

- **Personal drives** and shared **libraries** with members and owner/editor/viewer roles — see [Cloud storage](docs/cloud.md)
- Library folders with their own permissions, file check-out and check-in, content approval, custom metadata columns with sorting and filtering, and guest links for single items or a whole library
- Folders, file upload and download, preview pictures of Office, OpenDocument and PDF files, a Recent list, favorites, *Shared with me*, rename, move and a per-drive recycle bin
- **Share links** for files and folders (with password and expiry) and **version history** that keeps previous contents of a file
- **Search** by name and inside the text of Office, OpenDocument and PDF files
- **Ondura Drive** syncs drives, libraries and shared folders with the computer: the server reports changes to the client as they happen (long poll), so there is no polling — see [Client API](docs/client-api.md)
- **Nextcloud-compatible** so the official Nextcloud mobile and desktop apps connect to the personal drive and the shared libraries, for automatic photo upload and desktop sync, with previews, favorites, search, the recycle bin and versions in the apps, and the Nextcloud Notes apps work with the personal notes — see [Nextcloud clients](docs/nextcloud.md)

**Office in the browser**

- **Word, Excel and PowerPoint files** (docx, xlsx, pptx, and OpenDocument) open in editors in the web app and are edited by several people at once; the file stays the real thing and is written back as people edit, with versions, so the desktop apps, WebDAV and Nextcloud see the same content
  - **Documents:** styles, fonts, lists, tables, pictures (insert, resize), links, headers and footers, footnotes, a table of contents, page layout (orientation, margins, columns), comments, tracked changes, find and replace
  - **Spreadsheets:** about 120 functions (German names accepted), number formats, fonts, colours and borders, merged cells, freeze panes, sort and filter, charts, conditional formats, dropdown lists, notes, a fill handle, pivot-like summaries
  - **Presentations:** text, shapes, pictures, tables and charts, slide backgrounds, transitions and entrance effects, speaker notes, presenting with a presenter view
- **PDF files**: annotate, fill in forms, organise pages, save chosen pages as a new PDF and sign in the browser; changes are appended, so existing signatures stay valid
- **Collaborative documents** in Markdown with live presence, comments anchored to text with replies and @mentions, revision history and download as Markdown, text, HTML or Word — see [Collaborative documents](docs/collab.md)

| Ondura Text | Ondura Sheets |
| --- | --- |
| ![Ondura Text](docs/screenshots/word.png) | ![Ondura Sheets](docs/screenshots/excel.png) |

| Ondura Slides | Ondura PDF |
| --- | --- |
| ![Ondura Slides](docs/screenshots/powerpoint.png) | ![Ondura PDF](docs/screenshots/pdf.png) |

| Files | A site |
| --- | --- |
| ![Files](docs/screenshots/cloud.png) | ![A site](docs/screenshots/sites.png) |

**Sites**

- Intranet **sites** (Ondura Sites): from a template (team, project, event, or one saved from another site) or empty, with owners, editors and readers
- **Pages and news** with sections and web parts, **lists** with typed columns, views, forms, comments and item history, **document libraries**, a site **calendar** and site **notebooks** and **plans**
- A weekly e-mail digest of what is new in your sites

**Ondura Meet**

- **Chat** one to one, in groups and in the **channels** of sites, with threads, files, reactions, editing, @mentions and read receipts
- **Federation** with other Ondura servers, like external access between Microsoft 365 tenants: chat with people of other organisations by their address after they accept a request, partner domains connect directly and share free/busy; administrators switch it off, trust or block domains
- **Audio and video calls** and **meetings** with a link, a lobby for guests, screen sharing, a chat and polls beside the call, breakout rooms, background blur and recording into the drive; the server only connects the participants, the media goes directly between them
- **Live captions** in calls with a transcript, also saved beside recordings
- **Whiteboards** drawn on together, on their own in Files or beside a call
- **Webinars and town halls** with registration, presenters, up to 100 watching attendees and a moderated Q&A

| Meet | Tasks |
| --- | --- |
| ![Meet](docs/screenshots/meet.png) | ![Tasks](docs/screenshots/tasks.png) |

**Forms and bookings**

- **Forms and quizzes**: sections with branching, Likert scales, rankings, file uploads, points and right answers, answered through a link by the organisation or anyone, with summaries and CSV export
- **Booking pages**, also for teams with several people and services

**Document archive**

- **Archive (DMS)** for letters, invoices and contracts: full-text search, OCR for scans, correspondents, document types and tags that it learns to assign from what you filed, moving files in from Files or mail, shared with others as a whole or one document at a time

**Notes and plans**

- **Notebooks** with sections and pages, shared with people or belonging to a site, with page templates, comments and version history; also over EWS and ActiveSync
- **Plans**: buckets, task cards with assignees, checklists, dependencies, comments and attachments, templates

**Web app**

- The **Ondura web app** in the browser at `/mail`: Mail, Calendar, Contacts, Files, Sites, Meet, Tasks, Plans and Notes, each at its own URL – no extra client needed, in German and English, light and dark
- Focused Inbox, Quick Steps, rules, sweep, categories, send later, undo send, snooze, templates, mail merge, signatures, e-mail to task, attachments and share links straight from Files
- A notification bell for mentions, shares, approvals and assigned tasks, and **push notifications** (Web Push) for mail, chat and reminders even when no tab is open
- Shares the same storage as ActiveSync, EWS, IMAP and the Ondura apps, so changes appear everywhere at once — see [Webmail](docs/webmail.md)

![Webmail](docs/screenshots/webmail.png)

**Sign-in and security**

- **Two-step sign-in** with an authenticator app, and app passwords for mail apps
- **Single sign-on** with any OpenID Connect or SAML 2.0 provider (Microsoft Entra ID, ADFS, Keycloak, Authentik, Shibboleth, Google …)
- **Browser sign-in for apps**: the Ondura apps sign in through the web app (with SSO and two-step sign-in) and get an app password of their own
- **Passkeys** (Windows Hello, Touch ID, phones, security keys)
- **Sign-in rules** per account or for everyone: allowed networks, required two-step sign-in and required app passwords
- **Sensitivity labels** on mail and files that keep them inside the organisation or require encrypted mail
- **Virus scanning** of mail and files with ClamAV
- Rate-limited sign-ins, sandboxed HTML mail, and the security model and hardening in [SECURITY.md](SECURITY.md)

**Administration**

- **Admin Center** in the browser: accounts and mailboxes, aliases, permissions, quotas, domains with the DNS records to enter, DKIM keys, rooms, the delivery queue, devices, S/MIME trust, single sign-on – in German and English, light and dark
- **Transport rules** for the whole organization (conditions on sender, recipient, subject, text, attachments, size, headers and sensitive data such as IBANs and card numbers; subject tags, disclaimers, copies, redirects, rejecting)
- **Directory sync** from LDAP / Active Directory and **SCIM provisioning** (Entra ID, Okta, authentik)
- **Online archive**, **litigation hold** and **eDiscovery** search across mailboxes
- **Retention** for mail and files, and a searchable **audit log** (sign-ins and failed sign-ins, admin changes, sharing, work in other mailboxes; CSV export)
- **Modular**: webmail, the Admin Center, cloud storage (`[cloud]`) and collaboration (`[collab]`) can each be turned off – turn them all off and Ondura runs as a pure mail server; administrators switch apps such as Files, Sites, Meet, Tasks, Notes, Forms and Bookings on and off in the Admin Center (Sites needs Files)
- Command line for scripts and quick changes; TLS certificates (e.g. Let's Encrypt) are picked up automatically after renewal; PostgreSQL or SQLite

![Admin Center](docs/screenshots/admin-center.png)

## Download

Get the packages from the [releases page](https://github.com/Ondura-Suite/Ondura-Server/releases):

| System | File |
| --- | --- |
| Debian 12+, Ubuntu 22.04+ (x86_64) | `ondura-server_<version>-1_amd64.deb` |
| Debian 12+, Ubuntu 22.04+ (ARM64) | `ondura-server_<version>-1_arm64.deb` |
| Other Linux distributions | `ondura-server-<version>-<arch>-linux.tar.gz` |

On Debian and Ubuntu you can install from the MirraNET APT repository (`apt.mirranet.de`) instead, so new versions arrive with `sudo apt upgrade`:

```sh
sudo install -d /etc/apt/keyrings
sudo curl -fsSL https://apt.mirranet.de/mirranet.gpg -o /etc/apt/keyrings/mirranet.gpg
echo "deb [signed-by=/etc/apt/keyrings/mirranet.gpg] https://apt.mirranet.de stable main" \
    | sudo tee /etc/apt/sources.list.d/mirranet.list
sudo apt update && sudo apt install ondura-server
```

Development builds of `main` (not released, for testing) are in the `dev` suite instead of `stable`; see [packaging/apt/README.md](packaging/apt/README.md).

## Quick start

```sh
sudo apt install ./ondura-server_<version>-1_amd64.deb
sudo nano /etc/ondura-server/config.toml          # host name, certificate
sudo ondura-server domain add example.com         # prints the DNS records
sudo ondura-server user add you@example.com --name "Your Name" --admin
sudo systemctl start ondura-server
```

Administrators need two-step sign-in: open `https://<your host name>/mail` first, sign in with the mailbox you just created and set up an authenticator app or a passkey when the web app asks. Then open `https://<your host name>/admin` and sign in there. The [admin guide](docs/admin.md) walks through DNS, certificates, firewalls and client setup.

## Documentation

Every server also serves this documentation as HTML, for exactly its version, at `https://<your host>/docs/` (with navigation, a table of contents per page and search); `ondura-server docs --out <folder>` writes it as static pages.

- [Admin guide](docs/admin.md) – installation, configuration, DNS, certificates, clients, backups, accounts and mailboxes
- [Webmail](docs/webmail.md) – the web app at `/mail`: mail, calendar, contacts, files, sites, Meet, tasks, plans and notes
- [Cloud storage](docs/cloud.md) – personal drives, shared libraries, sharing, versions and the Office editors in the browser
- [IMAP and POP3](docs/imap.md) – ports and protocol support for standard mail clients
- [Client API](docs/client-api.md) – the API the Ondura apps use: discovery, browser sign-in, file sync and push
- [Nextcloud clients](docs/nextcloud.md) – connecting the Nextcloud apps for photo auto-upload and sync, and the Nextcloud Notes apps
- [Collaborative documents](docs/collab.md) – real-time co-editing, sharing, and the client API
- [Development](docs/development.md) – architecture, protocols, building and testing
- [Security](SECURITY.md) and [fuzzing](docs/fuzzing.md)

## License

Ondura Server is free software under the [GNU Affero General Public License v3.0](LICENSE) or later. Third-party components and their licenses are listed in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

Exchange ActiveSync and Exchange Web Services are implemented from the protocol documentation Microsoft publishes in its Open Specifications; no Microsoft source code is used. Microsoft holds patents it actively licenses chiefly around **Exchange ActiveSync**; the EWS specifications largely fall under the Open Specifications Promise. Publishing and self-hosting this source is common practice for open-source ActiveSync servers (e.g. Z-Push) — a patent license mainly matters when you **operate the server for third parties or distribute it commercially**, and is primarily a US concern. This is not legal advice; see [Legal notes](docs/admin.md#legal-notes). Microsoft, Microsoft 365, Exchange, ActiveSync, Outlook, Word, Excel and PowerPoint are trademarks of the Microsoft group of companies; Ondura Server is not affiliated with or endorsed by Microsoft.
