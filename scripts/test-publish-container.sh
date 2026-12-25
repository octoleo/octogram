#!/usr/bin/env bash
# Exercise both registries without using a real credential, daemon or network.
set -euo pipefail
publisher=$(cd "$(dirname "$0")" && pwd -P)/publish-container.sh
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd "$work"
mkdir bin remote
export PATH="$work/bin:$PATH" GITHUB_STEP_SUMMARY="$work/summary"
export GH_TOKEN=offline-github GITHUB_ACTOR=github-bot GH_REPO=octoleo/octogram
export DOCKERHUB_USERNAME=hub-bot DOCKERHUB_TOKEN=offline-hub
export VERSION=1.2.3 GITHUB_SHA=0123456789abcdef0123456789abcdef01234567
printf 'tested image' >archive
EXPECTED=$(sha256sum archive | cut -d' ' -f1)
export EXPECTED
cat >bin/gh <<'GH'
#!/usr/bin/env bash
set -euo pipefail
[[ $GH_TOKEN == offline-github && -z ${DOCKERHUB_TOKEN:-} ]]
case "$*" in
    "api repos/$GH_REPO/commits/tags/v$VERSION --jq .sha") echo "$GITHUB_SHA" ;;
    "api repos/$GH_REPO/releases/latest --jq .tag_name") echo "${LATEST:-v$VERSION}" ;;
    "release download v$VERSION --pattern "*" --clobber") cp archive "$7/$5" ;;
    *) exit 1 ;;
esac
GH
cat >bin/docker <<'DOCKER'
#!/usr/bin/env bash
set -euo pipefail
[[ -z ${GH_TOKEN:-} && -z ${DOCKERHUB_TOKEN:-} && $* != *offline-* ]]
id="sha256:$EXPECTED"
digest=$(printf 'sha256:%064d' 1)
ref=${!#}
tag=${ref##*:}
case "$1 ${2:-}" in
    "image load") for t in "$VERSION" "v$VERSION" latest; do echo "$id" >"local-$t"; done ;;
    "image inspect")
        if [[ $4 == '{{.Id}}' ]]; then cat "local-$tag"; else echo "$GITHUB_SHA"; fi ;;
    "image tag") [[ $3 == "$id" ]]; echo "$id" >"local-$tag" ;;
    "run --rm") echo "octogram $VERSION" ;;
    "login "*)
        read -r password
        if [[ $REGISTRY == docker.io ]]; then
            [[ $* == 'login --username hub-bot --password-stdin' && $password == offline-hub ]]
        else
            [[ $* == 'login ghcr.io --username github-bot --password-stdin' && $password == offline-github ]]
        fi
        touch "$DOCKER_CONFIG/authenticated" ;;
    "push "*)
        [[ -f $DOCKER_CONFIG/authenticated && $ref == "$REGISTRY/octoleo/octogram:$tag" ]]
        echo "$tag" >>pushes
        cp "local-$tag" "remote/$tag"
        if [[ -f lost ]]; then rm lost; exit 1; fi
        echo "$tag: digest: $digest size: 1234" ;;
    "pull "*)
        [[ $ref == "$REGISTRY/octoleo/octogram:$tag" ]]
        if [[ ! -f $DOCKER_CONFIG/authenticated ]]; then
            [[ $DOCKER_CONFIG == */anonymous && ! -f private ]] || exit 1
            echo "$tag" >>public
        elif [[ -f denied ]]; then
            echo 'pull access denied' >&2
            exit 1
        fi
        if [[ ! -e remote/$tag ]]; then
            if [[ $REGISTRY == docker.io ]]; then echo "$ref: not found"; else echo 'manifest unknown'; fi
            exit 1
        fi
        cp "remote/$tag" "local-$tag"
        if [[ -f wrong && $tag == "v$VERSION" ]]; then digest=$id; fi
        echo "Digest: $digest" ;;
    *) exit 1 ;;
esac
DOCKER
printf '#!/bin/sh\nexit 0\n' >bin/sleep
chmod +x bin/*
publish() { bash "$publisher" >out 2>&1; }
reject() {
    if publish; then echo "Unexpected publication" >&2; exit 1; fi
    grep -q "$1" out
}
REGISTRY=example.com reject 'REGISTRY must be'
REGISTRY=docker.io DOCKERHUB_TOKEN= reject 'Set DOCKERHUB_TOKEN'
for REGISTRY in ghcr.io docker.io; do
    export REGISTRY
    rm -f remote/* public pushes
    touch denied
    reject 'Could not check or publish'
    [[ ! -f pushes ]]
    rm denied
    touch lost
    publish
    printf '%s\n' "$VERSION" "v$VERSION" latest | cmp - pushes
    cmp public pushes
    publish
    [[ $(wc -l <pushes) == 3 && $(wc -l <public) == 6 ]]
    echo another-release >remote/latest
    LATEST=v2.0.0 publish
    [[ $(<remote/latest) == another-release ]]
    touch private
    reject 'Anonymous pull failed'
    rm private
    touch wrong
    reject 'Unexpected digest'
    rm wrong
    [[ $(wc -l <pushes) == 3 ]]
    publish
    [[ $(wc -l <pushes) == 4 && $(tail -1 pushes) == latest ]]
    echo conflict >"remote/$VERSION"
    reject 'differs from the release archive'
    [[ $(wc -l <pushes) == 4 ]]
    echo "Verified $REGISTRY publishing, retries, conflicts, anonymous checks and latest."
done
