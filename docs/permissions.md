# Choose the smallest grant that works

One OctoGram state directory belongs to one Telegram user. Applications receive
bearer tokens. They never need that user's Telegram session, database key,
phone number, API hash or login codes.

| Operation | Required permission |
| --- | --- |
| List allowed chats or read the chat title and type | `chats:read` |
| Read history, search or fetch one message | `messages:read` |
| Download a message attachment, stream it or retrieve a thumbnail | `media:read` |
| Issue a temporary URL for one of these files | `media:read` and `media:sign` |
| Send text or reply | `messages:send` |
| Send a file with an optional caption | `messages:send` and `media:send` |
| Edit text | `messages:edit` |
| Delete for everyone | `messages:delete` |
| Receive message change events | `events:read` and `messages:read` |
| Report a displayed or clicked sponsored message | `sponsors:report` |
| Rename a group or channel or change its description | `chats:manage` |
| Remove a ban | `members:manage` |
| Ban a user | `members:manage` and `messages:delete` |

Every operation also requires the target chat's numeric ID on the grant.
Telegram still enforces the signed-in account's rights. A ban can delete a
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
separate token when two chats require different permissions. There are no
implicit grants for new chats.

Run `octogram token list` to see grant IDs, scopes and Unix expiry times.
Use `octogram token revoke 1` to revoke grant number 1. To rotate a secret,
issue its replacement, switch the consumer and then revoke the old grant.
Revocation affects subsequent requests and live event access. An operation
already accepted by Telegram cannot be recalled by revoking a grant.

## Allow a backend to issue browser links

Add `media:sign` only for a backend that needs to [issue signed media URLs](media.md). Existing read-only grants can continue to download, play and preview files with an Authorization header. Anyone with a signed link can read that version of the file until the link expires or access is withdrawn. Check the viewer's permissions before issuing or renewing a link.

## OIDC identities

The operator binds a trusted issuer and exact subject to a local list of
chat IDs and permissions. Only the intersection of the JWT access token's
scopes and this grant is usable. The earlier expiry wins. A valid identity
alone grants no access. ID tokens are never accepted by the REST API.

Treat local token creation and grant administration as privileged operations.
Only the service account and trusted administrators should have access to the
state directory. No token can administer grants over HTTP.
