#!/usr/bin/env bash
# Run one compiled package in a fresh workspace. No CI-provider-specific commands.
set +x
set -euo pipefail
umask 077
[[ $# == 2 ]] || { echo 'Usage: bash scripts/live-test.sh BINARY LIVE_TEST_FILE' >&2; exit 2; }
unset key
key=${OCTOGRAM_LIVE_KEY:-}
unset OCTOGRAM_LIVE_KEY
[[ $key =~ ^[0-9a-f]{64}$ ]] || { echo 'Missing or invalid OCTOGRAM_LIVE_KEY.' >&2; exit 1; }
[[ -s $2 ]] || { echo 'Missing encrypted LiveTest fixture. See docs/live-test.md.' >&2; exit 1; }
exe=$(command -v -- "$1") || { echo 'OctoGram binary not found.' >&2; exit 1; }
suite=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../tests" && pwd -P)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/gnupg" "$work/home" "$work/state"
# Check integrity before allowing tar to see any bytes. Keep keys out of argv.
gpg --no-options --homedir "$work/gnupg" --batch --pinentry-mode loopback \
    --no-autostart --no-symkey-cache \
    --passphrase-fd 3 --quiet --output "$work/fixture.tar" --decrypt -- "$2" 3<<<"$key"
unset key
tar --no-same-owner --no-same-permissions -C "$work/state" -xf "$work/fixture.tar" targets.json a b
rm -- "$work/fixture.tar"
env -i HOME="$work/home" PATH="$PATH" timeout --kill-after=60s 15m \
    node "$suite/live.mjs" "$exe" "$work/state"
