# Use an OpenID Connect provider

OctoGram signs in to Telegram once as the account owner. People and applications
call the REST API with OAuth access tokens. Each subject needs a separate
[local grant](permissions.md), even when the provider already issued every
requested scope. The API never accepts an ID token.

The operator must sign in to the intended Telegram account before issuing
a grant. On an [upgrade from 0.2.x](changelog.md#upgrading-from-02x), recreate
each required issuer and subject policy on the verified account. For named
profiles, use the same `--account` on the service and all grant commands.

## Configure the provider

1. Register OctoGram as an API with a dedicated audience and the [scopes](permissions.md)
   you plan to grant. Start with `messages:read` and `media:read`.
2. Configure signed [RFC 9068 JWT access tokens](https://www.rfc-editor.org/rfc/rfc9068)
   with `alg=RS256`, a signing key ID (`kid`) and `typ=at+jwt`. The issuer
   must publish OpenID discovery and its signing keys over HTTPS without redirects.
3. For `octogram oidc-login`, register a **public client** with the
   [device authorization grant](https://www.rfc-editor.org/rfc/rfc8628).
   Configure the provider to issue the OctoGram audience for that client
   and its requested scopes. The CLI requests `openid` automatically.
   Applications with their own OAuth flow can skip the device client.

## Connect OctoGram

Set these variables in Bash. Use the exact issuer from discovery, including
any tenant path and trailing slash.

```bash
read -r -p 'HTTPS issuer URL: ' OCTOGRAM_OIDC_ISSUER
read -r -p 'API audience: ' OCTOGRAM_OIDC_AUDIENCE
read -r -p 'CLI public client ID: ' OCTOGRAM_OIDC_CLIENT_ID
export OCTOGRAM_OIDC_ISSUER OCTOGRAM_OIDC_AUDIENCE OCTOGRAM_OIDC_CLIENT_ID
```

The server needs the issuer and audience. The CLI login also needs the public
client ID. To accept only provider-issued tokens, run `octogram serve --oidc-only`
or set `OCTOGRAM_OIDC_ONLY=true` for the service. Otherwise local bearer tokens
remain usable alongside OIDC tokens.

For the packaged systemd user service, add the issuer and audience as
`NAME=value` lines in `~/.config/octogram/environment`. Include
`OCTOGRAM_OIDC_ONLY=true` there to disable local tokens. Run
`systemctl --user restart octogram.service` to load the new settings.
Keep access tokens out of that file.

## Authorize a read-only feed

The consumer runs this command and follows the browser prompt. Keep shell
tracing disabled. The CLI prints the verified subject to stderr and writes
only the access token to stdout.

```bash
token=$(octogram oidc-login --scope messages:read,media:read)
```

The account operator verifies the subject with the identity provider, then
runs the following commands as the service user in the same state directory
(`$XDG_STATE_HOME/octogram` or `~/.local/state/octogram` by default).
Use the subject without its display quotes and the numeric chat ID from
`octogram chats`. Stop the service before running `octogram chats`.

```bash
read -r -p 'Verified subject (sub): ' subject
read -r -p 'Telegram chat ID: ' chat
octogram token grant-oidc --issuer "$OCTOGRAM_OIDC_ISSUER" --sub "$subject" \
  --name sermons --chat "$chat" --scope messages:read,media:read --expires 365d
```

Repeating the command replaces the complete grant for this issuer and subject.
Repeat `--chat` to include more chats. Use separate service subjects when
consumers need different chat lists. OctoGram intersects the granted scopes
with the access token's scopes and uses the earlier expiry. A 15-minute
token still expires after 15 minutes under this 365-day grant.

For [temporary browser media URLs](media.md), include `media:sign` alongside
`media:read` in the provider's allowed scopes, the access token request and
the local grant. A signed link expires no later than the access token or the
local grant. Replacing or revoking the local grant invalidates its links.
A replacement receives a new numeric grant ID even when the permissions
are unchanged. Check `octogram token list` for the current ID.

The consumer can now send the access token as a bearer credential. Use HTTPS for
remote connections or `http://127.0.0.1:8787` locally. This example passes the
header to curl on stdin to keep the token out of the command line.

```bash
read -r -p 'OctoGram base URL: ' base
read -r -p 'Authorized chat ID: ' chat
printf 'Authorization: Bearer %s\n' "$token" | \
  curl --fail-with-body --silent --show-error --header @- \
    "${base%/}/v1/chats/$chat/messages?limit=10"
unset token
```

The operator can revoke access immediately for subsequent requests.

```bash
octogram token revoke-oidc --issuer "$OCTOGRAM_OIDC_ISSUER" --sub "$subject"
```

## Troubleshooting

- The access token must include `iss`, `sub`, `aud`, `exp`, `iat`, `client_id`,
  `jti` and a space-delimited `scope`. Synchronize the clocks on both servers.
  OctoGram checks `nbf` when present. Opaque and sender-constrained tokens
  are unsupported.
- Device login checks the signed RS256 ID token against the CLI client ID.
  Both tokens must identify the same subject. The provider must advertise
  `device_authorization_endpoint` and `token_endpoint`. The CLI stores no
  refresh token. Repeat login when the access token expires.
- Signing keys expire from the cache after five minutes. An unfamiliar key
  ID may trigger a refresh once every 15 seconds. Existing JWTs are validated
  locally until expiry. Revoke the OctoGram grant to withdraw access before then.
