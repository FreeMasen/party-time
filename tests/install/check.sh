#!/usr/bin/env bash
# Runs inside a test server (see run.sh), as root:
#
#   check.sh PROXY TLS
#
# PROXY is none, haproxy, nginx, caddy or apache; TLS is none, certbot,
# auto (Caddy) or files. It installs party-time from /release the way a
# person would (as a normal user, through sudo), creates an event and a
# guest with party-admin, then accepts the invitation over the web through
# the proxy, and checks the upgrade path (`init --defaults`) keeps working.
#
# Outgoing email is on (written to files in the outbox) for every proxy, so
# the guest's email change is confirmed from the emailed link; with no
# proxy it stays off, as a fresh install leaves it.
#
# certbot and Caddy get real certificates from Pebble (Let's Encrypt's test
# server, https://pebble:14000); "files" uses a self-signed certificate.
set -euo pipefail
# Never pipe a command into `grep -q`: grep stops reading at the first match,
# the command can die writing to the closed pipe, and with pipefail the match
# counts as a failure. Capture the output first: grep -q pattern <<< "$(cmd)".

PROXY=$1
TLS=$2
HOST=party.test
PEBBLE=https://pebble:14000/dir

step() { printf '\n--- %s\n' "$*"; }
fail() { printf '\nFAIL: %s\n' "$*" >&2; exit 1; }

# ---- the scenario's surroundings ---------------------------------------------
case "$TLS" in
    certbot | auto)
        step "Trusting Pebble's CA"
        cp /pebble/minica.pem /usr/local/share/ca-certificates/pebble-minica.crt
        update-ca-certificates > /dev/null
        ;;
esac
case "$TLS" in
    certbot)
        # certbot reads this for every run, including renewals.
        mkdir -p /etc/letsencrypt
        echo "server = $PEBBLE" > /etc/letsencrypt/cli.ini
        ;;
    auto)
        # Point Caddy's automatic HTTPS at Pebble; keep the stock site.
        { printf '{\n\tacme_ca %s\n}\n\n' "$PEBBLE"; cat /etc/caddy/Caddyfile; } > /tmp/Caddyfile
        mv /tmp/Caddyfile /etc/caddy/Caddyfile
        ;;
    files)
        step "Making a self-signed certificate"
        mkdir -p /etc/ssl/party-test
        openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=$HOST" \
            -addext "subjectAltName=DNS:$HOST" \
            -keyout /etc/ssl/party-test/key.pem -out /etc/ssl/party-test/cert.pem 2> /dev/null
        ;;
esac

case "$TLS" in
    none) BASE="http://$HOST" ;;
    *) BASE="https://$HOST" ;;
esac
[[ "$PROXY" == none ]] && BASE="http://$HOST:6565"
if [[ "$PROXY" == none ]]; then
    EMAIL_JSON='{"transport": "off"}'
else
    EMAIL_JSON='{"transport": "file", "from": "Harness Parties <parties@party.test>"}'
fi
OUTBOX=/var/lib/party-time/outbox

case "$TLS" in
    files) TLS_JSON='{"mode": "files", "cert": "/etc/ssl/party-test/cert.pem", "key": "/etc/ssl/party-test/key.pem"}' ;;
    certbot) TLS_JSON='{"mode": "certbot", "email": "harness@example.test"}' ;;
    *) TLS_JSON="{\"mode\": \"$TLS\"}" ;;
esac
cat > /home/tester/answers.json << EOF
{
  "public_url": "$BASE",
  "proxy": "$PROXY",
  "tls": $TLS_JSON,
  "timezone": "America/Chicago",
  "email": $EMAIL_JSON,
  "default_host": {"name": "Harness Host", "email": "host@example.test"}
}
EOF
chown tester: /home/tester/answers.json

# ---- install -------------------------------------------------------------------
step "Installing ($PROXY, TLS $TLS) as tester, through sudo"
su - tester -c '/release/party-time init --answers ~/answers.json' || fail "the installer failed"

systemctl is-active --quiet party-time || fail "party-time isn't running"
case "$PROXY" in
    none) ;;
    apache) systemctl is-active --quiet apache2 || fail "apache2 isn't running" ;;
    *) systemctl is-active --quiet "$PROXY" || fail "$PROXY isn't running" ;;
esac

# ---- the admin CLI -------------------------------------------------------------
for _ in $(seq 30); do
    party-admin guest list > /dev/null 2>&1 && break
    sleep 1
