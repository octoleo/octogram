#!/usr/bin/env bash
# Run only on disposable release runners. Use the public feed with a scoped key.
set -euo pipefail
: "${VERSION:?}" "${EXPECTED:?}"
[[ $EUID == 0 && $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && $EXPECTED =~ ^[a-f0-9]{64}$ ]]
[[ ! -e /usr/bin/octogram ]] || { echo 'OctoGram is already installed.' >&2; exit 1; }
bash "$(dirname "$0")/configure-vdm-apt.sh"
export DEBIAN_FRONTEND=noninteractive LC_ALL=C
apt-get -o APT::Update::Error-Mode=any update
test "$(apt-cache policy octogram | awk '$1 == "Candidate:" { print $2 }')" = "$VERSION"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd "$work"
apt-get download "octogram=$VERSION"
test "$(sha256sum -- *.deb | cut -d' ' -f1)" = "$EXPECTED"
apt-get install -y --no-install-recommends "octogram=$VERSION"
test "$(octogram --version)" = "octogram $VERSION"
octogram --state-dir "$work/installed" doctor
test "$(octogram --state-dir "$work/installed" token list)" = '[]'
apt-get purge -y octogram
test ! -e /usr/bin/octogram
