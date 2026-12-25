#!/usr/bin/env bash
# Publish only the draft whose files passed the preceding package checks.
set +x
set -euo pipefail
export LC_ALL=C
umask 077

fail() { printf '%s\n' "$*" >&2; exit 1; }
: "${GH_TOKEN:?Set GH_TOKEN}" "${GH_REPO:?Set GH_REPO}" "${VERSION:?Set VERSION}"
: "${GITHUB_SHA:?Set GITHUB_SHA}" "${EXPECTED:?Set EXPECTED}"
[[ $GH_REPO == octoleo/octogram && $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ &&
    $GITHUB_SHA =~ ^[a-f0-9]{40}$ && $EXPECTED =~ ^[a-f0-9]{64}$ ]] ||
    fail "Expected the OctoGram repository, stable version, commit and release digest."

repo="repos/$GH_REPO"
tag="v$VERSION"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
files=("octogram_${VERSION}_linux_amd64.docker.tar.gz" SHA256SUMS-docker)
files+=("octogram-$VERSION-1-x86_64.pkg.tar.zst" PKGBUILD SHA256SUMS-arch)
files+=("OctoGram-$VERSION-x86_64.AppImage" SHA256SUMS-appimage)
for suite in ubuntu24.04 ubuntu26.04 debian13; do
    name="octogram_${VERSION}_${suite}_amd64"
    files+=("$name.deb" "$name.tar.gz" "SHA256SUMS-$suite")
done
names=$(printf '%s\n' "${files[@]}" | jq -Rsc 'split("\n")[:-1] | sort')

# Discard partial responses (including incomplete pagination) between attempts.
read_api() {
    local delay
    for delay in 0 2 5 10; do
        if ((delay)); then sleep "$delay"; fi
        if gh api "$@" >"$work/reply"; then cat "$work/reply"; return; fi
    done
    fail "Could not read GitHub release state for $tag."
}

# The public by-tag endpoint omits drafts. Resolve exactly one release once,
# then keep using that ID, including after a lost PATCH response.
id=$(read_api --paginate "$repo/releases?per_page=100" |
    jq -ser --arg tag "$tag" '[.[][] | select(.tag_name == $tag)] |
        select(length == 1) | .[0].id | numbers') ||
    fail "Expected exactly one release for $tag."

pinned=
refresh() {
    local record assets present commit
    record=$(read_api "$repo/releases/$id")
    jq -e --arg tag "$tag" --arg sha "$GITHUB_SHA" --argjson id "$id" --argjson names "$names" '
        .id == $id and .tag_name == $tag and .prerelease == false and
        (.draft == false or (.draft == true and .target_commitish == $sha)) and
        ([.assets[].name] | sort) == $names and all(.assets[]; .state == "uploaded")' \
        <<<"$record" >/dev/null || fail "Unexpected release, draft target or asset list for $tag."
    assets=$(jq -c '[.assets[] | [.name, .id]] | sort' <<<"$record")
    [[ -z $pinned || $pinned == "$assets" ]] || fail "Release assets changed for $tag."
    pinned=$assets
    draft=$(jq -r .draft <<<"$record")

    # GitHub ignores target_commitish when a tag exists. Never move one.
    if [[ $draft == true ]]; then
        present=$(read_api "$repo/git/matching-refs/tags/$tag" |
            jq -r --arg ref "refs/tags/$tag" 'any(.[]; .ref == $ref)')
        if [[ $present == false ]]; then return; fi
    fi
    commit=$(read_api "$repo/commits/tags/$tag" | jq -er .sha)
    [[ $commit == "$GITHUB_SHA" ]] || fail "Tag $tag points to a different commit."
}

verify_files() {
    local delay dir digest
    for delay in 0 2 5 10; do
        if ((delay)); then sleep "$delay"; fi
        dir=$(mktemp -d "$work/download.XXXXXXXX")
        if gh release download "$tag" --dir "$dir"; then
            digest=$(cd "$dir" && sha256sum -- * | sha256sum | cut -d' ' -f1)
            [[ $digest == "$EXPECTED" ]] || fail "Release bytes differ for $tag."
            rm -rf -- "$dir"
            return
        fi
        rm -rf -- "$dir"
    done
    fail "Could not download the assets for $tag."
}

refresh
if [[ $draft == true ]]; then
    verify_files
    for delay in 1 2 5 10 20; do
        refresh
        if [[ $draft == false ]]; then break; fi
        gh api --method PATCH "$repo/releases/$id" -F draft=false -f target_commitish="$GITHUB_SHA" \
            >/dev/null || echo "Checking whether GitHub published $tag despite the failed response." >&2
        sleep "$delay"
    done
    refresh
    [[ $draft == false ]] || fail "$tag is still a draft. Re-run the failed job to resume."
fi
verify_files
printf 'Verified published release %s at %s with digest %s\n' "$tag" "$GITHUB_SHA" "$EXPECTED"
