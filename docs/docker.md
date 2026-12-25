# Run OctoGram with Docker

The Linux amd64 image includes the OctoGram CLI, HTTP service and TDLib from the Ubuntu 24.04 package. Use Docker Engine with the Compose plugin. Each Telegram account needs its own Compose project and volume.

**Upgrading from 0.2.x?** [Record your grants](#back-up-and-upgrade) before starting the new image. OctoGram 0.3.0 disables grants that lack a verified Telegram account ID.

## Install and sign in

Use the [Compose file](https://github.com/octoleo/octogram/blob/v0.3.0/compose.yaml) from this release. If you already have a checkout, run the commands from its root and skip the first block. Otherwise, start in a new directory.

```bash
mkdir -m 700 octogram && cd octogram
base=https://raw.githubusercontent.com/octoleo/octogram/v0.3.0
curl -fsSLO "$base/compose.yaml"
curl -fsSLO "$base/.env.example"
```

Compose defaults to `ghcr.io/octoleo/octogram:0.3.0`. The equivalent release tag is `ghcr.io/octoleo/octogram:v0.3.0`. To follow new stable releases, set `OCTOGRAM_IMAGE=ghcr.io/octoleo/octogram:latest` in `.env` and explicitly pull when ready to upgrade.

```bash
docker compose pull
```

If the registry denies access, [load the GitHub release archive](#load-the-github-release-archive) or [sign in to GHCR](#registry-access) before continuing.

Have your [Telegram API ID and hash](https://my.telegram.org/apps) ready. Run setup in an interactive terminal. Enter the credentials, phone number, login code and any two-step verification password when prompted. Hidden input stays blank.

```bash
docker compose run --rm octogram doctor
docker compose run --rm octogram setup
docker compose run --rm octogram chats
docker compose up -d --wait
curl -fsS "http://$(docker compose port octogram 8787)/healthz"
```

A healthy service returns `{"status":"ready"}`. Setup saves the account credentials and generates the database key once. Removing the one-off container leaves the named volume intact. Keep using the same directory or Compose project name.

## Read a chat

Choose a signed numeric ID from `chats`, including any leading minus sign. The following Bash commands create a one-hour grant for a single chat and fetch its five most recent messages.

```bash
read -rp 'Chat ID: ' chat
token=$(docker compose exec -T octogram octogram token create \
    --name feed --chat "$chat" --scope messages:read,media:read --expires 1h)
printf 'Authorization: Bearer %s\n' "$token" |
    curl --disable -fsS --header @- \
    "http://$(docker compose port octogram 8787)/v1/chats/$chat/messages?limit=5"
unset token
```

Add `media:sign` only for a backend issuing [temporary browser links](media.md). Keep bearer credentials out of browser code. List and revoke [grants](permissions.md) without restarting the service.

```bash
docker compose exec -T octogram octogram token list
read -rp 'Grant ID to revoke: ' grant
docker compose exec -T octogram octogram token revoke "$grant"
```

## Configuration and state

The defaults need no `.env` file. For overrides, copy [.env.example](https://github.com/octoleo/octogram/blob/v0.3.0/.env.example) once with `install -m 600 .env.example .env`. Edit the copy and run `docker compose up -d --wait` to apply changes. Compose also reads exported shell variables. Clear settings from unrelated installations before starting.

| Setting | Purpose |
| --- | --- |
| `OCTOGRAM_IMAGE` | Complete image reference, including the tag or digest. |
| `OCTOGRAM_PORT` | Host loopback port, default 8787. Change this for a second project. |
| `OCTOGRAM_LISTEN` | Keep `0.0.0.0:8787` inside the container. A different port requires editing the target port in `compose.yaml` too. Binding to container loopback would block host access. |
| `OCTOGRAM_STATE_DIR` | Defaults to `/var/lib/octogram/state`. Keep it inside the persistent volume at `/var/lib/octogram`. |
| `OCTOGRAM_TDLIB` | Optional absolute path inside the container to a trusted library. The package supplies `/usr/lib/octogram/libtdjson.so`. |
| `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, `OCTOGRAM_DB_KEY` | Optional overrides of saved credentials. Empty optional values are ignored. |
| `OCTOGRAM_OIDC_ISSUER`, `OCTOGRAM_OIDC_AUDIENCE` | Configure both for [OIDC](oidc.md). |
| `OCTOGRAM_OIDC_CLIENT_ID` | Public device client for `docker compose run --rm octogram oidc-login`. |
| `OCTOGRAM_OIDC_ONLY` | Set to `true` to require provider-issued tokens. Defaults to `false`. |

For external credential management, start with a fresh volume. Inject all three Telegram settings from a secret manager and run `docker compose run --rm octogram login` in place of `setup`. Generate the database key once with `openssl rand -base64 32` and supply the same values for every subsequent login, chat listing and service start. Setup persists the values. Environment variables can appear in container inspection and rendered Compose configuration. Protect Docker access and never share those outputs.

Compose publishes the API only on host loopback. Other containers on its network can still reach the service. Use a [TLS reverse proxy](operations.md#http-boundary) for remote clients. The container runs as UID and GID 10001 with a read-only root filesystem, private temporary storage and no Linux capabilities.

Docker initializes the `octogram-data` volume with a private state directory (0700). It can contain the session, database key, grant metadata, plaintext media, webhook credentials and queued payloads. Keep the volume on encrypted host storage. The supplied Compose service uses the unnamed account directory. For [named encrypted accounts](operations.md#named-encrypted-accounts), run OctoGram on a host with FUSE and gocryptfs.

## Logs, login and chat discovery

```bash
docker compose ps
docker compose logs --tail 100 -f octogram
```

Only one TDLib process can own the account at a time. Stop the service before running `setup`, `login` or `chats`. Skip the login command if you only need chat IDs.

```bash
docker compose stop octogram
docker compose run --rm octogram login
docker compose run --rm octogram chats --limit 500
docker compose up -d --wait
```

## Back up and upgrade

Before stopping a 0.2.x service, run `docker compose exec -T octogram octogram token list` with the old container. Privately record the required chats, scopes, expiry times, OIDC issuers and subjects. The first time 0.3.0 opens the grant database for a verified account, it disables all grants without an `account_id`. Plan for clients to reconnect with replacement grants.

Store the archive on encrypted storage outside the checkout. This example compresses the volume without encrypting it. Back up any externally managed credentials separately.

```bash
(
    set -eu
    umask 077
    read -rp 'Private backup directory: ' destination
    test -d "$destination"
    archive=$(mktemp "$destination/octogram-XXXXXXXX.tar.gz")
    docker compose stop octogram
    docker compose run --rm -T --entrypoint tar octogram -C /var/lib/octogram -czf - . > "$archive"
    tar -tzf "$archive" >/dev/null
    printf 'Saved %s\n' "$archive"
)
```

For this upgrade, set `OCTOGRAM_IMAGE=ghcr.io/octoleo/octogram:0.3.0` in `.env`. Keep the same project name and volume. If you use bot publishing or a trusted proxy, bring the `OCTOGRAM_BOT_TOKEN` and `OCTOGRAM_TRUSTED_PROXY` environment entries you need into your existing Compose file from the [0.3.0 example](https://github.com/octoleo/octogram/blob/v0.3.0/compose.yaml).

Check the resolved image before pulling it. To resume after a backup alone, leave the image unchanged and skip the pull. Restarting invalidates existing signed media links.

```bash
docker compose config --images
docker compose pull
docker compose up -d --wait
docker compose exec -T octogram octogram --version
docker compose exec -T octogram octogram token list
```

Reissue the required [local grants](#read-a-chat) and [OIDC policies](oidc.md#authorize-a-read-only-feed) for the verified account. Run the CLI inside the service with `docker compose exec -T octogram octogram token create` or `docker compose exec -T octogram octogram token grant-oidc` and the appropriate policy options. Replace local bearer tokens in each consumer and verify a permitted request.

Never use `docker compose down --volumes` on a session you want to keep. For recovery, stop the old service and restore a trusted archive into a fresh project volume. Review the recovered grants and revoke any stale permissions before starting the restored service. Keep the original session stopped.

```bash
read -rp 'Backup archive: ' archive
export COMPOSE_PROJECT_NAME="octogram-restore-$(date +%s)"
docker compose run --rm -T --entrypoint tar octogram -C /var/lib/octogram -xzf - < "$archive"
docker compose run --rm octogram token list
```

Keep that project name for future commands. Once you have checked the grants, run `docker compose up -d --wait`.

## Load the GitHub release archive

This path works without registry access. The [v0.3.0 release](https://github.com/octoleo/octogram/releases/tag/v0.3.0) includes the Docker image and its checksum manifest. The archive loads all three local tags, including `latest`.

```bash
(
    set -eu
    base=https://github.com/octoleo/octogram/releases/download/v0.3.0
    archive=octogram_0.3.0_linux_amd64.docker.tar.gz
    mkdir -p dist
    cd dist
    curl -fsSLO "$base/$archive"
    curl -fsSLO "$base/SHA256SUMS-docker"
    sha256sum --check SHA256SUMS-docker
    docker load --input "$archive"
)
docker run --rm --pull never ghcr.io/octoleo/octogram:0.3.0 --version
```

Keep the default pinned tag. Skip `docker compose pull` and continue with `doctor` and `setup` above. You can also transfer the two verified files to another host before loading them. Telegram still requires network connectivity.

## Registry access

To check anonymous pull access without changing saved Docker credentials, run the following on the Docker host.

```bash
(
    config=$(mktemp -d) || exit 1
    trap 'rm -rf -- "$config"' EXIT
    docker --config "$config" pull ghcr.io/octoleo/octogram:0.3.0
)
```

GitHub defaults new container packages to private visibility. A package administrator can [change package visibility](https://docs.github.com/en/packages/learn-github-packages/configuring-a-packages-access-control-and-visibility). For a private package, you need read access and a [classic personal access token](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry) with `read:packages`. Authorize it for organization SSO if required.

```bash
read -rp 'GitHub username: ' username
read -rsp 'GitHub package token: ' gh_token
printf '\n'
printf '%s' "$gh_token" | docker login ghcr.io --username "$username" --password-stdin
unset gh_token
docker compose pull
```

## Build locally from release files

From a checkout of this release, use Docker BuildKit and the Noble package. The [Dockerfile](https://github.com/octoleo/octogram/blob/v0.3.0/Dockerfile) checks the package checksum, name, architecture and version before installing it. Building requires access to the Ubuntu image and package archives.

```bash
(
    set -eu
    base=https://github.com/octoleo/octogram/releases/download/v0.3.0
    mkdir -p dist
    curl -fsSL "$base/octogram_0.3.0_ubuntu24.04_amd64.deb" -o dist/octogram_0.3.0_ubuntu24.04_amd64.deb
    curl -fsSL "$base/SHA256SUMS-ubuntu24.04" -o dist/SHA256SUMS-ubuntu24.04
    docker build --platform linux/amd64 --build-arg VERSION=0.3.0 -t octogram:0.3.0 .
)
export OCTOGRAM_IMAGE=octogram:0.3.0
docker compose run --rm --pull never octogram doctor
```

Keep the image override in `.env` to reuse the local build across shells. Continue with the same setup commands and skip the registry pull.

## Optional subscriptions and bot publishing

The 0.3.0 image supports per-chat and account-wide subscriptions. Prepare a
private JSON array using the [webhook configuration format](webhooks.md).
The following commands replace all subscriptions in the project volume
and restart the service to apply the new configuration.

```bash
read -rp 'Path to the private webhook configuration: ' config
docker compose run --rm -T --no-deps octogram webhook configure < "$config" &&
  docker compose restart octogram
docker compose run --rm -T --no-deps octogram webhook list
docker compose run --rm -T --no-deps octogram webhook status
```

For [bot publishing](publishing.md#publish-callback-buttons-as-a-bot), supply
`OCTOGRAM_BOT_TOKEN` separately and grant the required bot permissions.
The service still needs its Telegram user session. Only set
`OCTOGRAM_TRUSTED_PROXY` for a [trusted last hop](permissions.md#request-limits)
that overwrites `X-Real-IP`.
Changing the environment requires recreating the service with
`docker compose up -d --wait`. Protect access to the Docker daemon and avoid
printing resolved Compose configuration when credentials are present.
