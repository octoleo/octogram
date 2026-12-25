#!/usr/bin/env bash
# Exercise publication with real .deb files and an offline stand-in for the registry.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd "$work"
mkdir -p bin registry release pkg/DEBIAN
export PATH="$work/bin:$PATH"
export VDM_PACKAGES_URL=https://registry.invalid GITHUB_REPOSITORY_OWNER=octoleo
export VDM_PACKAGES_USER=test VDM_PACKAGES_TOKEN=offline
unset GITHUB_STEP_SUMMARY

cat > bin/curl <<'CURL'
#!/usr/bin/env bash
set -euo pipefail
out= upload= auth=
while (( $# > 1 )); do
    case $1 in
        --output) out=$2; shift ;;
        --upload-file) upload=$2; shift ;;
        --header) [[ $2 == @- ]]; read -r auth; shift ;;
        --user) exit 9 ;;
    esac
    shift
done
url=$1
suite=${url#https://registry.invalid/api/packages/octoleo/debian/pool/}
suite=${suite%%/*}
[[ $suite == noble || $suite == resolute || $suite == trixie ]]
echo "$url" >> registry/requests
if [[ -n $upload ]]; then
    [[ $url == */main/upload && $auth == "Authorization: Basic $(printf test:offline | base64)" ]]
    [[ ! -e registry/$suite ]]
    cp "$upload" "registry/$suite"
    echo 201
else
    [[ $url == */main/octogram_0.1.0_amd64.deb && -z $auth ]]
    if [[ -f registry/$suite ]]; then
        cp "registry/$suite" "$out"
        echo 200
    else
        echo 404
    fi
fi
CURL
chmod +x bin/curl
cat > pkg/DEBIAN/control <<'CONTROL'
Package: octogram
Version: 0.1.0
Architecture: amd64
Maintainer: Test <test@example.invalid>
Description: Offline publication test
CONTROL
for release in ubuntu24.04 ubuntu26.04 debian13; do
    stem=octogram_0.1.0_${release}_amd64
    echo "$release" > pkg/suite
    dpkg-deb --build --root-owner-group pkg "release/$stem.deb" >/dev/null
    tar -czf "release/$stem.tar.gz" -C pkg suite
    (cd release && sha256sum "$stem.deb" "$stem.tar.gz" > "SHA256SUMS-$release")
done

publish() {
    bash "$root/scripts/publish-vdm-debs.sh" octogram v0.1.0 release verified
}
# A broken final manifest must stop publication before the first request.
cp release/SHA256SUMS-debian13 saved
echo 'invalid' > release/SHA256SUMS-debian13
if publish 2>error; then exit 1; fi
grep -q 'checksum mismatch' error
[[ ! -e registry/requests ]]
mv saved release/SHA256SUMS-debian13

publish
publish
[[ $(grep -c '/upload$' registry/requests) == 3 ]]
cmp registry/noble verified/*ubuntu24.04_amd64.deb
cmp registry/resolute verified/*ubuntu26.04_amd64.deb
cmp registry/trixie verified/*debian13_amd64.deb
for pkg in release/*.deb; do cmp "$pkg" "verified/${pkg##*/}"; done

echo conflict > registry/noble
if publish 2>error; then exit 1; fi
grep -q 'bytes conflict' error
[[ $(<registry/noble) == conflict ]]
