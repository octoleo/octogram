#!/usr/bin/env bash
# End-to-end bootstrap with an encrypted fixture, private HTTPS server and no Telegram credentials.
set +x
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
encrypted=false
if [[ ${1:-} == --encrypted ]]; then
    encrypted=true
    shift
fi
work=$(mktemp -d)
pid= server=
stop_service() {
    if [[ -n $pid ]]; then
        kill -TERM "$pid" 2>/dev/null || true
        wait "$pid" || true
        pid=
    fi
}
cleanup() {
    stop_service
    if [[ -n $server ]]; then kill "$server" 2>/dev/null || true; wait "$server" || true; fi
    rm -rf -- "$work"
}
trap cleanup EXIT
export work
unset TELEGRAM_API_ID TELEGRAM_API_HASH OCTOGRAM_DB_KEY OCTOGRAM_ACCOUNT OCTOGRAM_STATE_DIR
unset OCTOGRAM_MANAGED OCTOGRAM_DEFAULT_ACCOUNT TAR_OPTIONS
unset OCTOGRAM_SESSION_FILE OCTOGRAM_SESSION_URL OCTOGRAM_SESSION_KEY_FILE OCTOGRAM_SESSION_PROFILE
unset OCTOGRAM_LISTEN OCTOGRAM_OIDC_ISSUER OCTOGRAM_OIDC_AUDIENCE
ln -s "$(realpath "${1:-${CARGO_TARGET_DIR:-target}/debug/octogram}")" "$work/real"
export OCTOGRAM_TDLIB="$work/fixture.so" OCTOGRAM_FIXTURE=ready
cc -shared -fPIC -pthread -Wall -Werror tests/tdjson.c -o "$OCTOGRAM_TDLIB"
cat > "$work/setup" <<'SH'
#!/usr/bin/env bash
set -eu
dir=$(dirname "$0")
export OCTOGRAM_TDLIB="$dir/fixture.so" OCTOGRAM_FIXTURE=ready
export TELEGRAM_API_ID=12345 TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef
[[ $1 == --state-dir && $3 == setup ]]
"$dir/real" "$@"
printf 'session-data' >"$2/db/fixture"
SH
chmod 700 "$work/setup"
TAR_OPTIONS='--exclude=db' script -qec 'bash scripts/session-setup.sh "$work/setup" "$work/input"' /dev/null </dev/null >/dev/null
key=$work/input/session.key
archive=$work/input/session.tar.gpg
[[ $(stat -c %a "$work/input") == 700 && $(stat -c %a "$key") == 600 && $(stat -c %a "$archive") == 600 ]]
if script -qec 'bash scripts/session-setup.sh "$work/setup" "$work/input"' /dev/null </dev/null >/dev/null; then
    echo 'Session setup reused an existing directory.' >&2; exit 1
fi
start() {
    : >"$work/output"
    "$work/real" --state-dir "$state" serve --listen 127.0.0.1:0 "$@" >"$work/output" 2>&1 &
    pid=$!
    for ((i=0;i<200;i++)); do
        address=$(sed -n 's/^OctoGram listening on //p' "$work/output")
        if [[ -n $address ]]; then
            "$work/real" healthcheck --listen "$address"
            return
        fi
        kill -0 "$pid" 2>/dev/null || break
        sleep .1
    done
    cat "$work/output" >&2
    exit 1
}
reject() {
    if timeout 15 "$work/real" --state-dir "$state" serve --listen 127.0.0.1:0 "$@" >"$work/output" 2>&1; then
        echo 'Unexpected import success' >&2; exit 1
    else
        [[ $? != 124 ]]
    fi
    ! grep -q 'OctoGram listening on' "$work/output" || exit 1
    if grep -Fqf "$key" "$work/output" || grep -q 'private-url-token' "$work/output"; then
        echo 'Secret logged during import' >&2; exit 1
    fi
}

if [[ $encrypted == true ]]; then
    # Use a real gocryptfs mount with its own private key directory. The CLI
    # must share the active mount and resolve the same account after remount.
    export HOME="$work" OCTOGRAM_ACCOUNT=work OCTOGRAM_KEY_DIR="$work/profile-keys"
    state="$work/profiles"
    profile="$state/accounts/work"
    start --session-file "$archive" --session-key-file "$key"
    mountpoint -q "$profile/open"
    [[ $(<"$profile/open/session/db/fixture") == session-data ]]
    "$work/real" --state-dir "$state" token create --name private-feed --chat -42 \
        --scope messages:read --expires 1h >/dev/null
    stop_service
    [[ -f $profile/encrypted/gocryptfs.conf && ! -e $profile/open/session ]]
    if grep -rFaql session-data "$profile/encrypted"; then
        echo 'Session data found in plaintext in the encrypted profile.' >&2; exit 1
    fi
    start
    "$work/real" --state-dir "$state" token list |
        jq -e 'length == 1 and .[0].account_id == 7 and .[0].name == "private-feed"' >/dev/null
    stop_service
    OCTOGRAM_FIXTURE=revoked reject
    [[ ! -d $profile/encrypted && -z $(ls -A "$OCTOGRAM_KEY_DIR") ]]
    reject
    [[ ! -e $profile/encrypted && -z $(ls -A "$OCTOGRAM_KEY_DIR") ]]
    reject --session-file "$archive" --session-key-file "$key"
    [[ ! -e $profile/encrypted && -z $(ls -A "$OCTOGRAM_KEY_DIR") ]]
    echo 'Verified named session import, CLI grants, encrypted remount and revocation.'
    exit 0
fi

