#!/bin/sh
# certbot deploy hook: copies the renewed certificate of the server's host
# name to /etc/ondura-server/tls, readable by the ondura group. Ondura Server
# notices the new files on its own within five minutes (no restart needed);
# the reload at the end takes them up at once.
#
# Install:
#   ln -s /usr/share/ondura-server/certbot-deploy-hook.sh /etc/letsencrypt/renewal-hooks/deploy/ondura-server
# and run it once after the first `certbot certonly`:
#   RENEWED_LINEAGE=/etc/letsencrypt/live/mail.example.com /usr/share/ondura-server/certbot-deploy-hook.sh
set -eu
config=/etc/ondura-server/config.toml
host=$(sed -n 's/^hostname *= *"\(.*\)"/\1/p' "$config" | head -n1)
lineage=${RENEWED_LINEAGE:-/etc/letsencrypt/live/$host}
case "$lineage" in
    */live/"$host") ;;
    *) exit 0 ;;
esac
install -d -o root -g ondura -m 0750 /etc/ondura-server/tls
# -T: the names are files, whatever is there. Until this hook first ran the
# directory belongs to the service, and root must not follow a link in it
# into another directory.
install -T -o root -g ondura -m 0640 "$lineage/fullchain.pem" /etc/ondura-server/tls/fullchain.pem.new
install -T -o root -g ondura -m 0640 "$lineage/privkey.pem" /etc/ondura-server/tls/privkey.pem.new
mv -T /etc/ondura-server/tls/privkey.pem.new /etc/ondura-server/tls/privkey.pem
mv -T /etc/ondura-server/tls/fullchain.pem.new /etc/ondura-server/tls/fullchain.pem
systemctl reload ondura-server 2>/dev/null || true
