# Serve multiple Telegram accounts

One OctoGram service listens on one port. Each registered name runs a separate
TDLib process with its own Telegram identity, grants, media, event streams,
webhooks and retry queue. Workers have no listening ports. By default only
the local CLI can register accounts. To let users pair a device by QR code
or phone, register an [application](applications.md) locally and set
`OCTOGRAM_APPLICATIONS_ORIGIN` to the public HTTPS origin of the API.
Ordinary API tokens cannot register, restart or remove accounts.

## Start on Linux

Run all commands as the service user. Use short, case-sensitive names of
1–64 ASCII letters, digits, underscores or hyphens. These names appear in
request URLs and logs. Avoid using phone numbers or other personal data.

```bash
octogram account add work
octogram account add personal
octogram account list
octogram serve --managed
```

The first two commands prompt for separate Telegram logins. Leave the last
command running and use another terminal for administration. The default
listener is `127.0.0.1:8787`. To run the packaged systemd service, put
`OCTOGRAM_MANAGED=true` in [the service environment](operations.md#configuration)
and use `systemctl --user enable --now octogram.service` on a fresh install.
Restart a running service after changing its environment. Do not start a second
manager on the same state directory.

### Import instead of signing in

Use a separate [session package](sessions.md) for each new account. Choose
a local archive or a direct HTTPS URL. For example, register two accounts
with different sources in the same running service.

```bash
octogram account add work --session-file "$HOME/work/session.tar.gpg" \
  --session-key-file "$HOME/work/session.key"
(
  read -rsp 'Private direct HTTPS URL for personal: ' OCTOGRAM_SESSION_URL
  printf '\n'
  export OCTOGRAM_SESSION_URL
  octogram account add personal --session-key-file "$HOME/personal/session.key"
)
```

Only the registration command needs the source and key. Workers reopen the
installed data, including after an upgrade. An import cannot overwrite retained
state. The separate two-account [LiveTest](live-test.md) fixture also supports
`--session-profile a` or `b`. Regular packages need no selector.

## Start with Docker Compose

Use the [release Compose files and storage settings](docker.md#install-and-sign-in).
Save `OCTOGRAM_MANAGED=true` in the project's private `.env` for subsequent
container replacements. To use [Docker Hub](https://hub.docker.com/r/octoleo/octogram),
also set `OCTOGRAM_IMAGE=octoleo/octogram:0.5.0`. Compose defaults to GHCR.

```bash
export OCTOGRAM_MANAGED=true
docker compose run --rm octogram account add work
docker compose run --rm octogram account add personal
docker compose up -d --wait
docker compose exec -T octogram octogram account list
```

For a preauthorized login, replace the corresponding interactive `account add`
line. [Stage the key and choose the file or URL](docker.md#start-from-an-encrypted-session-package)
and run the following command in place of the single-account first boot.

```bash
docker compose -f compose.yaml -f compose.import.yaml run --rm -T octogram account add work
```

Remove the temporary import mount and inputs from your deployment after
registration. Use normal `docker compose up -d --wait` with no import override.
To run the commands below in a running container, replace the leading
`octogram` with `docker compose exec -T octogram octogram`. Omit `-T` for
interactive sign-in. To add another package, run the one-off import command
using the same project and volume.

## Grant access and make a request

Wait for `octogram account status work` to report `ready`. To discover chat IDs,
create a short-lived listing grant from a trusted terminal. Issue narrower
[permissions](permissions.md) for the application.

```bash
token=$(octogram --managed-account work token create --name discovery \
  --all-chats --scope chats:read --expires 1h)
printf 'Authorization: Bearer %s\n' "$token" |
  curl --disable -fsS --header @- http://127.0.0.1:8787/v1/accounts/work/chats
unset token
```

For every [API operation](api.md), replace the initial `/v1` with
`/v1/accounts/work` or `/v1/accounts/personal`. Use returned media URLs as
given. Temporary media links expire on that worker's restart. A token for
`work` cannot access `personal`, even for a shared chat. [OIDC](oidc.md)
issuer and audience settings apply to all workers. Grant each subject access
on each intended account. The same local selector works for `token` and
`webhook` subcommands. Restart the affected worker after webhook configuration.

By default an unqualified request such as `GET /v1/chats` returns 404 in
managed mode. To support an existing client, set `--default-account work` on
`serve --managed`, or `OCTOGRAM_DEFAULT_ACCOUNT=work`. An unknown or malformed
explicit name never uses the default. Missing accounts return 404. An enabled
worker that is starting or retrying returns 503. The manager does not replay
writes after a disconnect. Check message history before retrying a send.

## Operations and recovery

| Command | Effect |
| --- | --- |
| `octogram account list` | Print local names, pinned IDs, status and worker PIDs as JSON. |
| `octogram account status work` | Inspect one account, including while the service is stopped. |
| `octogram account restart work` | Request a new worker. Poll status until ready. |
| `octogram account remove work` | Disable routing and wait for this worker to exit. Keep its private state, grants and queue. |
| `octogram account add work` | Re-enable retained state, or sign in if no authorization remains. |

For offline chat discovery, remove the account from service, run
`octogram --managed-account work chats`, then add it back. This also works for
interactive `login` and `setup`. Removing an account does not revoke Telegram
or API access permanently. Revoke unwanted grants before re-enabling it.

`GET /healthz` checks the shared service. An empty manager is ready for setup.
With registrations present, at least one worker must be ready. Monitor
`account list` separately for partial outages. A worker starts in `starting`,
then reports `ready` after online verification. A crash or temporary failure
produces `retrying` with backoff up to 60 seconds. Other workers keep running.
`stopped` means the manager is down and `disabled` means the registration is
off. For `invalid`, check permissions and restore a matching registration and
state from a trusted backup. Never edit a Telegram ID to force a match.

On confirmed Telegram logout OctoGram clears only that account's local data
and stops reconnecting. For `signed_out`, remove the registration and add the
account again interactively. Recreate grants and webhooks. Do not reuse the
revoked authorization.

## Persistent data and trust boundary

The Linux base is `$XDG_STATE_HOME/octogram` or `~/.local/state/octogram`.
Docker stores the base at `/var/lib/octogram/state`. A name such as `work`
has its own `managed/work/` directory under this base.

| Relative to `managed/work/` | Contents |
| --- | --- |
| `enabled.json` | Desired registration, pinned Telegram ID and restart generation |
| `worker.lock`, `runtime.json` | Local coordination and last observed status |
| `state/` or `state/session/` for imports | Credentials, account pin, TDLib databases, files, grants, subscriptions and delivery queue |
| `.octogram-bot-token` inside the active state | Optional private bot token for this account, mode 0600. Restart its worker after changes. |
| `receiver.sock` inside the active state | Optional private Unix socket created by a local webhook receiver |

Back up the whole stopped [data mount](docker.md#back-up-and-upgrade),
including hidden files. Protect the volume and backups with host encryption.
Managed workers share a Linux user and filesystem. Use separate hosts or
containers with distinct storage for mutually untrusted administrators.
Global Telegram credentials and the single-account bot environment variable
are not forwarded to workers. Keep API access behind a [trusted TLS
proxy](operations.md#http-boundary) off loopback.

Plain `octogram serve` keeps the existing single-account layout and routes.
Managed mode leaves that installation and [named encrypted profiles](operations.md#named-encrypted-accounts)
in place. It serves only explicitly registered accounts. Create a fresh
Telegram authorization for a separate installation and do not run two copies
of the same authorization concurrently.
