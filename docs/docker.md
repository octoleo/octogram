# Run OctoGram with Docker

The Linux amd64 image contains OctoGram, TDLib, GnuPG, GNU tar and their runtime dependencies from Debian 13 Trixie. It runs as UID and GID 10001 without a shell or package manager. Use Docker Engine with the Compose plugin. Use [managed accounts](managed.md#start-with-docker-compose) to serve several accounts in one container on one port. The single-account setup below remains the default.

## Install and sign in

Use the [Compose file](https://github.com/octoleo/octogram/blob/v0.5.0/compose.yaml) from this release. If you already have a checkout, run the commands from its root and skip the first block. Otherwise, start in a new directory.

```bash
mkdir -m 700 octogram && cd octogram
base=https://raw.githubusercontent.com/octoleo/octogram/v0.5.0
curl -fsSLO "$base/compose.yaml"
curl -fsSLO "$base/compose.import.yaml"
curl -fsSLO "$base/.env.example"
```

Compose pins `ghcr.io/octoleo/octogram:0.5.0`. [Docker Hub](https://hub.docker.com/r/octoleo/octogram) publishes the same image. To select it, set `OCTOGRAM_IMAGE=octoleo/octogram:0.5.0` in your project's `.env`. Both registries publish `0.5.0`, `v0.5.0` and `latest`. You can also [load the GitHub release archive](#load-the-github-release-archive).

```bash
docker compose pull
docker compose run --rm octogram doctor
```

Choose storage before your first sign-in. Compose defaults to the project’s named volume. To use a [host directory](#named-volume-or-host-directory), set it up first. If you already have a [session package](#start-from-an-encrypted-session-package), skip interactive setup.

For interactive setup, have your [Telegram API ID and hash](https://my.telegram.org/apps) ready. Enter your credentials, phone number, login code and any two-step verification password when prompted. Hidden input stays blank.

```bash
docker compose run --rm octogram setup
docker compose run --rm octogram chats
docker compose up -d --wait
curl -fsS "http://$(docker compose port octogram 8787)/healthz"
```

A healthy service returns `{"status":"ready"}`. Setup saves the credentials and generates the database key once. Removing the one-off container leaves the mounted data intact.

## Named volume or host directory

The default named volume is `octogram-data`, scoped to your Compose project. Run the following to identify the actual volume or host directory for a running service.

```bash
docker inspect "$(docker compose ps -q octogram)" --format \
    '{{range .Mounts}}{{if eq .Destination "/var/lib/octogram"}}{{.Type}} {{.Name}} {{.Source}} -> {{.Destination}}{{end}}{{end}}'
```

For direct host access, configure an **absolute path** on the Docker host. These commands prepare a new directory for standard rootful Linux Docker. Rootless Docker and user namespace remapping require the corresponding host-mapped UID and GID. Keep the directory and backups on encrypted storage.

```bash
sudo install -d -m 0700 -o 10001 -g 10001 /srv/octogram/data
export OCTOGRAM_DATA_DIR=/srv/octogram/data
```

Save `OCTOGRAM_DATA_DIR=/srv/octogram/data` in the project’s private `.env` for subsequent shells. The directory maps to `/var/lib/octogram`. Keep this setting consistent. Switching between a named volume and a bind mount starts with the contents of the newly selected location. To move data, stop the service and [back up and restore](#back-up-and-upgrade) first.

With the default `OCTOGRAM_STATE_DIR=/var/lib/octogram/state`, preserve the **entire parent mount**. For the bind example, the paths below are relative to `/srv/octogram/data/`.

For managed mode, preserve every directory under `state/managed/`. Each account has [its own copy of the following data](managed.md#persistent-data-and-trust-boundary) under `state/managed/NAME/state/` or `state/managed/NAME/state/session/` after import.

For single imported accounts, replace `state/` in this table with `state/session/`. Its `.octogram-imported` file marks the completed import. Leave `OCTOGRAM_STATE_DIR` unchanged. OctoGram automatically locates the active account.

| Relative path | Contents |
| --- | --- |
| `state/credentials.json`, `state/account` | Saved credentials and database key, verified Telegram account ID |
| `state/db/` | Telegram session, TDLib databases, thumbnail and preview cache |
| `state/files/` | Downloaded Telegram media |
| `state/access.sqlite3` | Token digests, OIDC grants, permissions and revocations |
| `state/webhooks.json` | Webhook subscriptions and receiver secrets |
| `state/webhooks.sqlite3` | Delivery queue, pending retries and statistics |
| `state/upload-*` | Temporary uploads, normally cleaned up automatically |

Keep private metadata, SQLite side files and any import records with the data. A real Telegram logout clears the affected account data. A normal container stop preserves it. Compose uses a read-only root filesystem and an ephemeral `/tmp`. The application binary and runtime libraries are replaced with the image. Supply external credentials such as OIDC and bot settings separately at each start.

## Start from an encrypted session package

[Prepare a session package](sessions.md#prepare-the-package) on a trusted Linux machine. Use a new private output directory. This setup needs only your own Telegram login. With the APT or Arch package installed, run the following command.

```bash
octogram-session-setup octogram "$HOME/octogram-session"
```

Keep the resulting `session.key` separate from `session.tar.gpg` in storage. The package initializes one fresh volume. Avoid running copies of the same Telegram authorization concurrently. Telegram can invalidate the session.

On the Docker host, prepare a temporary read-only mount for the first boot. The example assumes the key is in `$HOME/octogram-session`. The private copy gives the container user access without making the original key readable by other users.

```bash
export OCTOGRAM_SESSION_DIR="$(mktemp -d)"
sudo chown 10001:10001 "$OCTOGRAM_SESSION_DIR"
sudo install -o 10001 -g 10001 -m 0600 "$HOME/octogram-session/session.key" "$OCTOGRAM_SESSION_DIR/session.key"
```

Choose **one** of the following sources in the same Bash shell.

**Local archive**

```bash
unset OCTOGRAM_SESSION_URL
sudo install -o 10001 -g 10001 -m 0600 "$HOME/octogram-session/session.tar.gpg" "$OCTOGRAM_SESSION_DIR/session.tar.gpg"
export OCTOGRAM_SESSION_FILE=/run/octogram/session.tar.gpg
```

**Direct HTTPS download**

```bash
unset OCTOGRAM_SESSION_FILE
read -rsp 'Direct HTTPS URL of the encrypted archive: ' OCTOGRAM_SESSION_URL
printf '\n'
export OCTOGRAM_SESSION_URL
```

The URL must return the encrypted file directly. A private link can be visible in the initial container's environment. Avoid displaying resolved Compose output. Protect Docker access.

Start with the import override. After it reports healthy, run the ordinary Compose configuration to remove the import mount and environment. The second container uses the same data without the key, archive or URL. The override disables automatic restarts during import, so a failed import can be corrected before retrying.

```bash
docker compose -f compose.yaml -f compose.import.yaml up -d --wait &&
    docker compose up -d --wait &&
    docker compose exec -T octogram octogram healthcheck
```

After success, remove only the temporary copies. Preserve your originals privately.

```bash
sudo rm -f -- "${OCTOGRAM_SESSION_DIR:?}/session.key" "$OCTOGRAM_SESSION_DIR/session.tar.gpg"
sudo rmdir -- "$OCTOGRAM_SESSION_DIR"
unset OCTOGRAM_SESSION_DIR OCTOGRAM_SESSION_FILE OCTOGRAM_SESSION_URL OCTOGRAM_SESSION_PROFILE
```

The standard package needs no profile. To select the second account from a [LiveTest](live-test.md) package, stage its key and archive under the names above and export `OCTOGRAM_SESSION_PROFILE=b` before boot. The default is `a`. Do not share a running test authorization with the release tests.

## Run two accounts on one host

For one shared listener, [use managed mode](managed.md#start-with-docker-compose). For separate containers and ports, use different project names to isolate the default named volumes. Start with `OCTOGRAM_DATA_DIR` unset in the shell and `.env`, or set a distinct host path per project. Each account uses the same image. These examples assume interactive sign-in.

```bash
docker compose -p personal run --rm octogram setup
docker compose -p work run --rm octogram setup
OCTOGRAM_PORT=8787 docker compose -p personal up -d --wait
OCTOGRAM_PORT=8788 docker compose -p work up -d --wait
docker compose -p personal exec -T octogram octogram token list
docker compose -p work exec -T octogram octogram token list
```

Use the same project name and port each time you recreate that service. For unattended deployments, store each project's port and optional data path in separate `--env-file` files. Keep container ports at 8787.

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

The defaults need no `.env` file. For overrides, copy [.env.example](https://github.com/octoleo/octogram/blob/v0.5.0/.env.example) once with `install -m 600 .env.example .env`. Edit the copy and run `docker compose up -d --wait` to apply changes. Compose also reads exported shell variables. Clear settings from unrelated installations before starting.

| Setting | Purpose |
| --- | --- |
| `OCTOGRAM_IMAGE` | Complete image reference, including the tag or digest. |
| `OCTOGRAM_MANAGED` | Set to `true` for one worker per registered account on the shared listener. |
| `OCTOGRAM_APPLICATIONS_ORIGIN` | Optional public HTTPS origin of the API, such as `https://api.example.org`. Enables [Applications](applications.md) in managed mode. |
| `OCTOGRAM_DEFAULT_ACCOUNT` | Optional managed name for unqualified `/v1/` requests. |
| `OCTOGRAM_PORT` | Host loopback port, default 8787. Change this for a second project. |
| `OCTOGRAM_DATA_DIR` | Optional absolute host path for the entire data mount. Defaults to a project-scoped named volume. |
| `OCTOGRAM_LISTEN` | Keep `0.0.0.0:8787` inside the container. A different port requires editing the target port in `compose.yaml` too. Binding to container loopback would block host access. |
| `OCTOGRAM_STATE_DIR` | Defaults to `/var/lib/octogram/state`. Keep it inside the persistent volume at `/var/lib/octogram`. |
| `OCTOGRAM_TDLIB` | Optional absolute path inside the container to a trusted library. The package supplies `/usr/lib/octogram/libtdjson.so`. |
| `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, `OCTOGRAM_DB_KEY` | Optional overrides of saved credentials. Empty optional values are ignored. |
| `OCTOGRAM_OIDC_ISSUER`, `OCTOGRAM_OIDC_AUDIENCE` | Configure both for [OIDC](oidc.md). |
| `OCTOGRAM_OIDC_CLIENT_ID` | Public device client for `docker compose run --rm octogram oidc-login`. |
| `OCTOGRAM_OIDC_ONLY` | Set to `true` to require provider-issued tokens. Defaults to `false`. |

For external credential management, start with a fresh volume. Inject all three Telegram settings from a secret manager and run `docker compose run --rm octogram login` in place of `setup`. Generate the database key once with `openssl rand -base64 32` and supply the same values for every subsequent login, chat listing and service start. Setup persists the values. Environment variables can appear in container inspection and rendered Compose configuration. Protect Docker access and never share those outputs.

Compose publishes the API only on host loopback. Other containers on its network can still reach the service. Use a [TLS reverse proxy](operations.md#http-boundary) for remote clients. The container runs as UID and GID 10001 with a read-only root filesystem, private temporary storage and no Linux capabilities.

The Compose service defaults to the unnamed account directory. For [named encrypted accounts](operations.md#named-encrypted-accounts), run OctoGram on a host with FUSE and gocryptfs.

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

Use an encrypted storage location outside the checkout. The following backup covers the complete data mount and compresses it on the host. Back up any externally managed credentials separately.

```bash
(
    set -euo pipefail
    umask 077
    read -rp 'Private backup directory: ' destination
    test -d "$destination"
    archive=$(mktemp "$destination/octogram-XXXXXXXX.tar.gz")
    docker compose stop octogram
    docker compose run --rm -T --entrypoint /usr/bin/tar octogram -C /var/lib/octogram -cf - . |
        gzip > "$archive"
    tar -tzf "$archive" >/dev/null
    printf 'Saved %s\n' "$archive"
)
```

Set `OCTOGRAM_IMAGE` in `.env` to the desired tag or use `ghcr.io/octoleo/octogram:latest` to follow stable releases. Keep the same project name, data mount and internal state path. Check the resolved image before pulling. A restart invalidates temporary signed media links.

To enable [Applications](applications.md) on a 0.4.0 Compose installation,
also update the Compose file to 0.5.0 or add `- OCTOGRAM_APPLICATIONS_ORIGIN`
to the service's environment list. The older file does not forward that setting.
Existing single-account and managed deployments can leave pairing disabled.

```bash
docker compose config --images
docker compose pull
docker compose up -d --wait
docker compose exec -T octogram octogram --version
```

For a managed installation, check `docker compose exec -T octogram octogram account list`.
For a single account use `docker compose exec -T octogram octogram token list`.

Never use `docker compose down --volumes` on a session you want to keep. To recover, stop the old service and restore a trusted backup into a fresh project volume. If using bind mounts, select a **new empty** host directory instead. Review restored permissions before starting.

```bash
read -rp 'Backup archive: ' archive
export COMPOSE_PROJECT_NAME="octogram-restore-$(date +%s)"
( set -o pipefail
  gzip -dc -- "$archive" | docker compose run --rm -T --entrypoint /usr/bin/tar octogram -C /var/lib/octogram -xf -
) && docker compose run --rm octogram token list
```

Keep the selected project name and data path for future commands. After checking permissions, run `docker compose up -d --wait`.

## Load the GitHub release archive

This path works without registry access. The [v0.5.0 release](https://github.com/octoleo/octogram/releases/tag/v0.5.0) includes the Docker image and its checksum manifest. The archive loads all three local tags, including `latest`.

```bash
(
    set -eu
    base=https://github.com/octoleo/octogram/releases/download/v0.5.0
    archive=octogram_0.5.0_linux_amd64.docker.tar.gz
    mkdir -p dist
    cd dist
    curl -fsSLO "$base/$archive"
    curl -fsSLO "$base/SHA256SUMS-docker"
    sha256sum --check SHA256SUMS-docker
    docker load --input "$archive"
)
docker run --rm --pull never ghcr.io/octoleo/octogram:0.5.0 --version
```

Keep the default pinned tag. Skip `docker compose pull` and continue with `doctor` and `setup` above. You can also transfer the two verified files to another host before loading them. Telegram still requires network connectivity.

## Registry access

To check anonymous pull access without changing saved Docker credentials, run the following on the Docker host.

```bash
(
    config=$(mktemp -d) || exit 1
    trap 'rm -rf -- "$config"' EXIT
    docker --config "$config" pull octoleo/octogram:0.5.0
    docker --config "$config" pull ghcr.io/octoleo/octogram:0.5.0
)
```

Both images are public. If one registry is unavailable, change `OCTOGRAM_IMAGE` to the other registry's versioned tag and keep the same data mount.

## Build locally from release files

From a checkout of this release, use Docker BuildKit and the Debian 13 package. The [Dockerfile](https://github.com/octoleo/octogram/blob/v0.5.0/Dockerfile) checks the package checksum, name, architecture and version before installing it. Building requires access to the Debian image and package archives.

```bash
(
    set -eu
    base=https://github.com/octoleo/octogram/releases/download/v0.5.0
    mkdir -p dist
    curl -fsSL "$base/octogram_0.5.0_debian13_amd64.deb" -o dist/octogram_0.5.0_debian13_amd64.deb
    curl -fsSL "$base/SHA256SUMS-debian13" -o dist/SHA256SUMS-debian13
    docker build --platform linux/amd64 --build-arg VERSION=0.5.0 -t octogram:0.5.0 .
)
export OCTOGRAM_IMAGE=octogram:0.5.0
docker compose run --rm --pull never octogram doctor
```

Keep the image override in `.env` to reuse the local build across shells. Continue with the same setup commands and skip the registry pull.

## Optional subscriptions and bot publishing

The image supports per-chat and account-wide subscriptions. Prepare a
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
