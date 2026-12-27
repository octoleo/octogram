# OctoGram

Give a PHP script or JavaScript service read-only access to one Telegram feed, or authorize an application to publish to specific chats. OctoGram runs a Telegram **user account** through [TDLib](https://core.telegram.org/tdlib) and exposes a Rust/Axum REST API. No bot token is required for the user account. A separate, optional bot can publish callback keyboards. This is an independent client that uses the Telegram API.

[Install with APT](docs/apt.md) · [Docker Compose](docs/docker.md) · [Multiple accounts](docs/managed.md) · [Applications](docs/applications.md) · [Portable sessions](docs/sessions.md) · [Arch and AppImage](docs/linux.md) · [API reference](docs/api.md) · [Media playback](docs/media.md) · [Permissions](docs/permissions.md) · [Webhooks](docs/webhooks.md) · [Publishing](docs/publishing.md) · [OpenID Connect](docs/oidc.md) · [PHP and Node.js examples](examples/README.md)

## 1. Install

**Ubuntu 24.04, Ubuntu 26.04 or Debian 13, amd64.** Use the OctoLeo VDM feed. If you already receive OctoVault or JoomChecker from this feed, run the following commands. Otherwise [add the signing key and repository once](docs/apt.md#add-the-repository-once).

Keep a single OctoLeo entry in `/etc/apt/sources.list.d/`. To avoid requests
for the `i386` index, check its format and keep the suite and keyring unchanged.

- In a `.sources` file, add `Architectures: amd64` above `Signed-By:` if missing.
- In `gitea.list`, put `arch=amd64` before `signed-by=` inside the brackets on the OctoLeo line.

```bash
sudo apt update
sudo apt install octogram
octogram doctor
```

**GitHub Releases.** Download the matching `.deb` or `.tar.gz` and its distribution-specific SHA-256 manifest from [v0.5.0](https://github.com/octoleo/octogram/releases/tag/v0.5.0). Both formats include TDLib. To install the Debian package on Noble, Resolute or Trixie, run the following from the directory containing your two downloads.

```bash
suite="$(. /etc/os-release && printf '%s%s' "$ID" "$VERSION_ID")"
sha256sum --check --ignore-missing "SHA256SUMS-$suite" &&
sudo apt install "./octogram_0.5.0_${suite}_amd64.deb"
```

For the archive, verify the matching manifest, extract into its own directory, and run `./octogram doctor` there. Keep the adjacent `lib/` folder. The systemd user unit is included in the Debian package.

**Arch Linux and AppImage, x86_64.** The [Linux download guide](docs/linux.md) includes the native `pacman` package, rebuildable `PKGBUILD` and portable command-line AppImage. All include TDLib.

**Docker and Compose, Linux amd64.** The [Docker guide](docs/docker.md) covers sign-in, configuration, persistent storage and upgrades. The [Compose file](https://github.com/octoleo/octogram/blob/v0.5.0/compose.yaml) pins `ghcr.io/octoleo/octogram:0.5.0`. Use the same image on [Docker Hub](https://hub.docker.com/r/octoleo/octogram) as `octoleo/octogram:0.5.0`. Both registries also publish `:v0.5.0` and `:latest`. The image includes TDLib. You can also [load it from GitHub Releases](docs/docker.md#load-the-github-release-archive).

```bash
docker pull octoleo/octogram:0.5.0
docker run --rm octoleo/octogram:0.5.0 doctor
```

**Cargo or a checkout.** Install [TDLib](docs/tdlib.md) separately, then run `cargo install octogram --version 0.5.0 --locked` from [crates.io](https://crates.io/crates/octogram/0.5.0) or `cargo install --git https://github.com/octoleo/octogram --tag v0.5.0 --locked` from this GitHub release. For an existing checkout use `cargo install --path . --locked`.

## 2. Connect Telegram

**Building a client for other users?** Start with [Applications](docs/applications.md).
In managed mode, register each app and its permissions with `octogram application`,
then enable pairing on your server. Your client presents the QR code or phone
login and handles any extra Telegram prompts. Each installation proves possession
of its own key and rotates credentials for the existing REST API. The Telegram
session stays on the server. The setup below is for an operator signing in locally.

For encrypted profiles, follow [named account setup](docs/operations.md#named-encrypted-accounts) and use the same `--account` on every command. The default setup below requires a protected volume.

**Already have a session package?** Start the server directly on a fresh installation. Supply the two paths once. After the first successful start, use `octogram serve` on the same state directory.

```bash
octogram serve --session-file "$HOME/octogram-session/session.tar.gpg" \
    --session-key-file "$HOME/octogram-session/session.key"
```

See [session setup](docs/sessions.md) for package creation, direct HTTPS downloads, systemd and existing LiveTest packages. The [Compose import example](docs/docker.md#start-from-an-encrypted-session-package) also supports a host data directory. For a new interactive sign-in, follow the steps below.

Run all OctoGram commands as the **same ordinary Linux user**. Obtain your own API ID and hash under [Telegram API development tools](https://my.telegram.org/apps). You need an existing Telegram account.

```bash
octogram setup
octogram chats
```

Setup prompts for your API ID and hash, generates a database key, then asks for your phone number with country code, the Telegram login code and any required second factor. Hidden input stays blank as you type. OctoGram reuses the session on later starts. Never send login codes, the hash or session files to a consumer.

Find the chat you want in the JSON list. Use its **signed numeric ID** including any leading minus sign. For a longer list, run `octogram chats --limit 500`. Each invocation covers the main and archived lists. Telegram allows one running OctoGram process to own this session directory at a time. Stop the service before running `chats`, `login` or `setup`. The token commands work while it runs.

## 3. Start the API

On an APT or pacman installation, run the following as the same user.

```bash
systemctl --user daemon-reload
systemctl --user enable --now octogram.service
curl -fsS http://127.0.0.1:8787/healthz
```

A healthy service returns `{"status":"ready"}`. To run it in the foreground instead, use `octogram serve` and keep that terminal open. The default address is loopback only. See [operation and security](docs/operations.md) for systemd, remote HTTPS, state protection and troubleshooting.

## 4. Read one chat

This Bash example issues a one-hour token for one chat. It can read messages and download attachments. It cannot list other chats or post anything.

```bash
read -rp 'Chat ID from octogram chats: ' chat
token=$(octogram token create --name first-feed --chat "$chat" \
  --scope messages:read,media:read --expires 1h)
printf 'Authorization: Bearer %s\n' "$token" | \
  curl --fail-with-body --silent --show-error --header @- \
  "http://127.0.0.1:8787/v1/chats/$chat/messages?limit=10"
unset token
```

Use the returned `next_before` as `before` to fetch the next page. To restrict the result to audio files, add `&kind=audio`. For working integrations, see the [PHP and JavaScript clients](examples/README.md).

Run `octogram token list` to see grant IDs and `octogram token revoke 1` to revoke grant 1. Each secret is printed only at creation. Store long-lived tokens in a server-side secret store.

**Use an identity provider.** Follow the [OIDC setup](docs/oidc.md) to use signed OAuth access tokens, CLI device login and per-subject chat grants. Set `OCTOGRAM_OIDC_ONLY=true` on the service to reject all local tokens. Both modes require explicit permissions. Local tokens work without configuring a provider.

## Serve multiple accounts

Use one listener with a separate TDLib worker for each Telegram user. You can
register or restart one account while the others keep serving requests.

```bash
octogram account add work
octogram account add personal
octogram serve --managed
```

Use `octogram --managed-account work token create` with your grant options
and call `/v1/accounts/work/chats`. See [managed accounts](docs/managed.md)
for session import, Docker, systemd, default routing and recovery. For
independent listeners with gocryptfs, see [encrypted profiles](docs/operations.md#named-encrypted-accounts).

## Choose the integration

- **Read only.** Use `--chat` once or repeat it. Grant `messages:read` for history and individual posts. Add `media:read` only when the consumer needs the files.
- **Account-wide access.** Explicit `--all-chats` includes future cloud chats. Permissions still apply independently. `--all-scopes` includes destructive REST operations. The TDLib bridge requires a separate explicit grant. See the [grant examples and limits](docs/permissions.md).
- **Build a scoped client.** Use [Applications](docs/applications.md) for user sign-in and per-device access to selected chats and actions.
- **Build a trusted backend.** Discover available TDLib methods with `octogram capabilities`, then use the [account-wide bridge](docs/bridge.md) and [account update subscriptions](docs/webhooks.md#account-wide-subscriptions).
- **Receive changes.** Use a live SSE stream or [configure webhook receivers](docs/webhooks.md) for signed delivery with persistent retries. Receivers can get message IDs, normalized messages or filtered account updates.
- **Publish.** Use [typed messages, buttons, file uploads and albums](docs/publishing.md) or grant separate bot access for callback actions.

## What the API covers

- Read cloud conversations, groups and channels. Search, paginate, inspect sender profiles when available and download permitted media.
- Use `media.download_url`, `media.stream_url` and `media.thumbnail_url` to retrieve available files, play audio or video with byte-range seeking and display previews. A backend with `media:read` and `media:sign` can [issue temporary browser links](docs/media.md) without exposing its API token.
- Send text and files, reply in a chat or forum topic, edit text and delete messages. Rename chats, change descriptions and manage bans within Telegram's own permissions.
- Subscribe to chat-specific change events. Use the [permission matrix](docs/permissions.md) to authorize each action separately.
- Review the [OpenAPI definition](docs/openapi.yaml) and [channel display requirements](docs/channel-display.md) before building a user interface.

OctoGram deliberately exposes a defined set of operations. Existing device-only Secret Chats are unavailable. Protected content is redacted. Bot creation and bot-token rotation stay with [BotFather](https://t.me/BotFather). An OctoGram bearer token only grants access to this API.

## Development

The local integration tests use a C compiler, Bash, jq, curl, Debian packaging tools, PHP 8.1+ with cURL, Node.js 20.11+, util-linux, OpenSSL and GnuPG. They run without Telegram or identity-provider credentials.

```bash
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
bash tests/cli.sh
bash tests/session.sh
bash tests/managed.sh
node tests/applications.mjs
bash tests/live-workspace.sh
bash tests/storage.sh
bash tests/apt.sh
bash tests/arch-registry.sh
bash tests/github.sh
```

The CLI test uses a local TDLib fixture. The [native smoke test](docs/tdlib.md) opens the real JSON library without Telegram credentials. See [release instructions](docs/releases.md) for GitHub, VDM packages, GHCR, Docker Hub and crates.io.

[Workspace tests](docs/live-test.md) accept an extracted OctoGram binary. Run the CLI and HTTP checks locally or in CI. LiveTest adds two real Telegram users and a signed webhook receiver on the same worker.

OctoGram is licensed under [Apache-2.0](LICENSE). Bundled TDLib uses the [Boost Software License 1.0](https://github.com/tdlib/td/blob/master/LICENSE_1_0.txt).
