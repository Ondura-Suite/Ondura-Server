# Roadmap

What Ondura Server still lacks compared with Microsoft 365, and the order in
which it is being built. Items are ticked off as they land. Each one keeps
to the project's rules: no foreign services, no database migrations (new
state goes into new tables or JSON fields), tests and documentation with
every change.

## Done recently

- [x] Forms: sections with branching, Likert scales, rankings, file uploads
- [x] Forms: quiz mode (right answers, points, results)
- [x] Meet: quick polls in conversations, channels and calls
- [x] Bookings: team pages with several people and services
- [x] OpenDocument: odt footnotes and tracked changes, odp master pages
  edited as themselves

## Phase 1 — closing gaps in what exists

- [x] Virus scanning also for files written by the browser editors and for
  mail stored over IMAP `APPEND` (and EWS, drafts, imports)
- [x] Transport rules look into ZIP archives attached to mail (words and
  sensitive data in the files inside)
- [x] WebDAV and Nextcloud clients honour restricted folders for people who
  aren't members of the library
- [x] PDF: make new PDFs (blank pages, from pictures, from other PDFs)
- [x] Presentations: motion paths and the remaining effects played when
  presenting
- [x] odt: endnotes, tables of contents and simple fields edited as the file
  itself
- [x] odt: whole paragraphs inserted, joined or deleted as tracked changes
- [x] odp: charts, animations and transitions edited as the file itself

## Phase 2 — mail and directory

- [x] Distribution lists and group mailboxes (shared inbox, calendar and
  library for a team, like Microsoft 365 groups)
- [x] Message recall for mail inside the organisation
- [x] Read receipts (MDN) asked for and answered
- [x] Spam quarantine people and admins can review and release
- [x] Focused Inbox for Outlook over EWS (inference classification)
- [x] Directory sync from LDAP / Active Directory and SCIM provisioning

## Phase 3 — Meet

- [x] Live captions in calls (from the browser's speech recognition, shared
  with everyone in the call) and a transcript beside recordings
- [x] Whiteboard in calls and as a document of its own
- [x] Webinars and town halls: registration, presenters and attendees,
  Q&A, attendees without camera and microphone
- [x] Background blur of its own where the camera doesn't offer it (a soft
  oval that follows the face; no segmentation model)

## Phase 4 — security and compliance

- [x] Sensitivity labels for mail and files (marking, encryption for mail
  marked confidential, no sharing outside for labelled files)
- [x] Sign-in rules per account: allowed networks, two-step required

## Later

- [ ] Media server (SFU) for calls with more than 16 people speaking
  (needs a WebRTC stack on the server: a crate exception, or an external
  SFU such as LiveKit or mediasoup; webinars already take 100 watching)

## Needs testing by hand

Built, but only checked with stand-ins here:

- Passkeys with phones, Windows Hello and security keys
- Virus scanning with a real ClamAV
- Signed PDFs in Adobe Acrobat
- Calls across NAT with coturn, and in Safari, Firefox and on phones
- Presentations in PowerPoint itself
- Directory sync against a real Active Directory (tested with OpenLDAP)
- Live captions with real speech recognition (tested with a stand-in)
- Focused Inbox and the other EWS additions in Outlook for Mac
- SCIM provisioning from Entra ID itself (tested with its request shapes)

## Elsewhere

- Ondura Meet in the Ondura desktop client (Ondura-Core repository)
