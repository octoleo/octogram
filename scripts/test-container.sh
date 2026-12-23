#!/usr/bin/env bash
# Exercise an already-built image and the published Compose service, offline.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
[[ $# == 2 ]] || { echo "Usage: bash scripts/test-container.sh IMAGE VERSION" >&2; exit 2; }
image=$1
version=$2

# Check the actual image and bundled library before loading the test double.
run=(docker run --rm --pull never --network none)
uid=$("${run[@]}" --entrypoint id "$image" -u)
[[ $uid =~ ^[1-9][0-9]*$ ]]
[[ $("${run[@]}" "$image" --version) == "octogram $version" ]]
"${run[@]}" "$image" doctor | grep -Ex 'TDLib [0-9]+(\.[0-9]+){2} ready'

work=$(mktemp -d)
project="octogram-test-${work##*.}"
project=${project,,}
export OCTOGRAM_IMAGE="$image" OCTOGRAM_PORT=0
unset OCTOGRAM_OIDC_ISSUER OCTOGRAM_OIDC_AUDIENCE OCTOGRAM_OIDC_ONLY OCTOGRAM_OIDC_CLIENT_ID
unset OCTOGRAM_ACCOUNT OCTOGRAM_STATE_DIR OCTOGRAM_LISTEN
unset OCTOGRAM_TRUSTED_PROXY OCTOGRAM_BOT_TOKEN
unset TELEGRAM_API_ID TELEGRAM_API_HASH OCTOGRAM_DB_KEY OCTOGRAM_TDLIB
compose=(docker compose -p "$project" --env-file "$work/empty.env" -f compose.yaml -f "$work/fixture.yaml")
cleanup() {
    if [[ -f "$work/started" ]]; then
        "${compose[@]}" down --volumes
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
touch "$work/empty.env"
cc -shared -fPIC -pthread tests/tdjson.c -o "$work/tdjson.so"
chmod 0555 "$work/tdjson.so"
cat >"$work/fixture.yaml" <<EOF
services:
  octogram:
    restart: "no"
    environment:
      OCTOGRAM_TDLIB: /fixture.so
      OCTOGRAM_FIXTURE: ready
    volumes:
      - "$work/tdjson.so:/fixture.so:ro"
EOF

# Only a new, project-scoped test volume may be created and removed here.
volume="${project}_octogram-data"
"${compose[@]}" config --format json | jq -e --arg name "$volume" --arg image "$image" '
    .services.octogram.image == $image and [.volumes[].name] == [$name]
' >/dev/null
if docker volume inspect "$volume" >/dev/null 2>&1; then
    echo "Refusing to use an existing test volume" >&2
    exit 1
fi
touch "$work/started"
cli=("${compose[@]}" run --rm -T --no-deps --pull never)
if "${cli[@]}" octogram token create --name premature --chat -42 --scope messages:read \
    --expires 1h >"$work/unverified" 2>"$work/err"; then
    echo "A token was issued without a verified account" >&2
    exit 1
fi
[[ ! -s $work/unverified ]]
grep -q 'No verified Telegram account' "$work/err"
"${cli[@]}" -e TELEGRAM_API_ID=12345 -e TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef \
    -e OCTOGRAM_DB_KEY=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA= octogram setup
token=$("${cli[@]}" octogram token create --name test --chat -42 --scope messages:read --expires 1h)
id=$("${cli[@]}" octogram token list |
    jq -er '.[] | select(.name == "test" and .account_id == 7 and .revoked_at == null) | .id')

# A fresh container must find both the saved account and the same grants.
"${compose[@]}" up --detach --pull never --no-build octogram
address=$("${compose[@]}" port octogram 8787)
[[ $address =~ ^127\.0\.0\.1:[1-9][0-9]*$ ]]
http=(curl --disable --noproxy '*' -sS --max-time 5)
if ! "${http[@]}" --fail --retry 10 --retry-all-errors --retry-delay 1 "http://$address/healthz" |
    jq -e '.status == "ready"' >/dev/null; then
    "${compose[@]}" logs octogram >&2
    exit 1
fi
read_octogram_history() {
    printf 'Authorization: Bearer %s\n' "$token" |
        "${http[@]}" --header @- --output "$work/body" --write-out '%{http_code}' \
            "http://$address/v1/chats/-42/messages"
}
[[ $(read_octogram_history) == 200 ]]
jq -e '.data[0].text == "hello"' "$work/body" >/dev/null
"${cli[@]}" octogram token revoke "$id"
[[ $(read_octogram_history) == 401 ]]
echo "Verified OctoGram $version as UID $uid, Compose state, HTTP access and token revocation."
