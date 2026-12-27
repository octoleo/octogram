# Install OctoGram on Ubuntu or Debian

OctoGram uses the [OctoLeo package feed](https://get.vastdevelopmentmethod.com/octoleo/-/packages/debian/octogram)
for Ubuntu **24.04 LTS** (Noble) and **26.04 LTS** (Resolute), and Debian **13** (Trixie) on amd64.
If you already use this feed for OctoVault or JoomChecker, skip to
[Install and verify](#install-and-verify). Downloads are public.

## Add the repository once

From a checkout of OctoGram, run these commands.

```bash
sudo apt-get update
sudo apt-get install -y ca-certificates curl gnupg
sudo bash scripts/configure-vdm-apt.sh
```

Without a checkout, run this block in Bash. It checks the operating system release
and the [reviewed signing key](../.github/vdm-apt-fingerprint) before installing
a keyring scoped to this repository.

```bash
(
set -euo pipefail
source /etc/os-release
case "$ID/$VERSION_ID/${VERSION_CODENAME:-}/$(dpkg --print-architecture)" in
    ubuntu/24.04/noble/amd64|ubuntu/26.04/resolute/amd64|debian/13/trixie/amd64) ;;
    *) echo 'Expected Ubuntu 24.04, Ubuntu 26.04 or Debian 13 on amd64.' >&2; exit 1 ;;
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

Run [Telegram setup](../README.md) or [start from a saved session](sessions.md) as the account that will operate OctoGram.
Use that same account and state directory when managing tokens.

## Upgrade or remove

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

## Check the APT source

If APT skips `main/binary-i386/Packages` or shows no candidate, locate the active entry.

```bash
dpkg --print-architecture
grep -nHF 'get.vastdevelopmentmethod.com/api/packages/octoleo/debian' \
    /etc/apt/sources.list /etc/apt/sources.list.d/*.{list,sources} 2>/dev/null
```

Keep a single OctoLeo entry in `/etc/apt/sources.list.d/`. To avoid requests
for the `i386` index, check its format and keep the suite and keyring unchanged.

- In a `.sources` file, add `Architectures: amd64` above `Signed-By:` if missing.
- In `gitea.list`, put `arch=amd64` before `signed-by=` inside the brackets on the OctoLeo line.

Check that the suite matches your release, then run `sudo apt update`.

If APT reports a signing error, confirm the fingerprint before updating the
keyring. Keep signature verification enabled.
