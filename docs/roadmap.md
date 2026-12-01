# Roadmap

What is planned beyond what Ondura Server does today. Every change keeps to
the project's rules: no foreign services, tests and documentation with every
change; changes to the database schema come with a migration of existing
data.

## Planned

- [ ] Media server (SFU) for calls with more than 16 people speaking
  (needs a WebRTC stack on the server: a crate exception, or an external
  SFU such as LiveKit or mediasoup; webinars already take 100 watching)
- [ ] DANE (TLSA) for outbound delivery, once the resolver validates DNSSEC
- [ ] `mail-auth` 0.15 with a newer Rust toolchain (clears the `rsa` and
  `zip` advisories, see [SECURITY.md](../SECURITY.md))

## Tested with stand-ins only

Built and covered by tests, but not yet tried against the real thing:

- Passkeys with phones, Windows Hello and security keys
- Virus scanning with a real ClamAV
- Signed PDFs in Adobe Acrobat
- Calls across NAT with coturn, and in Safari, Firefox and on phones
- Presentations in PowerPoint itself
- Directory sync against a real Active Directory (tested with OpenLDAP)
- Live captions with real speech recognition
- Focused Inbox and the other EWS additions in Outlook for Mac
- SCIM provisioning from Entra ID itself (tested with its request shapes)
