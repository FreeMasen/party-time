#!/usr/bin/env bash
# Builds party-time and installs it as a systemd service on Linux.
#
#   ./scripts/build_and_install.sh
#
# Run it as your normal user from anywhere in the repo; it builds with your
# cargo and uses sudo for the install steps. Rerun it to upgrade: it
# replaces the binary, library, templates and unit, keeps the database and
# settings, and restarts the service if it's running.
#
# Layout (override with environment variables):
#   PREFIX=/usr/local        binary in $PREFIX/bin, libduckdb in $PREFIX/lib
#   APP_DIR=/opt/party-time  working directory: public/templates, public/css
#   DATA_DIR=/var/lib/party-time   database and admin token (service-owned)
#   CONFIG_DIR=/etc/party-time     party-time.env settings
#   SERVICE_USER=party             system user the service runs as
#
# DESTDIR=/some/dir stages everything under that directory instead, for
# packaging or a trial run: no sudo, no user creation, no ldconfig, no
# systemctl.
set -euo pipefail

PREFIX="${PREFIX:-/usr/local}"
APP_DIR="${APP_DIR:-/opt/party-time}"
DATA_DIR="${DATA_DIR:-/var/lib/party-time}"
CONFIG_DIR="${CONFIG_DIR:-/etc/party-time}"
SERVICE_USER="${SERVICE_USER:-party}"
DESTDIR="${DESTDIR:-}"

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPTS="$REPO/scripts"

say() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

# Privileged commands: plain when staging or already root, else via sudo.
if [[ -n "$DESTDIR" || "$(id -u)" -eq 0 ]]; then
    as_root() { "$@"; }
else
    command -v sudo > /dev/null || die "sudo is needed to install (or run as root)"
    as_root() { sudo "$@"; }
fi

# Fills in the @...@ placeholders in an installable file.
render() {
    sed -e "s|@PREFIX@|$PREFIX|g" \
        -e "s|@APP_DIR@|$APP_DIR|g" \
        -e "s|@DATA_DIR@|$DATA_DIR|g" \
        -e "s|@CONFIG_DIR@|$CONFIG_DIR|g" \
        -e "s|@SERVICE_USER@|$SERVICE_USER|g" \
        "$1"
}

if [[ -z "$DESTDIR" ]]; then
    [[ "$(uname -s)" == Linux ]] || die "this installs a systemd service, so it needs Linux (use DESTDIR=... for a trial run elsewhere)"
    command -v systemctl > /dev/null || die "systemctl not found; this script installs a systemd service"
fi
command -v cargo > /dev/null || die "cargo not found; install Rust from https://rustup.rs"

# ---- build -----------------------------------------------------------------
say "Building release binary"
(cd "$REPO" && cargo build --release --locked)
BIN="$REPO/target/release/party-time"
[[ -x "$BIN" ]] || die "build didn't produce $BIN"

# The duckdb crate downloads a prebuilt libduckdb into target/ and links the
# binary against it, so the library has to be installed alongside.
HOST="$(rustc -vV | sed -n 's/^host: //p')"
LIB_DIR="$(ls -d "$REPO/target/duckdb-download/$HOST"/v* 2> /dev/null | sort -V | tail -n 1 || true)"
LIB=""
for candidate in "$LIB_DIR/libduckdb.so" "$LIB_DIR/libduckdb.dylib"; do
    [[ -f "$candidate" ]] && LIB="$candidate" && break
done
[[ -n "$LIB" ]] || die "couldn't find libduckdb under target/duckdb-download/$HOST"

# ---- install ---------------------------------------------------------------
if [[ -z "$DESTDIR" ]] && ! id -u "$SERVICE_USER" > /dev/null 2>&1; then
    say "Creating system user $SERVICE_USER"
    as_root useradd --system --home-dir "$DATA_DIR" --no-create-home \
        --shell /usr/sbin/nologin "$SERVICE_USER"
fi

