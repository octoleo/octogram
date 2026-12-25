#!/usr/bin/env bash
# Provision a new, dedicated test installation using OctoGram's own sign-in.
set -euo pipefail
umask 077
unset TAR_OPTIONS
[[ $# == 2 && -t 0 ]] || { echo 'Usage from a terminal: bash scripts/live-setup.sh BINARY NEW_PRIVATE_DIRECTORY' >&2; exit 2; }
exe=$(command -v -- "$1")
out=$2
mkdir -m700 -- "$out"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/home" "$work/gnupg"
for role in a b; do
    printf 'Sign in to dedicated test account %s\n' "$role"
    client=(env -i HOME="$work/home" PATH="$PATH" "$exe" --state-dir "$work/$role")
    "${client[@]}" setup
    "${client[@]}" chats | jq -r '.[] | [.id,.type,.title] | @tsv'
done
a=$(<"$work/a/account")
b=$(<"$work/b/account")
[[ $a != "$b" ]] || { echo 'Two distinct accounts are required.' >&2; exit 1; }
read -r -p 'Private test channel TDLib ID (A owns, B subscribes): ' channel
read -r -p 'Private test supergroup TDLib ID (A owns, B joins): ' group
[[ $channel =~ ^-[1-9][0-9]*$ && $group =~ ^-[1-9][0-9]*$ && $channel != "$group" ]]
jq -n --arg a "$a" --arg b "$b" --arg channel "$channel" --arg group "$group" \
    '{a:$a,b:$b,channel:$channel,group:$group}' > "$work/targets.json"

# Only seal the two accounts created here. Never accept an existing profile.
openssl rand -hex 32 > "$out/live-test.key"
tar -C "$work" -cf - targets.json a b |
    gpg --no-options --homedir "$work/gnupg" --batch --pinentry-mode loopback \
        --no-autostart --no-symkey-cache --s2k-count 65011712 \
        --passphrase-fd 3 --symmetric --cipher-algo AES256 --output "$out/live-test.tar.gpg" \
        3< "$out/live-test.key"
echo 'Created live-test.tar.gpg and live-test.key. Keep the key private and separate.'
