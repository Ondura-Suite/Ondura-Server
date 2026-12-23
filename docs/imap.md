# IMAP and POP3

Ondura speaks IMAP4rev1 (and POP3) so standard mail clients — Thunderbird,
Apple Mail, K-9, mutt — can use an account alongside the Exchange protocols,
ActiveSync and the native Ondura client. All of them share one mailbox: a
message filed, flagged or categorized in one client shows up in the others.

## Ports

| Service | Port | Transport |
| --- | --- | --- |
| IMAP | 143 | STARTTLS |
| IMAP | 993 | implicit TLS |
| POP3 | 110 | STARTTLS |
| POP3 | 995 | implicit TLS |

The listeners are configured under `[imap]` in the server config and share the
SMTP/HTTPS TLS certificate. Set any list to empty to disable that port.

## IMAP support

Authentication is `LOGIN` and `AUTHENTICATE PLAIN`; on a plaintext port the
client must `STARTTLS` first. Implemented commands: `CAPABILITY`, `NOOP`,
`LOGOUT`, `STARTTLS`, `LIST`/`LSUB`, `NAMESPACE`, `SELECT`/`EXAMINE`, `STATUS`,
`CREATE`/`DELETE`/`RENAME`, `SUBSCRIBE`/`UNSUBSCRIBE`, `APPEND`, `CHECK`,
`CLOSE`, `EXPUNGE`, `FETCH`, `STORE`, `SEARCH`, `COPY`, `MOVE`, their `UID`
variants, and `IDLE`.

Folders map to mailboxes with `/` as the hierarchy separator; the inbox is
always `INBOX`, and Sent/Drafts/Trash/Junk/Archive carry their special-use
flags. Message flags map to `\Seen`, `\Flagged`, `\Answered` and `\Draft`;
`\Deleted` is tracked per session and acted on at `EXPUNGE` (moved to Deleted
Items, or removed outright when already there). Each mailbox reports a stable
`UIDVALIDITY` and messages carry a monotonic UID that rises on arrival and is
never given out again, also not after the newest message was deleted. A draft
that is saved over in the web app or Outlook gets a new one, so a mail program
loads it again. `APPEND`
keeps the date-time a client passes as the message's arrival time (so
imapsync and other migration tools keep the original dates); without one it
is the time of the upload.

`BODYSTRUCTURE` is reported as a single text part; clients fetch `BODY[]` (and
`BODY[HEADER]`/`BODY[TEXT]`/`HEADER.FIELDS`) for full content. `SEARCH` covers
RFC 3501: flags, `UID` and sequence sets, `FROM`/`TO`/`CC`/`BCC`/`SUBJECT`/
`BODY`/`TEXT`, `HEADER`, `SINCE`/`BEFORE`/`ON` (by arrival, the `SENT…` keys
too), `LARGER`/`SMALLER`, `NOT`, `OR` and parentheses. A key it doesn't know is
answered `BAD`.

Limits: a line has at most 64 KiB (8 KiB before the sign-in) and all lines of
one command together twice that, however many literals join them; literals have
at most 64 MiB together. A `FETCH` names at most 100 different parts of a
message, a `SEARCH` at most 200 keys. A mailbox has at most 10,000 folders, 50
levels deep, with names of up to 255 characters. A client has three minutes
to sign in, and one that takes nothing of an answer for three minutes is
disconnected; `IDLE` ends after 35 minutes (clients start it again after 29,
as RFC 2177 says). How many connections there can be is in the
[admin guide](admin.md#connections-and-memory).

`RENAME` also moves a folder: `RENAME Work/2025 Archive/2025` puts it into
the folder *Archive*. The folders every mailbox has (Inbox, Sent Items, …)
keep their names.
