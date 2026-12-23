#!/usr/bin/env bash
# Interactive TDLib login on the dedicated GitHub Codespace. No session export.
set -euo pipefail
umask 077
[[ ${CODESPACES:-} == true && -t 0 ]] || { echo 'Run interactively inside the private test Codespace.' >&2; exit 1; }
exe=${1:-octogram}
root="$HOME/.local/state/octogram-live"
mkdir -p -m700 "$root"
exec 9>"$root/lock"
flock -n 9 || exit 1
for role in a b; do
    printf 'Sign in to dedicated test account %s\n' "$role"
    env -i HOME="$HOME" PATH="$PATH" "$exe" --state-dir "$root/$role" setup
    env -i HOME="$HOME" PATH="$PATH" "$exe" --state-dir "$root/$role" chats |
        jq -r '.[] | [.id,.type,.title] | @tsv'
done
a=$(<"$root/a/account")
b=$(<"$root/b/account")
[[ $a != "$b" ]] || { echo 'Two distinct accounts are required.' >&2; exit 1; }
read -r -p 'Private test channel TDLib ID (A owns, B subscribes): ' channel
read -r -p 'Private test supergroup TDLib ID (A owns, B joins): ' group
[[ $channel =~ ^-[1-9][0-9]+$ && $group =~ ^-[1-9][0-9]+$ && $channel != "$group" ]]
jq -n --arg a "$a" --arg b "$b" --arg channel "$channel" --arg group "$group" \
  '{a:$a,b:$b,channel:$channel,group:$group}' > "$root/targets.json"
echo 'Ready for LiveTest. Keep this private Codespace dedicated to the two test users.'
