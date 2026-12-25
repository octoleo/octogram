# Applications

Applications let users connect a device to OctoGram without an operator signing
in each user or distributing a permanent API token. The operator registers the
client once, defines its maximum access and chooses who may start pairing.
The client owns the presentation and agreement. OctoGram returns JSON,
handles Telegram sign-in and issues credentials for the [existing API](api.md).

Use a [CLI grant](permissions.md) for a backend publishing from an account
you already manage. Use Applications when each installation signs in to its
user's own existing Telegram account. Both can run on one managed listener.

## Register a client

Run these commands as the service user against the manager's state directory.
The first command prompts privately for a [Telegram API ID and hash](https://my.telegram.org/apps).
The example allows reading and viewing one selected chat. Enter its signed
Telegram chat ID. The user must already have access to that chat.

```bash
octogram application credentials
read -rp 'Signed Telegram chat ID: ' chat
octogram application create reader --name 'Reader' \
  --description 'Read posts and report visible messages in the selected chat.' \
  --public --chat "$chat" --max-devices 20 --lifetime 90d \
  --scope chats:read,messages:read,messages:view,media:read,events:read,sponsors:report
octogram application list
```

Choose one enrollment policy. Use the most restrictive one your deployment supports.

- `--public` allows **any software** with the client ID and a fresh key to
  start a login. Telegram still has to authorize the account. Choose this
  deliberately for public registration. A client ID or a copy of the server's
  public key cannot establish that a particular binary is genuine.
- `--key-thumbprint` accepts only the listed installation keys. Repeat for
  multiple trusted devices. Provision each [RFC 7638](https://www.rfc-editor.org/rfc/rfc7638)
  SHA-256 public JWK thumbprint through a trusted channel. Keep the private
  key on that device. This suits a small fleet under your control.
- `--oauth-client-id` requires an [OAuth provider](oidc.md#require-oauth-approval-for-application-pairing)
  to authorize the specified client and the `applications:pair` scope before
  Telegram sign-in can start. The provider can handle device authorization
  or an authorization code with PKCE. OctoGram checks the resulting access
  token. Telegram's QR code is a separate Telegram authorization.

An installation key proves possession on later requests. It does not attest
the client software or prove that a client actually obtained informed consent.
Use the registered-key or provider option for restricted enrollment.

Repeat `--chat` for up to 1,000 chat IDs. Only use `--all-chats` when the
application needs every supported chat the user can access, including private
conversations. Login service chats and Secret Chats are excluded. Select
[scopes](permissions.md) explicitly. Application grants cannot use
`tdlib:client`, `chats:create`, `bots:send` or `media:sign`. For a channel client,
also support [Telegram's sponsored messages](channel-display.md).

Add `--qr-only` to disable phone initiation. Telegram can still request a
password. The default cap is 100 active and pending devices together
(range 1–10,000). The default device lifetime is 90 days (range 1 minute
to 365 days). A token refresh never extends the device lifetime.

The default Telegram credentials are saved once. For deployments that need
separate Telegram app credentials, use `application credentials --profile news`
and pass `--profile news` to `application create` or `update`. Use a new profile
when rotating credentials. For unattended provisioning, supply
`TELEGRAM_API_ID` and `TELEGRAM_API_HASH` to the credentials command only.
Each installation gets a separate database key.

## Optional webhook notifications

A client can always use live event streams when permitted. If an application
also runs an HTTPS notification backend, the operator can preconfigure
[webhooks](webhooks.md) once. Put a JSON array of subscriptions in a private
file (mode 0600) using the existing webhook format. Every subscription must
use an allowed chat, an HTTPS receiver, a signing secret and event-only
payloads. Neither account-wide subscriptions nor message bodies are allowed.
Include both `messages:read` and `events:read` in the grant.

For example, the following registers a separate app with an operator-managed
receiver. Supply a unique shared secret from your secret store. The temporary
input file is removed after OctoGram saves the policy.

```bash
(
  set -euo pipefail
  umask 077
  file=$(mktemp)
  trap 'rm -f "$file"' EXIT
  read -rp 'Signed chat ID: ' chat
  read -rp 'HTTPS receiver URL: ' receiver
  read -rsp 'Receiver signing secret: ' secret
  printf '\n'
  printf '%s\n' "$receiver" "$secret" | jq -Rn --argjson chat "$chat" '
    [inputs] as $v |
    [{name:"notice",chat:$chat,url:$v[0],secret:$v[1],
      events:["new","edited","deleted"]}]' >"$file"
  octogram application create alerts --name Alerts --public --chat "$chat" \
    --scope messages:read,events:read --webhooks "$file"
)
```

The public registration lists only the HTTPS receiver origins in
`webhook_origins`. Before opting in, tell users which origins receive event
metadata. A device requests delivery by including `"webhooks":true` in
`/pair`. Omission or false leaves notifications off. With no registered
receivers, true returns 400. The client cannot submit a callback address.

Each signed event includes the opaque `device_id`, `event_id`, event type,
chat ID and message IDs. A resync notice can include a reason. Receivers
verify the [signature](webhooks.md) and deduplicate retries. OctoGram
checks device authorization again before delivery. The webhook contains
no API grant, message text or separate Telegram account identifier.
Revoke and re-pair to change the device's notification preference.

## Enable the managed listener

Pairing is off by default. Configure the exact external HTTPS origin without
a path. Terminate TLS at your [reverse proxy](operations.md). The example
assumes the proxy forwards to the default loopback listener.

```bash
export OCTOGRAM_APPLICATIONS_ORIGIN=https://api.example.org
octogram serve --managed
```

For [systemd](operations.md#configuration) or [Docker Compose](docker.md), set
`OCTOGRAM_MANAGED=true` and `OCTOGRAM_APPLICATIONS_ORIGIN` in the service
environment. Restart the service after changing its environment. With Compose,
use `docker compose run --rm octogram application` for the local commands.
Only one manager may own this state. Leave `--oidc-only` off because paired
devices use local credentials. Removing the origin suspends the device routes
and cleanup. To retire sessions permanently, disable the app first and allow
logout to finish.

Preserve the original path, `DPoP` and `Authorization` headers. Forward
streaming responses without buffering. Restrict direct access to the backend.
Set `OCTOGRAM_TRUSTED_PROXY` only when the single trusted last hop overwrites
`X-Real-IP`. Disable request and response body logging and credential capture.
For browser integrations, use the same origin or a controlled proxy with
an explicit origin allowlist. Never put login URLs or tokens into query strings.

## Client protocol

All paths below are relative to the configured origin. See the
[OpenAPI contract](openapi.yaml), the [proof example](../tests/dpop.mjs)
and the [end-to-end exchange](../tests/applications.mjs). The test uses a
disposable key and loopback transport. Production clients need HTTPS and a
persistent installation key, preferably non-exportable.

### 1. Fetch the application details

`GET /v1/applications/reader` needs no credentials. Read `name`, `description`,
`allowed`, `denied`, `chat_selection` (`all` or `selected`), `session_location`,
`device_lifetime` in seconds, `methods`, `enrollment`, `registration_open` and
`revision`. The public response omits private chat IDs, account identities,
device keys and Telegram credentials. OAuth registrations also return the
provider details and `oauth_client_id`.

The client decides how to present these details and ask for agreement.
Explain that the server holds a Telegram session and that the listed
permissions limit what **the client** can do through OctoGram. A server
operator with control of that session is a trusted party. If the person
declines, stop here. Pause prevents new pairings. A disabled or unknown
application returns 404.

### 2. Sign each subsequent request

Generate a P-256 key pair for this installation. Send one fresh
[DPoP proof](https://www.rfc-editor.org/rfc/rfc9449) JWT in the `DPoP` header
on every POST and every protected API request, including GET and HEAD.

- Sign with ES256. The protected header contains `typ: dpop+jwt`, `alg: ES256`
  and `jwk` containing the public EC key (`kty`, `crv`, `x`, `y`).
- Use a unique random `jti` (16–128 printable non-space ASCII characters),
  `iat` in Unix seconds, the exact HTTP method in `htm` and the full external
  HTTPS origin plus path in `htu`. Omit the query and fragment. Include the
  account path on API calls. Keep the clock synchronized. Proofs can be at
  most 60 seconds old or 10 seconds ahead.
- When sending an Authorization header, also include `ath` equal to the
  unpadded base64url SHA-256 digest of the token alone. Omit `ath` otherwise.
  A retry needs a new proof. The manager keeps its replay cache in memory.

### 3. Start and complete Telegram login

Use JSON and `Content-Type: application/json` for all POSTs. The following
operations share the prefix `/v1/applications/reader`.

1. Send `POST /pair` with `method` set to `qr` or `phone` and `revision`
   copied from the accepted metadata. Include `webhooks` only for an explicit
   [notification preference](#optional-webhook-notifications). Only OAuth enrollment requires
   Authorization here, using the provider's bearer access token. An ordinary
   OctoGram API grant cannot start enrollment. Expect `state: starting`,
   `pairing_token`, `expires_in` (600 seconds) and `interval` (1 second).
2. Send `POST /next` with `{}`, `Authorization: DPoP` followed by a space
   and the pairing token, and a proof from the same key. Serialize requests.
   Poll at the advertised interval while the state is `starting` or `pending`.
3. For `qr`, encode the exact `qr_url` locally as a QR code. Keep polling and
   replace the code whenever Telegram changes the URL. The person approves
   in Telegram. Treat the URL as secret and never use a remote QR generator.
4. For an input challenge, send the returned state and one answer to `/next`,
   for example `{"state":"phone","value":"+12025550123"}`. Phone numbers
   require a leading plus and 5–15 digits. Other prompts are `code`,
   `email_address`, `email_code` and `password`. Preserve leading zeroes and
   spaces. Use `delivery` and `length` when supplied. Telegram controls
   delivery and two-step verification. Never store answers or replay an old
   answer automatically. On `error: invalid_answer`, collect a correction.
5. To abandon a login, send `POST /cancel` with `{}` and the pairing token.
   A successful cancellation returns 204. A manager restart cancels pending
   logins. A completed pairing token cannot be reused.

Only `state: ready` returns `device_id`, `api_base`, `token_type` (`DPoP`),
`access_token`, `refresh_token`, `expires_in`, the absolute Unix timestamp
`device_expires_at` and the space-separated `scope`. Store credentials in
protected device storage. The manager verifies the Telegram identity before
granting access. It never associates a new device with an existing CLI grant.

### 4. Call the existing API

Use the returned `api_base` in place of `/v1` in the [API guide](api.md).
Send `Authorization: DPoP` followed by a space and the access token, plus
a fresh proof. A new worker may briefly return 503. Retry reads with backoff.

- Fetch the accessible chats with `GET /chats`. Use the returned decimal
  string IDs for history and media. Fetch media with signed request headers.
- Subscribe to `GET /chats/{id}/events` for live server-sent events. Reconcile
  history on a resync or reconnect. [Webhooks](webhooks.md) remain private
  operator configuration. A paired device cannot register arbitrary callback URLs.
- Report genuinely visible history items to `POST /chats/{id}/viewed` with
  e.g. `{"message_ids":["27","28"]}`. This requires `messages:read` and
  `messages:view` and may advance the user's Telegram read position. A history
  fetch alone does not report a view. Sponsored interactions are separate.

### 5. Refresh or disconnect

Access tokens last up to 15 minutes. Send `POST /refresh` under the
application prefix with a JSON object containing only `refresh_token` and
a fresh proof. Omit Authorization and `ath`. Serialize refreshes and replace
both tokens atomically. The previous pair stops working immediately. Reconnect
open event and media streams with the new credentials. If the new tokens
are lost, the old refresh token cannot recover them.

To disconnect, send `POST /revoke` under the application prefix with `{}`,
the current access token and its proof. After 204, erase local credentials.
If the key is lost, use operator revocation or end the session in Telegram.

## Operations and limits

```bash
octogram application devices reader
octogram application pause reader
octogram application resume reader
```

Revoke one installation with `octogram application revoke reader "$device_id"`
using the exact ID from `devices`. Pause cancels pending logins and keeps
existing devices working. `application disable reader` revokes every device in
this app. Resume allows fresh pairings and never restores revoked credentials.
`application update` takes the complete set of creation arguments and invalidates
all existing devices, even for a name change. It preserves the enrollment status.
No manager restart is needed for policy changes.

Each installation runs its own TDLib worker with a random managed profile,
even if another app uses the same Telegram account. Budget memory, storage
and Telegram session capacity per device. The private `applications/` directory
holds the policy registry, token digests, Telegram credential profiles and a
separate secret per installation. The managed profile contains TDLib's database
and file cache. Protect the entire state directory and backups with filesystem
permissions and encryption at rest. Revocation denies new requests immediately.
The manager checks active streams every two seconds and retries Telegram logout
and removal of retired device data in the background. Keep the manager running
and connected to complete cleanup. Backups have their own retention policy.

Pairing allows eight pending logins per manager, eight starts per IP per minute
and three submissions of the same phone number per ten minutes. The third
rejected Telegram answer ends a login. Request bodies are limited to 4 KiB
and answers to 1,024 UTF-8 bytes. Apply additional limits at a public proxy.

- 400 indicates invalid input or an unexpected challenge. 401 means the
  proof, key or credential failed. Check the origin, clock and token type.
- For 403 on startup, reload metadata and check the enrollment policy and
  revision. Never silently accept changed permissions.
- On 429, back off. On 502, the Telegram exchange failed or ended.
  Do not automate repeated login attempts. On 503, check provider settings,
  worker readiness and local storage. The server withholds raw Telegram errors.

For verification, run the [offline and live tests](live-test.md). Do not share
session files, tokens, QR URLs, codes, passwords or request dumps in bug reports.
