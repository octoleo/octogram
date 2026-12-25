# Operating OctoGram

For one listener serving several Telegram users, see [managed accounts](managed.md).
The following setup covers a single Telegram login per service.

## Startup and service management

For an existing encrypted package, [import the session](sessions.md) on
first start. A regular interactive installation keeps its state directly
under the state directory. An imported installation uses the `session/`
subdirectory there. Both use exactly the same service and token commands.
Back up the entire state directory, including hidden files.

Use one dedicated Linux user and one state directory per Telegram account. Run
`octogram doctor` to check the native library and `octogram setup` to authorize
Telegram. The packaged unit uses the same defaults as the interactive CLI.

```bash
systemctl --user enable --now octogram.service
systemctl --user status octogram.service
journalctl --user -u octogram.service -n 50
```

For unattended operation after logout on a dedicated host, an administrator
can enable the user's systemd manager at boot with
`sudo loginctl enable-linger "$USER"`. After installing a newer binary, restart
the service so it uses the updated binary and TDLib.

To discover additional chat IDs or renew an expired session, first stop the
service. This releases the TDLib database lock.

```bash
systemctl --user stop octogram.service
octogram login
octogram chats --limit 500
systemctl --user start octogram.service
```

Run `octogram healthcheck` to test the local listener without opening TDLib or the account database. Specify `--listen` if using a custom port.

In single-account mode, only `setup` and `login` prompt for Telegram authentication. A service that loses
its session exits. End a compromised session from **Telegram → Settings →
Devices** and revoke all affected API grants. Changing the account requires a
separate directory so existing permissions cannot follow it.


## Named encrypted accounts

Use a separate short name for each Telegram user. Each named account gets its
own encrypted filesystem, login, grants, queue, downloads, temporary files
and listener. The process boundary isolates TDLib's native receive loop.
Keep unrelated accounts under distinct Linux users if process isolation is
required against local administrators of other accounts.

On a Linux host with FUSE available to the ordinary service user, install
`gocryptfs` and use the same name on every command. The following example
uses two listeners. Run the two serve commands in separate terminals or
under separate supervisors.

```bash
sudo apt-get install gocryptfs
octogram --account work setup
octogram --account work chats
octogram --account personal setup
octogram --account personal chats
octogram --account work serve --listen 127.0.0.1:8787
octogram --account personal serve --listen 127.0.0.1:8788
```

`OCTOGRAM_ACCOUNT` is equivalent to `--account`. Names use letters, digits,
underscores and hyphens. Route each listener separately at your reverse
proxy. HTTP callers cannot switch profiles. The default hardened systemd
unit and the Docker example are for the default unnamed directory or managed mode.
Named profiles need permission to mount FUSE and a mount namespace shared
with their administrative CLI. Do not grant a container broad privileges
to enable FUSE. In a restricted service, supply a private encrypted
filesystem from the host as the default single-account state directory.

Encrypted files live under `accounts/NAME/encrypted` in the state directory.
The mounted view under `accounts/NAME/open` is accessible to the service
while it is running. The last normal CLI or service exit unmounts it.
Check for an orphaned mount after a forced kill. Missing encryption support
blocks named-account startup. Keep `OCTOGRAM_KEY_DIR` outside the state
tree, ideally on separately protected storage. The default key directory
is `~/.config/octogram/keys`. The key filename depends on the absolute state
path. Preserve both that path and the key location across upgrades.
A stolen encrypted volume alone should reveal no message contents.
An attacker controlling a running service or both the key and the volume
can read them.

### When Telegram revokes a device

TDLib reports `authorizationStateLoggingOut` on confirmed logout. OctoGram
stops the account, marks cleanup pending, drains local tasks, removes the
named volume key, unmounts the profile and deletes the encrypted volume.
The next start resumes interrupted cleanup. For an unnamed directory it
removes the known TDLib databases, credentials, account pin, media,
uploads, grants, subscriptions and outbox. Unrelated files and other named
profiles are preserved. A regular service stop, connection loss or
initialization error leaves the account intact.

At service startup TDLib can return local identity data before a network exchange. OctoGram calls TDLib’s `getActiveSessions` once and requires the current session before exposing HTTP or delivering queued events. A timeout blocks startup and preserves state. There is no recurring authorization poll.

An offline process can act only once TDLib observes the revocation. Existing
receiver copies, external secrets, filesystem snapshots and backups are
outside this operation. Set separate access and retention policies for them.
Authenticate again with `setup`, then reissue grants and configure receivers.
TDLib can resynchronize available cloud data. Deleted messages and previously
discarded event history cannot be recreated.

## Configuration

The Debian user unit reads optional environment settings from
`~/.config/octogram/environment`, one `NAME=value` per line. Create the directory
with mode 0700 and the file with mode 0600. Restart the unit after changes.
Shell commands need the same variables exported separately. Do not add
`export` to the systemd file.

