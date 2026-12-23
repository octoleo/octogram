# Choose the smallest grant that works

Each OctoGram account has its own Telegram identity, grants and state.
Applications receive bearer tokens. They never need the user's Telegram
session, database key, phone number, API hash or login codes.

## Choose the account before issuing a grant

Complete `setup` or `login` first. OctoGram pins the numeric Telegram user
ID returned by `getMe`. Every local and OIDC grant records this ID as
`account_id`. Each lookup, media recheck and revocation checks the grant
against the selected account. A missing or mismatched pin prevents access.

Install [encrypted account support](operations.md#named-encrypted-accounts) first. Use the same account name for setup, service startup and token management.
For a named account called `work`, run these commands in order.

```sh
octogram --account work setup
octogram --account work chats
octogram --account work token list
```

Use `octogram --account work token create` in place of `octogram token create`
in the examples below. Omitting `--account` uses the original single-account
directory. A token is valid only for the selected account, even when both
accounts can see the same group. Grant IDs are local to each account. An
OIDC identity needs a separate grant on each account it may access.

**Upgrade notice.** Older releases allowed grants to be created before
Telegram verified the account. The first opening of the access database
after verification disables all grants that lack an owner and reports how
many were disabled. A pin saved later cannot prove who originally owned
them. Before upgrading, record the required chat IDs, scopes and subjects
with the old `octogram token list`. Reissue the necessary grants on the
correct account and replace local bearer tokens in your applications.

## Choose permissions

| Operation | Required permission |
| --- | --- |
| List allowed chats or read the chat title and type | `chats:read` |
| Read history, search or fetch one message | `messages:read` |
| Download a message attachment, stream it or retrieve a thumbnail | `media:read` |
| Issue a temporary URL for one of these files | `media:read` and `media:sign` |
| Send a supported message or reply as the account | `messages:send` |
| Send a file or album | `messages:send` and `media:send` |
| Forward a message, copy or story | Source needs `messages:forward`, `messages:read` and `media:read`. Destination needs `messages:send` and `media:send`. |
| Publish through the configured bot | `messages:send` and `bots:send`, plus `media:send` for bot media |
| Edit text | `messages:edit` |
| Delete for everyone | `messages:delete` |
| Receive message change events | `events:read` and `messages:read` |
| Report a displayed or clicked sponsored message | `sponsors:report` |
| Rename a group or channel or change its description | `chats:manage` |
| Remove a ban | `members:manage` |
| Ban a user | `members:manage` and `messages:delete` |
| Use permitted account-wide TDLib client methods | `--all-chats` and explicit `tdlib:client` |
| Create a chat through the TDLib client | `--all-chats`, `tdlib:client` and `chats:create` |

Each operation also checks the target chat against the grant. A token with
only `messages:read` cannot publish, list chats, download files or open a live
stream. Telegram still enforces the sender's rights. A ban can delete a
member's history. Test administrative operations in a disposable private group.

## Issue a read-only feed token

Run `octogram chats` as the account operator to obtain the chat ID before
starting the service. A feed with a known ID needs no chat listing access.

```sh
octogram token create --name sermons --chat -1001234567890 \
  --scope messages:read,media:read --expires 365d
```

Save the single line of output in your consuming application's secret store.
The service retains only a digest for lookup. Repeat `--chat` to include more
chats. The same set of permissions applies to every ID on that grant. Issue a
separate token when two chats require different permissions. An explicit
chat list never grows when the account joins another group.

## Select chats separately from actions

Both `token create` and `token grant-oidc` require one chat selection and one
permission selection. Use `--chat` or `--all-chats` for the former and
`--scope` or `--all-scopes` for the latter. They cannot be mixed within a
selection. These examples illustrate three different grants.

```sh
# Read messages in either named chat, without publishing.
octogram token create --name two-feeds --chat -42 --chat -1001234567890 \
  --scope messages:read --expires 24h

# Discover and read every supported chat, including newly joined ones.
octogram token create --name reader --all-chats \
  --scope chats:read,messages:read --expires 1h

# Permit all standard chat operations in one chat for a short maintenance window.
octogram token create --name maintenance --chat -42 --all-scopes --expires 15m
```

**Reserve `--all-chats --all-scopes` for trusted services.** The account's private
messages, groups and channels may be in scope,
including chats added later. The combination can expose login messages and
allow destructive actions. Secret Chats and invalid IDs remain excluded.
`--all-scopes` records the current standard permissions individually at
issuance. It includes `chats:create` only with `--all-chats`. It always
excludes `tdlib:client`. Future permissions do not expand existing grants.
No API token can configure webhooks, administer grants or read the Telegram
session.

`GET /v1/chats` needs `chats:read`. For an all-chats grant it pages through a
snapshot of TDLib's main and archived lists, up to 10,000 IDs from each,
with duplicate and unsupported IDs removed. Use `?limit=50&offset=0` and
pass `next_offset` as the next offset until null. Page sizes range from
1 to 100 and default to 100. The snapshot may change between requests.
An explicit chat list still returns its original unpaged response unless
you provide `limit` or `offset`. An all-chats grant can address a known
cloud chat ID directly with the relevant scope, even if discovery omitted it.

## Delegate TDLib client access

The TDLib client can perform account-wide reads and changes through its
permitted methods. Use a separate, short-lived token for a trusted client.
Keep read-only integrations on the scoped REST endpoints.

```sh
octogram --account work token create --name client --all-chats \
  --scope tdlib:client --expires 15m
```

To allow chat creation as well, specify `--scope tdlib:client,chats:create`.
Both scopes require `--all-chats`. Grant the individual REST scopes separately
when a client also uses REST endpoints. With OIDC, the operator's local grant
and the provider-issued access token must both name `tdlib:client` explicitly.
Neither `*` nor `tdlib:*` matches it.

## Review and revoke access

Run `octogram token list` to see grant IDs, account IDs, scopes and Unix expiry times.
The `chats` field contains an array of signed IDs or the string `"all"`.
Use `octogram token revoke 1` to revoke grant number 1. To rotate a secret,
issue its replacement, switch the consumer and then revoke the old grant.
Revocation affects subsequent requests and live event access. An operation
already accepted by Telegram cannot be recalled by revoking a grant.

## Allow a backend to issue browser links

Add `media:sign` only for a backend that needs to [issue signed media URLs](media.md). Existing read-only grants can continue to download, play and preview files with an Authorization header. Anyone with a signed link can read that version of the file until the link expires or access is withdrawn. Check the viewer's permissions before issuing or renewing a link.

## OIDC identities

The operator binds a trusted issuer and exact subject to a local chat
selection and permissions. Only the intersection of the JWT access token's
scopes and this grant is usable. The earlier expiry wins. A valid identity
alone grants no access. ID tokens are never accepted by the REST API.

Treat local token creation and grant administration as privileged operations.
Only the service account and trusted administrators should have access to the
state directory.

## Request limits

OctoGram applies shared admission limits before verifying a bearer token or
signed file URL. Media requests and normal API calls use the same budgets.
The process admits up to 128 requests concurrently through response setup.
The rate is 256 requests per second per process with a burst of 512, and
64 per second per peer IP with a burst of 128. A second budget permits
24 responses with HTTP 401 or 403 per peer before throttling, recovering
one allowance per second. Already admitted requests can still finish.
Tracking covers 4,096 peer addresses plus a shared overflow budget.
The lightweight `/healthz` probe remains independent.

Pause on HTTP 429, honor `Retry-After` and apply increasing delays with
jitter for persistent limits. Resolve authentication or scope errors before
resuming. Check history if a write's outcome is uncertain. The peer address
comes from the TCP connection by default. Apply per-client limits,
request deadlines and connection caps at the proxy as well.

By default all clients behind one proxy share its budget. To separate them,
set `OCTOGRAM_TRUSTED_PROXY` to the exact IP of a dedicated last-hop proxy
and configure that proxy to **overwrite** `X-Real-IP` with the verified
client address. For example, on a directly internet-facing Nginx proxy,
use `proxy_set_header X-Real-IP $remote_addr;`. Restrict the listener so
no other client can connect from the trusted IP. Do not trust a shared
NAT gateway. OctoGram ignores forwarding headers from any other peer.
Missing, malformed or repeated `X-Real-IP` values use the proxy's bucket.
