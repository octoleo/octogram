#!/usr/bin/env bash
# Exercise Gitea publication offline with a disposable real signing key.
set -euo pipefail
work=$(mktemp -d)
export GNUPGHOME="$work/keys"
trap 'gpgconf --kill gpg-agent || true; rm -rf -- "$work"' EXIT
mkdir -m700 "$GNUPGHOME" "$work"/{bin,scripts,.github,registry,release}
cp "$(dirname "$0")/../scripts/publish-vdm-arch.sh" "$work/scripts/"
cd "$work"
export PATH="$work/bin:$PATH" GITHUB_STEP_SUMMARY="$work/summary"
export VDM_PACKAGES_URL=https://registry.invalid GITHUB_REPOSITORY_OWNER=octoleo
export VDM_PACKAGES_USER=test VDM_PACKAGES_TOKEN=offline
export name=octogram-0.1.0-1-x86_64.pkg.tar.zst

cat > bin/curl <<'CURL'
#!/usr/bin/env bash
set -euo pipefail
out= upload= auth= redirect=
while (( $# > 1 )); do
    case $1 in
        --output) out=$2; shift ;;
        --upload-file) upload=$2; shift ;;
        --header) [[ $2 == @- ]]; read -r auth; shift ;;
        --user | *offline*) exit 9 ;;
        --location) redirect=yes ;;
    esac
    shift
done
feed=https://registry.invalid/api/packages/octoleo/arch
if [[ -n $upload ]]; then
    [[ $1 == "$feed/octoleo" && -z $redirect && $auth == "Authorization: Basic $(printf test:offline | base64)" ]]
    [[ ! -f registry/$name ]]
    echo PUT >> registry/requests
    cp "$upload" "registry/$name"
    gpg --batch --detach-sign "registry/$name"
    # The first publication stayed invisible beyond the original four GETs.
    echo 5 > "registry/$name.pending"
    echo 2 > "registry/$name.sig.pending"
    # Model a lost response after Gitea accepted the package.
    exit 52
fi
[[ -z $auth ]]
case $1 in
    "$feed/repository.key"|"$feed/octoleo/x86_64/$name"|"$feed/octoleo/x86_64/$name.sig") ;;
    *) exit 9 ;;
esac
file=registry/${1##*/}
if [[ -f $file.pending ]] && (( $(<"$file.pending") > 0 )); then
    echo "$(( $(<"$file.pending") - 1 ))" > "$file.pending"
    echo 404
elif [[ -f $file ]]; then
    cp "$file" "$out"
    echo 200
else
    echo 404
fi
CURL
printf '#!/usr/bin/env bash\nexit 0\n' > bin/sleep
chmod +x bin/curl bin/sleep
probe() { bash scripts/publish-vdm-arch.sh --probe; }
publish() { bash scripts/publish-vdm-arch.sh octogram v0.1.0 release verified; }
publish | grep 'GitHub Releases'
gpg --batch --passphrase '' --quick-generate-key 'Offline test <test@example.invalid>' ed25519 sign 1d
gpg --armor --export > registry/repository.key
fingerprint=$(gpg --with-colons --list-keys | awk -F: '$1=="fpr" && !seen++ {print $10}')
probe | grep -F "$fingerprint"
if publish 2>error; then exit 1; fi
grep -q 'pin its fingerprint' error
echo '0000000000000000000000000000000000000000' > .github/vdm-arch-fingerprint
if publish 2>error; then exit 1; fi
grep -q 'differs' error
echo "$fingerprint" > .github/vdm-arch-fingerprint
echo archive > "release/$name"
echo recipe > release/PKGBUILD
(cd release && sha256sum "$name" PKGBUILD > SHA256SUMS-arch)
echo damaged >> "release/$name"
if publish 2>error; then exit 1; fi
grep -q 'checksum mismatch' error
[[ ! -f registry/requests ]]
echo archive > "release/$name"
publish
publish
[[ $(grep -c PUT registry/requests) == 1 ]]
cmp "verified/$name" "release/$name"
cmp "verified/$name.sig" "registry/$name.sig"
rm "registry/$name.sig"
if publish 2>error; then exit 1; fi
grep -q 'HTTP 404' error
[[ $(grep -c PUT registry/requests) == 1 ]]
echo damaged > "registry/$name.sig"
if publish 2>error; then exit 1; fi
grep -q 'Invalid Arch package signature' error
echo conflict > "registry/$name"
if publish 2>error; then exit 1; fi
grep -q 'bytes conflict' error
[[ $(<"registry/$name") == conflict ]]
