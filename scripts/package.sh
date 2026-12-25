#!/usr/bin/env bash
# Build artifacts from a release binary and the pinned shared library.
set -euo pipefail
umask 022
cd "$(dirname "$0")/.."

case ${1:-} in
    24.04|26.04) suite="ubuntu$1" ;;
    13) suite=debian13 ;;
    *) echo "Usage: bash scripts/package.sh 24.04|26.04|13" >&2; exit 2 ;;
esac
[[ $(dpkg --print-architecture) == amd64 ]] || { echo "An amd64 build host is required." >&2; exit 1; }
version=$(awk -F '"' '/^version = "/ { print $2; exit }' Cargo.toml)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "Expected a stable package version in Cargo.toml" >&2; exit 1; }
: "${OCTOGRAM_TDLIB:?Run scripts/build-tdlib.sh and export its output as OCTOGRAM_TDLIB}"
name="octogram_${version}_${suite}_amd64"
mkdir -p dist
work=$(mktemp -d dist/build.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
archive="$work/archive"
deb="$work/deb"
doc="$deb/usr/share/doc/octogram"

# Only stage known source documentation, never a working copy or a user's state.
install -Dm755 target/release/octogram "$archive/octogram"
install -Dm755 "$OCTOGRAM_TDLIB" "$archive/lib/libtdjson.so"
install -Dm755 scripts/session-setup.sh "$archive/scripts/session-setup.sh"
install -Dm644 packaging/octogram.service "$archive/packaging/octogram.service"
install -m644 README.md LICENSE "${OCTOGRAM_TDLIB%/*}/LICENSE_1_0.txt" "$archive/"
shopt -s nullglob
for file in docs/*.md docs/*.yaml docs/openapi*.json examples/*.php examples/*.js examples/*.mjs examples/*.md; do
    [[ -f "$file" && ! -L "$file" ]] || continue
    install -Dm644 "$file" "$archive/$file"
done

install -Dm755 "$archive/octogram" "$deb/usr/bin/octogram"
install -Dm755 "$archive/scripts/session-setup.sh" "$deb/usr/bin/octogram-session-setup"
install -Dm755 "$archive/lib/libtdjson.so" "$deb/usr/lib/octogram/libtdjson.so"
install -Dm644 "$archive/packaging/octogram.service" "$deb/usr/lib/systemd/user/octogram.service"
install -d "$doc" "$deb/DEBIAN"
install -m644 "$archive"/{README.md,LICENSE,LICENSE_1_0.txt} "$doc/"
for folder in docs examples; do
    if [[ -d "$archive/$folder" ]]; then cp -R "$archive/$folder" "$doc/"; fi
done
cat LICENSE "$doc/LICENSE_1_0.txt" > "$doc/copyright"
cat > "$deb/DEBIAN/control" <<CONTROL
Package: octogram
Version: $version
Architecture: amd64
Maintainer: Vast Development Method <octoleo@users.noreply.github.com>
Section: net
Priority: optional
Homepage: https://github.com/octoleo/octogram
Installed-Size: $(du -sk "$deb/usr" | cut -f1)
Depends: bash, ca-certificates, coreutils, gpg, libc6, libgcc-s1, libssl3t64, libstdc++6, openssl, tar, zlib1g
Recommends: gocryptfs
Description: Scoped REST access to Telegram user accounts via TDLib
 Serve one Telegram account or manage several through one HTTP endpoint.
 Run octogram --help for login, token management and service commands.
CONTROL

dpkg-deb -Zzstd -z6 --build --root-owner-group "$deb" "dist/$name.deb"
tar --sort=name --owner=0 --group=0 --numeric-owner -C "$archive" -czf "dist/$name.tar.gz" .
(cd dist && sha256sum "$name.deb" "$name.tar.gz" > "SHA256SUMS-$suite")
