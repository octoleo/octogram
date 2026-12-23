#!/usr/bin/env bash
# Pass the extracted or installed binary, or run after cargo build --locked.
# The CLI, storage and HTTP server are real. Only TDLib uses a fixture.
set -euo pipefail
umask 077
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
binary="${1:-${CARGO_TARGET_DIR:-$root/target}/debug/octogram}"
work=$(mktemp -d)
pid=
cleanup() {
    if [[ -n $pid ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
unset OCTOGRAM_OIDC_ISSUER OCTOGRAM_OIDC_AUDIENCE OCTOGRAM_OIDC_ONLY
unset OCTOGRAM_ACCOUNT OCTOGRAM_BOT_TOKEN OCTOGRAM_TRUSTED_PROXY
unset TELEGRAM_API_ID TELEGRAM_API_HASH OCTOGRAM_DB_KEY
export OCTOGRAM_TDLIB="$work/tdjson.so" OCTOGRAM_STATE_DIR="$work/state" OCTOGRAM_FIXTURE=ready
cc -shared -fPIC -pthread -Wall -Wextra -Werror "$root/tests/tdjson.c" -o "$OCTOGRAM_TDLIB"
[[ $("$binary" doctor) == 'TDLib fixture ready' ]]
[[ ! -e $OCTOGRAM_STATE_DIR ]]

# An empty installation remains inspectable. Neither auth mode may create
# grants until getMe has pinned the Telegram account.
[[ $("$binary" token list) == '[]' ]]
reject_grant() {
    if "$binary" token "$@" --name invalid --expires 1h >"$work/out" 2>"$work/err"; then
        echo "Unexpectedly created a grant" >&2
        exit 1
    fi
    [[ ! -s $work/out ]]
}
reject_grant create --chat -42 --scope messages:read
grep -q 'No verified Telegram account' "$work/err"
reject_grant grant-oidc --issuer https://issuer.example --sub feed --all-chats --all-scopes
grep -q 'No verified Telegram account' "$work/err"
[[ ! -e $OCTOGRAM_STATE_DIR/access.sqlite3 ]]

# Supply synthetic credentials only during setup. Later CLI processes must
# reuse the private configuration and reject unusable sessions without prompts.
TELEGRAM_API_ID=12345 TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef \
    OCTOGRAM_DB_KEY=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA= "$binary" setup
[[ $(stat -c %a "$OCTOGRAM_STATE_DIR/credentials.json") == 600 ]]
[[ $(<"$OCTOGRAM_STATE_DIR/account") == 7 ]]
reject_grant create --chat -42 --scope tdlib:client
grep -q 'tdlib:client requires --all-chats' "$work/err"
reject_grant create --chat -42 --scope chats:create
grep -q 'chats:create requires --all-chats' "$work/err"
reject_grant grant-oidc --issuer https://issuer.example --sub '*' --all-chats --scope tdlib:client
grep -q 'issuer and subject must be explicit' "$work/err"
for mode in login rejected bot; do
    if OCTOGRAM_FIXTURE=$mode timeout 10 "$binary" chats >"$work/out" 2>"$work/err"; then
        echo "unexpected success in $mode mode" >&2
        exit 1
    fi
    case $mode in
        login) grep -q 'login required' "$work/err" ;;
        rejected) grep -q '401' "$work/err" ;;
        bot) grep -q 'regular Telegram user' "$work/err" ;;
    esac
    if grep -q 'private-error-details' "$work/err"; then exit 1; fi
done
"$binary" chats | jq -e 'map([.id,.type,.archived]) ==
    [["-42","group",false],["314","private",true]]' >/dev/null

touch "$work/server"
# Ask the kernel for an unused loopback port, including on parallel CI runs.
"$binary" serve --listen 127.0.0.1:0 >"$work/server" 2>&1 &
pid=$!
for ((i=0; i<200; i++)); do
    listen=$(sed -n 's/^OctoGram listening on \(127\.0\.0\.1:[0-9]*\)$/\1/p' "$work/server")
    [[ -n $listen ]] && break
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.05
done
if [[ -z $listen ]]; then cat "$work/server" >&2; exit 1; fi

request() {
    local expected=$1 path=$2 status
    shift 2
    status=$(curl --disable --noproxy '*' --silent --show-error --max-time 5 \
        --header @- --output "$work/body" --write-out '%{http_code}' "http://$listen$path" "$@" \
        <<<"${token:+Authorization: Bearer $token}")
    if [[ $status != "$expected" ]]; then
        echo "${path%%\?*} expected $expected, got $status" >&2
        exit 1
    fi
}
token=
request 200 /healthz
request 401 /v1/chats/-42/messages
token=$("$binary" token create --name feed --chat -42 --scope messages:read --expires 1h)
request 200 '/v1/chats/-42/messages?limit=1'
jq -e '.data[0] | .chat_id == "-42" and .text == "hello" and .sender.name == "Reader"' "$work/body" >/dev/null
if grep -q 'private-number' "$work/body"; then exit 1; fi
# Use both published examples against the same real Axum listener.
(
    export OCTOGRAM_URL="http://$listen" OCTOGRAM_CHAT=-42 OCTOGRAM_TOKEN="$token"
    export OCTOGRAM_KIND=all OCTOGRAM_PAGES=1
    unset OCTOGRAM_DOWNLOAD_DIR
    php "$root/examples/feed.php" | jq -e '.data[0].text == "hello" and .next_before == "17"' >/dev/null
    node "$root/examples/feed.mjs" | jq -e '.data[0].text == "hello" and .next_before == "17"' >/dev/null
)
request 403 /v1/chats/314/messages
request 403 /v1/chats/-42/messages --json '{"text":"denied"}'
request 403 /v1/chats/-42/messages/18/media/sign --json '{"kind":"stream"}'
id=$("$binary" token list | jq -er '.[] | select(.name == "feed" and .account_id == 7) | .id')
"$binary" token revoke "$id"
request 401 /v1/chats/-42/messages

