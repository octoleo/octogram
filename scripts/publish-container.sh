#!/usr/bin/env bash
# Publish one registry from the same tested GitHub release archive on every retry.
set +x
set -euo pipefail
umask 077
fail() { echo "::error::$*" >&2; exit 1; }
: "${GH_TOKEN:?}" "${GH_REPO:?}" "${VERSION:?}" "${GITHUB_SHA:?}" "${EXPECTED:?}"
[[ $GH_REPO == octoleo/octogram && $VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ &&
   $EXPECTED =~ ^[a-f0-9]{64}$ && $GITHUB_SHA =~ ^[a-f0-9]{40}$ ]] ||
    fail "Expected the OctoGram repository, stable version, commit and release digest."

# Never send either token to an arbitrary registry or pass it on the command line.
case ${REGISTRY:-} in
    ghcr.io)
        login=(ghcr.io --username "${GITHUB_ACTOR:?}")
        password=$GH_TOKEN ;;
    docker.io)
        : "${DOCKERHUB_USERNAME:?Set DOCKERHUB_USERNAME}" "${DOCKERHUB_TOKEN:?Set DOCKERHUB_TOKEN}"
        login=(--username "$DOCKERHUB_USERNAME")
        password=$DOCKERHUB_TOKEN ;;
    *) fail "REGISTRY must be ghcr.io or docker.io." ;;
esac
unset DOCKERHUB_TOKEN DOCKERHUB_USERNAME
export -n GH_TOKEN
github() { GH_TOKEN="$GH_TOKEN" gh "$@"; }
source_image=ghcr.io/octoleo/octogram
image="$REGISTRY/octoleo/octogram"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export DOCKER_CONFIG="$work/auth"
mkdir "$DOCKER_CONFIG" "$work/anonymous"

retry() {
    local delay
    for delay in 0 3 10 30; do
        if ((delay)); then sleep "$delay"; fi
        if "$@"; then return; fi
    done
    return 1
}

image_id() { docker image inspect --format '{{.Id}}' "$1"; }

file="octogram_${VERSION}_linux_amd64.docker.tar.gz"
test "$(retry github api "repos/$GH_REPO/commits/tags/v$VERSION" --jq .sha)" = "$GITHUB_SHA"
retry github release download "v$VERSION" --pattern "$file" --dir "$work" --clobber
printf '%s  %s\n' "$EXPECTED" "$work/$file" | sha256sum --check
docker image load --input "$work/$file"
id=$(image_id "$source_image:$VERSION")
[[ $id =~ ^sha256:[a-f0-9]{64}$ ]]
for tag in "v$VERSION" latest; do
    test "$(image_id "$source_image:$tag")" = "$id"
done
test "$(docker image inspect --format '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$source_image:$VERSION")" = "$GITHUB_SHA"
test "$(docker run --rm --pull never --network none "$source_image:$VERSION" --version)" = "octogram $VERSION"
docker run --rm --pull never --network none "$source_image:$VERSION" doctor

printf '%s\n' "$password" | docker login "${login[@]}" --password-stdin
unset password
digest=

# A pull always checks the remote tag, even if the archive supplied a local tag.
# Capture only the successful attempt. Compare the image ID with the archive
# and the manifest digest across all authenticated and public pulls.
pull_image() {
    docker pull "$1" >"$work/pull" 2>&1
}
verify_pull() {
    local ref=$1 remote
    [[ $(image_id "$ref") == "$id" ]] || fail "Image for $ref differs from the release archive."
    remote=$(awk '$1 == "Digest:" {print $2}' "$work/pull" | tail -1)
    [[ $remote =~ ^sha256:[a-f0-9]{64}$ && $remote == "${digest:-$remote}" ]] ||
        fail "Unexpected digest for $ref ($remote, expected $digest)."
    digest=$remote
}

verify_tag() {
    local ref=$1
    verify_pull "$ref"
    DOCKER_CONFIG="$work/anonymous" retry pull_image "$ref" ||
        fail "Anonymous pull failed for $ref. Check public visibility and registry access."
    verify_pull "$ref"
    echo "Verified authenticated and anonymous pulls of $ref at $digest" | tee -a "$GITHUB_STEP_SUMMARY"
}

# Check before every write, including after a lost push response. Never move
# either version tag, and never interpret a network or access error as absence.
publish_tag() {
    local tag=$1 ref="$image:$1" delay current pushed
    for delay in 0 3 10 30; do
        if ((delay)); then sleep "$delay"; fi
        if [[ $tag == latest ]]; then
            current=$(retry github api "repos/$GH_REPO/releases/latest" --jq .tag_name)
            if [[ $current != "v$VERSION" ]]; then
                echo "Keeping latest at $current during this older release retry."
                return
            fi
        fi
        if pull_image "$ref"; then
            if [[ $tag != latest || $(image_id "$ref") == "$id" ]]; then
                verify_tag "$ref"
                return
            fi
        elif ! grep -Eiq 'manifest unknown|name unknown|repository name not known to registry' "$work/pull" &&
             ! grep -Fq "$ref: not found" "$work/pull"; then
            cat "$work/pull" >&2
            continue
        fi
        docker image tag "$id" "$ref"
        if docker push "$ref" | tee "$work/push"; then
            pushed=$(awk '$2 == "digest:" {print $3}' "$work/push" | tail -1)
            [[ $pushed =~ ^sha256:[a-f0-9]{64}$ && $pushed == "${digest:-$pushed}" ]] ||
                fail "Unexpected push digest for $ref ($pushed, expected $digest)."
            digest=$pushed
            retry pull_image "$ref" || fail "Authenticated pull failed for $ref."
            verify_tag "$ref"
            return
        fi
    done
    fail "Could not check or publish $ref."
}

publish_tag "$VERSION"
publish_tag "v$VERSION"
publish_tag latest
