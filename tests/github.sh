#!/usr/bin/env bash
# Exercise the final publication step with no network, secrets or real tags.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd "$work"
mkdir bin files
export PATH="$work/bin:$PATH" GH_TOKEN=offline GH_REPO=octoleo/octogram LC_ALL=C
VERSION=$(awk -F '"' '/^version = "/ { print $2; exit }' "$root/Cargo.toml")
grep -Fxq "  version: $VERSION" "$root/docs/openapi.yaml" || {
    echo "OpenAPI version must match Cargo.toml ($VERSION)" >&2
    exit 1
}
export VERSION GITHUB_SHA=0123456789abcdef0123456789abcdef01234567
for suite in ubuntu24.04 ubuntu26.04 debian13; do
    stem="octogram_${VERSION}_${suite}_amd64"
    printf '%s' "$suite" >"files/$stem.deb"
    printf '%s' "$suite" >"files/$stem.tar.gz"
    (cd files && sha256sum "$stem.deb" "$stem.tar.gz" >"SHA256SUMS-$suite")
done
echo arch >"files/octogram-$VERSION-1-x86_64.pkg.tar.zst"
echo recipe >files/PKGBUILD
echo portable >"files/OctoGram-$VERSION-x86_64.AppImage"
(cd files && sha256sum -- *.pkg.tar.zst PKGBUILD >SHA256SUMS-arch && sha256sum -- *.AppImage >SHA256SUMS-appimage)
echo image >"files/octogram_${VERSION}_linux_amd64.docker.tar.gz"
(cd files && sha256sum -- *.docker.tar.gz >SHA256SUMS-docker)
EXPECTED=$(cd files && sha256sum -- * | sha256sum | cut -d' ' -f1)
export EXPECTED
(cd files && printf '%s\n' *) | jq -Rn --arg tag "v$VERSION" --arg sha "$GITHUB_SHA" '
    {id:42, tag_name:$tag, target_commitish:$sha, draft:true, prerelease:false,
     assets:([inputs] | to_entries | map({id:.key, name:.value, state:"uploaded"}))}' >draft

cat >bin/gh <<'GH'
#!/usr/bin/env bash
set -euo pipefail
repo=repos/$GH_REPO
tag=v$VERSION
case "$*" in
    "api --paginate $repo/releases?per_page=100")
        jq -s . record
        if [[ -f interrupted ]]; then rm interrupted; exit 1; fi ;;
    "api $repo/releases/42") cat record ;;
    "api $repo/git/matching-refs/tags/$tag")
        if [[ -f tag ]]; then echo "[{\"ref\":\"refs/tags/$tag\"}]"; else echo '[]'; fi ;;
    "api $repo/commits/tags/$tag") jq -Rn --arg sha "$(<tag)" '{sha:$sha}' ;;
    "release download $tag --dir "*)
        echo download >>log
        cp files/* "$5/"
        if [[ -f partial ]]; then rm partial; exit 1; fi
        if [[ -f corrupt && -f tag ]]; then echo wrong >"$5/SHA256SUMS-docker"; fi ;;
    "api --method PATCH $repo/releases/42 -F draft=false -f target_commitish=$GITHUB_SHA")
        echo patch >>log
        if [[ -f transient ]]; then rm transient; echo 'HTTP 500' >&2; exit 1; fi
        [[ ! -f stuck ]] || exit 1
        jq '.draft=false' draft >record
        echo "$GITHUB_SHA" >tag
        if [[ -f lost ]]; then rm lost; exit 1; fi ;;
    *) echo "Unexpected call: $*" >&2; exit 1 ;;
esac
GH
printf '#!/usr/bin/env bash\nexit 0\n' >bin/sleep
chmod +x bin/gh bin/sleep
publish() { bash "$root/scripts/publish-github.sh"; }
reject() {
    if publish >out 2>error; then echo "Unexpected publication" >&2; exit 1; fi
    grep -q "$1" error
}

# Conflicting targets, missing assets or a changed digest must prevent PATCH.
jq '.target_commitish="main"' draft >record
reject 'draft target'
jq '.assets |= .[1:]' draft >record
reject 'asset list'
cp draft record
echo other >tag
reject 'different commit'
rm tag
EXPECTED=$(printf '%064d' 0) reject 'bytes differ'
[[ ! -s log || $(<log) != *patch* ]]

# Interrupted discovery and download, then a 500 followed by a lost response.
: >log
touch interrupted partial transient lost
publish
[[ $(grep -c patch log) == 2 && $(grep -c download log) == 3 ]]
publish
[[ $(grep -c patch log) == 2 && $(grep -c download log) == 4 ]]

# Recheck the actual public download and stop on permanent errors.
cp draft record
rm tag
touch corrupt
reject 'bytes differ'
cp draft record
rm tag corrupt
touch stuck
reject 'still a draft'
