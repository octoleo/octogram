#!/usr/bin/env bash
# Use only in a disposable Ubuntu or Debian environment. Exercise both delivery formats offline
# with respect to Telegram and the configured identity provider.
set -euo pipefail
cd "$(dirname "$0")/../dist"
case ${1:-} in
    24.04|26.04) distro=ubuntu ;;
    13) distro=debian ;;
    *) echo "Usage: bash scripts/test-package.sh 24.04|26.04|13" >&2; exit 2 ;;
esac
suite="$distro$1"

# shellcheck source=/dev/null
source /etc/os-release
if [[ $EUID != 0 || $ID != "$distro" || $VERSION_ID != "$1" ]]; then
    echo "Run as root in a disposable $distro $1 container." >&2
    exit 1
fi
if dpkg-query --show octogram >/dev/null 2>&1 || [[ -e /usr/bin/octogram || -e /usr/lib/octogram ]]; then
    echo "Refusing to alter a pre-existing OctoGram installation." >&2
    exit 1
fi

sha256sum --check "SHA256SUMS-$suite"
shopt -s nullglob
packages=(octogram_*_"${suite}"_amd64.deb)
[[ ${#packages[@]} == 1 ]] || { echo "Expected one package for $suite." >&2; exit 1; }
deb=${packages[0]}
version=$(dpkg-deb -f "$deb" Version)
[[ $(dpkg-deb -f "$deb" Package) == octogram ]]
[[ "$deb" == "octogram_${version}_${suite}_amd64.deb" ]]

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export HOME="$work/home" DEBIAN_FRONTEND=noninteractive
mkdir -m 700 "$HOME"
unset OCTOGRAM_TDLIB
smoke() {
    local exe=$1 state=$2
    [[ $("$exe" --version) == "octogram $version" ]]
    "$exe" --state-dir "$state" doctor
    [[ $("$exe" --state-dir "$state" token list) == '[]' ]]
    # Let the bundled native library initialize a fresh database. There is no
    # phone number or user session. The service must stop before binding HTTP.
    if TELEGRAM_API_ID=12345 TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef \
        OCTOGRAM_DB_KEY=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA= \
        timeout 45 "$exe" --state-dir "$state" serve --listen 127.0.0.1:0 >"$work/startup" 2>&1; then
        echo "Service unexpectedly started without Telegram authorization" >&2
        exit 1
    fi
    grep -q 'Telegram login required' "$work/startup"
    test -d "$state/db"
}

apt-get install -y --no-install-recommends "./$deb"
test -s /usr/lib/systemd/user/octogram.service
test -s /usr/lib/octogram/libtdjson.so
test -x /usr/bin/octogram-session-setup
bash -n /usr/bin/octogram-session-setup
gpg --version >/dev/null
openssl version
tar --version | grep -F 'GNU tar'
smoke /usr/bin/octogram "$work/installed"
apt-get purge -y octogram
[[ ! -e /usr/bin/octogram && ! -e /usr/bin/octogram-session-setup &&
    ! -e /usr/lib/octogram/libtdjson.so && ! -e /usr/lib/systemd/user/octogram.service ]]

# The runtime dependencies remain installed, but the archive must supply its own TDLib.
mkdir "$work/archive"
tar -C "$work/archive" -xzf "${deb%.deb}.tar.gz"
test -s "$work/archive/lib/libtdjson.so"
test -x "$work/archive/scripts/session-setup.sh"
bash -n "$work/archive/scripts/session-setup.sh"
smoke "$work/archive/octogram" "$work/standalone"
echo "Verified OctoGram $version archive, installation and purge on $suite."
