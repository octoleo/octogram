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
# Keep test targets outside the accounts. Exercise the public importer for both
# profiles, then remove all bootstrap inputs before the supervisor starts.
tar --extract --to-stdout --file="$work/fixture.tar" -- targets.json >"$work/state/targets.json"
rm -- "$work/fixture.tar"
printf '%s\n' "$key" > "$work/key"
unset key
for role in a b; do
    name=alice
    if [[ $role == b ]]; then name=bob; fi
    env -i HOME="$work/home" PATH="$PATH" "$exe" --state-dir "$work/state" account add "$name" \
        --session-file "$2" --session-key-file "$work/key" --session-profile "$role" >/dev/null
done
rm -- "$work/key"
env -i HOME="$work/home" PATH="$PATH" timeout --kill-after=60s 15m \
    node "$suite/live.mjs" "$exe" "$work/state"
