# Ondura Server – admin guide

For administrators who run Ondura Server for a company, a club, a family or themselves. End users only need their e-mail address and password.

This guide and the others are also served by every Ondura Server as HTML at `https://<host>/docs/` (the version running there; linked from the Admin Center and the web app's account menu). `ondura-server docs --out <folder>` writes them as static pages for any web server.

Contents:

1. [Requirements](#requirements)
2. [Installation](#installation)
3. [Configuration](#configuration)
4. [Storage backend](#storage-backend)
5. [TLS certificate](#tls-certificate)
6. [Domains and DNS](#domains-and-dns)
7. [Accounts and mailboxes](#accounts-and-mailboxes)
8. [Directory sync and provisioning](#directory-sync-and-provisioning)
9. [Settings and avatars](#settings-and-avatars)
10. [Admin Center](#admin-center)
11. [Services](#services)
12. [Command line](#command-line)
13. [Clients](#clients)
14. [Mail flow](#mail-flow)
15. [Devices](#devices)
16. [Spam filtering](#spam-filtering)
17. [Virus scanning](#virus-scanning)
18. [Behind a reverse proxy](#behind-a-reverse-proxy)
19. [Backup and restore](#backup-and-restore)
20. [Updates](#updates)
21. [Troubleshooting](#troubleshooting)
22. [Protocol support](#protocol-support)
23. [Legal notes](#legal-notes)

## Requirements

- A Linux server with a public IPv4 (and ideally IPv6) address – Debian 12+, Ubuntu 22.04+ or any distribution for the tarball. One CPU core and 1 GB RAM are enough for dozens of mailboxes.
- A host name for the server, e.g. `mail.example.com`, with A/AAAA records pointing to it and **reverse DNS (PTR)** of the server's addresses set to the same name. Many receiving servers reject mail from addresses without matching reverse DNS; most hosting providers let you set it in their console.
- Outgoing connections on port 25. Some providers block it for new accounts until you ask; without it, set a relay (see [Mail flow](#mail-flow)).
- Outgoing HTTPS (port 443) to the browsers' push services (e.g. `fcm.googleapis.com`, `*.push.services.mozilla.com`, `*.push.apple.com`) if people turn on push notifications. The server's VAPID key is created on first use in `<data_dir>/vapid.key`; keep it with the backups, since a new key invalidates every browser's subscription.
- Back up `<data_dir>/smime.key` too: it seals the S/MIME private keys people imported, and without it those keys (and the mail encrypted for them) can't be opened on this server any more. The server makes a new one only where there is none; if the file can't be read (wrong owner after a restore), S/MIME reports that and the file stays as it is.
- The same goes for `<data_dir>/secrets.key`. It seals the keys and passwords the server itself keeps in the database, and [without it the server doesn't start](#backup-and-restore).
- Free ports **25** (SMTP), **465** and **587** (submission), **443** (HTTPS) and **80** (redirect, certificate renewal). Stop other mail servers first, e.g. `systemctl disable --now postfix` or `exim4`.
- For Meet calls between different networks: **UDP 3478** (STUN/TURN) and **UDP 49160–49260** (relayed media) open towards the server, see [Calls](#calls-stun-and-turn). Behind a NAT or a forwarding gateway, forward these ports to the server unchanged and keep the callers' source addresses (no masquerading), and set `[turn] public_ip` to the public address.

## Installation

### Debian and Ubuntu

Install from the MirraNET APT repository (`apt.mirranet.de`, Debian 12+, Ubuntu 22.04+, x86_64 and ARM64). Import the signing key, add the repository, then install; later releases arrive with `sudo apt upgrade`:

```sh
sudo install -d /etc/apt/keyrings
sudo curl -fsSL https://apt.mirranet.de/mirranet.gpg -o /etc/apt/keyrings/mirranet.gpg
echo "deb [signed-by=/etc/apt/keyrings/mirranet.gpg] https://apt.mirranet.de stable main" \
    | sudo tee /etc/apt/sources.list.d/mirranet.list
sudo apt update && sudo apt install ondura-server
```

Development builds of `main` (not released, for testing) are in the `dev` suite instead of `stable`; see [packaging/apt/README.md](../packaging/apt/README.md).

Or download a release package from GitHub and install the file directly:

```sh
sudo apt install ./ondura-server_<version>-1_amd64.deb
```

The package

- installs `/usr/bin/ondura-server` and the systemd service `ondura-server` (enabled, not started),
- creates the system user `ondura`, the data folder `/var/lib/ondura-server` and `/etc/ondura-server/config.toml` with the machine's host name,
- installs PostgreSQL (the default backend) and provisions a local `ondura` database — see [Storage backend](#storage-backend); to run without a database server, switch to the SQLite fallback instead,
- ships `/usr/share/ondura-server/certbot-deploy-hook.sh` for Let's Encrypt.

The service binds the privileged ports through `CAP_NET_BIND_SERVICE` and runs as `ondura` with a read-only system. Start it after the configuration:

```sh
sudo systemctl start ondura-server
sudo journalctl -u ondura-server -f
```

`apt purge ondura-server` removes the configuration; mailbox data in `/var/lib/ondura-server` is always kept.

### Other distributions

Unpack the tarball, copy `ondura-server` to `/usr/local/bin` and install `pdftoppm` (package `poppler-utils` or `poppler`, for PDF previews in Files; the Debian package installs it) and, for previews of videos and iPhone photos in the Nextcloud apps, optionally `ffmpeg` and libheif's `heif-dec` (packages `ffmpeg`, `libheif-examples` and `libheif-plugin-libde265`; the Debian package recommends them), then create the user, folders and configuration like the Debian package does:

```sh
sudo useradd --system --home /var/lib/ondura-server ondura
sudo install -d -o ondura -g ondura -m 0750 /var/lib/ondura-server
sudo install -d -o root -g ondura -m 0750 /etc/ondura-server /etc/ondura-server/tls
sudo ondura-server --config /etc/ondura-server/config.toml init --hostname mail.example.com
sudo cp packaging/ondura-server.service /etc/systemd/system/
sudo systemctl enable ondura-server
```

The default backend is PostgreSQL. Install the `postgresql` package and run `sudo ondura-server setup-postgres`, or set `backend = "sqlite"` in the configuration to run without a database server — see [Storage backend](#storage-backend).

## Configuration

`/etc/ondura-server/config.toml` (all keys except `hostname` are optional):

```toml
# Public name of the server: web app, Exchange, Autodiscover, TLS certificate
# name, and the mail server unless mail_hostname names another.
hostname = "mail.example.com"
# Name of the mail server (MX, SMTP, IMAP) if mail is reached under another
# name than hostname, e.g. hostname = "ondura.example.com" and
# mail_hostname = "mx.example.com". See "A host name of its own for mail".
# mail_hostname = "mx.example.com"
# Where the server keeps its files (cloud files, keys, SQLite). Any path
# outside /usr, /etc, /boot and /home works with the shipped systemd unit;
# it must belong to the ondura user. See "A data directory elsewhere".
data_dir = "/var/lib/ondura-server"
# Default time zone for calendars (IANA name).
time_zone = "Europe/Berlin"

[tls]
cert = "/etc/ondura-server/tls/fullchain.pem"
key = "/etc/ondura-server/tls/privkey.pem"

[http]
https = ["[::]:443"]
http = ["[::]:80"]           # redirects to HTTPS unless behind_proxy = true
redirect_http = true         # false: the web app only over HTTPS (see below)
hsts = false                 # true: browsers keep to HTTPS for a year
behind_proxy = false
trusted_proxies = []         # proxies whose X-Forwarded-For is trusted
admin_center = true          # serve the Admin Center at /admin
only_known_hosts = true      # answer only under the server's own names (see below)

[smtp]
inbound = ["[::]:25"]        # mail from other servers
submission = ["[::]:587"]    # mail programs, STARTTLS + login
submissions = ["[::]:465"]   # mail programs, TLS + login
max_message_size = 52428800  # bytes
verify_incoming = true       # SPF, DKIM and DMARC checks
enforce_dmarc = true         # reject mail failing DMARC with p=reject
queue_lifetime_days = 5      # then undeliverable mail bounces
dane = true                  # hold mail servers to what their domain publishes (see "Mail flow")
dane_exceptions = []         # domains and mail servers that are left out of it
# relay = "smtp.provider.example:587"
# relay_username = "user"
# relay_password = "secret"

[spam]
# rspamd = "http://127.0.0.1:11333"   # instead of the built-in checks
# junk_score = 5.0                    # from this score: Junk Email
# quarantine_score = 10.0
# reject_score = 15.0
# quarantine_days = 30
# quarantine_notice_hours = 4           # mail recipients about held mail at most this often (0 = never)
# quarantine_notice_from = "spam@example.com"   # sender of the notices (default postmaster@<hostname>)
# quarantine_notice_name = "IT Spamfilter"      # its name (default Ondura)
# builtin = true                      # the built-in checks (see "Spam filtering")
# dnsbl = ["bl.spamcop.net", "psbl.surriel.com"]   # add 4 points each
# dnsbl_reject = ["zen.spamhaus.org"]              # reject at once
# domain_bl = ["dbl.spamhaus.org", "multi.surbl.org"]  # sender and link domains, 5 points each
# greylisting = "suspicious"          # off | suspicious | all
# greylist_delay = 300
# trust_contacts = true

[activesync]
provisioning = true          # devices must accept the security policy
require_password = false     # require a device PIN or password
min_password_length = 4
max_heartbeat = 1680         # seconds a device may wait for push

[collab]
enabled = true               # real-time collaborative documents (see docs/collab.md)

[cloud]
enabled = true               # personal drives + shared libraries (see docs/cloud.md)
# files_dir = "/var/lib/ondura/cloud"   # defaults to <data_dir>/cloud

[features]                   # apps on by default; the Admin Center can switch each (see "Apps")
# files = true               # defaults to [cloud] enabled
# sites = true               # needs files
# meet = true
# tasks = true
# notes = true
# forms = true
# bookings = true
# dms = true                # the document archive
```

Mail, collaboration (`[collab]`) and cloud storage (`[cloud]`) are independent
modules; set `enabled = false` on either to run without it. The apps of the
web app can be switched one by one, see [Apps](#apps).

`[::]` listens on IPv6 and, on Linux, also on IPv4. Restart the service after changes: `systemctl restart ondura-server`.

Logs go to the journal. `ONDURA_LOG=debug` in the service environment (`systemctl edit ondura-server`) shows every request, including decoded ActiveSync traffic.

### A host name of its own for mail

By default `hostname` is both the Ondura server (web app, Exchange ActiveSync,
EWS, Autodiscover, the Ondura apps) and the mail server. With `mail_hostname`
the mail server gets a name of its own, for example the web app under
`ondura.example.com` and mail under `mx.example.com`:

```toml
hostname = "ondura.example.com"
mail_hostname = "mx.example.com"
```

`mail_hostname` is then used for the MX record and the SPF `a:` and
submission SRV records shown under *Domains*, the SMTP greeting and EHLO
(also when sending to other servers), the `Received:` headers, bounces
(`mailer-daemon@…`) and the SMTP server that Autodiscover hands to mail
programs. Everything over HTTPS stays on `hostname`. Both names need A/AAAA
records pointing to this server; the reverse DNS (PTR) of its addresses should
be the mail host name, since other mail servers compare it with the EHLO name.
SMTP and IMAP use the same certificate as HTTPS, so it must contain both names:
`ondura-server certificate` adds `mail_hostname` by itself. Changing it needs a
restart. Without `mail_hostname` (or with the same name as `hostname`)
nothing changes.

### Apps under host names of their own

The apps of the web app can also have host names of their own, for example Mail under `mail.ondura.example.com` and Files under `files.ondura.example.com`, with the hub at the server's host name `ondura.example.com`. This is optional; without it every app is under its path on the host name (`/mail`, `/files`, …), as before.

```toml
hostname = "ondura.example.com"

[http.apps]
mail = "mail.ondura.example.com"      # Mail, calendar, contacts
files = "files.ondura.example.com"
sites = "sites.ondura.example.com"
# also: tasks, notes, meet (chat and meetings), forms, bookings, dms,
# and auth (the sign-in page, see below)
```

- Each name needs a DNS record (A/AAAA, or a CNAME to the host name) and must be in the certificate: `ondura-server certificate` adds the configured names by itself; run it again after adding one.
- On an app's host its path is left out: `files.ondura.example.com/12` is folder 12, `mail.ondura.example.com/calendar` the calendar. The old addresses (`ondura.example.com/files/12`) redirect there, so links in mails, notifications and bookmarks keep working. Apps without a host of their own stay under their path on the host name.
- One sign-in counts for all of them: the session cookie is set for the domain shared by the host name and the app hosts (here `ondura.example.com`). Names below the host name, as above, keep it narrow; with names beside it (`files.example.com` next to `ondura.example.com`) the cookie is sent to every host of `example.com`.
- Passkeys work on every app host when the app hosts are below the host name; otherwise each host has passkeys of its own.
- The Admin Center and sign-in with an identity provider (OpenID Connect, SAML) stay on the host name. Mail programs, the Ondura apps, ActiveSync, EWS, CalDAV/CardDAV and Autodiscover keep using the host name; nothing changes for them.

### The sign-in page

Signed out, every page of the web app sends the browser to one sign-in page and passes its own address along (`?return=…`); after signing in – with password, two-step code, passkey or a sign-in provider (OpenID Connect, SAML) – the browser goes back there. Signing out leads to the sign-in page.

The page is `https://<hostname>/auth`, or a host of its own with `auth` under `[http.apps]`:

```toml
[http.apps]
auth = "login.ondura.example.com"
```

Then `<hostname>/auth` redirects there. Like the other app hosts it needs a DNS record and a place in the certificate (`ondura-server certificate` adds it), and the sign-in counts for all hosts below the shared domain. Only addresses of this server are accepted as `return`; anything else leads to the hub. Public pages – meeting links, forms, booking pages, shared files and documents – stay open without signing in. The Admin Center keeps its own sign-in.

### Only under the server's own names

With `only_known_hosts = true` under `[http]` the server answers HTTP and HTTPS only under its own names; any other name gets `421 Misdirected Request`. That keeps it from answering under its IP address or under a stranger's DNS record that points here. Its own names are:

- the host name and the apps' host names (`[http.apps]`),
- `autodiscover.<domain>` for every mail domain of the server,
- the names in `extra_hosts`, e.g. the old name while moving the server (`extra_hosts = ["old.example.com"]`),
- `localhost` and loopback addresses, for checks on the machine itself.

`ondura-server init` writes the setting on; in configurations from before it is off until you add it. Mail (SMTP, IMAP, POP3) is not affected. Behind a reverse proxy the proxy has to pass on the `Host` header (nginx: `proxy_set_header Host $host;`).

### Web app only over HTTPS

By default plain HTTP on port 80 redirects every request to HTTPS. With `redirect_http = false` under `[http]` the web app, the Admin Center and the APIs are only reachable over HTTPS; port 80 answers them with `403`. Port 80 keeps doing what clients and certificates need it for:

- `/autodiscover/…` and `/.well-known/…` (Autodiscover, the server's identity for the Ondura apps, CalDAV/CardDAV) still redirect to HTTPS, so mail programs and the Ondura apps find the server through an `autodiscover` name as before;
- Let's Encrypt's checks are answered, so `ondura-server certificate` and its renewals keep working.

To close port 80 completely, set `http = []` – then certificates need another way to renew (DNS challenge). `hsts = true` also tells browsers to use only HTTPS for the host names for a year (`Strict-Transport-Security`); only turn it on once HTTPS works for every name. Behind a reverse proxy (`behind_proxy = true`) the proxy decides about plain HTTP.

### A data directory elsewhere

To keep the data on another disk, e.g. `/mnt/ondura-server`, create the
directory, give it to the service user and point `data_dir` at it:

```
sudo mkdir -p /mnt/ondura-server
sudo chown -R ondura:ondura /mnt/ondura-server
sudo systemctl restart ondura-server
```

The shipped unit makes only `/usr`, `/etc` and `/boot` read-only
(`ProtectSystem=full`) and hides `/home`, so paths under `/var`, `/srv`,
`/mnt`, `/opt` and so on work as they are. It also limits the service to
internet and local sockets (`RestrictAddressFamilies`); a helper reached
another way needs a drop-in that adds its address family. Older units used
`ProtectSystem=strict`, which allowed writing only to `/var/lib/ondura-server`;
with such a unit, or a path the unit doesn't allow, the server stops at start
with "read-only file system" and names the drop-in that allows it
(`sudo systemctl edit ondura-server`, then `[Service]` and
`ReadWritePaths=/mnt/ondura-server`). Move existing data with the server
stopped (`rsync -a /var/lib/ondura-server/ /mnt/ondura-server/`).

## Storage backend

Ondura stores all data through one database. Two backends are supported:

- **PostgreSQL** (default) — a database server, local or remote. On Debian/Ubuntu
  the package installs PostgreSQL and provisions a local database automatically,
  so there is nothing to do.
- **SQLite** (fallback) — embedded in the server, a single file under `data_dir`
  (`/var/lib/ondura-server/ondura.db`). No database server; useful for a minimal
  setup or when PostgreSQL is unavailable.

Writes go through one connection, one at a time; reads (most requests) run in
parallel on read-only connections, one per CPU core and at most eight. With
PostgreSQL the server therefore holds up to nine connections; with SQLite the
extra connections read the same file alongside the writer (WAL mode).

When PostgreSQL is restarted (for an update, say) the server waits up to ten
seconds for it and goes on; people notice a pause at most. If it stays away
longer, everyone hears that it may work later: other mail servers keep their
messages and deliver them again, mail programs and phones keep what they have,
and nobody is signed out. The server finds its way back by itself, a restart
isn't needed.

Both speak the same schema; you pick one in the configuration:

```toml
[database]
backend = "postgres"
url = "host=/var/run/postgresql user=ondura dbname=ondura"
# For SQLite instead:
# backend = "sqlite"
```

### PostgreSQL (default)

With the Debian/Ubuntu package you get this out of the box: `postgresql` is a
dependency, and the package creates a role `ondura` and a database `ondura`
owned by it during installation. The service connects over the local socket as
the `ondura` role using peer authentication, so no password is stored, and it
builds the schema on first start.

If you install another way, or PostgreSQL was not reachable during install,
provision it yourself (as root, after the `postgresql` package is running):

```sh
sudo ondura-server setup-postgres
```

This creates the role and database, sets `[database]` in
`/etc/ondura-server/config.toml`, and is idempotent. Use `--role`, `--dbname`
or `--url` to override the defaults (for example a remote server with a password
in the URL), and `--dry-run` to see the steps first. Restart the service
afterwards.

### SQLite (fallback)

To run without a database server, set `backend = "sqlite"` in the configuration
and restart. Everything is then stored in `/var/lib/ondura-server/ondura.db`.

Switching backends does not migrate existing data; choose the backend before
putting the server into use, or move data over yourself.

## TLS certificate

On first start, if the configured certificate and key do not exist yet, the server generates a **self-signed certificate** for its host name so it always starts. Clients will warn about it until you install a real one; replace it as below — the new certificate is picked up automatically, no restart needed.

All client protocols need a certificate trusted by clients for the host name. Ondura Server gets one from Let's Encrypt with certbot:

```sh
sudo apt install certbot
sudo ondura-server certificate --email you@example.com
```

The server must be running and reachable on port 80 under its host name (DNS A/AAAA records, firewall). It answers Let's Encrypt's check itself — certbot puts the challenge files into `<data_dir>/acme` and the HTTP listener serves them under `/.well-known/acme-challenge/` — so port 80 stays with the server, now and for every renewal. Before contacting Let's Encrypt the command checks that `http://<hostname>/` reaches this server, so a DNS or firewall problem doesn't use up Let's Encrypt's few allowed failures.

The certificate is copied to the `cert` and `key` paths under `[tls]` (readable by the `ondura` group). certbot's timer renews it and runs `ondura-server certificate install` as its deploy hook, which installs the renewed certificate the same way. Options:

- `--domain autodiscover.example.com` (repeatable): more host names in the same certificate. `mail_hostname` and the apps' own host names are always included.
- `--dry-run`: a test run with Let's Encrypt, nothing is saved. `--staging`: an untrusted test certificate.
- `--skip-check`: skip the reachability check, e.g. when the server can't reach its own public address.

Ondura Server checks the certificate files every five minutes and uses new ones without a restart; `systemctl reload ondura-server` takes them up at once. A certificate obtained otherwise (DNS challenge, a reverse proxy) works too: put its files where `[tls]` points; `packaging/certbot-deploy-hook.sh` (installed as `/usr/share/ondura-server/certbot-deploy-hook.sh`) is a deploy hook for such a certbot setup.

If you remove the `[tls]` section entirely (no `cert`/`key` configured), TLS is disabled: HTTPS, STARTTLS and port 465 stay off and a warning is logged; only plain SMTP on port 25 works. With `cert`/`key` set but the files missing, a self-signed certificate is generated instead (see above). If only the key is there, it is used for that certificate and stays the key, so a certificate a CA issues for it later fits; a file that can't be used goes on as `<name>.old`.

Certificate and key have to belong together. While only one of the two files is new, the server goes on with the pair from before, says so in its log and looks again five minutes later. When you copy the files yourself, copy the key first.

## Domains and DNS

*Mail flow → Domains* lists the DNS records per domain and, below them, the **firewall** ports the server needs: incoming ones from its listeners (SMTP, submission, IMAP/POP3, HTTPS; behind a reverse proxy HTTPS at the proxy and the proxy's port to Ondura), outgoing SMTP (or the relay's port), DNS and HTTPS. Listeners only on `127.0.0.1` need no rule.

Add every domain the server receives mail for:

```sh
sudo ondura-server domain add example.com
```

This also creates the DKIM key and prints the DNS records (the Admin Center shows them under *Domains* with copy buttons):

| Name | Type | Value | Purpose |
| --- | --- | --- | --- |
| `example.com.` | MX | `10 mail.example.com.` | Mail for the domain goes to this server |
| `example.com.` | TXT | `v=spf1 mx a:mail.example.com ~all` | SPF |
| `ondura202611._domainkey.example.com.` | TXT | `v=DKIM1; k=rsa; p=…` | DKIM signature key |
| `_dmarc.example.com.` | TXT | `v=DMARC1; p=quarantine; rua=mailto:postmaster@example.com` | DMARC policy |
| `autodiscover.example.com.` | CNAME | `mail.example.com.` | Autodiscover |
| `_autodiscover._tcp.example.com.` | SRV | `0 0 443 mail.example.com.` | Autodiscover (alternative) |
| `_submission._tcp.example.com.` | SRV | `0 1 587 mail.example.com.` | Mail submission for other clients |

Notes:

- If a hosting provider still sends mail for the domain (newsletters, web forms), add it to the SPF record, e.g. `v=spf1 mx a:mail.example.com include:_spf.provider.example ~all`.
- With the `autodiscover` CNAME the certificate must also cover `autodiscover.example.com` (`certbot … -d mail.example.com -d autodiscover.example.com`). The SRV record works without that.
- Start DMARC with `p=none` if you are not sure all senders of the domain sign correctly, and tighten it later.
- Long DKIM records: most DNS providers split them automatically. At Hetzner DNS, enter the value as one string.
- **DKIM records from version 1.1.100 or older** (the value starts with `p=MIIBCgKCAQEA`) should be replaced with the one shown now (`p=MIIBIjANBgkqhkiG9w0`). It is the same key in the form everybody uses. OpenDKIM and SpamAssassin can't read the old one and report the signature as broken; nothing else has to change, and mail already signed stays valid.

## Accounts and mailboxes

The Admin Center lists them under *Accounts*. An Ondura account is the sign-in for the whole suite (mail, files, Office, chat, Meet), not only for mail; an account can exist without a mailbox. Its sign-in name has the form `name@domain`, like a user principal name (UPN) at Microsoft, and is usually also its primary mail address.

The list shows each account with its picture. Click a column heading to sort. Tick accounts to enable, disable or delete several at once; what can't be changed (an account on litigation hold, say) is named afterwards, and your own account can't be ticked.

A click on an account opens its page (`#mailboxes/<id>`): an overview with storage, devices and two-step sign-in, and a menu on the left for its settings.

For a fresh server, the quickest start is one command, which creates your mail domain (derived from the host name, or pass `--domain`) and an admin mailbox with a generated password:

```sh
sudo ondura-server bootstrap
```

It is safe to run again and prints the DNS records to publish. To do it by hand instead, use `domain add` and `user add --admin` below.

There are three kinds of mailbox:

| Kind | Use |
| --- | --- |
| `user` | A person: an Ondura account, signs in with its user name (`name@domain`) and password. |
| `shared` | A team address (info@, support@): no own login, opened by users with *full access*. |
| `room` | A meeting room or resource: no login, books itself – it accepts invitations when free and declines conflicts. |

Further addresses go to the same mailbox as **aliases**; `@example.com` as alias catches every address of the domain that does not exist. Plus addressing (`name+anything@example.com`) always works. One address is the **primary** address — the default sender address and the one shown as the mailbox name. In the mailbox's *E-mail addresses* tab, the ★ next to an alias makes it the primary address; the former primary becomes an alias, so mail to it still arrives and the user can still sign in with either address. Only these addresses sign in (also through single sign-on): a plus address or an address that only a catch-all takes mail for does not open the mailbox. Apps signed in with an app password keep working even after the old address is removed (an app password names its account; the address given with it only has to agree while it still exists), and the Ondura client takes over the new primary address at its next start.

**Permissions**: *full access* lets a user open a shared or another person's mailbox (Ondura Mail and other EWS clients open it by its address; the web app lists it under *Mailboxes* in the mail folder list). *Send as* lets them send with that address. *Send on behalf* lets them send with the mailbox as From while the message names them as Sender, so recipients see "X on behalf of Y"; the server sets the Sender header itself (one set by a client is removed). It works from the web app, SMTP clients and Outlook. With full access but no send-as, the web app opens the mailbox for reading and organising and says that sending from it needs send-as.

**Quota**: optional per mailbox in the Admin Center; 0 means unlimited. It
applies to the mail items and to the personal drive (Files) separately. The
mailbox list shows both: mail use with the quota bar, and the files below it;
the *General* tab of an account also shows how much of the drive sits in the
recycle bin. Older file versions are not counted. Each person sees the same
breakdown, by folder and with their largest files, under *Settings → Storage*
in the web app.

**Profile**: the *Profile* tab holds the details shown in the organization
directory (Contacts → Directory in the web app): job title, department, office,
work and mobile phone, and the manager, from which the directory also lists
direct reports. The manager is picked from the accounts (search by name or
address) and kept by account, not by address: when the manager gets a new
primary address, the profile shows it, and when their account is deleted,
the profile has no manager. An address of no account (someone outside) is
kept as text. People edit their own details under *Settings → Profile*, except the manager: only administrators set it (Admin Center, directory sync, SCIM); a user's own save keeps it.
Endpoint: `POST /admin/api/mailboxes/{id}/profile` with `managerId` (account
id, 0 for none) or `manager` (an address or alias of an account). Managers
saved by address in earlier releases are linked to their accounts at start.

**Shared mailbox signature**: for `shared` accounts the *Signature* tab (in
place of *Profile*) holds a formatted signature. Anyone sending from the
mailbox's address who has no signature of their own for it gets this one in
the web app's composer. People who may send as or on behalf of the mailbox can
change it in their Settings too (recorded as `mailbox.signature`). Endpoint:
`POST /admin/api/mailboxes/{id}/signature`
(`{ "html" }`, empty removes it).

**Room details**: for `room` accounts the *Room* tab (in place of *Profile*)
holds the building, floor, number of seats and the equipment (a comma-separated
list such as "Beamer, Video conference"). The mailbox list shows building and
seats under the type, and people booking a meeting filter rooms by them.
The same tab holds the room's **booking policy**: the longest meeting it
accepts (minutes), how many days ahead it can be booked, and who may book it
(addresses or `@domain`s; empty means everyone), plus optional **booking
delegates** (addresses). With booking delegates, requests from anyone else are
accepted tentatively and wait in the delegates' *Room requests* list in the
calendar (they also get a notice); a delegate approves or declines with an
optional comment, and an approval turns into a decline if the room has been
booked in the meantime. Delegates' own requests go through at once. Who asks is
who sent the request, not the organizer it names (unless the sender may send or
keep the calendar for that person); a request from outside in the name of an
account here is ignored unless the domain vouches for it. The room declines requests
outside the policy with the reason as the reply's comment, and the room finder
shows such rooms as not bookable. Endpoint: `POST
/admin/api/mailboxes/{id}/room` (`{ "building", "floor", "capacity",
"equipment": [], "maxMinutes", "windowDays", "bookers": [], "approvers": [] }`).

### Accounts without a mailbox

An account does not have to be a mailbox. Every `user` account is first of all an
account — it signs in and can use Files, Sites, Tasks and Notes — and a
mailbox is an optional capability on top. With the mailbox turned off the account
receives no mail and cannot use the mail protocols (SMTP, IMAP, POP3, EWS,
ActiveSync) or the Mail app, but everything else works and the Nextcloud file
client still connects. Turn the mailbox on later and the account becomes a full
mailbox with no further setup.

Create an account without a mailbox with `user add --no-mailbox`, or toggle it any
time with `user mailbox you@example.com on|off`; in the Admin Center the mailbox
is a checkbox on the account's *General* tab and on the create dialog. `shared`
and `room` accounts are always mailboxes.

### Hiding accounts from people search

System accounts (an archive, a notification sender, a bot) can be hidden from
the address list, like Exchange's *hide from address lists*: they no longer
show up in the web app's people search, the directory in Contacts, recipient
suggestions, share and people pickers, chat, the desktop app, room lists, or
the directory search of Outlook (EWS) and phones (ActiveSync). Mail to the
address is still delivered, the account still signs in, and someone who types
the full address still reaches it. Tick *Hide from people search* on the
account's *General* tab or the create dialog (the list marks such accounts
*hidden* and has a *Hidden* filter), or run
`user hidden archive@example.com on|off`.

### Two-step sign-in

Each person can turn on two-step sign-in in the web app's settings: an
authenticator app (any TOTP app — Microsoft or Google Authenticator, Aegis,
1Password, …) scans a QR code, and from then on signing in to the web app, the
Admin Center and the Nextcloud client's login page needs a six-digit code as
well as the password. Ten one-time recovery codes are shown when it is turned
on. Codes from two steps (one minute) before or after the server's time are
taken, so a phone whose clock is a little off still works. Each code signs in
once: entered again (in another browser, or in the Admin Center right after
the web app) it is refused as *already used* (`codeUsed`), which doesn't count
as a wrong code; the next code from the app works. After five wrong codes in
a row, codes are refused for 15 minutes (`codeLocked`, the page says how many
minutes are left). Whoever gets that far has given the right password, so the
break doesn't stay that short: from the fourth time on it takes twice as long
each time, up to a day. A right code or a new password starts over, and so do
seven days without a wrong code. Every wrong code is in the audit log as
`login.failed` with *right password, wrong code*: if that wasn't the person,
somebody knows the password, and it should be changed.

Mail apps (IMAP, POP3, SMTP, ActiveSync, EWS) have no way to ask for a code.
They sign in with the account password or with an **app password**: each
person creates app passwords in the web app's settings (one per device, shown
once, sixteen letters) and can delete them again. The setting *Mail apps only
with app passwords* stops mail and sync apps — including the Nextcloud client
— from using the account password at all. An account keeps its 100 most
recently used app passwords; older ones go when more are made (apps that
sign in with the account password get a new one each time).

**With two-step sign-in, apps take app passwords only.** As soon as an
account has an authenticator app set up (or a sign-in rule asks it for
two-step sign-in), mail and sync apps refuse its account password, so
nothing opens the mailbox with the password alone. The setting is then
shown as on and can't be turned off. Outlook, Apple Mail and the like show
their usual password prompt in that case (the mail protocols can't say
why); the audit log says `needs an app password`. People who turn on
two-step sign-in create an app password for each mail app and enter it
there in place of the account password. A passkey alone doesn't change
this unless a rule asks for two-step sign-in, because the password still
signs in to the web app then.

**Asking for app passwords without two-step sign-in.** A sign-in rule
(below) can ask for app passwords on its own: mail and sync apps then
refuse the account password although the account has no second step. In
the web app's settings the option is shown as on, with a note that the
administrator set it.

**An app password makes no further ones by itself.** An app signed in
with an app password (the Ondura apps over `/api/v1`) can list and revoke
app passwords, but a new one takes the account password with the request;
the web app, signed in with password and second step, makes them as
before. The Nextcloud login page and the Paperless token endpoint hand an
app password that was entered there back to the app instead of making
another. Whoever gets hold of one app password therefore can't leave a
second behind that survives the first being revoked.

Changing the account password in the web app signs out every other
browser session of the account (the answer's `ended` says how many), and
so does a reset in the Admin Center. Sign-in pages for apps opened but not
used expire after 20 minutes.

If someone loses their phone, turn it off for them in the Admin Center (the
account's *Password* tab shows a reset button when two-step sign-in is on or
the account has passkeys) or with `user two-step-reset`; both also remove the
account's passkeys. They then sign in with the password and set it up again.

### Passkeys

People can add **passkeys** in the web app's settings (*Passkeys*, with the
account password): Windows Hello, Touch ID / iCloud Keychain, Android or
Google Password Manager, a security key. The sign-in page then offers *Sign in
with a passkey*: no address or password needed, the browser asks for the
fingerprint, face or device PIN. As the device verifies the person, a passkey
counts as two-step sign-in; no code is asked. Passkeys work for the web app
and the Admin Center (its sign-in page has the same button; the account still
needs administrator rights), not for mail apps, and only when the server is opened by
its host name over HTTPS (or `localhost`), because a passkey belongs to the
host name it was made on; one made on another name of the server shows that
name in the list. Up to 20 per person; sign-ins are recorded as
`webmail.login.passkey` (`admin.login.passkey` in the Admin Center), changes as `passkey.add` / `passkey.delete`.
Technically: WebAuthn with discoverable credentials and required user
verification, no attestation; ES256 (P-256), EdDSA (Ed25519) and RS256 keys;
client data (type, challenge, origin), RP id hash, flags, signature and the
signature counter are checked by the server itself (`webauthn.rs`, table
`passkeys`).

### Online archive and litigation hold

A mailbox's *Archive & hold* tab in the Admin Center has two things:

- **Online archive** — once a day, mail older than a set number of days
  (default 365) moves from the mailbox's folders into a folder *Online
  Archive*, keeping the folder structure (*Online Archive/Inbox/Projects*).
  Drafts, outbox, deleted items and junk stay where they are. The archive
  doesn't count towards the mailbox quota and has a size limit of its own (0
  = none; when full, nothing more moves). Its folders are ordinary folders, so
  the web app and all mail apps show them, and people can also move mail
  there themselves. *Archive now* runs it for the mailbox right away. Turning
  the archive off leaves folders and mail in place; they count towards the
  quota again. Settings → Storage in the web app shows the archive's size.
- **Litigation hold** — with a reason or case number. While it is on,
  everything deleted from the mailbox for good — by the person, a mail app,
  emptying a folder, deleting a folder, the retention policy — is copied
  first and kept out of the person's sight. So is a message whose content is
  replaced, for example when a mail app takes its attachments out. Calendar,
  contacts, tasks and notes are kept too (their data as JSON), but not what
  they said before a change, and drafts aren't kept each time they are saved.
  *Held items* lists them (search by subject, sender or folder); each can be
  downloaded (`.eml`), all mail exported as one mbox file. A mailbox on hold
  can't be deleted, and held items can only be deleted after the hold ends.
  Setting and ending a hold, exports and downloads are in the audit log
  (`mailbox.hold.*`, `mailbox.held.*`, `mailbox.archive.*`).

Tables `online_archives`, `online_archive_folders`, `litigation_holds` and
`held_items` (`compliance.rs`). Endpoints (Admin Center API): `GET`/`PATCH
/admin/api/mailboxes/<id>/compliance` (`{ "archive": { "on", "afterDays",
"quotaMb" }, "hold": { "on", "note" } }`), `POST …/archive/run`, `GET
…/held?q=&offset=`, `GET …/held/<id>.eml`, `GET …/held/export.mbox`, `POST
…/held/delete`.

### Groups

*Groups* in the Admin Center (`groups.rs`; tables `mail_groups`,
`mail_group_members`) makes two kinds:

- **Distribution lists** — an address of one of the server's domains that
  stands for its members: accounts here, other lists (nested lists are
  followed, each address reached once, at most 5,000) and outside
  addresses, 2,000 of them at most. Mail to the list from other servers and
  from people here
  (web app, mail apps, ActiveSync, EWS) is delivered to every member;
  copies for outside members go through the queue. The list's address
  must not be a mailbox or alias, and none can be made for the address of
  a group. People find lists among the recipients
  in the web app (`GET /mail/api/directory/groups`).
- **Team groups** — a shared mailbox of its own
  (inbox and calendar, at the group's address) and a library (owned by the
  admin who made it). Members who have an account here get full access and
  send-as on the mailbox and are editors of the library; taking someone out
  takes both away, in one step with the change to the members. Deleting the
  group keeps mailbox and library; deleting the mailbox deletes the group.

Deleting an account takes its addresses off all groups: whoever gets one of
them later isn't on the lists of the person who had it before.

*Who may send*: anyone (also from outside), people of the organisation
(signed in here; mail from other servers is refused with `550 5.7.1` at
`RCPT`), or members only (by any of their addresses). A member outside is
known by the address their server gives, so with `verify_incoming` that
server has to be one the address's domain names in its SPF record. While that
record can't be read, it is asked to try again later. People here who may not
send get a bounce. A list's address is its own also in a domain with a
catch-all alias. Endpoints: `GET /admin/api/groups`, `POST
/admin/api/groups` (`{ address, name, kind: "list"|"team", who:
"anyone"|"org"|"members", members: [addresses] }`), `POST
/admin/api/groups/<id>` (`{ name, who, members }`), `DELETE
/admin/api/groups/<id>`; audited as `group.*`.

### Sensitivity labels

*Sensitivity labels* in the Admin Center (`labels.rs`; tables
`sensitivity_labels`, `item_labels`) are what people put on mail (a list in
the composer) and on files and folders (*Sensitivity label* in the file's
menu). Each has a name, a colour, a description everyone sees and two
rules:

- **Keep inside the organisation** — mail with the label is refused when a
  recipient is outside the server's domains (checked after distribution
  lists are expanded, so a list with outside members counts too); files and
  folders with it (and everything in a folder with it) can't get share
  links, and existing links stop working.
- **Only send encrypted** — mail with the label is refused unless it is
  S/MIME encrypted; choosing the label in the composer turns encryption on
  where the sender has a certificate.

Mail carries the label in the header `X-Ondura-Label` (and `Sensitivity:
Company-Confidential` when it has a rule); the checks run in submission for
every program that sends through the server, and readers see the label
above the message. Labels are audited (`label.*`; labelling a file as
`label.file`). Endpoints: `GET/POST /admin/api/labels`, `DELETE
/admin/api/labels/<id>`; for people `GET /mail/api/labels`, `POST
/mail/api/cloud/label` (`{ item, label: id | null }`, editors) and `"label":
<id>` in `POST /mail/api/send`.

### Failed sign-ins

After 10 wrong passwords for one name from one address within 15 minutes,
or 50 from one public address on any accounts, sign-ins with a password from
there are refused for 15 minutes (`429` with `Retry-After: 900` over HTTP,
`NO [UNAVAILABLE]` in IMAP, `454 4.7.0` in SMTP, `-ERR [SYS/TEMP]` in POP3 —
answers that mail apps take as temporary, so they don't ask for the password
again; audited as `login.locked`; the server log says when a lock starts).
All names of one account (its addresses, the part before the `@` alone,
`DOMAIN\name`) share one count.
The limit on all sign-ins from one address doesn't apply to private,
loopback and carrier-grade NAT addresses, since a router, NAT or proxy in
front of the server makes everybody come from such an address. App passwords are
not affected: they are long and random, so a valid one always signs in.
The Ondura client trades the password it was signed in with for an app
password of its own device (`POST /api/v1/app-password`).

The lock counts by the client's address. When every client reaches the
server from the same address — a NAT or tunnel in front that rewrites the
sender (masquerade), so the log shows one private address for everyone —
strangers guessing passwords lock out everybody, and the address-wide
limit is reached quickly. Forward connections without rewriting the sender
(DNAT only, with the replies routed back the same way), or put a reverse
proxy in front and list it in `trusted_proxies`, so the server sees the
real addresses.

### Sign-in rules

Where an account may sign in from, whether it needs two-step sign-in and
whether its mail apps need app passwords (`signin.rs`, table `signin_rules`): once for all accounts under *Settings
→ Sign-in rules for all accounts*, or per account in the mailbox's
*Sign-in* tab (*As for all accounts* or a rule of its own, which replaces
the general one).

- **Allowed networks** — addresses or ranges (`10.0.0.0/8`,
  `2001:db8::/32`; IPv4-mapped IPv6 counts as IPv4). Sign-ins from
  anywhere else are refused for the web app, the Admin Center, passkeys,
  single sign-on, mail and sync apps and app passwords alike (audited as a
  failed sign-in with `(network)`). Behind a reverse proxy the address
  comes from `X-Forwarded-For` (see [Behind a reverse
  proxy](#behind-a-reverse-proxy)). Careful with the rule for all
  accounts: a wrong range locks you out too (then remove the row from
  `signin_rules` in the database).
- **Require two-step sign-in** — an account without an authenticator app
  or passkey can sign in to the web app only to set one up (every other
  call answers `403` with `setup2fa`, and the web app shows the setup); the
  Admin Center refuses it until then. Mail and sync apps then need app
  passwords; the account password isn't accepted there. An account whose
  only second step is a passkey signs in with the passkey: its password
  alone is refused (`403` with `passkeyNeeded`), also in the Admin Center
  (which takes the passkey itself) and on the browser pages that connect an app (`/app-login`, the
  Nextcloud login page), which then ask to sign in to the web app first.
- **Require app passwords** — mail and sync apps (IMAP, POP3, SMTP,
  ActiveSync, EWS, the Nextcloud and Ondura clients) take app passwords
  only; the account password opens the web app and nothing else. Use it
  to keep account passwords out of mail programs without asking everyone
  for two-step sign-in. It takes effect at once: apps that hold the
  account password are refused from their next sign-in on (Outlook and
  the like show their password prompt), and each person creates app
  passwords in the web app's settings. The Ondura apps then sign in
  through the browser.

**Administrators always need two-step sign-in**, whatever the rules say:
organization admins and everyone with an admin role. An administrator
without an authenticator app or passkey can't open the Admin Center (the
sign-in page says so, and a session from before is signed out); they sign
in to the web app, which shows the setup, and then to the Admin Center.
Their mail and sync apps need app passwords. After installing, set it up
for the first administrator the same way. If an administrator loses the
phone, another one resets it, or `ondura-server user two-step-reset` on
the server.

Changes are audited as `signin.rule`. Endpoints: `GET/POST
/admin/api/signin-rules` (`{ networks, twoStep, appPasswords }`), `GET/POST
/admin/api/mailboxes/<id>/signin` (`{ own: rule | null }`).

## Directory sync and provisioning

### LDAP and Active Directory

*Settings → Directory sync* reads the people of an LDAP directory (Active
Directory, OpenLDAP, 389 DS, FreeIPA …) on a schedule (every 5 minutes to
7 days, default hourly) and with *Sync now* (`dirsync.rs`, own LDAP v3
client in `ldap.rs`):

- **Connection**: `ldap://` or `ldaps://` (port 389/636 unless given). The
  certificate is checked against the Mozilla roots, or against your own CA
  when its certificate is pasted; *Don't check the server's certificate* is
  for trusted networks only. The service account (bind DN and password; the
  password is never shown again) needs read access to the people and
  groups. *Test connection* binds and counts what the filters find, without
  saving.
- **People**: everyone under the base DN who matches the filter (default
  `(&(objectClass=person)(mail=*))`; for AD e.g.
  `(&(objectCategory=person)(objectClass=user)(mail=*))`) and has a `mail`
  on one of the server's domains gets an account with a random password
  (others are counted as skipped, also an entry whose address no account
  can have, which is named in the server log; an existing account with that
  address is taken over, except an administrator's, see below). Name
  (`displayName`, else `cn`), title, department
  (`department` or `departmentNumber`), office
  (`physicalDeliveryOfficeName`), `telephoneNumber`, `mobile` and
  `manager` fill the directory profile; `smtp:` entries of
  `proxyAddresses` become aliases; a changed `mail` becomes the primary
  address. In AD, `userAccountControl` decides whether the account is on.
  Entries are recognised by `objectGUID` (AD) or `entryUUID` (OpenLDAP),
  else by DN (table `ldap_links`), so renames and moves keep the account.
  Results are read in pages of 500 (AD's 1000-entry limit); at most
  50,000 entries.
- **Leaving**: with *Switch off accounts whose entry is gone*, accounts
  synced earlier and no longer found are switched off (not deleted). A run
  that finds nobody at all switches nobody off.
- **Administrators**: an account with administrator rights that was made
  here isn't taken over by an entry with its address (it counts as skipped,
  with a line in the server log). Otherwise whoever may enter an address in
  the directory could sign in to the Admin Center with the password of that
  entry. To hand such an account to the directory, take its administrator
  rights away, sync, and give them back. The last administrator is never
  switched off by a sync, whatever the directory says.
- **Groups**: with a group filter (e.g. `(&(objectClass=group)(mail=*))` or
  `(objectClass=groupOfNames)`), each group becomes a [distribution
  list](#groups) of its members that have accounts (who may send:
  organisation); the address is the group's `mail` or its `cn` on the
  first domain. The directory decides which of the people here are on the
  list; what it doesn't know stays when an administrator added it: outside
  addresses, other lists, shared mailboxes. Lists made this way are deleted
  when their group is gone, but not by a run that finds no group at all. A
  group that can't be taken over is named in the server log and its list
  stays as it is: its address belongs to an account, a team or the list of
  another group, or it has more than 2,000 members here (Active Directory
  sends more than 1,500 in parts; such a list is kept by hand).
- **Addresses with a meaning**: `admin`, `administrator`, `hostmaster`,
  `postmaster` and `webmaster` are where certificate authorities send the
  mail that proves whose domain it is, and `abuse`, `root`, `security` and a
  few more are where others report trouble. A group doesn't get one of them
  by its name: `Postmaster` becomes `postmaster-group@…`, and a `mail` like
  that is only taken over when the list was made in the Admin Center before.
- **Sign-in**: with *Check passwords of synced accounts with the directory*,
  web app, mail apps and app sign-ins of synced accounts bind as the person
  with the password given (empty passwords are refused before they reach
  the directory, where they would count as anonymous); the password stored
  here isn't used. App passwords, passkeys and single sign-on work as
  before. If the directory can't be reached, those sign-ins fail as "try
  again later": that doesn't count as a wrong password, so nobody is locked
  out, and mail apps keep the password they have. It is asked again after
  ten seconds. Where the
  web app asks for the account password (two-step sign-in, passkeys), the
  directory checks it too; it can only be changed there.
- **One address, two entries**: the account stays with the entry it was
  linked to first. Another entry with the same `mail` is skipped (counted
  as skipped, with a line in the server log) as long as the first one
  exists; otherwise whoever may edit one entry could take over someone
  else's account.

Each run is in the audit log (`ldap.sync` with the counts; created and
switched-off accounts as `mailbox.*` with `ldap` as the actor) and shown in
the settings. Endpoints: `POST /admin/api/ldap/test` (settings as body),
`POST /admin/api/ldap/sync`; the settings go with `PATCH
/admin/api/settings` (`ldap`).

### SCIM

Identity providers that provision accounts over SCIM 2.0 (Microsoft Entra
ID, Okta, authentik, JumpCloud …) can create, change and switch off
accounts here (`scim.rs`). Turn it on under *Settings → Provisioning (SCIM)*,
make a token (shown once; only its SHA-256 is kept) and enter the tenant URL
`https://<host>/scim/v2` and the token at the provider.

- **Users** are the accounts of kind *user*: `id` is the account number,
  `userName` the primary address (it must be on one of the server's
  domains). New users get a mailbox with a random password; they sign in
  through [single sign-on](#admin-center) or get a password from you.
  `displayName` / `name`, `title`, work and mobile `phoneNumbers`, the work
  address (as office), and the enterprise extension's `department` and
  `manager` fill the directory profile. A new `userName` becomes the primary
  address and the old one stays as alias. `active: false` switches the
  account off, also when something else in the same request is refused. Only
  the last administrator stays on: that request is refused. `DELETE`
  switches the account off and ends provisioning for it (it no
  longer shows in `/Users`), but the mailbox and its data stay until you
  delete them; provisioned again, the same account comes back.
- **An address given again**: when the provider makes a user with the address
  of an account it switched off before, but with another `externalId`, that
  is another person, and the request is refused (`409`): they would find the
  mail of the one before. Delete the old account in the Admin Center (or
  rename it, or switch it on when it is the same person after all); the
  provider's next try works then.
- **Groups** become [distribution lists](#groups) (who may send:
  organisation): the address is the work e-mail the provider sends or is made
  from the display name on the first domain (`Team Einkauf` →
  `team-einkauf@…`; names like `Postmaster` get `-group`, as with the
  directory above). Members are accounts and other groups of the provider,
  and can be added, removed or replaced with PATCH. What an administrator
  added to the list stays on it, because the provider can't know it:
  outside addresses, lists made here, shared mailboxes.
- Supported: `GET/POST /Users`, `GET/PUT/PATCH/DELETE /Users/<id>`, the same
  for `/Groups`, `eq` filters on `userName`, `emails.value`, `externalId`,
  `id` and `displayName`, paging with `startIndex`/`count` (at most 200; a
  page of large groups can be shorter, as `itemsPerPage` says),
  `excludedAttributes=members`, `/ServiceProviderConfig` and
  `/ResourceTypes`. No bulk, sort or ETags. The provider's ids are kept as
  `externalId` (table `scim_links`). Changes are audited with `scim` as the
  actor.
- What the server doesn't understand it refuses with `400` and changes
  nothing: other filters, a value for `active` that is neither true nor
  false, members to remove that can't be told. What it can't look up at the
  moment is a `500`, which the provider tries again, never an empty answer:
  some providers write back what they read. A request may have 8 MB, a group
  2,000 members.

## Settings and avatars

The Admin Center has a **Settings** page for operational settings that take
effect immediately (no restart): ActiveSync device policies and whether a device
password is required, and whether real-time collaboration is enabled. These are
stored in the database and override the configuration file. The page also shows
the infrastructure settings (hostname, backend, ports, limits) read-only — those
are changed in `config.toml` with a restart.

**Single sign-on** on the same page connects the web app to an OpenID Connect
provider (Keycloak, Authentik, Entra ID, Google and the like): issuer URL
(`https://…`; its discovery document is read from
`/.well-known/openid-configuration`), client ID and secret (stored on the
server, never shown again; empty keeps it), the name on the button, and the
redirect URI to register at the provider (`https://<host>/mail/api/oidc/callback`).
The provider may be on the local network. People whose verified e-mail
address belongs to an account here (its primary address or an alias) are
signed in; no accounts are created,
and mail apps keep using passwords or app passwords. An address the provider
marks as not verified (`email_verified`, or `xms_edov` from Entra ID) is
refused. Changes are audited
without the secret. See [webmail.md](webmail.md).

**SAML 2.0 sign-in** (its own card) does the same for providers that speak
SAML (ADFS, Entra ID, Shibboleth, Keycloak and the like). Ondura is the
service provider: its entity ID is `https://<host>/mail/api/saml/metadata`
(the metadata are served there) and its assertion consumer service is
`https://<host>/mail/api/saml/acs` (HTTP-POST). Enter the provider's single
sign-on address (HTTP-Redirect binding, `https://…`), its signing
certificate (PEM), optionally its entity ID (then the issuer is checked), the
attribute holding the e-mail address (empty: `email`, `mail`, the usual
claim URIs, then a NameID that is an address) and the name on the button.
The server checks the answer itself (`saml.rs`): an XML signature over the
response or its assertion made with that certificate (exclusive
canonicalisation, RSA with SHA-256/384/512 or ECDSA; SHA-1 is refused, so
set an older provider's signature algorithm to SHA-256), and only what it
covers is used; the status, destination, the request it answers, audience,
time limits (three minutes of clock skew), bearer confirmation and that the
assertion is used only once. Where only the assertion is signed, its
`SubjectConfirmationData` has to name the request (`InResponseTo`), as the
usual providers do. Encrypted assertions and sign-ins started at
the provider aren't accepted. The attempt's cookie needs HTTPS
(`SameSite=None; Secure`, so it comes along with the provider's post).

**Mail retention** on the same page sets how many days the server keeps mail
before it removes it for good (0 = forever, the default): in *Deleted Items*
and *Junk Email*, counted from the day a message lands there (a daily run
notes that day; a message taken out in time stays), and in all other mail
folders (inbox, sent, archive, own folders; not drafts or the outbox),
counted from the date received — at least 30 days, and the page asks for
confirmation. The run happens once a day for every mailbox, removes at most
20,000 messages per folder kind and run, and is recorded in the audit log as
`retention.purge` with the number removed. Calendar, contacts, tasks and
notes are never touched. Mail apps see the removals like any other deletion.

**File retention** sets how many days recycle bins and previous versions in
Files and libraries are kept (0 = until someone deletes them). Until a policy
is saved, recycle bins keep items for 30 days and previous versions forever;
this is also where files deleted in an Ondura Drive folder on a computer end
up:
items in a recycle bin counted from when they were deleted, previous versions
from when they were replaced; the current file always stays. It runs with
mail retention once a day, at most 20,000 bin items and versions per run, and
is recorded in the audit log as `retention.files`. The recycle bin in the web
app tells people how long items stay.

`PATCH /admin/api/settings` takes `{ "retention": { "deletedDays",
"junkDays", "mailDays", "binDays", "versionDays" } }`.

Each mailbox can have an **avatar** (profile picture), set in the Admin Center on
the mailbox's General tab, or by the user through the Ondura client / webmail.
Avatars are PNG, JPEG, WebP or GIF and are shown by Ondura clients. Both pages
let you move, resize and turn the picture first and upload the part in the
frame (384 × 384 px, animations become a still picture); the API takes up to
1 MB.

### Calls (STUN and TURN)

Browsers in a call connect to each other directly (WebRTC); the
server only passes the connection messages. Across routers they need a STUN
server to learn their public addresses and, where neither side can reach the
other (mobile networks, strict firewalls, carrier-grade NAT), a TURN server
that relays the media. Without them, a call between two homes stays at
"connecting" on both sides.

The server has a STUN/TURN server built in (service *STUN/TURN*, section
`[turn]`), on by default:

```toml
[turn]
listen = ["0.0.0.0:3478"]     # UDP; [] turns it off
# public_ip = "203.0.113.10"  # default: the IPv4 address hostname resolves to
min_port = 49160              # relay ports, one per relayed connection
max_port = 49260
private_peers = true          # relay to 10.x, 172.16.x, 192.168.x and 100.64.x
```

- Open **UDP 3478** and **UDP 49160–49260** in the firewall (`ufw allow 3478/udp`, `ufw allow 49160:49260/udp`).
- Behind NAT or a gateway that forwards to the server (port forwarding, WireGuard): forward the same UDP ports to the server with the same port numbers, set `public_ip` to the public address, and don't masquerade (SNAT) the forwarded traffic: the relay checks the callers' real source addresses, and STUN reports what it sees.
- Every call gets the server's address with credentials that expire after 24 hours (signed with a secret of the server); there is nothing to set up. The Admin Center shows on *Settings → Calls* whether it runs and under which address.
- Whoever is in a call names the addresses the relay sends to. It never sends to the server itself (loopback and the server's own addresses, except its relay ports) or to link-local, multicast and broadcast addresses. Private networks are allowed, because people in a call may sit in the server's network; on a server with only the internet around it, `private_peers = false` keeps callers away from the UDP services of its internal network. For a meeting guest the relay sends to a private address only where someone signed in waits in a call. Two guests who can't reach each other directly, one of them in the server's network, therefore need the relay from both sides: port 3478 at the public address has to be reachable from that network too.
- One person can use a third of the relay ports at a time, all guests together two thirds. A call takes one port per person and connection (two people: two ports; sixteen people: up to fifteen each), so widen `min_port`–`max_port`, in the firewall as well, if many large calls run at once.
- It answers over UDP only. For networks that only let HTTPS through, add a TURN server on TCP/TLS 443 (e.g. coturn with `turns:`) below.

The *Calls* card also lists further STUN and TURN servers (`stun:`, `turn:`,
`turns:` addresses, one per line), given to browsers in addition to the
built-in one. A TURN server there needs a user name and password, which
every browser in a call receives, a guest's too. The password is never shown
again; an empty field keeps it. `PATCH /admin/api/settings` takes `{ "ice": { "urls",
"username", "credential" } }`.

## Admin Center

`https://mail.example.com/admin` – sign in with a mailbox that has administrator rights (`--admin` when created, or the checkbox in the Admin Center). It has the same functions as the command line
On a phone or a narrow window the navigation sits behind the menu button
at the top left, and lists too wide for the screen show each entry as a card.
The Admin Center can be installed as an app of its own like the web app's
apps (see *Installing the apps* in the web app guide). Beyond the command
line it offers:

- overview of storage (mailboxes, and files: personal drives and shared
  libraries beside sites, with recycle bins and older versions), devices, the queue and the connection details for clients,
- the **load** of the server on the overview: memory and CPU used by the Ondura
  process (CPU as a share of the whole machine, beside the machine's own), and
  the network throughput of the host (all interfaces but loopback; a process
  can't be measured on its own here), and how full the disk with the data
  directory is (and the one with the cloud files, when that is another).
  Figures are sampled every 5 seconds from
  `/proc` and the last 15 minutes of all but the disk are drawn as small charts that update while
  the overview is open (`GET /admin/api/system`). Only on Linux,
- the **system status** on the overview (`GET /admin/api/health`, for admins
  with access to the settings), one line per check with a fix where one is
  needed: the data directory (and a separate cloud files directory) is
  writable, belongs to the user the service runs as and has enough free space
  (a warning below 2 GB or 5 %; "read-only" points to the systemd unit's
  `ReadWritePaths`); the database answers (SQLite is flagged as the fallback);
  the certificate at `[tls] cert` is readable, not expired, not self-signed,
  valid for at least 14 more days and covers `hostname`, `mail_hostname` and
  the apps' host names (wildcards count); requests with `X-Forwarded-For` come
  from a trusted proxy (`behind_proxy`, `trusted_proxies`) that also sends
  `X-Forwarded-Proto: https`; and no spam blocklist refused the server's DNS
  resolver in the last day. *Check again* runs the checks once more,
- **Check for updates** in the *Server* card of the overview (for admins who may change the
  settings): asks GitHub for the newest release of Ondura Server and of the Ondura apps and
  shows whether this server is up to date (see [Updates](#updates)),
- the **devices** of all accounts: computers with the Ondura apps, phones and
  tablets, with updates sent to computers from here (see [Devices](#devices)),
- mailbox details with folders and sizes, forwarding, automatic replies status and devices,
- an audit log (see below).

Admin Center sessions end after eight hours without use; web app sessions after two weeks without use (each use moves the end on, so people who keep working stay signed in). The two are separate: a web app session (also one from single sign-on) does not open the Admin Center, which always asks for its own sign-in. Sign-ins are rate limited per user name and address. To turn the Admin Center off, set `admin_center = false`.

### Admin roles

An account with the *Organization admin* switch (`ondura-server user admin`,
or the checkbox on the account) may do everything in the Admin Center.
Under *Settings → Admin roles* organization admins give other accounts
rights for single areas without making them organization admins. A role has

- a **level per area** – none, read or change – for accounts, aliases,
  groups, domains, mail traffic, queue, quarantine, devices, transport
  rules, spam filter, sensitivity labels, S/MIME trust, settings (with
  services, directory sync and sign-in rules), audit log and eDiscovery,
- optionally **domains**: then its members see and change only what belongs to
  these domains — accounts, aliases and groups by their address, devices by
  their owner, queued mail, quarantined mail and the mail traffic log by
  sender or recipient. Areas that concern the whole server (rules, spam
  filter, labels, S/MIME, settings, audit log, eDiscovery) can only be granted
  by a role without domains, and only such a role may add or remove domains,
- **members**: the accounts that hold it.

A new role can start from a **template** – Helpdesk, User management, Mail
flow, Security & compliance, Domain admin (meant with domains selected) or
Read only – which fills in name, description and rights; all stay editable.
Whoever holds several roles gets the rights of all of them. Members sign in at
`/admin` as usual and see only the pages their roles grant; pages they may
only read are marked *Read only* and have no buttons that change anything.
The server checks every request itself, so the page is no way around a role.
Only organization admins manage roles and give or take organization admin
rights, and only they change the accounts of admins (organization admins and
role members) and their aliases, so a delegated admin can't take over a more
powerful account by resetting its password or by taking over one of its
addresses. Held items of a mailbox on litigation hold are
mail: listing and downloading them takes the right to *change* that mailbox,
reading mailboxes is not enough. eDiscovery is the same: searching, opening
and exporting mail take *change*, so a role like *Read only* reads nobody's
mail. When a role's domain is removed, the role keeps it (and with it its
limit) until an organization admin takes it out. Changes to roles are audited (`admin-role.create`,
`.update`, `.delete`). Taking a role away ends the member's Admin Center
session at its next request. API: `GET/POST /admin/api/roles`,
`PUT/DELETE /admin/api/roles/<id>`; `GET /admin/api/me` returns the signed-in
admin's `access`.

### Mail traffic

*Mail flow → Mail traffic* shows what happened to mail and why. The buttons
above the tiles pick the period: *Today*, *This week* (from Monday), *This
month*, *This year* or *All time* (everything still kept). The tiles count, per
recipient and from the start of that period at midnight in the admin's time
zone:

| Tile | Counts |
| --- | --- |
| Received | mail from other servers delivered to a mailbox (also into Junk Email or the [quarantine](#quarantine)) |
| Sent | mail from the organization's accounts handed to the receiving server, or delivered to a mailbox of this server |
| Rejected | refused for good: incoming mail at the SMTP dialogue (unknown or disabled mailbox, relay, blocklist, DMARC, spam score, virus, transport rule, size), sent mail by a policy (send-as, virus, transport rule, sensitivity label, group permission) |
| Deferred | asked to try again later (greylisting, scanner, database or the sender's DNS records briefly unavailable) |
| Undeliverable | sent mail the receiving server refused, or that the queue gave up on |

Each tile draws a line — per day for the last 7 days (today, this week) or
30 days (this month), per month for the last 12 months (this year) or since the
oldest entry (all time) — and, when clicked, filters the log below to its kind.
The log shows the chosen period only. The log lists every message per recipient with time,
direction, result, envelope sender (`<>` for bounces), recipient, subject,
reason and the address of the connecting server. The reason is the SMTP reply
and, where a check decided, the details behind it — for a spam rejection the
score and the tests that hit (`550 5.7.1 Message rejected as spam (spam score
16.2: DATE_MISSING, …)`), for a transport rule its name. `554 5.6.0` stands
for a message with more than 10,000 parts, more than 5,000 lines of header or
over 1 MB of it, `554 5.4.6` for one that has passed a hundred servers, usually
because two mailboxes or rules forward to each other. The log can be
filtered by result and direction and searched by sender, recipient, subject,
reason or address; *Load older* pages back. *Received* lists everything the
server took in, like its tile: mail in the junk folder and in the quarantine is
there too, marked in colour. *Junk* and *Quarantine* show only those. Lines
are kept for 365 days by default; *Settings → Mail traffic* changes that (0 keeps them forever, at most
3650), and the maintenance service removes older ones. Servers before this
setting kept 30 days, so their log starts filling up from the update. The same
data comes from
`GET /admin/api/mailflow/stats?since=<unix time>&offset=<seconds east of UTC>&from=<unix time>`
(totals since `since`, `0` for all; per day from `from`; also `keepDays` and
`oldest`) and
`GET /admin/api/mailflow/log?outcome=&direction=&q=&since=<unix time>&before=<id>&limit=`
(`outcome` takes several, separated by commas).

A rejected message never reaches the server's storage, so it can't be
released; the sending server tells its sender. Mail held by the spam filter
or a rule is in the [quarantine](#quarantine) instead.

### Transport rules

*Mail flow → Rules* holds rules for the whole organization. They run in order on every message the server accepts: mail coming in from other servers (*incoming*) and mail sent by the organization's accounts — from Outlook, phones, the web app or any SMTP client, also to other mailboxes on the server (*sent*). Mail the web app encrypts (S/MIME) is looked at twice: before it is encrypted, so that a rule can reject it for what it says, and like all other mail when it is sent, when only its headers can be read; mail encrypted by Outlook or another program is only seen encrypted. A rule applies when all of its filled-in conditions match:

| Condition | Matches when |
| --- | --- |
| Direction | incoming, sent, or both |
| Sender | the From address is one of the listed addresses or ends in a listed `@domain` |
| Recipient | any recipient is listed (address or `@domain`) |
| Recipient outside | at least one recipient is outside the organization's domains |
| Subject | the subject contains one of the words (case-insensitive) |
| Attachment | the message has an attachment |
| Size | the message is larger than the given number of KB |
| Header | the message has this header; with a value, the header contains it (case-insensitive, as written) |
| Text | the subject or the message text contains one of the words (case-insensitive) |
| Sensitive data | the subject and text hold at least the given number of IBANs and/or credit card numbers |

IBANs are recognized by their country's length and the mod-97 check digits, card numbers by a known issuer prefix (Visa, Mastercard, American Express, Discover, Diners, JCB, Maestro, UnionPay), a fitting length and the Luhn check; both may be written with single spaces (cards also with hyphens) between groups. With *Also look in attachments*, text words and sensitive data are also searched in attachments: plain text (txt, csv, md, html and the like), PDF (with `pdftotext` from poppler-utils, at most 20 seconds), Word, Excel and PowerPoint (docx, xlsx, pptx), OpenDocument (odt, ods, odp) and RTF — all pages, sheets and slides — and inside ZIP archives (the names of the files in it and the text of those files, also of a ZIP inside, at most 200 files); files over 25 MB, pictures, other archives and encrypted ZIP entries are skipped. A message that is attached counts with its subject, its text and its own attachments (up to three messages, one in the other). A rule such as "sent, to outside, contains a credit card number → reject" keeps card data from leaving by mail.

Exceptions — sender, recipient or subject words — keep a rule from applying even when its conditions match.

Actions: put a text in front of the subject (once), append a notice (disclaimer) as its own text part after the message (not on signed or encrypted mail, and only one notice per message: that of the first rule that applies), send a copy (Bcc) to addresses, redirect the message to addresses instead of its recipients, add a header (`X-…`; address, subject, date and authentication headers can't be set), deliver incoming mail to the junk folder, hold it in the [quarantine](#quarantine), or reject the message with a reason (sent mail is refused with that reason; incoming mail gets `550 5.7.1`). *Don't apply further rules* ends the run after a matching rule. Rules can be switched off, reordered and tried out with *Test rules*, which shows which rules a message with a given sender, recipients, subject, text and extra headers would hit, without sending anything. Copies and redirects to outside addresses go through the delivery queue. Creating, changing, switching and deleting rules is recorded in the audit log (`transport-rule.*`).

### S/MIME trust

*Settings → S/MIME trust* lists the root and intermediate certificates the server trusts for S/MIME signatures (PEM or DER files; several certificates in one file are fine; at most 200). The web app shows a signed message as *verified* when the signer's certificate leads to one of them and is meant for e-mail; see the S/MIME part of [webmail.md](webmail.md). Without entries, signatures are checked but not their certificate chain. Adding a self-signed certificate of a person trusts exactly that certificate (unless it says that it is one of a CA, then also what it issued). Changes are recorded in the audit log (`smime-root.add`, `smime-root.delete`). Endpoints: `GET /admin/api/smime-roots`, `POST /admin/api/smime-roots` (`{ "data": <base64 of the file> }`), `DELETE /admin/api/smime-roots/<id>`.

Below, *Revocation lists* shows the certificate revocation lists the server has fetched for signed mail: issuer, address, number of entries, when it was fetched (with a note when the last fetch failed) and when the next list is due. The server fetches them by itself; see [webmail.md](webmail.md). Endpoint: `GET /admin/api/smime-crls`. *OCSP checks* shows the answers of OCSP responders for certificates that name no list: certificate, responder, status (good, revoked, unknown), when it was fetched (with a note when the last fetch failed) and until when the answer holds. Endpoint: `GET /admin/api/smime-ocsp`.

Phones that leave the check of a certificate to the server (ActiveSync `ValidateCert`) get the same answer as the web app: valid only when it leads to one of these certificates, is meant for e-mail, has not expired and is on no revocation list. Without entries here such a phone shows signers as unknown.

A shared mailbox's own S/MIME certificate is imported on its *Signature* tab (PKCS#12 with its password, or PEM; it must be for one of the mailbox's addresses). See [webmail.md](webmail.md) for how it is used. Endpoints: `POST /admin/api/mailboxes/<id>/smime` (`{ "data": <base64>, "password" }`), `DELETE /admin/api/mailboxes/<id>/smime/<certificate id>`; recorded as `mailbox.smime.import` / `mailbox.smime.delete`.

### eDiscovery

*eDiscovery* in the Admin Center searches mail across all mailboxes (or
chosen ones), e.g. for a retention duty or legal proceedings: words (all
must occur in subject, sender, recipients or text), a sender and a recipient
(parts of addresses or names), a period and "only with attachments".
Optionally items kept by a litigation hold are searched too (by subject,
sender and folder; a recipient or attachment condition leaves them out). It
shows the count and size per mailbox and the newest 500 matches; each can be
downloaded as `.eml`, all matches (up to 50,000) exported as one mbox file
whose `From ` lines name the mailbox, and the list exported as CSV. Searches,
opened messages and exports are recorded in the audit log
(`ediscovery.search`, `.open`, `.export`, `.list`). Endpoints: `POST
/admin/api/ediscovery` (`{ "words", "from", "to", "after", "before",
"attachments", "mailboxes": [ids], "held" }`), `GET
/admin/api/ediscovery/item/<m…|h…>.eml`, `GET
/admin/api/ediscovery/export.mbox?q=<query as JSON>`, `GET …/export.csv?q=`
(`ediscovery.rs`).

### Branding

*Settings → Branding* puts the organization's own name and logo in place of
"Ondura" and the Ondura logo: in the web app (top bar, start page, window
title, sign-in page, share-link pages) and in the Admin Center (header,
window title, sign-in page). Texts of the web app that name Ondura – "Sign in
with your Ondura account", "Ondura Meet" – then name the brand. The name has
at most 40 characters; empty means "Ondura". The logo is a PNG, JPEG, WebP,
GIF or SVG of at most 512 KB, best square; *Use the Ondura logo* goes back.
The server keeps the name with the other settings and the logo in the `meta`
table (`branding.logo`), serves the logo at the usual `/mail/logo.svg` and
`/admin/logo.svg` (with its own content type; an SVG can't run scripts there)
and puts the name into each page as `<meta name="ondura-brand">`. API: `PATCH
/admin/api/settings` with `{ "brandName" }`, `PUT` or `DELETE
/admin/api/branding/logo` with the image as the body (`branding.rs`). The
desktop and phone apps keep their own name and icon.

*Logo in mail programs (BIMI)* is the logo Gmail, Apple Mail, Yahoo and
others show next to the organization's mails. It is served to everyone,
without signing in, at `https://<hostname>/.well-known/bimi.svg`; until an
admin sets one, that is the Ondura logo on a full square. BIMI only takes SVG
Tiny PS, so an uploaded SVG is cleaned on upload (`bimi.rs`): root set to
`version="1.2" baseProfile="tiny-ps"`, the viewBox made square (the drawing
centred), a `<title>` added (the brand name) when missing; editor data,
comments, DOCTYPE, scripts, animations, links, event handlers and external
references are left out; CSS classes and `style` become presentation
attributes. Clip paths, masks, filters, patterns, embedded pictures and the
like are refused with the reason, and so is a result over 32 KB. *Use the
branding logo* takes over the branding logo (if it is an SVG). API: `PUT` or
`DELETE /admin/api/branding/bimi` with the SVG as the body, `POST
…/branding/bimi?from=logo`. Every domain's DNS records (Admin Center and
`ondura-server dns`) list the matching TXT record as optional:
`default._bimi.<domain>  TXT  "v=BIMI1; l=https://<hostname>/.well-known/bimi.svg; a="`.
Mail programs show the logo only when the domain's DMARC policy is
`p=quarantine` or `p=reject`; Gmail and Apple Mail also want a mark
certificate (VMC/CMC, then `a=` points to it).

The other way round, Ondura Mail shows the BIMI logos of other senders: mail
that passed DMARC at delivery, under a policy of `p=quarantine` or `p=reject`,
is marked (`SENDER_VERIFIED` flag, needs `smtp.verify_incoming`), and the web
app and the desktop app show the sender domain's logo as its picture in the
message list when the sender has no profile picture. The server looks up
`default._bimi.<domain>` (then the organizational domain), fetches the `l=`
SVG over https from public addresses only, cleans it like an upload and keeps
it for a day (a missing logo for six hours). Signed-in clients get it at
`GET /mail/api/bimi/<domain>` or `GET /api/v1/bimi/<domain>` (404 without
one); the server's own domains answer with the organization's BIMI logo.

*Default appearance* (as the system, light, dark) and *Default accent colour*
set the web app's look for everyone who hasn't chosen their own under
*Settings → Appearance*; a person's own choice always wins. They are kept with
the other settings (`PATCH /admin/api/settings` with `{ "defaultTheme",
"defaultAccent" }`) and put into the pages as `<meta name="ondura-look">` for
the first paint.

### Audit log

The *Audit log* page records who did what and when:

| Actions | What |
| --- | --- |
| `admin.login`, `webmail.login` | Sign-ins to the Admin Center and the web app (with the address they came from). |
| `login.failed`, `login.locked` | Wrong passwords, wrong two-step codes after the right password, and sign-ins refused because of too many failures (the typed address, which app, and the address they came from), from the web app, the Admin Center, mail programs, phones and the Ondura and Nextcloud apps. An app repeats a refused sign-in all the time, so the same one is written every ten minutes at most; on the mail ports only names of accounts are recorded, and one public address causes at most 100 entries in ten minutes. |
| `mailbox.*`, `alias.*`, `domain.*`, `permission.*`, `device.*`, `transport-rule.*`, `settings.change`, … | Changes made in the Admin Center. |
| `2fa.*`, `app-password.*`, `passkey.*` | Two-step sign-in turned on or off, app passwords created, passkeys added or removed. |
| `smime.import`, `smime.delete` | S/MIME certificates imported or removed by their owner. |
| `share.*` | Share links created and revoked, library members, folder permissions, calendars and documents shared. |
| `delegate.send`, `delegate.delete`, `delegate.move`, `delegate.empty`, `delegate.sweep` | Sending, deleting and moving in a mailbox opened with full access, recorded under the person who did it, with the mailbox in the details. |

The page filters by words in the user or details, by action (a group such as `share.*` or one action) and by period, loads older entries page by page, and exports the current filter as CSV. Entries are kept for the number of days set under *Settings → Audit log* (365 by default, `0` keeps them forever); older ones are removed every few minutes. Endpoints: `GET /admin/api/audit?q=&action=&from=&to=&before=&limit=` and `GET /admin/api/audit/export.csv` with the same filter.

## Services

Ondura Server is one program, but its parts run as separate services (`services.rs`). Each listener and background worker has a supervisor of its own: if one fails – a port that can't be bound, a crash – only that service is marked *Failed* and started again after 5 s, then after up to 5 minutes; the others keep running. Mail delivery goes on while IMAP is down, and the web app stays up when port 25 is taken.

| Service | What it covers |
|---|---|
| `smtp` | Mail from other servers (`[smtp] inbound`, port 25) |
| `submission` | Sending from mail apps (`submission`/`submissions`, 587/465) |
| `delivery` | The queue of outgoing mail |
| `imap`, `pop3` | Mailbox access for mail apps |
| `web` | HTTP/HTTPS – web app, Admin Center, Autodiscover |
| `activesync`, `ews`, `dav` | Exchange ActiveSync, EWS, CalDAV/CardDAV on the web server |
| `files` | Files: `/files`, its API, WebDAV and the Nextcloud-compatible access |
| `meet` | Calls and meetings |
| `jobs` | Search index, directory sync, retention, online archive, calendar subscriptions, clean-ups |
| `scheduler` | Send later, snoozed mail, Web Push, copies for mail apps |
| `maintenance` | Database clean-up every 6 hours |
| `federation` | Sending chat messages and contact answers to other Ondura servers (see [Federation](#federation)) |

The Admin Center shows them under *Settings → Services* with their state (*Running*, *Stopped*, *Failed* with the error, *Not set up* when the configuration file has no ports for it), the ports, how long they have been running and how often they were restarted. Each can be restarted, stopped and started on its own; the page refreshes every 5 seconds.

- **Restarting a listener** binds its ports again; connections already open (an IMAP session, a running upload) are kept.
- **The web server** can only be restarted, not stopped – the Admin Center runs on it.
- **Stopping a web part** (`activesync`, `ews`, `dav`, `files`, `meet`) answers its requests with `503 Service Unavailable`; the rest of the web server keeps working. Restarting Meet ends calls in progress.
- **Stopped services stay stopped** when the server restarts, until an administrator starts them again (meta key `services_stopped`).

### Connections and memory

Each port takes a number of connections at once. The numbers are fixed, there is nothing to set:

| Service | In all | From one address | Of one account |
|---|---|---|---|
| `smtp`, `submission` (per port) | 512 | 20 | 100 |
| `imap` (per port) | 4,096 | 64 | 200 |
| `pop3` (per port) | 512 | 32 | 200 |
| `web` (per port, WebSockets included) | 4,096 | 256 | 300 |
| Documents open for editing | 4,096, and 300 people in one document | 100 (guests) | 100 |

- **An address** is an IPv4 address or an IPv6 `/64`. Its number counts for connections without a sign-in only, so an office behind one address isn't short of any. Private addresses (a reverse proxy, a gateway, the own network) have no number of their own.
- **When all are in use**, a new connection takes the place of one that nobody has signed in on, from the network that holds most of them.
- **Messages and uploads on their way, and answers being fetched**, have room for eight of the largest messages there can be (`max_message_size`; at least 1 GB, at most a quarter of the machine's memory), once for mail and once for the web. What doesn't fit is answered `452` (mail) or `503` (web) and comes again a little later.
- **Room on the disk**: mail is put off (`452` or `451`, so the other server tries again; `507` in the web app) when less than 1.25 % of the disk with the database, at most 256 MB, would stay free. On a full disk the database can't write anything, and then nobody could sign in to delete something. Files stop earlier, at 5 % or 1 GB, and the system status warns before both. For PostgreSQL the server looks at `/var/lib/postgresql`; with a database elsewhere keep an eye on that machine's disk yourself.
- **Open files**: the server raises its own limit to 65,536, as far as the system lets it.
- **Exports** (mailbox archives, held messages, search results of eDiscovery): one at a time for each mailbox or administrator, four in all.

**Reading the configuration again**: *Reload configuration* on the same page, `systemctl reload ondura-server` (SIGHUP) or `POST /admin/api/config/reload` reads `config.toml` again without restarting the server. Values read when they are used – app host names, `only_known_hosts`, limits, `[spam]`, `[cloud]`, `[features]`, `[activesync]`, … – apply at once; listeners whose ports (or `behind_proxy`/`hsts`) changed are restarted, unless they were stopped. `hostname`, `time_zone`, `data_dir`, `[database]` and `[tls]` keep their running values until the server is restarted; the result says which. A file with an error changes nothing and the error is shown. Reloads are audited (`config.reload`).

Endpoints: `GET /admin/api/services`, `POST /admin/api/services/<id>/start|stop|restart`. Changes are audited (`service.start`, `service.stop`, `service.restart`).

## Apps

Administrators decide which apps the organization has (`features.rs`): **Files**, **Sites**, **Meet** (chat, channels, calls, meetings, webinars), **Tasks**, **Notes**, **Forms** and **Bookings**. Mail with its calendar and contacts is the core of the server and always on. The Admin Center has them under *Settings → Apps*, each with a switch.

| App | Needs | What goes off with it |
|---|---|---|
| `files` | – | Files in the web app, `/mail/api/cloud/…`, `/api/v1/cloud/…`, share links, the Nextcloud-compatible sync (`/remote.php`) and its previews (`/index.php/core/preview`, `/index.php/apps/files/api/v1/thumbnail`), attaching files from Files. Discovery, sign-in and OCS of the Nextcloud apps (`/status.php`, `/index.php/login`, `/ocs`) stay while Notes is on |
| `sites` | `files` | Sites, their pages, lists, news and channels' site links, new document libraries (`/mail/api/site…`, `/mail/api/cloud/library…`), the weekly site digest, site calendars in mail apps |
| `meet` | – | Meet in the web app (chat, channels, calls, meetings, webinars), `/mail/api/chat…`, `/mail/api/call…`, `/mail/api/meet…`, `/api/v1/meet…`, `/api/v1/chats`, the *Online meeting* switch for events and the call buttons on people |
| `tasks` | – | Tasks in the web app (`/mail/api/task…`, `/mail/api/plan…`); tasks in mail apps over ActiveSync, EWS and CalDAV stay |
| `notes` | – | Notes in the web app and shared notebooks (`/mail/api/note…`, `/mail/api/notebook…`), the Nextcloud Notes API (`/index.php/apps/notes/…`) |
| `forms` | – | Forms and their public pages (`/mail/api/forms…`, `/mail/api/form/…`) |
| `bookings` | – | Booking pages and their public pages (`/mail/api/bookings…`, `/mail/api/book/…`) |
| `dms` | – | The document archive (`/dms`, `/mail/api/dms…`); its documents stay on disk while it is off |

Team plans in Tasks are kept in the file store: they are only there while both Tasks and Files are on.

- **Off means off for everyone**: the app disappears from the web app's app launcher and start page, an address of it opens the start page, and every interface of it answers `403` with `{"error": "…", "feature": "<id>"}`. Its background work (digests, copies for mail apps) pauses.
- **Nothing is deleted.** Switch the app on again and its data is back as it was.
- **Dependencies**: an app is only active when everything it needs is active. Switching Files off also takes Sites off the air – Sites keeps its switch and is back as soon as Files is on again; the Admin Center says so before Files goes off. An app can't be switched on while something it needs is off (*"Sites needs Files: switch Files on first."*).
- **Defaults** come from `[features]` in the configuration file (`files` from `[cloud] enabled` when not set); the Admin Center's switches take precedence and are kept in the runtime settings (meta key `server_settings`, field `features`). *As in the configuration file* undoes them. Existing installations need no migration: without changes everything stays on.
- **Ondura apps and other clients** learn which apps are on from `features.apps` in `/.well-known/ondura-server` and from `features` in `GET /api/v1/me` and `GET /mail/api/me`.

This is different from stopping the `files` or `meet` *service* (see [Services](#services)): a stopped service is an operational pause that answers `503` and leaves the app in place; an app switched off here is gone from the product until it is switched on again.

Endpoints: `GET /admin/api/features`, `PATCH /admin/api/features` with `{"<id>": true|false, …}` (ids left out keep their state; several at once, e.g. Files and Sites together), `POST /admin/api/features/reset`. They belong to the *Settings* area of admin roles. Changes are audited (`features.change`, `features.reset`).

## Federation

Ondura servers of different organisations can work together, like external access between Microsoft 365 tenants (`federation.rs`). People find someone on another Ondura server by their full address – in Meet's people search, in *New conversation* or by writing to the address – and chat with them one-to-one. The first contact is a **request**: the other person sees the conversation with *Accept* and *Block* (writing back accepts too); until then they get at most 20 messages. Only the person asked accepts a request, never the server it came from, and at most 200 requests wait per person, 20 of them from one domain. People of **trusted domains** connect without a request and see each other's free/busy times when scheduling (times only, no subjects). Calls, files, polls and reactions stay within the organisation for now; conversations with someone from outside show an *External* badge.

*Settings → Federation with other Ondura servers* in the Admin Center:

| Setting | Meaning |
|---|---|
| Federation | *Off* (no connection to other servers, no discovery document), *Open* (every Ondura server, with a contact request; the default) or *Only trusted domains* |
| Share free/busy times | With trusted domains and accepted contacts |
| Trusted domains | One per line: contact without a request. A server name after a space (`partner.de mail.partner.de`) is used when discovery can't find the partner; it may then be on the local network |
| Blocked domains | One per line, refused both ways, subdomains included |

The page also shows this server's discovery address, its key and how many messages wait to be delivered (with the last error). The settings are kept in the runtime settings (meta key `server_settings`, field `federation`) and can be set with `PATCH /admin/api/settings` (`{"federation": {"mode": "off"|"open"|"trustedOnly", "trusted": [{"domain", "host"}], "blocked": [...], "freeBusy": true}}`); changes are audited (`settings.change`), as are requests (`federation.request`) and answers (`federation.contact`).

**How servers find and trust each other**

- Every server has an Ed25519 key (meta key `federation_key`, made on first use). `GET /.well-known/ondura-federation` publishes it with the server's address, the mail domains it serves and what it offers (`lookup`, `contact`, `chat`, `freebusy`).
- To reach `someone@example.org` the server looks for that document at the host entered for a trusted domain, else at the target of the `_autodiscover._tcp.example.org` SRV record (see [Domains and DNS](#domains-and-dns)), at `example.org`, `autodiscover.example.org` and `mail.example.org` – HTTPS only, with a valid certificate, on public addresses. The document must list `example.org`. Results are kept for an hour, and "no server there" for five minutes, so a call that names a domain can't send the server out again and again. The SRV record is believed as it comes, like an MX record for mail; for a partner domain enter the server's name as well (`partner.de mail.partner.de`), then only that host counts.
- Servers call each other with `POST /federation/v1/<op>` and a signature over method, path, receiving host, time and body hash (headers `Ondura-Fed-Time`, `Ondura-Fed-Signature`). The receiver checks it with the key of the sending person's domain, so nobody can speak for a domain without controlling its server; calls more than five minutes off are refused. Lookups are limited to 120 per minute and domain and only answer for an exact address of a person (not shared mailboxes, rooms, disabled or hidden accounts, nor for addresses only a catch-all alias takes mail for).
- Another server changes and deletes only the messages its own people wrote, and answers for free/busy times only of the people it was asked about.
- What goes out waits in `fed_outbox` and is sent by the `federation` service, in order per person, retried with growing pauses for up to three days, also when the other side can't look this server up at the moment (`503`) or the clocks differ (`401`). A server that is slow or down holds up only what goes there. When the other side blocks, nothing more goes there.

For two servers to find each other, port 443 must be reachable and the Autodiscover records of the domain (or a trusted-domain entry with the server) must be in place. Accounts are not created on the other server: someone from outside is a contact of the person they talk to (`fed_contacts`), shown in the conversation with their name and address.

## Command line

Run as root (or as `ondura`); files created by root are handed over to the service user automatically.

```sh
ondura-server domain add|remove|list [example.com]
ondura-server user add you@example.com --name "Your Name" [--password …] [--admin] [--kind user|shared|room] [--no-mailbox]
ondura-server user passwd you@example.com [--password …]     # without --password: random, printed; signs the account out of the web app
ondura-server user admin you@example.com on|off
ondura-server user mailbox you@example.com on|off            # give or remove the mailbox
ondura-server user hidden you@example.com on|off             # hide from or show in people search
ondura-server user two-step-reset you@example.com            # turn off two-step sign-in, remove passkeys (lost phone)
ondura-server user delete you@example.com
ondura-server user list
ondura-server alias add info@example.com you@example.com
ondura-server alias remove info@example.com
ondura-server alias list
ondura-server dkim generate|show example.com
ondura-server dns example.com                               # DNS records again
ondura-server dane [example.org …]                          # does DNSSEC work here, and what these domains demand of their mail servers
ondura-server queue list | retry <id> | delete <id>
ondura-server secrets reset                                 # start over when secrets.key is lost, see "Backup and restore"
ondura-server setup-postgres [--role ondura] [--dbname ondura] [--url …] [--dry-run]
ondura-server bootstrap [--domain …] [--email …] [--password …]   # first-run: domain + admin mailbox
```

Deleting an account (here or in the Admin Center) removes its mail, calendar, personal files and personal notebooks. What it holds for others stays: libraries it owns pass to another member (a library owner first, else an editor or viewer, who becomes owner), its documents in libraries that stay pass to the library's owner, notebooks it made for a site pass to another site member, and pictures it pasted into documents, site pages, signatures or notes of others pass to the owner of that content (so they keep showing). A library nobody else is a member of is deleted with the account.

With the default PostgreSQL backend the database uses peer authentication, so admin commands only connect as the `ondura` service user. When run as root (e.g. `sudo ondura-server user add …`) the command automatically re-runs as that user, so it just works; the server itself must be started through systemd, which already runs as `ondura`.

The configuration file defaults to `/etc/ondura-server/config.toml` (`--config` or `ONDURA_CONFIG` for another one).

## Clients

With the Autodiscover record in place, clients only need the e-mail address and password.

| Client | Setup |
| --- | --- |
| Browser (no install) | Open `https://mail.example.com/mail` and sign in – see the [webmail guide](webmail.md) |
| Ondura Mail | Add an Exchange Server (on-premises) account. EWS URL if asked: `https://mail.example.com/EWS/Exchange.asmx` |
| iPhone / iPad | *Settings › Mail › Accounts › Add Account › Microsoft Exchange*. Server if asked: `mail.example.com` |
| Android (Gmail app, Samsung Email) | *Add account › Exchange*. Server: `mail.example.com` |
| Outlook for iOS / Android | Add the address, choose *Exchange* if asked. |
| Thunderbird, Evolution and other EWS clients | Exchange/EWS account with `https://mail.example.com/EWS/Exchange.asmx` |
| Other mail programs | Sending via SMTP `mail.example.com`, port 587 (STARTTLS) or 465 (SSL/TLS), login with address and password |

User names: the e-mail address, an alias, or the part before `@` when it is unique on the server. `DOMAIN\name` is accepted as well.

Classic Outlook for Windows (MAPI) is not supported; use Ondura Mail on Windows.

## Mail flow

**Incoming**: other servers deliver to port 25. Ondura Server accepts mail only for its domains, checks SPF, DKIM and DMARC (result in the `Authentication-Results` header; such a line that a message brings along under this server's name is removed), rejects mail that fails DMARC with `p=reject` and puts `p=quarantine` failures and spam into the junk folder. If the DNS has no answer for a record that this takes, mail from a `p=reject` domain has to come again later (`451`) and mail from a `p=quarantine` domain goes to the junk folder: whoever forges a sender could be counting on that. Has it none for the DMARC record of a name below a domain, the record of the domain above counts. DMARC speaks for the one domain in `From`, which is read as mail programs read it: `eva@ example.com` and `eva@example.com.` are `eva@example.com`. A message that names addresses of several domains there, or a domain that can't exist (`eva@example..com`), or that has a second `From`, could show another sender in every program, so it is rejected as well (`550`; with `enforce_dmarc = false` it goes to the junk folder). Mail from people here names exactly one sender, an address they may send from.

**Outgoing**: messages to other domains are signed with the domain's DKIM key and delivered via the recipient's MX hosts, with opportunistic TLS. Up to 20 messages go out at once, at most three of them to the same domain (or in all, through a relay), so a slow mail server holds up only its own mail. Failed attempts are retried after 5, 10 and 30 minutes, then every few hours; after `queue_lifetime_days` the sender gets a non-delivery report. The queue is visible in the Admin Center and with `ondura-server queue list`. A message can go to 2,000 recipients; a distribution list counts as one of them.

**Encryption on the way**: mail is encrypted if the other server can do that, with whatever certificate it has. Nobody could tell otherwise which one is right, or that it could encrypt at all. A domain that wants more publishes it, in one of two ways, and both are honoured automatically:

- **DANE**: the domain names the certificates of its mail servers in the DNS (TLSA records) and signs that with DNSSEC, as many providers in Germany and the Netherlands do. A mail server that shows another certificate, or doesn't encrypt, gets no mail. The domain's next one is tried, and if there is none left, the message waits in the queue like after any other failed attempt. So it does when the signatures of the domain are wrong.
- **MTA-STS**: the domain names its mail servers on a web page and wants certificates from a known CA for them (`mode: enforce`). The policy is asked for once an hour and holds for as long as it says. Where a server has DANE records as well, those decide about its certificate.

DANE needs DNS servers that pass on the signatures, also over TCP, because signed answers are long. Some forget them when another program has asked for the same before without wanting them; those won't do. The server asks those in `/etc/resolv.conf`, or the ones behind systemd-resolved, and checks everything itself from the root of the DNS down, so they don't have to be trusted. If one loses a proof now and then, the server asks the DNS servers of the domain itself for it (port 53). `ondura-server dane` tells for each whether it does, and `ondura-server dane example.com` what a domain demands of its mail servers. If none does, as with some routers and providers, mail goes as it would without DANE, and the log says so at the start; a resolver of your own fixes that ([Spam filtering](#spam-filtering) shows how to set one up). If signatures stop coming through later, mail to other domains waits for up to an hour and then goes without DANE.

`dane_exceptions` leaves out domains and mail servers, each with all names below it: those that your own DNS server answers differently than the rest of the world, or a partner whose records are broken and stay that way. Names that only a local network knows (`.lan`, `.local` and the like) are always left out. `dane = false` turns it off altogether.

**Relay**: if port 25 is blocked or you want a provider to send for you, set `smtp.relay` (STARTTLS on port 587, or implicit TLS on port 465) and optionally `relay_username`/`relay_password`.

**Automatic replies** are sent at most once every four days per sender, never to mailing lists, bounces or other automatic messages. A reply has at most 128 KB.

## Devices

*Devices* in the Admin Center lists the computers with the Ondura desktop apps and the phones and tablets that sync with ActiveSync, each with its user. An account can have several; its own are also in the account's *Devices* tab. The page needs access to the area devices, and roles limited to domains see the devices of their accounts only.

Click a column heading to sort. Tick devices to request an update, sign them out or remove them, several at once; what fails for one doesn't stop the others and is named afterwards. A click opens a device on a page of its own (`#devices/…`, which can be kept as a bookmark): an overview, its users, and for computers hardware and management, for phones the app, with the actions above.

Nothing here deletes anything on a device. Signing out, blocking and removing concern this server and the account; mail, files and programs on the device stay as they are.

### Computers

One row per installation of the Ondura apps (`GET /admin/api/clients`): the computer's name and system, the main account (the first Ondura account signed in there; other accounts of this server on it are listed on its page), the version (marked "older" when another client already runs a newer one) and whether it is connected (push connection open or a request in the last 5½ minutes, otherwise when it was last seen). Clients before 1.1.106 report only their version and are shown by address. Computers not seen for 90 days are dropped.

**Management.** The Ondura app asks once whether the organisation (the brand name, else the host name) may manage Ondura on the computer. Who agrees gets the **Ondura agent**, a small service of the operating system that keeps a direct line to this server, also while no Ondura app is open. People can take it back at any time in the account menu of the app (*Management of this computer*). Who had already agreed to updates by the server isn't asked again and gets no notice: the agent starts by itself after the update of the app.

The agent reports the computer's name, operating system, manufacturer, model, serial number, mainboard, BIOS, processor, memory, drives, free space on the system drive and graphics card, and nothing about the person: no user names, files or installed programs. The agent is part of the Windows setup in `C:\Program Files` and of the `.deb` and `.rpm` packages. On macOS, with the AppImage and with the Microsoft Store app there is none; these computers are listed without serial number and hardware.

- **Push update** (*Push update …* for several computers, or on the page of one): pick a release (listed from GitHub, or typed). Only computers whose user allowed management can be picked. The server only names the version; the computer downloads it from Ondura's releases, checks the signature and installs it. The agent does so while no Ondura app is open; otherwise the app installs it as soon as no call runs and nothing is unsaved. The request ends when the computer reports the version; *Take back* ends it before.
- **Query data again** has the agent send its data now. It does so by itself every 12 hours.
- **Sign out** takes back the app passwords the computer signs in with. If it uses the account's own password, there is nothing to take back: change that password instead.
- **Remove** ends the management, switches the agent off and takes the computer off the list, optionally signing it out as well. A computer that is still signed in shows up again with its next request, unmanaged.

A reverse proxy has to pass on WebSockets for `/api/v1/agent/ws`, as for `/api/v1/ws`.

### Phones and tablets

With `provisioning = true`, a device must accept the server's security policy before it syncs; `require_password = true` makes the policy demand a device PIN of `min_password_length`. What a phone tells about itself (model, system, language, operator) depends on its mail app. Outlook for iOS and Android syncs through Microsoft's servers and reports neither the model nor the system.

- **Sign out** takes back the app password the phone was set up with, as for computers.
- **Block** stops a device from syncing until unblocked.
- **Remove** forgets the device; it sets up its sync again on the next connection unless it was signed out.

Only administrators can remove a device that is blocked: in their own list in the web app people can remove the others.

All of this goes by the id a device names itself, as ActiveSync has it. Someone who has the phone *and* gets at the password in it can sign in with another device, so for a stolen phone also change the account's password, or remove the app password the phone was set up with. Use the maker's own service (Find My, Find Hub) to erase a lost phone.

An account can have 100 phones and tablets. When there are more, the one that hasn't synced for the longest time is forgotten (never a blocked one).

## Spam filtering

Ondura Server checks mail from other servers itself; nothing has to be installed. Each check adds points, and the total decides:

**Admin Center**: *Mail flow → Spam filter* sets everything below except `rspamd` – the detection strength (*Low* = junk from 7 points, *Medium* = 5, *High* = 3.5, or a custom score), the quarantine and reject scores (0 = off), how long quarantined mail is kept, the blocklists, greylisting, trusting contacts and the built-in checks as a whole. It also shows how much the learning filter knows and can reset it. Values saved there take precedence over `[spam]` in the configuration file, take effect at once and are audited (`settings.change`, `spam.reset_learning`). Endpoints: `PATCH /admin/api/settings` with `{ "spam": { "builtin", "junkScore", "quarantineScore", "rejectScore", "quarantineDays", "dnsbl", "dnsblReject", "greylisting", "greylistDelay", "trustContacts" } }` (only the named fields change), `POST /admin/api/spam/reset-learning`.

| Score | What happens |
|---|---|
| below `junk_score` (default 5) | inbox |
| from `junk_score` | Junk Email |
| from `quarantine_score` (if set) | held in the quarantine |
| from `reject_score` (if set) | rejected (`550`) |

The checks (`antispam/`):

- **The connecting server**: DNS blocklists – a listing on one of `dnsbl_reject` (default Spamhaus ZEN) rejects the mail at `MAIL FROM` already, one of `dnsbl` adds 4 points; no reverse DNS name (1.5) or one that doesn't resolve back (1); a HELO that is an IP address (1), no host name (1.5) or this server's own name or domain (4).
- **The domains**: the sender's domain (From and envelope) and the domains of all links in the message, each reduced to its registered part, are looked up on the domain blocklists of `domain_bl` (default Spamhaus DBL and SURBL); a listing adds 5 points, once per list. The server's own domains are skipped.
- **Authentication** (with `verify_incoming`): SPF fail (3) or softfail (1), invalid DKIM signatures (1.5), DMARC fail (2.5); `p=reject` still rejects, `p=quarantine` still goes to Junk Email.
- **The message**: no `Date` (1), a date more than a day ahead (1.5) or a month old (1), no `Message-ID` (1), a display name that shows another address than the sender's (2.5, typical for phishing), no or an empty `From` (2), a subject in capitals (1) or empty (0.5), a sender under a top-level domain mostly used for spam such as `.auction`, `.autos`, `.shop`, `.top`, `.xyz` (1.5), none of the recipients in To or Cc without being list mail (1.5; 3 when To and Cc only name addresses of other domains, as spam sent in blind copy does).
- **The Bayesian filter**, trained by the users: a message moved into Junk Email (web app, Outlook, phones, IMAP programs) is learned as spam, one moved out of it as wanted mail; mail from a recipient's contacts is learned as wanted on delivery. Once 20 messages of each kind are learned it adds up to 5 points (probability ≥ 99 %) or takes up to 3 off (≤ 1 %). Moves by inbox rules, retention and the server itself don't count. The data is in `spam_tokens`/`spam_learned`, shared by all mailboxes.

Each message gets `X-Spam-Score` and `X-Spam-Status: Yes|No, score=… required=… tests=…` (which checks counted, with their points), spam also `X-Spam-Flag: YES`. The same score and tests are in the *Reason* column of [Mail traffic](#mail-traffic) for delivered mail too, together with a safe or blocked sender or a transport rule that decided, so an admin sees why a message got through.

**Blocklists and the DNS resolver**: Spamhaus, SURBL and other lists don't answer queries that come through public resolvers (Google, Cloudflare, many hosting providers' own); they answer with an error code (`127.255.255.x`, `127.0.1.255`, SURBL `127.0.0.1`), and the list then checks nothing. The server notices this and shows it in the Admin Center (*Spam filter* and the overview) for a day after the last refusal. The fix is a resolver of your own with the server's address and reverse DNS:

```sh
sudo apt install unbound
# /etc/systemd/resolved.conf: under [Resolve] set DNS=127.0.0.1 and Domains=~.
sudo systemctl restart systemd-resolved ondura-server
```

`DNS=` alone doesn't stop systemd-resolved from also asking the DNS servers the
network interface got by DHCP (`resolvectl status` lists them under the
interface), and their answers can still be refused. Turn those off in netplan
(`dhcp4-overrides: {use-dns: false}` and `dhcp6-overrides: {use-dns: false}`
under the interface, then `sudo netplan apply`).

**Safe and blocked senders** of each mailbox decide before the score: mail from a blocked sender always goes to Junk Email, mail from a safe sender – and, with `trust_contacts` (default), from a contact – never goes there or to the quarantine (unless DMARC fails, since the sender may be forged). An entry is an address or a domain (with its subdomains). Users keep them in the web app under *Settings → Junk Email*, and with *Junk → Block sender* / *Not junk → Never block sender* on a message; Outlook's *Junk → Block Sender* / *Never Block Sender* use EWS `MarkAsJunk`. Endpoints: `POST /mail/api/junk` (`{ "id", "junk", "sender": "block" | "safe" }`), `GET /mail/api/junk/senders`, `POST /mail/api/junk/sender` (`{ "entry", "blocked" }` or `{ "entry", "remove": true }`). A transport rule still overrides both.

**Greylisting** answers the first attempt of an unknown sender with `451` – real servers try again after a few minutes, most spam software doesn't. With `greylisting = "suspicious"` (default) only servers without a confirmed reverse DNS name or on a blocklist are greylisted, so mail from well-run servers isn't delayed; `all` greylists every new sender, `off` none. A network (/24, IPv6 /64) that came back once is let through for 35 days. A server that the SPF record of the envelope sender's domain authorizes is never greylisted: large providers retry from ever other networks, so their mail would otherwise wait for hours.

Mail from this machine and from private networks (`10.x`, `192.168.x`, …) skips the blocklist, reverse DNS and greylisting checks – behind a gateway that doesn't pass on the real addresses all mail would look like it came from there.

**Blocklists and DNS**: Spamhaus and others refuse queries that come through big public resolvers (Google, Cloudflare and often the hosting provider's); the server then logs a warning once and ignores the list. A resolver of your own on the server fixes that:

```sh
sudo apt install unbound   # then use 127.0.0.1 as resolver (/etc/systemd/resolved.conf: DNS=127.0.0.1)
```

**rspamd** can take over instead: with `rspamd = "http://127.0.0.1:11333"` rspamd scores every message and the built-in checks are off (the safe and blocked senders still apply). rspamd's action decides by default (*reject* rejects, *add header*/*rewrite subject* go to junk); `junk_score` and `reject_score` set your own thresholds.

### Quarantine

With `quarantine_score` set, mail scoring at or above it (and below `reject_score`) isn't delivered but held on the server (`quarantine.rs`, table `quarantine`), one entry per recipient mailbox. A transport rule can hold mail too (*Hold incoming mail in the quarantine*). Held mail stays `quarantine_days` (default 30) and is then deleted by the daily job; copies that rules would send to outside addresses aren't sent.

- **Recipients** see *Quarantine* with the number of held messages in the web app's folder list (and always under *Settings → Mail → Junk Email → Open quarantine*; `/mail/#quarantine` opens it): sender, subject, why it was held, the text as plain text only (no HTML, pictures or opened attachments), *Release* (delivered to the inbox with inbox rules and Focused Inbox, marked `X-Ondura-Released: quarantine`) and *Delete*. Endpoints: `GET /mail/api/quarantine`, `GET /mail/api/quarantine/<id>`, `POST /mail/api/quarantine/release` and `/quarantine/delete` (`{ "id" }`).
- **Administrators** see all held mail under *Mail flow → Quarantine*, search by sender, subject or mailbox, download a message as `.eml`, release or delete it. Endpoints: `GET /admin/api/quarantine?q=`, `GET /admin/api/quarantine/<id>.eml`, `POST /admin/api/quarantine/<id>/release`, `DELETE /admin/api/quarantine/<id>`.

- **Notices by mail**: when mail is held, the recipient gets a mail (into the inbox; from *Ondura* `postmaster@<hostname>` unless *Quarantine notice sender* in *Mail flow → Spam filter* – `quarantineNoticeName`, `quarantineNoticeFrom` – says otherwise; empty goes back to the default) listing what is in their quarantine now – the new messages marked, at most 50 –, each with a *Release* link, and a link to the quarantine in the web app. The first held message is reported within a few minutes; after that a mailbox gets at most one notice every `quarantine_notice_hours` (default 4; *Mail flow → Spam filter → Quarantine notices*, 0 turns them off). A notice only goes out when something new was held. The release link (`/mail/release/<token>`, a random token per held message) works without signing in: it shows sender and subject and asks first, and only the form's button releases the message, so link scanners in mail filters don't release anything. People turn the notices off under *Settings → Mail → Junk Email* (`"quarantineNotice": false` on `POST /mail/api/settings`).

Releases, deletions and downloads are audited (`quarantine.*`; releases by link with `(notice link)`).

## Virus scanning

Ondura Server can check mail and uploaded files with [ClamAV](https://www.clamav.net):

```sh
sudo apt install clamav-daemon
```

Then in the Admin Center under *Settings → Virus scanning (ClamAV)*: turn it
on and enter clamd's address — its local socket (`/run/clamav/clamd.ctl` on
Debian/Ubuntu, also as `unix:/path`) or `host:port` for a clamd listening on
TCP (`TCPSocket 3310` in `clamd.conf`). *Test connection* asks clamd for its
version and has it check the EICAR test file. What is checked:

- **Mail** — incoming mail from other servers is refused with `550 5.7.1
  Message contains a virus (<name>)`; mail sent by people here (web app,
  mail apps, ActiveSync, EWS) is not sent and the sender gets the reason.
  Mail that apps store themselves — IMAP `APPEND` (answered `NO [CANNOT]`),
  messages and drafts saved over EWS (`ErrorVirusDetected`), drafts of the
  web app and messages imported through the client API — is not stored.
- **Files** — uploads in Files and libraries, through share links (guest
  uploads), WebDAV/Nextcloud (single and chunked uploads), files sent in
  chats, uploads to form questions, pictures and pages put into files open
  in the browser editors, and every file the editors write back are not
  stored when something is found; the person sees the reason.

Files and messages larger than the size limit (25 MB by default; clamd's own
`StreamMaxLength` is 25 MB too) aren't checked. When clamd can't be reached,
mail and files pass with a warning in the server log, unless *Refuse while
clamd can't be reached* is on: then incoming mail gets a temporary `451`
(the sending server tries again) and uploads and sending fail for now. Every
find is recorded in the audit log as `antivirus.found` (who, which file or
message, what was found).

## Behind a reverse proxy

If nginx, Caddy or Traefik already serve port 443, let them forward to Ondura Server's plain HTTP listener:

```toml
[http]
https = []
http = ["127.0.0.1:8080"]
behind_proxy = true
trusted_proxies = ["127.0.0.1"]
```

nginx example:

```nginx
server {
    listen 443 ssl http2;
    server_name mail.example.com autodiscover.example.com;
    # ssl_certificate …
    client_max_body_size 110m;
    location /remote.php/ {            # files over WebDAV, of any size
        client_max_body_size 0;
        proxy_request_buffering off;
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto https;
        proxy_read_timeout 1900s;
        proxy_buffering off;
    }
    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto https;
        proxy_read_timeout 1900s;      # ActiveSync push and EWS streaming
        proxy_buffering off;
    }
}
```

nginx also needs `proxy_set_header Upgrade $http_upgrade;` and
`proxy_set_header Connection $connection_upgrade;` (with the usual `map`) for
the WebSockets of the client API, co-editing and Meet.

Apache example (2.4.47 or newer; `a2enmod ssl proxy proxy_http headers rewrite http2`),
one virtual host for the server, the apps' host names and `autodiscover`:

```apache
<VirtualHost *:80>
    ServerName mail.example.com
    ServerAlias *.example.com
    RewriteEngine On
    RewriteRule ^ https://%{HTTP_HOST}%{REQUEST_URI} [R=301,L]
</VirtualHost>

<VirtualHost *:443>
    ServerName mail.example.com
    ServerAlias *.example.com
    Protocols h2 http/1.1
    SSLEngine on
    SSLCertificateFile    /etc/letsencrypt/live/example.com/fullchain.pem
    SSLCertificateKeyFile /etc/letsencrypt/live/example.com/privkey.pem

    ProxyRequests     Off
    ProxyPreserveHost On                 # Ondura needs the host name
    AllowEncodedSlashes NoDecode         # file names with / or % over WebDAV
    ProxyTimeout      1900               # ActiveSync push and EWS streaming
    LimitRequestBody  0                  # large uploads (Ondura sets its own limits)
    RequestHeader set X-Forwarded-Proto "https"
    RequestHeader set X-Forwarded-Port  "443"
    ProxyPass        / http://10.0.0.5:80/ upgrade=websocket nocanon
    ProxyPassReverse / http://10.0.0.5:80/
</VirtualHost>
```

`X-Forwarded-For` is set by Apache itself. On Ondura, put the proxy's address
into `trusted_proxies`; the *System status* card on the Admin Center's
overview shows the address requests come from if it isn't trusted yet.

SMTP and IMAP are not proxied: they reach Ondura directly, so Ondura still
needs a valid certificate of its own at the `[tls]` paths for STARTTLS, port
465 and IMAPS, covering `hostname`, `mail_hostname` and the apps' host names.
*Mail flow → Domains* in the Admin Center shows these steps with the server's
own names and paths when `behind_proxy` is on. Three ways:

1. **Let's Encrypt through the proxy** (recommended): the proxy passes port 80
   – at least `/.well-known/acme-challenge/` – on to Ondura's HTTP listener
   (nginx: `location /.well-known/acme-challenge/ { proxy_pass
   http://127.0.0.1:8080; proxy_set_header Host $host; }` in the port 80
   server). Then `sudo ondura-server certificate --email you@example.com`
   works as without a proxy and certbot renews by itself.
2. **The proxy's certificate**: if the proxy manages the certificate (certbot,
   Caddy, Traefik), copy `fullchain.pem` and `privkey.pem` to the `[tls]` paths
   after every renewal — on the same machine with
   `/usr/share/ondura-server/certbot-deploy-hook.sh` as certbot deploy hook,
   from another machine with a deploy hook running `scp`/`rsync`. Ondura picks
   up new files within five minutes.
3. **DNS challenge**: without port 80, get the certificate with certbot and a
   DNS plugin for your DNS provider and put it at the `[tls]` paths as in 2.

## Backup and restore

A backup has three parts, and all of them are needed. The database has the accounts, mail, calendars, contacts, tasks, notes, chats and pages, but of a file only its name: **the contents of files are in the data directory**.

1. **The database.** With the default **PostgreSQL** backend use `pg_dump` (and `pg_restore` to restore):

   ```sh
   sudo -u postgres pg_dump -Fc ondura > /backup/ondura-$(date +%F).dump
   ```

   With the **SQLite** fallback it is one file (`/var/lib/ondura-server/ondura.db` plus `-wal`/`-shm` files). This makes a consistent copy while the server runs:

   ```sh
   sqlite3 /var/lib/ondura-server/ondura.db ".backup '/backup/ondura-$(date +%F).db'"
   ```

2. **The data directory** `/var/lib/ondura-server`, after the database:

   ```sh
   rsync -aH --delete --exclude 'ondura.db*' --exclude thumbs/ /var/lib/ondura-server/ /backup/ondura-data/
   ```

   | Part | What it is |
   |---|---|
   | `cloud/` | The contents of all files in Files and in libraries with their earlier versions, and the files of chats, site lists and forms. With `files_dir` in the configuration they are there instead: back up that folder. |
   | `dms/` | The documents of the archive. |
   | `smime.key` | Seals the S/MIME private keys people imported. Without it those keys can't be opened any more, and neither can the mail encrypted for them. |
   | `secrets.key` | Seals the keys and passwords the server keeps in the database: DKIM keys, the keys of two-step sign-in, the key for other Ondura servers, and the passwords for the directory, single sign-on, the TURN server and GIPHY. |
   | `vapid.key` | The server's key for push notifications of the browsers. |
   | `office/` | The originals of Office files that are open in the browser editors. |
   | `thumbs/` | Preview pictures. They are made again and needn't be backed up. |

   `-H` keeps copies and earlier versions, which share their data on the disk, from being stored twice.

3. **The configuration** `/etc/ondura-server`.

Keep the backup as private as the server itself: whoever has all three can read everything, the sealed keys included. Backups from releases up to 1.1.101 have the keys of `secrets.key` readable in the database, except for S/MIME. If somebody may have seen one, make new DKIM keys.

To restore, stop the service, put back all three parts of the same backup (the files in `/var/lib/ondura-server` belong to `ondura`; with SQLite remove old `-wal`/`-shm` files) and start the service. Phones and desktop apps synchronise again by themselves. A file whose contents aren't there is listed but can't be opened, and the log names it. Programs that keep files in step take what came after the backup for deleted: Ondura Drive puts such files into the computer's recycle bin, from where they can be uploaded again.

The server starts only with the `secrets.key` its database is sealed with, and says so if it is missing or another one. If the file is lost for good, let it start over:

```sh
sudo ondura-server secrets reset
```

This makes new DKIM keys and prints their records for the DNS. Two-step sign-in is turned off for the accounts it lists, and the passwords for the directory, single sign-on, the TURN server and GIPHY have to be entered again in the Admin Center; the first two are off until then.

## Updates

*Check for updates* on the overview of the Admin Center asks GitHub (`api.github.com`, HTTPS) which releases there are and shows the newest version of the server and of the Ondura apps, with links to the release notes. The server asks only when the button is pressed, tells GitHub nothing about itself, and installs nothing. The same check renews the list of versions under *Devices → Push update*. A development build counts as the release it was built on. Over the API: `GET /admin/api/updates` for the result of the last check, `POST /admin/api/updates/check` for a new one.

Install the new package over the old one (`apt install ./ondura-server_<new>.deb`) and restart the service. Schema changes are applied to the database when the server starts; clients keep their sync state.

## Troubleshooting

- **Port 25 unreachable / no mail arrives**: check the MX record, the firewall (`ss -ltnp | grep :25`) and that no other mail server is running.
- **Mail is rejected by Gmail, Microsoft, …**: check reverse DNS, SPF, DKIM (`ondura-server dns example.com`) and DMARC. The bounce in the sender's inbox contains the remote server's answer.
- **Mail to a domain stays in the queue because "the certificate isn't one that … publishes"**: its mail server has another certificate than the domain's DANE records say, as a rule because somebody renewed it and forgot the records. `ondura-server dane <domain>` shows them. Tell the operator; if that takes too long, add the domain's mail server to `dane_exceptions`.
- **Mail to a domain stays in the queue because of a "DNSSEC check"**: the domain is signed, but something about it is wrong or doesn't answer. Compare `ondura-server dane <domain>` with what a DNSSEC test on the web says (such as dnsviz.net). If that finds nothing, or a signature or proof is only said to be missing, it gets lost on the way to your server: try another DNS server, and let it reach port 53 of others (UDP and TCP).
- **Phones do not find the server**: test `https://autodiscover.example.com/autodiscover/autodiscover.xml` (should ask for a password) or enter `mail.example.com` as server manually.
- **iPhone keeps asking for the password**: the certificate must be valid for the name the phone uses.
- **Device stuck**: remove it in the Admin Center; it will resynchronise.
- **`attempt to write a readonly database`**: the SQLite database or its directory is not writable by the `ondura` service user — usually because the server or a CLI command was once run as root. Fix ownership: `sudo systemctl stop ondura-server && sudo chown -R ondura:ondura /var/lib/ondura-server && sudo systemctl start ondura-server`. The server checks this at startup and reports it clearly.
- **More details**: `ONDURA_LOG=debug` (see [Configuration](#configuration)).

## Protocol support

| Protocol | Supported |
| --- | --- |
| Ondura client API | Native JSON/REST + WebSocket API at `/api/v1` for the Ondura client only (HTTP Basic auth, `X-Ondura-Client` header). Reuses the mailbox handlers (folders, messages, send, flag, move, delete, calendar, contacts, tasks, notes) plus incremental sync by modseq (`/sync`) and a push WebSocket (`/ws`). Other clients use EWS/ActiveSync instead. |
| SMTP | Receiving (port 25), submission with STARTTLS (587) and implicit TLS (465), AUTH PLAIN/LOGIN, SIZE, 8BITMIME, PIPELINING, SMTPUTF8 |
| Exchange ActiveSync | Versions 12.0–14.1: Provision (security policy), FolderSync and folder commands, Sync (mail, calendar, contacts, tasks, notes; windowing, filters, long polling), Ping (push), GetItemEstimate, SendMail, SmartReply, SmartForward, MoveItems, ItemOperations (fetch, attachments, empty folder), MeetingResponse, Settings (automatic replies, device and user information), ResolveRecipients (with free/busy), Search (address book and mailbox), ValidateCert |
| Exchange Web Services | Folders (get, find, create, update, move, delete, empty, hierarchy sync), items (find with paging, restrictions, sorting and search; calendar view with recurring series; get with MIME content; create, update, delete, move, copy, send; item sync), meeting requests, replies and cancellations, attachments, ResolveNames, automatic replies, free/busy (GetUserAvailability), room lists, streaming and pull notifications, mail tips |
| Autodiscover | POX (`/autodiscover/autodiscover.xml`, Outlook and mobile schema) and JSON (`/autodiscover/autodiscover.json`) |
| iCalendar (iTIP) | Invitations, replies and cancellations by mail with other systems. A message brings at most 100 meetings into the calendar (a room answers 10); calendars with more events are imported as a file |

**Limits of EWS and ActiveSync.** One request can name up to 5,000 things over EWS and as many as the protocol allows over ActiveSync (512 changes, 1,000 moves, 100 recipients or certificates, folders each once). It reads up to 400 MB of mail and gets up to 64 MB as the answer; a sync up to 200 MB and 16 MB. What doesn't fit is answered with "server busy" (EWS), "more available" or a status for the single item, and programs fetch the rest with their next request. A search over EWS has up to 250 conditions, a list up to 5,000 entries a page, a calendar view covers up to two years.

A program that wasn't connected for so long that 50,000 newer deletions have happened in the mailbox fetches its folders anew, because the server no longer knows what was deleted before that.

**Notes over EWS and ActiveSync.** A note's notebook and section appear as
the categories `Notebook: <name>` and `Section: <name>`; changing or adding
those categories in a client moves the note (a client that drops them leaves
the note where it is). Attached files are listed at the end of the body with
their download address (`https://<hostname>/mail/api/cloud/download/<id>`);
the list is removed again when a client sends the body back.

**Shared notebooks over EWS and ActiveSync.** Every shared or site notebook
someone can open appears in their mailbox as a notes folder under *Notes*,
one note per page (title, text as Markdown, section as `Section: <name>`).
Pictures carry their full address (`https://<host>/mail/api/image/…`, they
open in a browser signed in to Ondura), and the page's open comments follow
the text after a "Comments (answer in Ondura)" line; that part and the long
addresses are dropped again when a note comes back from the app.
The server keeps both in step: page changes in Ondura reach the notes, and
notes changed, added or deleted in a mail app change, add or delete pages for
people who may edit the notebook (a changed text arrives in open editors like
any other edit); for viewers the notes are put back. What someone writes in
such a folder is never lost: a new note of a viewer, and one the notebook has
no room for, moves to the person's own notes. Removing someone from
the notebook (or the site) removes the folder; a folder deleted in a mail app
comes back. The copies are made when a mail app connects and refreshed every
30 seconds while the person's apps are in use (every ten minutes otherwise);
the web app keeps them out of its personal notes. Comments,
history and pictures stay with the page in the web app.

**Site calendars over EWS and ActiveSync.** Every site someone belongs to
appears in their mailbox as a calendar folder under *Calendar*, named after
the site, with each site event (series and their single changes) as an event
shown as *free*, so it doesn't block anyone, and without a reminder. Like the
notebook copies they are kept in step both ways: site events reach the
copies; events changed, added or deleted in a mail app change the site
calendar for editors of the site, through the same steps as the web app
(invitations of site events go out as usual), while a reminder or other
personal change set on the phone stays on the phone; for viewers the copies
are put back, and an event they add (or one the site calendar can't take)
moves to their own calendar. Leaving the site removes the folder. The web app,
CalDAV and free/busy leave these copies out (they show the site calendars
themselves).

**Plan tasks over EWS and ActiveSync.** The plan tasks assigned to someone
appear in their mailbox in the tasks folder *Assigned to me* under *Tasks*
(open ones, and completed ones for a week), with title, notes, start and due
date, progress, priority as importance, the checklist as steps and the
plan's name as category. Completing or changing such a task in a mail app
changes the plan task for people who may edit the plan (assignees and
newly assigned people are notified as in the web app); otherwise, and for a
copy deleted in the app, the copy is put back — unassigning happens in the
plan. A task created in this folder in a mail app moves to the person's own
*Tasks*. The folder appears with the first assigned task; the web app's task
list leaves it out (My Day shows plan tasks itself).

**Room lists over EWS.** `GetRoomLists` returns one list per domain
(`rooms@<domain>`) and one per building set in the room details
(`rooms-<building>@<domain>`, e.g. `rooms-haus-sued@example.com`), so Outlook's
room finder can pick a building; `GetRooms` returns the rooms of a list.

Not supported over Exchange protocols: MAPI/HTTP (classic Outlook for Windows), public folders. (IMAP/POP3 and CalDAV/CardDAV, including task lists, are separate services; see [imap.md](imap.md) and [webmail.md](webmail.md).)

## Legal notes

Exchange ActiveSync and Exchange Web Services are implemented from the protocol documentation Microsoft publishes free of charge as Open Specifications. No Microsoft source code is used.

Two points are worth separating:

- **Which protocol.** The EWS-related specifications largely fall under the Microsoft Open Specifications Promise. The patents Microsoft actively licenses are chiefly around **Exchange ActiveSync (EAS)**, through its Exchange ActiveSync IP Licensing program; for servers that license is typically per server.
- **Publishing vs. operating.** Publishing this source code (under the AGPL) is the common practice for open-source ActiveSync implementations — Z-Push, for one, has been public under the AGPL for over a decade. The patent-license question arises mainly for whoever **runs a server that offers the sync to others, or distributes or commercializes it**, and is primarily a matter of US patent law. Private or internal self-hosting carries low practical risk.

If you intend to offer Ondura Server to third parties or sell it, clarify the EAS patent-license situation first — via Microsoft's Exchange ActiveSync licensing program or an IP lawyer. This is not legal advice.

Microsoft, Exchange, ActiveSync and Outlook are trademarks of the Microsoft group of companies. They are used only to name the protocols and clients Ondura Server works with; Ondura Server is not affiliated with or endorsed by Microsoft.