done
step "Creating an event and a guest with party-admin"
TITLE="Harness Party $RANDOM"
out=$(party-admin event add --title "$TITLE" --when "2030-01-02 19:00" --location "The test rig")
echo "$out"
EVENT=$(sed -n 's/^Created event \([0-9]*\):.*/\1/p' <<< "$out")
[[ -n "$EVENT" ]] || fail "no event id in: $out"

out=$(party-admin guest add --name "Web Guest")
echo "$out"
GUEST=$(sed -n 's/^Created guest \([0-9]*\):.*/\1/p' <<< "$out")
[[ -n "$GUEST" ]] || fail "no guest id in: $out"

out=$(party-admin invite --event "$EVENT" --guest "$GUEST")
echo "$out"
LINK=$(grep -o "$BASE/i/[0-9a-f]*" <<< "$out" || true)
[[ -n "$LINK" ]] || fail "no invite link starting with $BASE in: $out"
TOKEN=${LINK##*/}

# ---- the web -------------------------------------------------------------------
CURL=(curl -sS --max-time 20 --resolve "$HOST:80:127.0.0.1" --resolve "$HOST:443:127.0.0.1" --resolve "$HOST:6565:127.0.0.1")
case "$TLS" in
    certbot | auto)
        # Pebble signs with a root it makes at startup.
        curl -sS --cacert /pebble/minica.pem https://pebble:15000/roots/0 > /tmp/pebble-root.pem
        curl -sS --cacert /pebble/minica.pem https://pebble:15000/intermediates/0 >> /tmp/pebble-root.pem
        CURL+=(--cacert /tmp/pebble-root.pem)
        ;;
    files) CURL+=(--cacert /etc/ssl/party-test/cert.pem) ;;
esac

accept_invite() {
    local jar=$1
    step "Accepting the invitation at $LINK"
    # Caddy gets its certificate in the background after it starts, and a
    # proxy reload takes a moment, so give the first request some time.
    local final="" try
    for try in $(seq 30); do
        final=$("${CURL[@]}" -c "$jar" -b "$jar" -L -o /tmp/landing.html -w '%{http_code} %{url_effective}' "$LINK" 2> /tmp/curl.err) && break
        final=""
        sleep 1
    done
    [[ -n "$final" ]] || { cat /tmp/curl.err >&2; fail "couldn't fetch the invite link (TLS or proxy trouble?)"; }
    [[ $try -gt 1 ]] && echo "(answered after $try tries)"
    echo "landed on: $final"
    [[ "$final" == "200 $BASE/"* ]] || fail "expected a 200 page on $BASE, got: $final"
    grep -q "party_guest" "$jar" || fail "no party_guest cookie after accepting the invite"
    "${CURL[@]}" -b "$jar" -o /tmp/events.html --fail "$BASE/events" || fail "GET /events failed"
    grep -q "$TITLE" /tmp/events.html || fail "/events doesn't list \"$TITLE\""
    echo "/events lists \"$TITLE\""
}
accept_invite /tmp/cookies

if [[ "$TLS" != none ]]; then
    step "Checking plain HTTP redirects to HTTPS"
    loc=$("${CURL[@]}" -o /dev/null -w '%{http_code} %{redirect_url}' "http://$HOST/events")
    echo "$loc"
    [[ "$loc" == "301 https://$HOST/events" || "$loc" == "308 https://$HOST/events" ]] || fail "expected a redirect to https, got: $loc"
fi

