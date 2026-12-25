#!/usr/bin/env bash
# Run as root in a disposable Arch base-devel container. makepkg runs unprivileged.
set -euo pipefail
umask 022
cd "$(dirname "$0")/.."
[[ $EUID == 0 && -f /etc/arch-release && $(uname -m) == x86_64 ]] ||
    { echo 'Expected a disposable Arch x86_64 build container.' >&2; exit 1; }

version=$(awk -F '"' '/^version = "/ { print $2; exit }' Cargo.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
source_file="octogram_${version}_debian13_amd64.tar.gz"
package="octogram-$version-1-x86_64.pkg.tar.zst"
digest=$(sha256sum < "dist/$source_file")
digest=${digest%% *}
grep -Fxq "$digest  $source_file" dist/SHA256SUMS-debian13

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
# Embed the source checksum so users can rebuild from the standalone recipe.
sed -e "s/^pkgver=.*/pkgver=$version/" -e "s/^sha256sums=.*/sha256sums=('$digest')/" \
    packaging/PKGBUILD > "$work/PKGBUILD"
install -m644 "dist/$source_file" "$work/"
chown nobody "$work"
(
    cd "$work"
    runuser -u nobody -- env HOME="$work" makepkg --clean --noconfirm --nosign
)
install -Dm644 -t dist/arch "$work/$package" "$work/PKGBUILD"
(cd dist/arch && sha256sum "$package" PKGBUILD > SHA256SUMS-arch)
bash scripts/test-arch.sh