# All-chats is opt-in. Discovery covers both lists and remains read-only.
token=$("$binary" token create --name discovery --all-chats --scope chats:read --expires 1h)
request 200 '/v1/chats?limit=1'
jq -e '.next_offset == 1 and [.data[].id] == ["-42"]' "$work/body" >/dev/null
request 200 '/v1/chats?limit=1&offset=1'
jq -e '.next_offset == null and [.data[].id] == ["314"]' "$work/body" >/dev/null
request 400 '/v1/chats?limit=101'
request 200 /v1/chats/314
request 403 /v1/chats/0
request 403 /v1/chats/-2000000000000
request 403 /v1/chats/-42/messages
request 403 /v1/chats/314/messages --json '{"text":"denied"}'
"$binary" token list | jq -e '.[] | select(.name == "discovery") | .chats == "all"' >/dev/null

# Normal publish permission never implies bot access. Even a fully authorized
# bot send requires an explicitly configured bot and an authorized target.
bot_body='{"method":"sendMessage","params":{"text":"test"}}'
token=$("$binary" token create --name writer --chat -42 --scope messages:send --expires 1h)
request 403 /v1/chats/-42/bot-messages --json "$bot_body"
token=$("$binary" token create --name admin --chat -42 --all-scopes --expires 1h)
"$binary" token list | jq -e '.[] | select(.name == "admin") |
    .account_id == 7 and (.scopes | index("tdlib:client") == null and index("chats:create") == null)' >/dev/null
request 403 /v1/chats/314/bot-messages --json "$bot_body"
request 503 /v1/chats/-42/bot-messages --json "$bot_body"
request 403 /v1/tdlib/getMe --json '{}'

# The TDLib bridge needs explicit account-wide permission. The test double
# supplies a user with a private phone number and a synthetic new channel.
token=$("$binary" token create --name all-standard --all-chats --all-scopes --expires 1h)
request 403 /v1/tdlib/getMe --json '{}'
token=$("$binary" token create --name client --all-chats --scope tdlib:client --expires 1h)
request 200 /v1/tdlib/getMe --json '{}'
jq -e '.["@type"] == "user" and .id == 7 and (has("phone_number") | not)' "$work/body" >/dev/null
request 403 /v1/tdlib/close --json '{}'
request 403 /v1/chats/-42/messages
channel='{"title":"News","is_channel":true,"description":"Test channel"}'
request 403 /v1/tdlib/createNewSupergroupChat --json "$channel"
id=$("$binary" token list | jq -er '.[] | select(.name == "client") | .id')
"$binary" token revoke "$id"
request 401 /v1/tdlib/getMe --json '{}'
token=$("$binary" token create --name creator --all-chats --scope tdlib:client,chats:create --expires 1h)
request 200 /v1/tdlib/createNewSupergroupChat --json "$channel"
jq -e '.["@type"] == "chat" and .id == -1000000000007 and .type.is_channel' "$work/body" >/dev/null

# A backend signs the link, then a browser seeks without a bearer credential.
mkdir -p "$OCTOGRAM_STATE_DIR/files"
printf 'seek' | dd of="$OCTOGRAM_STATE_DIR/files/partial" bs=1 seek=65536 status=none
token=$("$binary" token create --name player --all-chats \
    --scope messages:read,media:read,media:sign --expires 1h)
request 200 /v1/chats/-42/messages/18
stream=$(jq -er '.media.stream_url' "$work/body")
request 200 /v1/chats/-42/messages/18/media/sign --json '{"kind":"stream"}'
signed=$(jq -er 'select(.expires_at > now) | .url' "$work/body")
[[ $signed == "$stream?"* && $signed != *"$token"* ]]
token=
request 206 "$signed" --range 65536-65539 --dump-header "$work/headers"
grep -qi '^content-range: bytes 65536-65539/1048576' "$work/headers"
grep -qi '^content-type: audio/mpeg' "$work/headers"
printf 'seek' | cmp - "$work/body"
id=$("$binary" token list | jq -er '.[] | select(.name == "player") | .id')
"$binary" token revoke "$id"
request 401 "$signed" --range 65536-65539

kill -TERM "$pid"
wait "$pid"
pid=

# Operator-only configuration never needs the Telegram session. Validate and
# inspect the saved settings without starting workers or contacting a receiver.
printf '%s\n' '[{"name":"news","chat":-42,"url":"https://example.org/receiver","secret":"0123456789abcdef0123456789abcdef"}]' |
    "$binary" webhook configure
[[ $(stat -c %a "$OCTOGRAM_STATE_DIR/webhooks.json") == 600 ]]
"$binary" webhook list | jq -e 'length == 1 and (.[0] | .chat == "-42" and
    .payload == "event" and .events == ["new"] and .signed and
    (has("url") or has("secret") or has("bearer") | not))' >/dev/null
"$binary" webhook status | jq -e '.pending == 0' >/dev/null
printf '[]\n' | "$binary" webhook configure
"$binary" webhook list | jq -e 'length == 0' >/dev/null
