# Install OctoGram on Ubuntu

OctoGram uses the [OctoLeo package feed](https://get.vastdevelopmentmethod.com/octoleo/-/packages/debian/octogram)
for Ubuntu **24.04 LTS** (Noble) and **26.04 LTS** (Resolute) on amd64.
If you already use this feed for OctoVault or JoomChecker, skip to
[Install and verify](#install-and-verify). Downloads are public.

## Add the repository once

From a checkout of OctoGram, run these commands.

```bash
sudo apt-get update
sudo apt-get install -y ca-certificates curl gnupg
sudo bash scripts/configure-vdm-apt.sh
```

Without a checkout, run this block in Bash. It checks the Ubuntu release
and the [reviewed signing key](../.github/vdm-apt-fingerprint) before installing
a keyring scoped to this repository.

```bash
(
set -euo pipefail
source /etc/os-release
case "$ID/$VERSION_ID/${VERSION_CODENAME:-}/$(dpkg --print-architecture)" in
    ubuntu/24.04/noble/amd64|ubuntu/26.04/resolute/amd64) ;;
    *) echo 'Expected Ubuntu 24.04 or 26.04 on amd64.' >&2; exit 1 ;;
esac
sudo apt-get update
sudo apt-get install -y ca-certificates curl gnupg
feed=https://get.vastdevelopmentmethod.com/api/packages/octoleo/debian
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
curl --disable --fail --silent --show-error --location --proto '=https' \
    --proto-redir '=https' --output "$work/key" "$feed/repository.key"
gpg_cmd=(gpg --no-options --batch --homedir "$work" --no-default-keyring --keyring "$work/registry.gpg")
"${gpg_cmd[@]}" --output "$work/registry.gpg" --dearmor "$work/key"
fingerprint=$("${gpg_cmd[@]}" --with-colons --list-keys |
    awk -F: '$1=="pub"{p=1} $1=="fpr" && p{print $10; p=0}')
if [[ $fingerprint != D7AACCAC6EDB97EF1906EB46248D29AAC16BBD7F ]]; then
    echo 'Unexpected signing key. Stopping before installing the source.' >&2
    exit 1
fi
"${gpg_cmd[@]}" --export "$fingerprint" > "$work/key.gpg"
test -s "$work/key.gpg"
sudo install -Dm644 "$work/key.gpg" /etc/apt/keyrings/vdm-octoleo.gpg
sudo tee /etc/apt/sources.list.d/vdm-octoleo.sources >/dev/null <<EOF
Types: deb
URIs: $feed
Suites: $VERSION_CODENAME
Components: main
Architectures: amd64
Signed-By: /etc/apt/keyrings/vdm-octoleo.gpg
EOF
)
```

## Install and verify

```bash
sudo apt-get -o APT::Update::Error-Mode=any update &&
apt-cache policy octogram &&
sudo apt-get install -y octogram &&
octogram --version
```

Run [Telegram setup](../README.md) as the account that will operate OctoGram.
Use that same account and state directory when managing tokens.

## Upgrade or remove

**Before upgrading from 0.2.x**, run `octogram token list` as the service
user with the old binary. Record each required policy privately. See the
[0.3.0 upgrade steps](changelog.md#upgrading-from-02x) for grant replacement.

For a running installation using the packaged user service, run these
commands from the service user's shell.

```bash
sudo apt-get update &&
sudo apt-get install --only-upgrade octogram &&
octogram --version &&
octogram doctor &&
systemctl --user daemon-reload &&
systemctl --user restart octogram.service
```

Once `curl -fsS http://127.0.0.1:8787/healthz` reports readiness, check
the [grants](permissions.md) and verify a permitted request from each consumer.

Run `sudo apt-get remove octogram` to uninstall. Other OctoLeo applications
may share the source and keyring. Removing the package leaves your user data
in place. To retire the session, also end it in Telegram under **Settings →
Devices**.

If the package has no candidate, check the suite and architecture with
`cat /etc/apt/sources.list.d/vdm-octoleo.sources` and `dpkg --print-architecture`.
If APT reports a signing error, confirm the fingerprint before updating the
keyring. Keep signature verification enabled.
