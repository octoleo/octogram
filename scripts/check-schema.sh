#!/usr/bin/env bash
# Make a TDLib change visible before releasing a different native API.
set -euo pipefail
cd "$(dirname "$0")/.."
revision=$(sed -n 's/^readonly revision=//p' scripts/build-tdlib.sh)
[[ $revision =~ ^[0-9a-f]{40}$ ]]
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
source_file=${1:-}
if [[ -z $source_file ]]; then
    source_file=$work/td_api.tl
    curl --fail --silent --show-error --retry 3 --max-time 60 \
        "https://raw.githubusercontent.com/tdlib/td/$revision/td/generate/scheme/td_api.tl" -o "$source_file"
fi
# Ignore only comments, built-in primitives and the functions delimiter.
# New declarations require an explicit policy, even if they look familiar.
awk '/^---functions---/ {functions=1; next}
  /^[a-z]/ && $2 != "?" && $1 != "vector" {
    if (functions) kind="function"
    else if ($NF == "Update;") kind="update"
    else kind="type"
    print kind, $0
  }' "$source_file" > "$work/native"
awk '$1=="type" { print; next }
    $NF=="Update;" && $2 ~ /^update/ && $1 ~ /^(event|private|bot)$/ { $1="update";print;next }
    $1 ~ /^(client|create|operator|bot|device|value|test)$/ { $1="function";print;next }
    {exit 1}' src/tdlib.schema > "$work/bridge"
diff -u "$work/native" "$work/bridge"