| Name | Meaning |
| --- | --- |
| `OCTOGRAM_STATE_DIR` or `--state-dir` | Defaults to `$XDG_STATE_HOME/octogram` or `~/.local/state/octogram`. Must be private and owned by the service user. |
| `OCTOGRAM_MANAGED` or `serve --managed` | Start the [multi-account service](managed.md). |
| `OCTOGRAM_APPLICATIONS_ORIGIN` | Enable [Applications](applications.md) in managed mode. Set this to the public HTTPS origin of the API, for example `https://api.example.org`. Leave it unset to keep pairing disabled. |
| `OCTOGRAM_DEFAULT_ACCOUNT` or `serve --managed --default-account` | Route unqualified API calls to one registered account. Omit to require an account in each URL. |
| `OCTOGRAM_ACCOUNT` or `--account` | Select a named encrypted profile. Omit for the default single-account directory. |
| `OCTOGRAM_KEY_DIR` | Directory for named profile keys. Defaults to `~/.config/octogram/keys`. Keep it outside the state tree. |
| `OCTOGRAM_LISTEN` or `serve --listen` | Socket address. Defaults to `127.0.0.1:8787`. |
| `OCTOGRAM_TDLIB` | Optional absolute path to a trusted `libtdjson.so`. Otherwise OctoGram checks its packaged location, adjacent archive library and system loader. |
| `TELEGRAM_API_ID`, `TELEGRAM_API_HASH` | Telegram application credentials from [my.telegram.org](https://my.telegram.org/apps). |
| `OCTOGRAM_DB_KEY` | 32 random bytes encoded as standard padded base64. Keep the same value for every launch. |
| `OCTOGRAM_OIDC_ISSUER`, `OCTOGRAM_OIDC_AUDIENCE` | Configure both to accept provider-issued access tokens. |
| `OCTOGRAM_OIDC_CLIENT_ID` | Public device client for the [OIDC CLI](oidc.md). |
| `OCTOGRAM_OIDC_ONLY` | Set to `true` to reject local bearer tokens. Requires issuer and audience. |
| `OCTOGRAM_TRUSTED_PROXY` | Optional exact last-hop proxy IP. Only enable when it overwrites `X-Real-IP`. See [request limits](permissions.md#request-limits). |
| `OCTOGRAM_BOT_TOKEN` | Optional [bot sender](publishing.md#publish-callback-buttons-as-a-bot). Keep this secret separate from client grants. |

[Webhook subscriptions](webhooks.md) are managed through the operator CLI.
Protect the private webhook configuration and pending delivery database.
Monitor delivery failures, backlog, drops and service logs separately from
the Telegram session readiness probe.

## Protect the account

For imported accounts, all relative paths below refer to the active `session/` subdirectory.

The setup wizard keeps the Telegram application credentials and generated
database key in `credentials.json` (0600) in the state directory (0700).
Environment variables override individual saved values. TDLib encrypts its
database with this key. Anyone who obtains the **entire directory** can also
read the key. Protect it like a logged-in device. Never commit or distribute it.

To keep the key separate from state, start with an empty private directory,
supply all three Telegram settings from a secret manager, and run
`octogram login` directly. Use `openssl rand -base64 32` once to generate
the key and save it securely. Supply the same settings on every service
start. Using `setup` would persist them locally.

TDLib stores its database under `db/` and can retain downloaded files in
`files/` and preview data in `db/thumbnails/` and `db/temp/`.
Treat downloaded media, temporary uploads and SQLite grant metadata
as sensitive plaintext. Protect the volume and its backups. Upload staging
directories are removed after normal completion or cancellation. Inspect
leftover `upload-*` directories after a crash with the service stopped.
Monitor disk space. Local token secrets are stored as digests. Anyone able
to write the local grant database can create permissions. Only trusted
operators should run the CLI under this user.

## HTTP boundary

Keep the service on loopback. For remote consumers, terminate TLS at a
trusted reverse proxy and restrict network access. Forward `Authorization`
and, for [Applications](applications.md), `DPoP`. Preserve the original
request path. Turn off proxy caching and SSE buffering, limit client connection
counts and upload sizes, and allow time for downloads. Native requests have
a 60-second deadline, file downloads up to 300 seconds and pending sends up
to another 120 seconds for acknowledgement. Never log credentials, proofs,
request bodies, sensitive search terms or media. Store consumer credentials
on the server. Do not embed a long-lived token in public JavaScript.

For [browser playback](media.md), expose the three message file routes over
HTTPS and keep the signing endpoint on the backend when possible. Forward
the query string and the `Range` and `If-Range` headers unchanged. Preserve
206 and 416 responses and their `Content-Range` headers. Disable proxy
buffering, compression and shared caching on these routes. Keep query strings
out of access logs, traces and analytics. For example, log Nginx's `$uri`
instead of `$request` or `$request_uri`. Treat signed URLs as temporary
credentials. Service restarts invalidate them, so clients must be able to
request fresh links.

Use [least privilege](permissions.md). A grant to a service conversation can
expose login messages or let a script issue commands to another service.
Keep Telegram login notifications and BotFather outside ordinary grants.
Follow [Telegram's client terms](https://core.telegram.org/api/terms), including
user consent, content restrictions and [channel display](channel-display.md).
An authorized session does not grant republication rights.

## Troubleshooting

- **Library cannot load.** Run `octogram doctor`, unset any stale
  `OCTOGRAM_TDLIB` override, then reinstall the matching package or use the
  [native build guide](tdlib.md).
- **Database initialization failed.** Stop any other process using this
  directory. Check the original key and permissions before changing state.
- **No chats or wrong account.** Check the Linux user, state directory and
  active Telegram account. Refresh discovery with `octogram chats`.
- **401 or 403.** Verify the issuer, API audience, scope, expiry and exact
  signed chat ID. Inspect `octogram token list` as the service user.
- **A service reports login required.** Stop the unit, run `octogram login`
  interactively and restart the unit.
