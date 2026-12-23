#!/usr/bin/env bash
# Real CLI, mock Telegram. The optional second run mounts a real encrypted profile.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
binary=${CARGO_TARGET_DIR:-target}/debug/octogram
dir=$(mktemp -d)
export HOME=$dir OCTOGRAM_STATE_DIR="$dir/state" OCTOGRAM_KEY_DIR="$dir/keys"
export OCTOGRAM_TDLIB="$dir/fixture.so"
trap 'rm -rf -- "$dir"' EXIT
cc -shared -fPIC -pthread -Wall -Werror tests/tdjson.c -o "$OCTOGRAM_TDLIB"
check_logout() {
    OCTOGRAM_FIXTURE=ready TELEGRAM_API_ID=12345 TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef "$binary" "$@" setup
    OCTOGRAM_FIXTURE=ready "$binary" "$@" chats >/dev/null
    "$binary" "$@" token create --name test-probe --chat -42 --scope messages:read --expires 1h >/dev/null
    "$binary" "$@" token list | jq -e 'length==1' >/dev/null
    if [[ $# != 0 ]]; then
        test -f "$dir/state/accounts/work/encrypted/gocryptfs.conf"
        ! mountpoint -q "$dir/state/accounts/work/open"
        test "$(find "$dir/keys" -name '*.key' | wc -l)" -eq 1
        if grep -rFaql test-probe "$dir/state/accounts/work"; then exit 1; fi
    fi
    # A parameter error, even a 401, does not prove logout.
    if OCTOGRAM_FIXTURE=rejected "$binary" "$@" chats 2>/dev/null; then exit 1; fi
    if OCTOGRAM_FIXTURE=offline timeout 20 "$binary" "$@" serve --listen 127.0.0.1:0 >"$dir/offline" 2>&1; then exit 1; fi
    grep -Fq 'API and deliveries remain stopped' "$dir/offline"
    if grep -Eq 'listening on|private-error-details' "$dir/offline"; then exit 1; fi
    "$binary" "$@" token list | jq -e 'length==1' >/dev/null
    if OCTOGRAM_FIXTURE=revoked timeout 45 "$binary" "$@" serve >"$dir/log" 2>&1; then exit 1; fi
    grep -Fq 'Local account removed' "$dir/log"
    test ! -e "$dir/state/db"
    test ! -e "$dir/state/credentials.json"
    test ! -e "$dir/state/access.sqlite3"
    if [[ $# != 0 ]]; then
        test ! -e "$dir/state/accounts/work/encrypted"
        test -z "$(ls -A "$dir/keys")"
    fi
}
check_logout
if [[ ${1:-} == --encrypted ]]; then
    check_logout --account work
fi
