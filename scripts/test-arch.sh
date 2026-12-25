#!/usr/bin/env bash
# Test both the original build and a fresh download in a disposable Arch container.
set -euo pipefail
[[ $EUID == 0 && -f /etc/arch-release && $(uname -m) == x86_64 ]] ||
    { echo 'Expected a disposable Arch x86_64 container.' >&2; exit 1; }
if pacman -Q octogram >/dev/null 2>&1 || [[ -e /usr/bin/octogram || -e /usr/lib/octogram ]]; then
    echo 'Refusing to alter a pre-existing OctoGram installation.' >&2
    exit 1
fi
version=$(awk -F '"' '/^version = "/ { print $2; exit }' "$(dirname "$0")/../Cargo.toml")
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
package="octogram-$version-1-x86_64.pkg.tar.zst"
cd "${1:-dist/arch}"
sha256sum "$package" PKGBUILD | cmp - SHA256SUMS-arch
[[ $(pacman -Qp "$package") == "octogram $version-1" ]]

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export HOME="$work"
unset XDG_STATE_HOME OCTOGRAM_TDLIB OCTOGRAM_ACCOUNT OCTOGRAM_STATE_DIR
pacman -U --noconfirm "./$package"
test -s /usr/lib/systemd/user/octogram.service
test -s /usr/lib/octogram/libtdjson.so
test -x /usr/bin/octogram-session-setup
bash -n /usr/bin/octogram-session-setup
[[ $(octogram --version) == "octogram $version" ]]
octogram doctor
[[ $(octogram token list) == '[]' ]]
pacman -R --noconfirm octogram
[[ ! -e /usr/bin/octogram && ! -e /usr/bin/octogram-session-setup &&
    ! -e /usr/lib/octogram/libtdjson.so && ! -e /usr/lib/systemd/user/octogram.service ]]