SECRETS=("$TOKEN")
if [[ "$PROXY" != none ]]; then
    step "Sending a test email with party-admin"
    party-admin email test --to admin@party.test || fail "party-admin email test failed"
    grep -lqs "To: admin@party.test" "$OUTBOX"/*.eml || fail "no test email in $OUTBOX"

    step "Changing the guest's email through a confirmation email"
    rm -f "$OUTBOX"/*.eml
    out=$("${CURL[@]}" -b /tmp/cookies -o /dev/null -w '%{http_code} %{redirect_url}' -d email=web.guest@party.test "$BASE/me/email")
    [[ "$out" == "303 $BASE/me?email-sent=1" ]] || fail "expected a redirect to /me?email-sent=1, got: $out"
    eml=$(ls -t "$OUTBOX"/*.eml 2> /dev/null | head -1)
    [[ -n "$eml" ]] || fail "no confirmation email in $OUTBOX"
    # Undo quoted-printable line wrapping, then find the link.
    CONFIRM=$(tr -d '\r' < "$eml" | sed -e ':a' -e '/=$/{N;s/=\n//;ba}' | grep -o "$BASE/email/confirm/[0-9a-f]*" | head -1)
    [[ -n "$CONFIRM" ]] || fail "no confirmation link in $eml"
    echo "link: $CONFIRM"
    grep -q "web.guest@party.test" <<< "$(party-admin guest list)" && fail "the email changed before it was confirmed"
    "${CURL[@]}" -o /dev/null --fail "$CONFIRM" || fail "the confirmation page didn't load"
    grep -q "web.guest@party.test" <<< "$(party-admin guest list)" && fail "opening the link (not the button) changed the email"
    "${CURL[@]}" -X POST -o /tmp/confirmed.html --fail "$CONFIRM" || fail "confirming failed"
    grep -q "is now the email address" /tmp/confirmed.html || fail "the confirmation page didn't say it worked"
    grep -q "<web.guest@party.test>" <<< "$(party-admin guest list)" || fail "party-admin doesn't show the new email"
    echo "confirmed; party-admin shows <web.guest@party.test>"
    SECRETS+=("${CONFIRM##*/}")
fi

step "Checking secret tokens stayed out of the logs"
for TOKEN in "${SECRETS[@]}"; do
    if grep -rqs -- "$TOKEN" /var/log; then
        grep -rls -- "$TOKEN" /var/log >&2
        fail "a secret token is in a log file"
    fi
    if grep -q -- "$TOKEN" <<< "$(journalctl --no-pager 2> /dev/null)"; then
        journalctl --no-pager | grep -- "$TOKEN" | head -3 >&2
        fail "a secret token is in the journal"
    fi
done
echo "not in /var/log or the journal"

# ---- upgrade -------------------------------------------------------------------
step "Rerunning the installer with --defaults (an upgrade)"
su - tester -c '/release/party-time init --defaults' || fail "the rerun failed"
sleep 2
"${CURL[@]}" -b /tmp/cookies -o /tmp/events.html --fail "$BASE/events" || fail "GET /events failed after the rerun"
grep -q "$TITLE" /tmp/events.html || fail "/events lost \"$TITLE\" after the rerun"
echo "still serving \"$TITLE\" with the old cookie"

# ---- an earlier install, but no database ----------------------------------------
# The installer runs its questions as tester, who can't see into the data
# directory; it used to guess "an upgrade, so the database is there" and
# skip the default host. Now it checks with sudo.
step "Removing the database, then rerunning the installer"
DB=$(sh -c '. /etc/party-time/party-time.env; echo "$PARTY_DB"')
[[ -n "$DB" ]] || fail "no PARTY_DB in party-time.env"
systemctl stop party-time
rm -f "$DB" "$DB.wal"
out=$(su - tester -c '/release/party-time init --defaults' 2>&1) && fail "init --defaults went ahead with no database: $out"
grep -q "no database at $DB" <<< "$out" || fail "init --defaults didn't say the database is missing: $out"
echo "init --defaults stops and says why"
# The same answers without default_host (and the comma before it).
sed -e '/"default_host"/d' -e 's/^  "email": \(.*\),$/  "email": \1/' /home/tester/answers.json > /home/tester/no-host.json
chown tester: /home/tester/no-host.json
out=$(su - tester -c '/release/party-time init --answers ~/no-host.json' 2>&1) && fail "init --answers went ahead with no default_host: $out"
grep -q 'needs a "default_host"' <<< "$out" || fail "init --answers didn't ask for a default_host: $out"
echo "init --answers without a default_host stops and says why"
sed -i 's/"Harness Host"/"Second Host"/' /home/tester/answers.json
su - tester -c '/release/party-time init --answers ~/answers.json' || fail "the reinstall failed"
systemctl is-active --quiet party-time || fail "party-time isn't running after the reinstall"
for _ in $(seq 30); do
    party-admin guest list > /dev/null 2>&1 && break
    sleep 1
done
grep -q "Second Host" <<< "$(party-admin guest list)" || fail "the reinstall didn't create the default host"
echo "the reinstall made a new database with its default host"

printf '\nPASS: %s with TLS %s\n' "$PROXY" "$TLS"