state=$work/partial
mkdir "$state"
echo existing > "$state/credentials.json"
reject --session-file "$archive" --session-key-file "$key"
[[ $(<"$state/credentials.json") == existing && ! -e $state/session ]]
state=$work/local
mkdir -p "$state/managed/sibling/state" "$state/accounts/work"
printf 'sibling' >"$state/managed/sibling/state/account"
printf 'sibling' >"$state/accounts/work/keep"
chmod 0644 "$key"
reject --session-file "$archive" --session-key-file "$key"
chmod 0600 "$key"
reject --session-file "$archive" --session-key-file "$key" --session-profile b
openssl rand -hex 32 > "$work/bad.key"
printf 'bad archive' > "$work/corrupt"
reject --session-file "$archive" --session-key-file "$work/bad.key"
reject --session-file "$work/corrupt" --session-key-file "$key"
reject --session-file "$archive"
reject --session-url http://localhost/private-url-token --session-key-file "$key"
reject --session-file "$archive" --session-url https://localhost/private-url-token --session-key-file "$key"
mkdir "$work/keys"
gpg --no-options --homedir "$work/keys" --batch --no-autostart --no-symkey-cache \
    --pinentry-mode loopback --passphrase-fd 3 --output "$work/plain" --decrypt "$archive" 3<"$key"
tar -C "$work" -xf "$work/plain"
ln -s /etc/passwd "$work/session/db/invalid"
tar -C "$work" -cf - session | gpg --no-options --homedir "$work/keys" --batch --no-autostart \
    --no-symkey-cache --pinentry-mode loopback --passphrase-fd 3 --s2k-count 65011712 --symmetric --cipher-algo AES256 \
    --output "$work/link.gpg" 3<"$key"
reject --session-file "$work/link.gpg" --session-key-file "$key"
# A killed importer can leave a marked partial extraction. Never discard
# an operator's unmarked directory even if the name resembles a stage.
stage="$state/.octogram-import-Ab1234"
mkdir -p "$stage/session/db"
printf 'partial' > "$stage/session/db/partial"
reject --session-file "$archive" --session-key-file "$key"
[[ -s "$stage/session/db/partial" ]]
printf 'octogram-session-v1' > "$stage/.owner"
start --session-file "$archive" --session-key-file "$key"
[[ ! -e "$stage" ]]
if "$work/real" --state-dir "$state" setup >"$work/busy" 2>&1; then
    echo 'Setup was allowed to change a running profile' >&2; exit 1
fi
grep -q 'Stop this account' "$work/busy"
"$work/real" --state-dir "$state" token create --name local --chat -42 --scope messages:read --expires 1h >/dev/null
stop_service
start --session-file "$work/absent" --session-key-file "$work/absent"
"$work/real" --state-dir "$state" token list | jq -e 'length == 1 and .[0].account_id == 7' >/dev/null
stop_service
printf 'test-token' >"$state/session/.octogram-bot-token"
OCTOGRAM_FIXTURE=revoked reject
reject --session-file "$archive" --session-key-file "$key"
TELEGRAM_API_ID=12345 TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef \
    OCTOGRAM_DB_KEY=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA= reject
[[ ! -e $state/session/db && ! -e $state/session/credentials.json && ! -e $state/session/.octogram-bot-token ]]
[[ $(<"$state/managed/sibling/state/account") == sibling && $(<"$state/accounts/work/keep") == sibling ]]
[[ $("$work/real" --state-dir "$state" token list) == '[]' ]]
TELEGRAM_API_ID=12345 TELEGRAM_API_HASH=0123456789abcdef0123456789abcdef \
    "$work/real" --state-dir "$state" setup >/dev/null
[[ ! -e $state/.octogram-signed-out ]]
start
stop_service

# The service must start even after the download URL expires and both inputs disappear.
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=Test CA' \
    -keyout "$work/ca.key" -out "$work/ca.pem" >/dev/null 2>&1
openssl req -newkey rsa:2048 -nodes -subj '/CN=localhost' \
    -keyout "$work/tls.key" -out "$work/tls.csr" >/dev/null 2>&1
printf 'subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n' >"$work/ext"
openssl x509 -req -days 1 -in "$work/tls.csr" -CA "$work/ca.pem" -CAkey "$work/ca.key" \
    -CAcreateserial -extfile "$work/ext" -out "$work/tls.crt" >/dev/null 2>&1
node --input-type=module >"$work/port" <<'JS' &
import {createServer} from 'node:https';
import {readFileSync,appendFileSync} from 'node:fs';
process.chdir(process.env.work);
createServer({key:readFileSync('tls.key'),cert:readFileSync('tls.crt')},(req,res)=>{
    appendFileSync('requests','GET\n');
    res.end(readFileSync('input/session.tar.gpg'));
}).listen(0,'127.0.0.1',function(){console.log(this.address().port);});
JS
server=$!
for ((i=0;i<100;i++)); do [[ -s $work/port ]] && break; sleep .1; done
state=$work/remote
export SSL_CERT_FILE="$work/ca.pem"
export OCTOGRAM_SESSION_URL="https://127.0.0.1:$(<"$work/port")/private-url-token" OCTOGRAM_SESSION_KEY_FILE="$key"
start
stop_service
start
stop_service
[[ $(wc -l <"$work/requests") == 1 ]]
kill "$server"; wait "$server" || true; server=
rm -- "$key" "$archive"
start
stop_service
unset OCTOGRAM_SESSION_URL OCTOGRAM_SESSION_KEY_FILE
start
stop_service
echo 'Verified private session setup, local and one-time HTTPS imports, durable grants, logout and error handling.'
