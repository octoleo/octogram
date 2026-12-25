#!/usr/bin/env bash
# Test the final image, actual Compose mounts, a container upgrade and first import.
set +x
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
[[ $# == 2 ]] || { echo "Usage: bash scripts/test-container.sh IMAGE VERSION" >&2; exit 2; }
image=$1
version=$2
run=(docker run --rm --pull never --network none)
[[ $(docker image inspect --format '{{.Config.User}}' "$image") == 10001:10001 ]]
[[ $("${run[@]}" "$image" --version) == "octogram $version" ]]
"${run[@]}" "$image" doctor | grep -Ex 'TDLib [0-9]+(\.[0-9]+){2} ready'

work=$(mktemp -d)
project="octogram-test-${work##*.}"
project=${project,,}
export OCTOGRAM_IMAGE="$image" OCTOGRAM_PORT=0
unset OCTOGRAM_OIDC_ISSUER OCTOGRAM_OIDC_AUDIENCE OCTOGRAM_OIDC_ONLY OCTOGRAM_OIDC_CLIENT_ID
unset OCTOGRAM_ACCOUNT OCTOGRAM_STATE_DIR OCTOGRAM_LISTEN OCTOGRAM_DATA_DIR
unset OCTOGRAM_MANAGED OCTOGRAM_DEFAULT_ACCOUNT OCTOGRAM_APPLICATIONS_ORIGIN
unset OCTOGRAM_TRUSTED_PROXY OCTOGRAM_BOT_TOKEN
unset OCTOGRAM_SESSION_DIR OCTOGRAM_SESSION_KEY_FILE OCTOGRAM_SESSION_PROFILE
unset OCTOGRAM_SESSION_FILE OCTOGRAM_SESSION_URL
unset TELEGRAM_API_ID TELEGRAM_API_HASH OCTOGRAM_DB_KEY OCTOGRAM_TDLIB
compose=(docker compose -p "$project" --env-file "$work/empty.env" -f compose.yaml -f "$work/fixture.yaml")
cleanup() {
    if [[ -f "$work/started" ]]; then
        "${compose[@]}" down --volumes
    fi
    if [[ -d "$work/mounts" ]]; then
        sudo chown -R "$(id -u):$(id -g)" "$work/mounts"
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

# CI uses a disposable Docker daemon. Pin the public archive bytes to the
# previous release and restore the candidate's latest tag before publishing.
if [[ ${GITHUB_ACTIONS:-} == true ]]; then
    old=ghcr.io/octoleo/octogram:0.4.0
    curl --disable --proto '=https' --proto-redir '=https' -fsSL --retry 3 --max-time 120 \
        https://github.com/octoleo/octogram/releases/download/v0.4.0/octogram_0.4.0_linux_amd64.docker.tar.gz \
        -o "$work/previous.tar.gz"
    printf '2d1ba37ebac15a5963396c4378bcd2613352e611f896bdd315cc336012dff937  %s\n' \
        "$work/previous.tar.gz" | sha256sum --check
    docker image load --input "$work/previous.tar.gz"
    docker image tag "$image" ghcr.io/octoleo/octogram:latest
    [[ $("${run[@]}" "$old" --version) == "octogram 0.4.0" ]]
    "${run[@]}" octogram:slim /usr/bin/octogram doctor
    size=$(docker image inspect --format '{{.Size}}' "$image")
    slim=$(docker image inspect --format '{{.Size}}' octogram:slim)
    previous=$(docker image inspect --format '{{.Size}}' "$old")
    printf 'Docker image sizes (bytes): previous %s, Trixie slim %s, minimal %s\n' \
        "$previous" "$slim" "$size" | tee -a "$GITHUB_STEP_SUMMARY"
    # Both releases are minimal images. Compare against the same-version slim build.
    ((size < slim))
    export OCTOGRAM_IMAGE="$old"
fi

start_service() {
    if ! "${compose[@]}" "$@" up --wait --wait-timeout 90 --pull never --no-build octogram; then
        "${compose[@]}" "$@" logs --tail 40 octogram >&2
        return 1
    fi
    address=$("${compose[@]}" port octogram 8787)
    [[ $address =~ ^127\.0\.0\.1:[1-9][0-9]*$ ]]
    curl --disable --noproxy '*' -fsS --max-time 5 "http://$address/healthz" |
        jq -e '.status == "ready"' >/dev/null
}
read_octogram_history() {
    local path=${1:-/v1}
    printf 'Authorization: Bearer %s\n' "$token" |
        curl --disable --noproxy '*' -sS --max-time 5 --header @- --output "$work/body" \
            --write-out '%{http_code}' "http://$address$path/chats/-42/messages"
}

touch "$work/started"
cli=("${compose[@]}" run --rm -T --no-deps --pull never)
service=("${compose[@]}" exec -T octogram octogram)
if "${cli[@]}" octogram token create --name premature --chat -42 --scope messages:read \
    --expires 1h >"$work/unverified" 2>"$work/err"; then
    echo "A token was issued without a verified account" >&2
    exit 1
fi
[[ ! -s $work/unverified ]]
grep -q 'No verified Telegram account' "$work/err"
"${cli[@]}" -e TELEGRAM_API_ID=12345 -e TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef \
    -e OCTOGRAM_DB_KEY=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA= octogram setup

# The fixture produces empty TDLib directories. Check both survive and save
# an authentication-only package for the separate first-import test below.
mkdir -p "$work/db" "$work/files"
printf 'database' > "$work/db/record"
printf 'download' > "$work/files/media"
state=/var/lib/octogram/state
tar -C "$work" -cf - db files | "${cli[@]}" --entrypoint /usr/bin/tar octogram -C "$state" -xf -
if [[ ${GITHUB_ACTIONS:-} == true ]]; then
    mkdir "$work/gnupg"
    openssl rand -hex 32 > "$work/session.key"
    "${cli[@]}" --entrypoint /usr/bin/tar octogram -C /var/lib/octogram \
        --transform='s:^state:session:' -cf - state |
        gpg --no-options --homedir "$work/gnupg" --batch --pinentry-mode loopback \
            --no-autostart --no-symkey-cache --passphrase-fd 3 --s2k-count 65011712 --symmetric --cipher-algo AES256 \
            --output "$work/session.tar.gpg" 3<"$work/session.key"
fi
token=$("${cli[@]}" octogram token create --name test --chat -42 --scope messages:read --expires 1h)
id=$("${cli[@]}" octogram token list |
    jq -er '.[] | select(.name == "test" and .account_id == 7 and .revoked_at == null) | .id')
printf '[{"name":"probe","account_updates":true,"url":"http+unix://localhost/test","secret":"%s"}]' \
    "$(openssl rand -hex 32)" | "${cli[@]}" octogram webhook configure
start_service
[[ $(read_octogram_history) == 200 ]]
# The deliberately absent Unix socket leaves the restart notification queued.
"${compose[@]}" restart --no-deps octogram
start_service
"${service[@]}" webhook status | jq -e '.pending >= 1' >/dev/null

export OCTOGRAM_IMAGE="$image"
"${compose[@]}" stop octogram
start_service
[[ $("${service[@]}" --version) == "octogram $version" ]]
"${service[@]}" healthcheck
"${service[@]}" webhook list | jq -e '.[0].name == "probe"' >/dev/null
"${service[@]}" webhook status | jq -e '.pending >= 2' >/dev/null
for file in db/record files/media; do
    "${compose[@]}" exec -T octogram /usr/bin/tar -C "$state" -cf - "$file" |
        tar -xOf - "$file" | cmp - "$work/$file"
done
[[ $(read_octogram_history) == 200 ]]
jq -e '.data[0].text == "hello"' "$work/body" >/dev/null
"${cli[@]}" octogram token revoke "$id"
[[ $(read_octogram_history) == 401 ]]
echo "Verified OctoGram $version, persistent data, grants, media, queued webhooks and revocation."

if [[ ${GITHUB_ACTIONS:-} == true ]]; then
    "${compose[@]}" down --volumes
    # Match the documented rootful Linux host setup. Only these new private
    # directories are handed to the container UID, never the operator's key.
    mkdir "$work/mounts"
    export OCTOGRAM_DATA_DIR="$work/mounts/data" OCTOGRAM_SESSION_DIR="$work/mounts/import"
    sudo install -d -m 0700 -o 10001 -g 10001 "$OCTOGRAM_DATA_DIR" "$OCTOGRAM_SESSION_DIR"
    sudo install -m 0600 -o 10001 -g 10001 "$work/session.key" "$work/session.tar.gpg" "$OCTOGRAM_SESSION_DIR/"
    export OCTOGRAM_SESSION_FILE=/run/octogram/session.tar.gpg
    start_service -f compose.import.yaml
    "${service[@]}" healthcheck
    sudo test -f "$OCTOGRAM_DATA_DIR/state/session/.octogram-imported"
    token=$("${service[@]}" token create --name imported --chat -42 --scope messages:read --expires 1h)
    [[ $(read_octogram_history) == 200 ]]
    "${compose[@]}" down
    mv "$OCTOGRAM_SESSION_DIR" "$work/mounts/disconnected"
    unset OCTOGRAM_SESSION_DIR OCTOGRAM_SESSION_FILE
    start_service
    [[ $(read_octogram_history) == 200 ]]
    sudo cmp "$work/db/record" "$OCTOGRAM_DATA_DIR/state/session/db/record"
    echo 'Verified private read-only session import, host data and recreation without import files.'

    # Create a managed profile and its grant on the previous release, then
    # upgrade it in place. Only registration gets the read-only session mount.
    "${compose[@]}" down
    export OCTOGRAM_IMAGE="$old"
    export OCTOGRAM_DATA_DIR="$work/mounts/managed"
    sudo install -d -m 0700 -o 10001 -g 10001 "$OCTOGRAM_DATA_DIR"
    "${cli[@]}" -v "$work/mounts/disconnected:/run/octogram:ro" octogram account add alice \
        --session-file /run/octogram/session.tar.gpg --session-key-file /run/octogram/session.key
    export OCTOGRAM_MANAGED=true
    start_service
    "${service[@]}" healthcheck
    token=$("${service[@]}" --managed-account alice token create --name managed --chat -42 \
        --scope messages:read --expires 1h)
    [[ $(read_octogram_history /v1/accounts/alice) == 200 ]]
    "${compose[@]}" stop octogram
    export OCTOGRAM_IMAGE="$image"
    start_service
    [[ $("${service[@]}" --version) == "octogram $version" ]]
    [[ $(read_octogram_history /v1/accounts/alice) == 200 ]]
    jq -e '.data[0].text == "hello"' "$work/body" >/dev/null
    [[ $(read_octogram_history) == 404 ]]
    export OCTOGRAM_DEFAULT_ACCOUNT=alice
    start_service
    [[ $(read_octogram_history) == 200 ]]
    echo 'Verified managed upgrade, scoped reads and the explicit default after recreation.'
fi
