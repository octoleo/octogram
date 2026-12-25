# syntax=docker/dockerfile:1
# Test and install exactly the same package that goes to Debian users.
FROM debian:trixie-slim AS slim
ARG VERSION
RUN --mount=type=bind,source=dist,target=/packages <<'BUILD'
set -eu
: "${VERSION:?Pass the release version with --build-arg VERSION}"
cd /packages
deb="octogram_${VERSION}_debian13_amd64.deb"
test "$(dpkg --print-architecture)" = amd64
sha256sum "$deb" | grep -Fxf - SHA256SUMS-debian13
test "$(dpkg-deb -f "$deb" Package)" = octogram
test "$(dpkg-deb -f "$deb" Version)" = "$VERSION"
test "$(dpkg-deb -f "$deb" Architecture)" = amd64
apt-get update
DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends gpg tar "./$deb"
rm -rf /var/lib/apt/lists/*
BUILD

# Only the runtime files enter the final layer. Include TDLib explicitly as
# OctoGram loads it dynamically. Keep the loader at its ELF interpreter path.
FROM slim AS runtime
RUN <<'STAGE'
set -eu
mkdir -p /runtime/etc
install -d -m 1777 /runtime/tmp
install -d -m 0700 -o 10001 -g 10001 /runtime/var/lib/octogram /runtime/var/lib/octogram/state
printf 'octogram:x:10001:10001::/var/lib/octogram:/sbin/nologin\n' > /runtime/etc/passwd
printf 'octogram:x:10001:\n' > /runtime/etc/group
set -- /usr/bin/octogram /usr/lib/octogram/libtdjson.so /usr/bin/gpg /usr/bin/tar
ldd "$@" > /tmp/libraries
! grep -q 'not found' /tmp/libraries || exit 1
awk '$2 == "=>" && $3 ~ /^\// {print $3} $1 ~ /^\// && $2 ~ /^\(/ {print $1}' /tmp/libraries | sort -u > /tmp/files
cp -L --parents "$@" $(cat /tmp/files) /etc/nsswitch.conf /etc/ssl/certs/ca-certificates.crt /runtime/
# Keep third-party notices alongside the software.
cp -L --parents /usr/share/doc/*/copyright /usr/share/common-licenses/* /runtime/
STAGE

FROM scratch
ARG VERSION
LABEL org.opencontainers.image.title="OctoGram" \
      org.opencontainers.image.source="https://github.com/octoleo/octogram" \
      org.opencontainers.image.licenses="Apache-2.0" \
      org.opencontainers.image.version="${VERSION}"
COPY --from=runtime /runtime/ /
ENV PATH=/usr/bin \
    HOME=/var/lib/octogram \
    OCTOGRAM_STATE_DIR=/var/lib/octogram/state \
    OCTOGRAM_LISTEN=0.0.0.0:8787
USER 10001:10001
EXPOSE 8787/tcp
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["/usr/bin/octogram", "healthcheck"]
ENTRYPOINT ["/usr/bin/octogram"]
CMD ["serve"]
