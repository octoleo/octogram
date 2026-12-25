#!/usr/bin/env bash
# Sign in once and seal this new Telegram session for a separate installation.
set +x
set -euo pipefail
umask 077
# Personal tar defaults such as exclusions must not silently omit a database.
unset TAR_OPTIONS
if [[ $# != 2 || ! -t 0 ]]; then
    echo 'Usage from a terminal: octogram-session-setup BINARY NEW_PRIVATE_DIRECTORY' >&2
    exit 2
fi
exe=$(command -v -- "$1") || { echo 'OctoGram executable not found.' >&2; exit 1; }
for tool in gpg openssl tar; do
    command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 1; }
done
out=$2
mkdir -m 700 -- "$out"
work=$(mktemp -d)
cleanup() {
    rm -rf -- "$work"
    if [[ ! -f $out/session.tar.gpg ]]; then
        rm -f -- "$out/session.key" "$out/.session.tmp"
        rmdir -- "$out" || true
    fi
}
trap cleanup EXIT
mkdir "$work/home" "$work/gnupg"
settings=(HOME="$work/home" PATH="$PATH")
if [[ -n ${OCTOGRAM_TDLIB:-} ]]; then settings+=("OCTOGRAM_TDLIB=$OCTOGRAM_TDLIB"); fi
env -i "${settings[@]}" "$exe" --state-dir "$work/session" setup
test -s "$work/session/account"
test -s "$work/session/credentials.json"
test -d "$work/session/db"
openssl rand -hex 32 >"$out/session.key"
tar -C "$work" -cf - session |
    gpg --no-options --homedir "$work/gnupg" --batch --pinentry-mode loopback \
        --no-autostart --no-symkey-cache --s2k-count 65011712 \
        --passphrase-fd 3 --symmetric --cipher-algo AES256 --output "$out/.session.tmp" \
        3<"$out/session.key"
mv -- "$out/.session.tmp" "$out/session.tar.gpg"
echo 'Created session.tar.gpg and session.key. Keep the key private and separate from the archive.'
