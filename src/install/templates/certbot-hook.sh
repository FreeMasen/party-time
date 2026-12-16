#!/bin/sh
# Written by `party-time init`. certbot runs every script in
# /etc/letsencrypt/renewal-hooks/deploy/ after it gets or renews any
# certificate; this one acts only on {{ host }}'s.
set -e
[ "${RENEWED_LINEAGE:-}" = "/etc/letsencrypt/live/{{ host }}" ] || exit 0
{% if proxy == "haproxy" %}

# HAProxy wants the certificate and key in one file.
umask 077
install -d -m 700 "$(dirname "{{ pem }}")"
cat "$RENEWED_LINEAGE/fullchain.pem" "$RENEWED_LINEAGE/privkey.pem" > "{{ pem }}.new"
mv "{{ pem }}.new" "{{ pem }}"
{% endif %}

systemctl reload {{ service }} 2> /dev/null || true
