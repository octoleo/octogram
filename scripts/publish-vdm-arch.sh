#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Gitea signs Arch packages with a registry key separate from the APT key.
set +x
set -euo pipefail
umask 077
fail() { printf '%s\n' "$*" >&2; exit 1; }
report() {
    printf '%s\n' "$*"
    if [[ -n ${GITHUB_STEP_SUMMARY:-} ]]; then printf '%s\n' "$*" >> "$GITHUB_STEP_SUMMARY"; fi
}
unavailable() {
    report "VDM Arch publication skipped ($1). Use the Arch package and checksum from GitHub Releases."
    exit 0
}
[[ ( $# == 1 && $1 == --probe ) ||
   ( $# == 4 && $1 == octogram && $2 =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ) ]] ||
    fail "Usage: $0 --probe | octogram vX.Y.Z ASSET_DIR VERIFIED_DIR"

origin=${VDM_PACKAGES_URL:-https://get.vastdevelopmentmethod.com}
origin=${origin%/}
owner=${GITHUB_REPOSITORY_OWNER:-octoleo}
owner=${owner,,}
[[ $origin =~ ^https://[A-Za-z0-9.-]+(:[0-9]+)?$ && $owner == octoleo ]] ||
    fail 'Expected the OctoLeo registry on an HTTPS origin.'
feed="$origin/api/packages/$owner/arch"
pin="$(dirname "$0")/../.github/vdm-arch-fingerprint"
temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT
options=(--silent --show-error --proto '=https' --connect-timeout 15 --max-time 120 --write-out '%{http_code}')
download() {
    curl --disable "${options[@]}" --location --proto-redir '=https' --retry 2 --output "$2" "$1"
}

# The public package and detached signature may become visible at different
# times. Retry only reads, including after a lost or duplicate PUT response.
await_download() {
    local delay code
    for delay in 0 1 2 4 8 15 30 30 30; do
        if ((delay)); then sleep "$delay"; fi
        code=$(download "$1" "$2") || code=000
        case $code in
            200) return 0 ;;
            000|404|408|429|5??) continue ;;
            *) break ;;
        esac
    done
    fail "Could not verify ${1##*/} (HTTP $code). Re-run the failed job to resume."
}

status=$(download "$feed/repository.key" "$temp/key")
case $status in
    200) ;;
    404|410) unavailable "registry key returned HTTP $status" ;;
    *) fail "Registry key lookup failed (HTTP $status)." ;;
esac
gpg_cmd=(gpg --no-options --batch --homedir "$temp" --no-default-keyring --keyring "$temp/registry.gpg" --no-auto-key-retrieve)
"${gpg_cmd[@]}" --dearmor --output "$temp/registry.gpg" "$temp/key"
fingerprint=$("${gpg_cmd[@]}" --with-colons --list-keys |
    awk -F: '$1 == "pub" {primary=1} $1 == "fpr" && primary {print $10; primary=0}')
[[ $fingerprint =~ ^[0-9A-F]{40}$ ]] || fail 'Expected a single primary Arch signing key.'
report "VDM Arch signing key fingerprint: $fingerprint"
if [[ -f $pin ]]; then
    [[ $(<"$pin") == "$fingerprint" ]] || fail 'VDM Arch signing key differs from the reviewed fingerprint.'
elif [[ $1 != --probe ]]; then
    fail 'Review the signing key and pin its fingerprint in .github/vdm-arch-fingerprint before publishing.'
fi
[[ $1 != --probe ]] || exit 0

name="octogram-${2#v}-1-x86_64.pkg.tar.zst"
assets=$3
verified=$4
url="$feed/$owner/x86_64/$name"
(cd "$assets" && sha256sum "$name" PKGBUILD | cmp - SHA256SUMS-arch) || fail 'Arch release checksum mismatch.'
status=$(download "$url" "$temp/$name")
if [[ $status == 404 ]]; then
    : "${VDM_PACKAGES_USER:?Set the Gitea publishing username}" "${VDM_PACKAGES_TOKEN:?Set the Gitea package write token}"
    # Send credentials only to the original upload endpoint and never via argv.
    upload_status=$(
        printf 'Authorization: Basic %s\n' "$(printf '%s:%s' "$VDM_PACKAGES_USER" "$VDM_PACKAGES_TOKEN" | base64 -w0)" |
            curl --disable "${options[@]}" --header @- --upload-file "$assets/$name" --output /dev/null "$feed/$owner"
    ) || upload_status=000
    case $upload_status in
        201|409|000|5??) ;;
        404|410) unavailable "upload endpoint returned HTTP $upload_status" ;;
        *) fail "Arch upload failed (HTTP $upload_status)." ;;
    esac
    printf 'Arch upload HTTP %s. Checking the public package and signature.\n' "$upload_status"
    await_download "$url" "$temp/$name"
elif [[ $status != 200 ]]; then
    fail "Arch package lookup failed (HTTP $status)."
fi
cmp -s "$assets/$name" "$temp/$name" || fail 'Registry bytes conflict with release. The existing Arch package was retained.'
await_download "$url.sig" "$temp/$name.sig"
signer=$("${gpg_cmd[@]}" --status-fd=1 --verify "$temp/$name.sig" "$temp/$name" |
    awk '$2 == "VALIDSIG" {print $NF}') || fail 'Invalid Arch package signature.'
[[ $signer == "$fingerprint" ]] || fail 'Unexpected Arch package signer.'
mkdir -p -- "$verified"
mv -- "$temp/$name" "$temp/$name.sig" "$verified/"
report "Verified VDM Arch x86_64 package and signature at $url"
