#!/usr/bin/env bash
# Publish the tested GitHub release image without rebuilding or retagging other images.
set +x
set -euo pipefail
umask 077
: "${GH_TOKEN:?}" "${GH_REPO:?}" "${VERSION:?}" "${GITHUB_SHA:?}" "${EXPECTED:?}" "${GITHUB_ACTOR:?}"
[[ $GH_REPO == octoleo/octogram && $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ &&
   $EXPECTED =~ ^[a-f0-9]{64}$ && $GITHUB_SHA =~ ^[a-f0-9]{40}$ ]]
image=ghcr.io/octoleo/octogram
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export DOCKER_CONFIG="$work/auth"
mkdir "$DOCKER_CONFIG" "$work/anonymous"

retry() {
    local delay
    for delay in 0 3 10; do
        if ((delay)); then sleep "$delay"; fi
        if "$@"; then return; fi
    done
    return 1
}

# Keep digest output from the successful attempt only.
pull_image() {
    docker "$@" 2>&1 | tee "$work/pull"
}

file="octogram_${VERSION}_linux_amd64.docker.tar.gz"
test "$(retry gh api "repos/$GH_REPO/commits/tags/v$VERSION" --jq .sha)" = "$GITHUB_SHA"
retry gh release download "v$VERSION" --pattern "$file" --dir "$work" --clobber
printf '%s  %s\n' "$EXPECTED" "$work/$file" | sha256sum --check
docker image load --input "$work/$file"
id=$(docker image inspect --format '{{.Id}}' "$image:$VERSION")
for tag in "$VERSION" "v$VERSION" latest; do
    test "$(docker image inspect --format '{{.Id}}' "$image:$tag")" = "$id"
done
test "$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$image:$VERSION")" = "$GITHUB_SHA"
test "$(docker run --rm --pull never --network none "$image:$VERSION" --version)" = "octogram $VERSION"

printf '%s' "$GH_TOKEN" | docker login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
digest=
for tag in "$VERSION" "v$VERSION" latest; do
    if [[ $tag == latest ]]; then
        current=$(retry gh api "repos/$GH_REPO/releases/latest" --jq .tag_name)
        if [[ $current != "v$VERSION" ]]; then
            echo "Keeping latest at $current during this older release retry."
            continue
        fi
    fi
    ref="$image:$tag"
    retry docker push "$ref"
    retry pull_image pull "$ref"
    test "$(docker image inspect --format '{{.Id}}' "$ref")" = "$id"
    remote=$(awk '$1 == "Digest:" {print $2}' "$work/pull" | tail -1)
    [[ $remote =~ ^sha256:[a-f0-9]{64}$ && $remote == "${digest:-$remote}" ]] ||
        { echo "::error::Unexpected registry digest for $ref ($remote, expected $digest)"; exit 1; }
    digest=$remote
    echo "Verified $ref at $digest" | tee -a "$GITHUB_STEP_SUMMARY"
done
docker run --rm --pull never --network none "$image:$VERSION" doctor
if retry pull_image --config "$work/anonymous" pull "$image:$VERSION"; then
    test "$(awk '$1 == "Digest:" {print $2}' "$work/pull" | tail -1)" = "$digest"
    echo "Verified anonymous GHCR pull." | tee -a "$GITHUB_STEP_SUMMARY"
else
    echo "::warning::Anonymous pull failed. Check GHCR package visibility. The GitHub release also contains the image."
    echo "Check public access under Packages → octogram → Package settings → Change visibility." >> "$GITHUB_STEP_SUMMARY"
fi
