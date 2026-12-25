#!/usr/bin/env bash
# Drive the real managed harness with synthetic accounts. The fixture has
# no channel, so preflight must stop after the HTTP permission checks.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
unset OCTOGRAM_LIVE_KEY
export TMPDIR="$work/scratch"
mkdir "$TMPDIR"
cc -shared -fPIC -pthread -Wall -Werror tests/tdjson.c -o "$work/fixture.so"
ln -s "$(realpath "${1:-${CARGO_TARGET_DIR:-target}/debug/octogram}")" "$work/real"
cat > "$work/octogram" <<'SH'
#!/usr/bin/env bash
set -eu
[[ -z ${OCTOGRAM_LIVE_KEY:-} && $1 == --state-dir ]]
export OCTOGRAM_TDLIB="$(dirname "$0")/fixture.so"
case $2 in
    */state) export OCTOGRAM_FIXTURE=managed ;;
    */a) export OCTOGRAM_FIXTURE=ready ;;
    */b) export OCTOGRAM_FIXTURE=second ;;
    *) exit 1 ;;
esac
export TELEGRAM_API_ID=12345 TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef
exec "$(dirname "$0")/real" "$@"
SH
chmod 700 "$work/octogram"
# The initial sign-in is the only command that needs a terminal.
export work
printf '%s\n' -42 -43 | script -qec 'bash scripts/live-setup.sh "$work/octogram" "$work/new"' /dev/null >/dev/null
test -z "$(ls -A "$TMPDIR")"
test "$(stat -c %a "$work/new/live-test.key")" = 600
# Import each login independently using the public CLI. Only the chosen
# installation can be opened, and no test metadata or test grants are copied.
for role in a b; do
    args=()
    expected=7
    if [[ $role == b ]]; then args+=(--session-profile b); expected=8; fi
    state="$work/selected/$role"
    : >"$work/service"
    "$work/octogram" --state-dir "$state" serve --listen 127.0.0.1:0 \
        --session-file "$work/new/live-test.tar.gpg" --session-key-file "$work/new/live-test.key" \
        "${args[@]}" >"$work/service" 2>&1 &
    runner=$!
    for ((i=0;i<150;i++)); do
        grep -q 'OctoGram listening on' "$work/service" && break
        kill -0 "$runner" 2>/dev/null || break
        sleep .1
    done
    kill -TERM "$runner" 2>/dev/null || true
    wait "$runner" || { cat "$work/service" >&2; exit 1; }
    grep -q 'OctoGram listening on' "$work/service"
    [[ $(<"$state/session/account") == "$expected" && ! -e $state/targets.json ]]
    [[ $("$work/octogram" --state-dir "$state" token list) == '[]' ]]
done
run_failure() {
    if bash scripts/live-test.sh "$work/octogram" "$work/new/live-test.tar.gpg" >"$work/log" 2>&1; then
        echo 'Unexpected LiveTest success' >&2
        exit 1
    fi
    test -z "$(ls -A "$TMPDIR")"
    if grep -Fqf "$work/new/live-test.key" "$work/log" || grep -q 'private-number\|cleanup incomplete' "$work/log"; then exit 1; fi
}
run_failure
grep -q 'OCTOGRAM_LIVE_KEY' "$work/log"
export OCTOGRAM_LIVE_KEY
OCTOGRAM_LIVE_KEY=$(printf '%064d' 0)
run_failure
if grep -q 'LiveTest - ' "$work/log"; then exit 1; fi
OCTOGRAM_LIVE_KEY=$(<"$work/new/live-test.key")
run_failure
grep -q 'LiveTest failed during test chat membership and existing history' "$work/log" || { cat "$work/log" >&2; exit 1; }
echo 'Verified independent CLI grants, loopback HTTP, invalid target rejection and workspace cleanup.'
