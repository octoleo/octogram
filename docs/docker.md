# Run OctoGram with Docker

The Linux amd64 image includes the OctoGram CLI, HTTP service and TDLib from the Ubuntu 24.04 package. Use Docker Engine with the Compose plugin. Each Telegram account needs its own Compose project and volume.

## Install and sign in

Use the [Compose file](https://github.com/octoleo/octogram/blob/v0.2.1/compose.yaml) from this release. If you already have a checkout, run the commands from its root and skip the first block. Otherwise, start in a new directory.

```bash
mkdir -m 700 octogram && cd octogram
base=https://raw.githubusercontent.com/octoleo/octogram/v0.2.1
curl -fsSLO "$base/compose.yaml"
curl -fsSLO "$base/.env.example"
```

Compose defaults to `ghcr.io/octoleo/octogram:0.2.1`. The equivalent release tag is `ghcr.io/octoleo/octogram:v0.2.1`. To follow new stable releases, set `OCTOGRAM_IMAGE=ghcr.io/octoleo/octogram:latest` in `.env` and explicitly pull when ready to upgrade.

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

The defaults need no `.env` file. For overrides, copy [.env.example](https://github.com/octoleo/octogram/blob/v0.2.1/.env.example) once with `install -m 600 .env.example .env`. Edit the copy and run `docker compose up -d --wait` to apply changes. Compose also reads exported shell variables. Clear settings from unrelated installations before starting.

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

Compose publishes the API only on host loopback. Other containers on its network can still reach the service. Use a [TLS reverse proxy](operations.md#http-boundary) for remote clients. The container runs as UID and GID 10001 with a read-only root filesystem, private temporary storage and no Linux capabilities. Docker initializes the `octogram-data` volume from the image with a private state directory (0700). Keep the volume private. It can contain the account session, its database key, grant metadata and plaintext media.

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

For an upgrade, set `OCTOGRAM_IMAGE` to the desired tag in `.env`, then run the following. To resume after a backup alone, skip the pull. Restarting invalidates existing signed media links.

```bash
docker compose pull
docker compose up -d --wait
docker compose exec -T octogram octogram --version
```

Never use `docker compose down --volumes` on a session you want to keep. For recovery, stop the old service and restore a trusted archive into a fresh project volume. Review the recovered grants and revoke any stale permissions before starting the restored service. Keep the original session stopped.

```bash
read -rp 'Backup archive: ' archive
export COMPOSE_PROJECT_NAME="octogram-restore-$(date +%s)"
docker compose run --rm -T --entrypoint tar octogram -C /var/lib/octogram -xzf - < "$archive"
docker compose run --rm octogram token list
```

Keep that project name for future commands. Once you have checked the grants, run `docker compose up -d --wait`.

## Load the GitHub release archive

This path works without registry access. The [v0.2.1 release](https://github.com/octoleo/octogram/releases/tag/v0.2.1) includes the Docker image and its checksum manifest. The archive loads all three local tags, including `latest`.

```bash
(
    set -eu
    base=https://github.com/octoleo/octogram/releases/download/v0.2.1
    archive=octogram_0.2.1_linux_amd64.docker.tar.gz
    mkdir -p dist
    cd dist
    curl -fsSLO "$base/$archive"
    curl -fsSLO "$base/SHA256SUMS-docker"
    sha256sum --check SHA256SUMS-docker
    docker load --input "$archive"
)
docker run --rm --pull never ghcr.io/octoleo/octogram:0.2.1 --version
```

Keep the default pinned tag. Skip `docker compose pull` and continue with `doctor` and `setup` above. You can also transfer the two verified files to another host before loading them. Telegram still requires network connectivity.

## Registry access

To check anonymous pull access without changing saved Docker credentials, run the following on the Docker host.

```bash
(
    config=$(mktemp -d) || exit 1
    trap 'rm -rf -- "$config"' EXIT
    docker --config "$config" pull ghcr.io/octoleo/octogram:0.2.1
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

From a checkout of this release, use Docker BuildKit and the Noble package. The [Dockerfile](https://github.com/octoleo/octogram/blob/v0.2.1/Dockerfile) checks the package checksum, name, architecture and version before installing it. Building requires access to the Ubuntu image and package archives.

```bash
(
    set -eu
    base=https://github.com/octoleo/octogram/releases/download/v0.2.1
    mkdir -p dist
    curl -fsSL "$base/octogram_0.2.1_ubuntu24.04_amd64.deb" -o dist/octogram_0.2.1_ubuntu24.04_amd64.deb
    curl -fsSL "$base/SHA256SUMS-ubuntu24.04" -o dist/SHA256SUMS-ubuntu24.04
    docker build --platform linux/amd64 --build-arg VERSION=0.2.1 -t octogram:0.2.1 .
)
export OCTOGRAM_IMAGE=octogram:0.2.1
docker compose run --rm --pull never octogram doctor
```

Keep the image override in `.env` to reuse the local build across shells. Continue with the same setup commands and skip the registry pull.

## Optional subscriptions and bot publishing

These features require an image built from the updated source. The pinned
0.2.1 image predates them. Use [the webhook configuration format](webhooks.md)
to prepare your private JSON array, then replace the configuration in the
existing volume. A restart applies the saved configuration.

```bash
read -rp 'Path to the private webhook configuration: ' config
docker compose run --rm -T --no-deps octogram webhook configure < "$config" &&
  docker compose restart octogram
docker compose run --rm -T --no-deps octogram webhook list
docker compose run --rm -T --no-deps octogram webhook status
```

Compose forwards optional `OCTOGRAM_BOT_TOKEN` and `OCTOGRAM_TRUSTED_PROXY`
from the environment. See [operations](operations.md) before enabling either.
Changing the environment requires recreating the service with
`docker compose up -d`. Protect access to the Docker daemon and avoid
printing resolved Compose configuration when credentials are present.
