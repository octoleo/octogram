# syntax=docker/dockerfile:1
FROM ubuntu:24.04
ARG VERSION
LABEL org.opencontainers.image.title="OctoGram" \
      org.opencontainers.image.source="https://github.com/octoleo/octogram" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}"

# Use the same tested binary and TDLib as the Noble package. Neither the
# package archive nor the build toolchain needs to occupy an image layer.
RUN --mount=type=bind,source=dist,target=/packages \
    set -eu; \
    : "${VERSION:?Pass the release version with --build-arg VERSION}"; \
    cd /packages; \
    deb="octogram_${VERSION}_ubuntu24.04_amd64.deb"; \
    test "$(dpkg --print-architecture)" = amd64; \
    sha256sum "$deb" | grep -Fxf - SHA256SUMS-ubuntu24.04; \
    test "$(dpkg-deb -f "$deb" Package)" = octogram; \
    test "$(dpkg-deb -f "$deb" Version)" = "$VERSION"; \
    test "$(dpkg-deb -f "$deb" Architecture)" = amd64; \
    apt-get update; \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends curl "./$deb"; \
    rm -rf /var/lib/apt/lists/*; \
    groupadd --gid 10001 octogram; \
    useradd --uid 10001 --gid 10001 --no-create-home --no-log-init --home-dir /var/lib/octogram \
        --shell /usr/sbin/nologin octogram; \
    install -d -m 0700 -o 10001 -g 10001 /var/lib/octogram /var/lib/octogram/state

# Empty optional settings must not override the wizard, a saved credential,
# or TDLib discovery. Exec keeps SIGTERM delivery and the CLI exit status.
COPY --chmod=0755 <<'ENTRY' /usr/local/bin/octogram-entrypoint
#!/bin/sh
set -eu
umask 077
for key in TELEGRAM_API_ID TELEGRAM_API_HASH OCTOGRAM_DB_KEY OCTOGRAM_TDLIB \
           OCTOGRAM_OIDC_ISSUER OCTOGRAM_OIDC_AUDIENCE OCTOGRAM_OIDC_CLIENT_ID; do
    [ -n "$(printenv "$key")" ] || unset "$key"
done
exec /usr/bin/octogram "$@"
ENTRY

ENV HOME=/var/lib/octogram \
    OCTOGRAM_STATE_DIR=/var/lib/octogram/state \
    OCTOGRAM_LISTEN=0.0.0.0:8787
USER 10001:10001
EXPOSE 8787/tcp
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD curl --disable --noproxy '*' --fail --silent --show-error --max-time 3 \
        --output /dev/null "http://127.0.0.1:${OCTOGRAM_LISTEN##*:}/healthz" || exit 1
ENTRYPOINT ["/usr/local/bin/octogram-entrypoint"]
CMD ["serve"]
