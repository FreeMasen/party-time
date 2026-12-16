#!/usr/bin/env bash
# Installs party-time from scratch in throwaway Docker servers, once per
# proxy and TLS combination, and checks each one with party-admin and a
# web client (see check.sh).
#
#   tests/install/run.sh                 # every scenario
#   tests/install/run.sh nginx caddy     # scenarios whose name matches
#   KEEP=1 tests/install/run.sh nginx    # leave failed servers running
#
# Needs Docker. The first run builds party-time for Linux in a container
# (DuckDB is compiled in, so that takes a while; later runs reuse the
# build cache in the party-install-target volume). On a Linux machine that
# already built it (as CI does), PARTY_BIN=path/to/party-time skips that.
#
# certbot and Caddy's automatic HTTPS get real certificates from Pebble,
# Let's Encrypt's test ACME server, running next to the servers. Each
# server is reachable as party.test on the test network, which is how
# Pebble validates its HTTP challenges.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"
WORK="${WORK:-$REPO/target/install-test}"
IMAGE=party-install-test
NET=party-install-test
RUST_IMAGE="${RUST_IMAGE:-rust:1.98-bookworm}"
PEBBLE_IMAGE="${PEBBLE_IMAGE:-ghcr.io/letsencrypt/pebble:2.10.3}"

SCENARIOS=(
    none/none
    haproxy/none haproxy/certbot haproxy/files
    nginx/none nginx/certbot nginx/files
    caddy/none caddy/auto caddy/files
    apache/none apache/certbot apache/files
)
if [[ $# -gt 0 ]]; then
    picked=()
    for s in "${SCENARIOS[@]}"; do
        for want in "$@"; do
            [[ "$s" == *"$want"* ]] && { picked+=("$s"); break; }
        done
    done
    SCENARIOS=("${picked[@]}")
    [[ ${#SCENARIOS[@]} -gt 0 ]] || { echo "no scenario matches: $*" >&2; exit 2; }
fi

say() { printf '==> %s\n' "$*"; }

# ---- build party-time for Linux --------------------------------------------------
mkdir -p "$WORK/release"
if [[ -n "${PARTY_BIN:-}" ]]; then
    say "Using $PARTY_BIN"
    cp "$PARTY_BIN" "$WORK/release/party-time"
else
    say "Building party-time for Linux ($RUST_IMAGE)"
    docker run --rm \
        -v "$REPO:/src:ro" \
        -v party-install-target:/target \
        -v party-install-cargo:/usr/local/cargo/registry \
        -v "$WORK/release:/out" \
        -e CARGO_TARGET_DIR=/target \
        -w /src "$RUST_IMAGE" \
        sh -c 'cargo build --release --locked --bin party-time && cp /target/release/party-time /out/'
fi
rm -rf "$WORK/release/public"
cp -R "$REPO/public" "$WORK/release/public"

say "Building the test server image"
docker build -q -t "$IMAGE" "$HERE" > /dev/null

# ---- Pebble --------------------------------------------------------------------
cleanup() {
    docker rm -f pebble > /dev/null 2>&1 || true
    docker network rm "$NET" > /dev/null 2>&1 || true
}
cleanup
trap cleanup EXIT
docker network create "$NET" > /dev/null
say "Starting Pebble ($PEBBLE_IMAGE)"
docker run -d --name pebble --network "$NET" \
    -e PEBBLE_VA_NOSLEEP=1 -e PEBBLE_WFE_NONCEREJECT=0 \
    -v "$HERE/pebble.json:/test/config/pebble-config.json:ro" \
    "$PEBBLE_IMAGE" -config /test/config/pebble-config.json > /dev/null
mkdir -p "$WORK/pebble"
docker cp pebble:/test/certs/pebble.minica.pem "$WORK/pebble/minica.pem"

# ---- the scenarios --------------------------------------------------------------
results=()
failed=0
for s in "${SCENARIOS[@]}"; do
    proxy=${s%/*}
    tls=${s#*/}
    name="party-install-$proxy-$tls"
    log="$WORK/$proxy-$tls.log"
    say "Scenario $proxy / TLS $tls (log: $log)"
    docker rm -f "$name" > /dev/null 2>&1 || true
    docker run -d --name "$name" --hostname party \
        --network "$NET" --network-alias party.test \
        --privileged --cgroupns=private --tmpfs /run --tmpfs /run/lock \
        -v "$WORK/release:/release:ro" \
        -v "$WORK/pebble:/pebble:ro" \
        -v "$HERE/check.sh:/check.sh:ro" \
        "$IMAGE" > /dev/null
    # Wait for systemd to finish booting (it cleans /tmp on the way).
    for _ in $(seq 60); do
        state=$(docker exec "$name" systemctl is-system-running 2> /dev/null || true)
        [[ "$state" == running || "$state" == degraded ]] && break
        sleep 1
    done

    if docker exec "$name" /check.sh "$proxy" "$tls" > "$log" 2>&1; then
        results+=("PASS  $proxy / $tls")
        docker rm -f "$name" > /dev/null
    else
        failed=$((failed + 1))
        results+=("FAIL  $proxy / $tls  ($log)")
        {
            echo
            echo "==== journal ===="
            docker exec "$name" journalctl --no-pager -n 80 -u party-time -u haproxy -u nginx -u caddy -u apache2
        } >> "$log" 2>&1 || true
        tail -n 25 "$log" | sed 's/^/    /'
        if [[ -n "${KEEP:-}" ]]; then
            say "Leaving $name running (docker exec -it $name bash)"
        else
            docker rm -f "$name" > /dev/null
        fi
    fi
done

echo
printf '%s\n' "${results[@]}"
[[ $failed -eq 0 ]]
