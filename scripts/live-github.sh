#!/usr/bin/env bash
# Send the already verified archive and harness into the dedicated GitHub
# Codespace. No shell command received from the target is evaluated here.
set -euo pipefail
umask 077
[[ ${GITHUB_ACTIONS:-} == true && $GITHUB_REPOSITORY == octoleo/octogram ]]
[[ $GITHUB_REF == refs/heads/main || $GITHUB_REF == refs/heads/feature/chat-webhooks-and-publishing ]]
[[ $GITHUB_EVENT_NAME != pull_request && $GITHUB_EVENT_NAME != pull_request_target ]]
: "${GH_TOKEN:?Set the protected LIVE_CODESPACE_TOKEN secret}"
: "${LIVE_CODESPACE:?Set the protected LIVE_CODESPACE variable}"
[[ $LIVE_CODESPACE =~ ^[a-zA-Z0-9-]+$ ]]
export GH_PROMPT_DISABLED=1
shopt -s nullglob
archives=(dist/octogram_*_ubuntu24.04_amd64.tar.gz)
[[ ${#archives[@]} == 1 ]]
(cd dist && sha256sum -c SHA256SUMS-ubuntu24.04)
sha256sum "${archives[0]}" >> "$GITHUB_STEP_SUMMARY"
# SSH uses an encrypted GitHub Codespaces connection. Limit input to an exact
# archive and a tracked test script. Only the sanitized result goes back.
tar -cf - tests/live.mjs "${archives[0]}" |
  gh codespace ssh -c "$LIVE_CODESPACE" -- -T 'set -eu
    umask 077
    cd "$HOME/.local/state/octogram-live"
    exec 9>lock
    flock -n 9
    work=$(mktemp -d)
    trap "rm -rf -- \"$work\"" EXIT
    cd "$work"
    tar -xf -
    tar -xzf dist/octogram_*_ubuntu24.04_amd64.tar.gz
    env -i HOME="$HOME" PATH="$PATH" OCTOGRAM_GITHUB_LIVE=1 timeout -k 60 15m node tests/live.mjs ./octogram'