say "Installing binary and library into $DESTDIR$PREFIX"
as_root install -d -m 0755 "$DESTDIR$PREFIX/bin" "$DESTDIR$PREFIX/lib"
as_root install -m 0755 "$BIN" "$DESTDIR$PREFIX/bin/party-time"
as_root install -m 0644 "$LIB" "$DESTDIR$PREFIX/lib/$(basename "$LIB")"
if [[ -z "$DESTDIR" ]]; then
    as_root ldconfig
    # Some distributions (Fedora, RHEL, ...) don't search /usr/local/lib.
    if ! ldconfig -p | grep -q "$PREFIX/lib/$(basename "$LIB")"; then
        say "Adding $PREFIX/lib to the dynamic linker's search path"
        echo "$PREFIX/lib" | as_root tee /etc/ld.so.conf.d/party-time.conf > /dev/null
        as_root ldconfig
    fi
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
render "$SCRIPTS/party-admin" > "$TMP/party-admin"
as_root install -m 0755 "$TMP/party-admin" "$DESTDIR$PREFIX/bin/party-admin"

# Replace the templates wholesale, so ones deleted from the repo go too.
say "Installing templates and stylesheets into $DESTDIR$APP_DIR"
as_root install -d -m 0755 "$DESTDIR$APP_DIR"
as_root rm -rf "$DESTDIR$APP_DIR/public.new"
as_root install -d -m 0755 "$DESTDIR$APP_DIR/public.new/templates" "$DESTDIR$APP_DIR/public.new/css"
as_root cp -R "$REPO/public/templates/." "$DESTDIR$APP_DIR/public.new/templates/"
as_root cp -R "$REPO/public/css/." "$DESTDIR$APP_DIR/public.new/css/"
as_root chmod -R u=rwX,go=rX "$DESTDIR$APP_DIR/public.new"
as_root rm -rf "$DESTDIR$APP_DIR/public"
as_root mv "$DESTDIR$APP_DIR/public.new" "$DESTDIR$APP_DIR/public"

say "Preparing $DESTDIR$DATA_DIR"
as_root install -d -m 0750 "$DESTDIR$DATA_DIR"
[[ -z "$DESTDIR" ]] && as_root chown "$SERVICE_USER:$SERVICE_USER" "$DESTDIR$DATA_DIR"

as_root install -d -m 0755 "$DESTDIR$CONFIG_DIR"
ENV_FILE="$DESTDIR$CONFIG_DIR/party-time.env"
if as_root test -e "$ENV_FILE"; then
    say "Keeping existing settings in $ENV_FILE"
else
    say "Writing default settings to $ENV_FILE (edit PARTY_PUBLIC_URL!)"
    render "$SCRIPTS/party-time.env" > "$TMP/party-time.env"
    as_root install -m 0640 "$TMP/party-time.env" "$ENV_FILE"
    [[ -z "$DESTDIR" ]] && as_root chgrp "$SERVICE_USER" "$ENV_FILE"
fi

say "Installing systemd unit"
UNIT_DIR="$DESTDIR/etc/systemd/system"
render "$SCRIPTS/party-time.service" > "$TMP/party-time.service"
as_root install -d -m 0755 "$UNIT_DIR"
as_root install -m 0644 "$TMP/party-time.service" "$UNIT_DIR/party-time.service"

if [[ -n "$DESTDIR" ]]; then
    say "Staged under $DESTDIR"
    exit 0
fi

as_root systemctl daemon-reload
if systemctl is-active --quiet party-time; then
    say "Restarting party-time"
    as_root systemctl restart party-time
    systemctl --no-pager --lines=5 status party-time || true
elif as_root test -e "$DATA_DIR/data.duckdb"; then
    say "Installed. Start it with: sudo systemctl enable --now party-time"
else
    cat << EOF
==> Installed. First-time setup:
    1. Edit $CONFIG_DIR/party-time.env (at least PARTY_PUBLIC_URL)
    2. Create the database and its default host:
         party-admin init --name "Your Name" --email you@example.com
    3. Start the service:
         sudo systemctl enable --now party-time
    Then manage it with party-admin, e.g. party-admin guest list
EOF
fi
