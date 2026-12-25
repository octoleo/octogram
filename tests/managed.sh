#!/usr/bin/env bash
# One real supervisor, two independent Telegram fixtures and one HTTP listener.
set +x
set -euo pipefail
umask 077
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
binary="${1:-${CARGO_TARGET_DIR:-$root/target}/debug/octogram}"
work=$(mktemp -d)
base=$work/state
alice=$base/managed/alice/state
bob=$base/managed/bob/state/session
pid=
cleanup() {
    if [[ -n $pid ]]; then
        kill -TERM "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
trap 'echo "Managed integration check failed at line $LINENO" >&2' ERR
unset TELEGRAM_API_ID TELEGRAM_API_HASH OCTOGRAM_DB_KEY OCTOGRAM_ACCOUNT OCTOGRAM_STATE_DIR
unset OCTOGRAM_SESSION_FILE OCTOGRAM_SESSION_URL OCTOGRAM_SESSION_KEY_FILE OCTOGRAM_SESSION_PROFILE
unset OCTOGRAM_MANAGED OCTOGRAM_MANAGED_ACCOUNT OCTOGRAM_DEFAULT_ACCOUNT OCTOGRAM_LISTEN
unset OCTOGRAM_OIDC_ISSUER OCTOGRAM_OIDC_AUDIENCE OCTOGRAM_OIDC_ONLY OCTOGRAM_BOT_TOKEN OCTOGRAM_TRUSTED_PROXY
export OCTOGRAM_TDLIB="$work/fixture.so" OCTOGRAM_FIXTURE=managed
cc -shared -fPIC -pthread -Wall -Wextra -Werror "$root/tests/tdjson.c" -o "$OCTOGRAM_TDLIB"

cli() {
    "$binary" --state-dir "$base" "$@"
}
start() {
    : >"$work/server"
    "$binary" --state-dir "$base" serve --managed --listen 127.0.0.1:0 "$@" >"$work/server" 2>&1 &
    pid=$!
    for ((i=0; i<200; i++)); do
        listen=$(sed -n 's/^OctoGram listening on \(127\.0\.0\.1:[0-9]*\)$/\1/p' "$work/server")
        [[ -n $listen ]] && return
        kill -0 "$pid" 2>/dev/null || break
        sleep .1
    done
    cat "$work/server" >&2
    exit 1
}
stop() {
    kill -TERM "$pid"
    wait "$pid"
    pid=
    if grep -Eq 'private-number|private-error-details|0123456789abcdef' "$work/server"; then
        echo 'Worker leaked private Telegram data' >&2
        exit 1
    fi
}
wait_for() {
    local name=$1 expected=$2 old_pid=${3:-0} row i
    for ((i=0; i<200; i++)); do
        row=$(cli account status "$name")
        if jq -e --arg status "$expected" --argjson old "$old_pid" '
            .status == $status and ($status != "ready" or
                ((.pid | type) == "number" and .pid > 1 and .pid != $old))
        ' <<<"$row" >/dev/null &&
            [[ $expected != signed_out || -f $base/managed/$name/state/.octogram-signed-out ]]; then
            return
        fi
        kill -0 "$pid" 2>/dev/null || break
        sleep .1
    done
    echo "$name did not reach $expected. Last status $row" >&2
    exit 1
}
request() {
    local expected=$1 path=$2 token=$3 status
    shift 3
    # Keep both bearer credentials and signed URLs out of argv and diagnostics.
    status=$({
        printf 'url = "http://%s%s"\n' "$listen" "$path"
        if [[ -n $token ]]; then printf 'header = "Authorization: Bearer %s"\n' "$token"; fi
    } | curl --disable --noproxy '*' --path-as-is --silent --show-error --max-time 5 \
        --output "$work/body" --write-out '%{http_code}' --config - "$@")
    if [[ $status != "$expected" ]]; then
        echo "${path%%\?*} expected $expected, got $status" >&2
        exit 1
    fi
}

# Empty installs can accept new accounts while the supervisor is running.
start
request 200 /healthz ''
jq -e '.status == "ready"' "$work/body" >/dev/null
cli account list | jq -e 'length == 0' >/dev/null
(
    export TELEGRAM_API_ID=12345 TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef
    cli account add alice | jq -se 'length == 1 and .[0].name == "alice"' >/dev/null
    OCTOGRAM_FIXTURE=second "$binary" --state-dir "$work/session" setup
)
# Import a sealed single-account session. Subsequent starts have no inputs.
mkdir "$work/gnupg"
openssl rand -hex 32 >"$work/session.key"
tar -C "$work" -cf - session | gpg --no-options --homedir "$work/gnupg" --batch \
    --no-autostart --no-symkey-cache --s2k-count 65011712 --pinentry-mode loopback \
    --passphrase-fd 3 --symmetric --cipher-algo AES256 --output "$work/session.tar.gpg" 3<"$work/session.key"
cli account add bob --session-file "$work/session.tar.gpg" --session-key-file "$work/session.key"
rm -rf -- "$work/session" "$work/session.tar.gpg" "$work/session.key"
wait_for alice ready
wait_for bob ready
cli account list | jq -e '
    (sort_by(.name) | map([.name, .status, (.account_id | tostring)])) ==
    [["alice","ready","7"], ["bob","ready","8"]] and (map(.pid) | unique | length == 2)
' >/dev/null
[[ $(<"$alice/account") == 7 && $(<"$bob/account") == 8 && -f $bob/.octogram-imported ]]

# Identical labels and chat IDs must never confer access to the other account.
grant=(token create --name feed --all-chats --scope chats:read,messages:read,media:read,media:sign --expires 1h)
a=$(cli --managed-account alice "${grant[@]}")
b=$(cli --managed-account bob "${grant[@]}")
achats=/v1/accounts/alice/chats
bchats=/v1/accounts/bob/chats
request 200 "$achats?limit=1" "$a"
jq -e '[.data[].id] == ["-42"] and .next_offset == 1' "$work/body" >/dev/null
request 200 "$bchats" "$b"
request 401 "$achats" "$b"
request 401 "$bchats" "$a"
request 401 "$achats" ''
request 404 /v1/chats "$a"
request 404 /v1/accounts/unknown/chats "$a"
if cli --managed-account unknown token list >/dev/null 2>&1; then exit 1; fi
if cli account add ../escape </dev/null >/dev/null 2>&1; then exit 1; fi
if cli --managed-account alice chats >/dev/null 2>&1; then exit 1; fi
[[ ! -e $base/managed/unknown && ! -e $base/escape ]]
printf '%s\n' '[{"name":"news","chat":-42,"url":"https://example.org/receiver"}]' |
    cli --managed-account alice webhook configure
cli --managed-account alice webhook list | jq -e 'map(.name) == ["news"]' >/dev/null
cli --managed-account bob webhook list | jq -e 'length == 0' >/dev/null
printf '[]\n' | cli --managed-account alice webhook configure

# A signed link is scoped to its worker, even for the same message and file IDs.
printf 'seek' | dd of="$alice/files/partial" bs=1 seek=65536 status=none
media=$achats/-42/messages/18
request 200 "$media" "$a"
stream=$(jq -er '.media.stream_url' "$work/body")
[[ $stream == "$media/stream" ]]
request 200 "$media/media/sign" "$a" --json '{"kind":"stream"}'
signed=$(jq -er 'select(.expires_at > now) | .url' "$work/body")
[[ $signed == "$stream?"* && $signed != *"$a"* ]]
request 206 "$signed" '' --range 65536-65539
printf 'seek' | cmp - "$work/body"
request 401 "${signed/\/alice\//\/bob\/}" '' --range 65536-65539

# A worker crash must leave its sibling running and its own grants durable.
alice_pid=$(cli account status alice | jq -er '.pid')
bob_pid=$(cli account status bob | jq -er '.pid')
[[ $(awk '/^PPid:/ {print $2}' "/proc/$alice_pid/status") == "$pid" ]]
[[ $(awk '/^NSpgid:/ {print $NF}' "/proc/$alice_pid/status") == "$alice_pid" ]]
kill -KILL "$alice_pid"
request 200 "$bchats" "$b"
wait_for alice ready "$alice_pid"
[[ $(cli account status bob | jq -er '.pid') == "$bob_pid" ]]
request 200 "$achats" "$a"
request 401 "$signed" '' --range 65536-65539

# A failed online check is retryable, never evidence of logout. Temporarily
# disabling the healthy account makes the aggregate readiness check fail.
touch "$alice/db/offline"
cli account restart alice
wait_for alice retrying
request 503 "$achats" "$a"
request 200 "$bchats" "$b"
request 200 /healthz ''
cli account remove bob
wait_for bob disabled
request 404 "$bchats" "$b"
request 503 /healthz ''
[[ -f $bob/credentials.json && -f $bob/access.sqlite3 ]]
cli account add bob
wait_for bob ready "$bob_pid"
request 200 "$bchats" "$b"
rm -- "$alice/db/offline"
wait_for alice ready
request 200 "$achats" "$a"
alice_pid=$(cli account status alice | jq -er '.pid')
bob_pid=$(cli account status bob | jq -er '.pid')
stop
cli account list | jq -e 'length == 2 and all(.[]; .status == "stopped" and .pid == null)' >/dev/null

# A default must be explicit and never serve unknown named routes.
start --default-account alice
wait_for alice ready "$alice_pid"
wait_for bob ready "$bob_pid"
request 200 /v1/chats "$a"
request 401 /v1/chats "$b"
request 404 /v1/accounts/unknown/chats "$a"
request 200 /v1/chats/-42/messages/18 "$a"
jq -e --arg url "$stream" '.media.stream_url == $url' "$work/body" >/dev/null
request 200 "$bchats" "$b"
id=$(cli --managed-account bob token list | jq -er '.[] | select(.name == "feed" and .account_id == 8) | .id')
cli --managed-account bob token revoke "$id"
request 401 "$bchats" "$b"
request 200 "$achats" "$a"

# Confirmed Telegram logout erases only Bob's imported state and access DB.
printf '%s\n' '12345:test_token' > "$bob/.octogram-bot-token"
touch "$bob/db/revoked"
cli account restart bob
wait_for bob signed_out
[[ ! -e $bob/db && ! -e $bob/credentials.json && ! -e $bob/.octogram-bot-token && ! -e $bob/access.sqlite3 ]]
request 200 "$achats" "$a"
request 200 /healthz ''
stop

# A mismatched pin must also block local writes to an enabled profile.
sed -i 's/"account_id":7/"account_id":8/' "$base/managed/alice/enabled.json"
wait_for alice invalid
if cli --managed-account alice "${grant[@]}" >/dev/null 2>&1; then exit 1; fi
if printf '[]' | cli --managed-account alice webhook configure >/dev/null 2>&1; then exit 1; fi

# A damaged registration is not an empty, healthy installation.
cli account remove bob >/dev/null
printf '{' > "$base/managed/alice/enabled.json"
start
wait_for alice invalid
request 503 /healthz ''
request 404 "$achats" "$a"
stop
echo 'Verified managed routing, grants, media, worker recovery, restart and isolated logout.'
