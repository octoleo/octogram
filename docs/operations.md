# Operating OctoGram

## Startup and service management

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

Only `setup` and `login` prompt for Telegram authentication. A service that loses
its session exits. End a compromised session from **Telegram → Settings →
Devices** and revoke all affected API grants. Changing the account requires a
separate directory so existing permissions cannot follow it.

## Configuration

The Debian user unit reads optional environment settings from
`~/.config/octogram/environment`, one `NAME=value` per line. Create the directory
with mode 0700 and the file with mode 0600. Restart the unit after changes.
Shell commands need the same variables exported separately. Do not add
`export` to the systemd file.

| Name | Meaning |
| --- | --- |
| `OCTOGRAM_STATE_DIR` or `--state-dir` | Defaults to `$XDG_STATE_HOME/octogram` or `~/.local/state/octogram`. Must be private and owned by the service user. |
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
trusted reverse proxy and restrict network access. Forward the Authorization
header, turn off proxy caching and SSE buffering, limit client connection
counts and upload sizes, and allow time for downloads. Native requests have
a 60-second deadline, file downloads up to 300 seconds and pending sends up
to another 120 seconds for acknowledgement. Never log bearer headers,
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
