# Arch Linux and AppImage

The [0.4.0 release](https://github.com/octoleo/octogram/releases/tag/v0.4.0)
provides x86_64 downloads including TDLib. Ubuntu and Debian users can
[install directly with APT](apt.md). For the container, see [Docker](docker.md).

## Arch Linux with pacman

The OctoLeo VDM registry is signed separately from APT. To add it on
an Arch Linux system, verify the primary key fingerprint before trusting it.
Run this block in Bash. It appends the repository only if you have no
existing `[octoleo]` section.

```bash
(
    set -euo pipefail
    work=$(mktemp -d)
    trap 'rm -rf -- "$work"' EXIT
    url=https://get.vastdevelopmentmethod.com/api/packages/octoleo/arch
    curl --disable --fail --silent --show-error --location --proto '=https' \
        --proto-redir '=https' "$url/repository.key" -o "$work/key"
    fingerprint=$(gpg --homedir "$work" --batch --show-keys --with-colons "$work/key" |
        awk -F: '$1=="pub"{p=1} $1=="fpr" && p{print $10; p=0}')
    [[ $fingerprint == 9F70826316A330DF60F9BE137AB324B5F4FA3EC1 ]] || {
        echo 'Unexpected signing key' >&2
        exit 1
    }
    sudo pacman-key --add "$work/key"
    sudo pacman-key --lsign-key "$fingerprint"
    if ! grep -Fxq '[octoleo]' /etc/pacman.conf; then
        printf '\n[octoleo]\nSigLevel = Required\nServer = %s/$repo/$arch\n' "$url" |
            sudo tee -a /etc/pacman.conf >/dev/null
    fi
    sudo pacman -Syu octogram
    octogram doctor
)
```

## Arch Linux from GitHub

For a direct package install, start in an empty directory. The release
recipe includes the SHA-256 digest of the tested Debian 13 standalone
archive. It repackages those binaries with Arch dependencies. You can
also run `makepkg` as an ordinary user in the directory with the verified
`PKGBUILD` to rebuild the package.

```bash
(
    set -euo pipefail
    base=https://github.com/octoleo/octogram/releases/download/v0.4.0
    pkg=octogram-0.4.0-1-x86_64.pkg.tar.zst
    for file in "$pkg" PKGBUILD SHA256SUMS-arch; do
        curl -fsSLO --proto '=https' --proto-redir '=https' "$base/$file"
    done
    sha256sum "$pkg" PKGBUILD | cmp - SHA256SUMS-arch
    sudo pacman -U "./$pkg"
    octogram doctor
)
```

The package includes the user service, `octogram` and
`octogram-session-setup`. Follow [Connect Telegram](../README.md#2-connect-telegram)
or use an [encrypted package](sessions.md).

## Portable command-line AppImage

Use x86_64 Linux with glibc 2.39 or newer, a POSIX shell and FUSE support
or the extraction option below. The image bundles the binary, TDLib, C++
runtime, OpenSSL libraries and zlib. Importing sessions requires GnuPG and
GNU tar on the host. To create a session package, also install Bash,
coreutils and the OpenSSL CLI.

```bash
(
    set -euo pipefail
    base=https://github.com/octoleo/octogram/releases/download/v0.4.0
    image=OctoGram-0.4.0-x86_64.AppImage
    curl -fsSLO --proto '=https' --proto-redir '=https' "$base/$image"
    curl -fsSLO --proto '=https' --proto-redir '=https' "$base/SHA256SUMS-appimage"
    sha256sum "$image" | cmp - SHA256SUMS-appimage
    chmod +x "$image"
    "./$image" doctor
)
```

Run the CLI directly. The service uses the same private Linux state
directory as the installed binary. Use [managed mode](managed.md) for multiple accounts on one port.

```bash
./OctoGram-0.4.0-x86_64.AppImage setup
./OctoGram-0.4.0-x86_64.AppImage chats
./OctoGram-0.4.0-x86_64.AppImage serve
```

Without FUSE, insert `--appimage-extract-and-run` before the subcommand,
for example `./OctoGram-0.4.0-x86_64.AppImage --appimage-extract-and-run doctor`.
This runs the AppImage without a mount. Named encrypted profiles still
require host FUSE and gocryptfs.
