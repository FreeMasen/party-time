# A throwaway Ubuntu 24.04 server for tests/install/run.sh: systemd as
# PID 1, every proxy the installer supports, and certbot. All the proxies
# start disabled; `party-time init` enables the one it's asked for.
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        systemd systemd-sysv dbus sudo ca-certificates curl openssl \
        haproxy nginx caddy apache2 certbot \
    && rm -rf /var/lib/apt/lists/*

RUN for s in haproxy nginx caddy apache2; do systemctl disable "$s"; done \
    && systemctl mask getty.target console-getty.service systemd-logind.service

# The installer runs as a normal user and re-runs itself through sudo, as
# it would for a person.
RUN useradd --create-home --shell /bin/bash tester \
    && echo 'tester ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/tester \
    && chmod 440 /etc/sudoers.d/tester

STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
