# Send Telegram changes to webhook receivers

REST and server-sent events work without subscriptions. An operator can
send changes from one chat to several receivers, each with its own credentials
and payload policy. A separate opt-in subscription receives permitted updates
across the signed-in account. Only the operator CLI can configure destinations.

For [Application notifications](applications.md#optional-webhook-notifications),
supply signed HTTPS event receivers when registering the application.
The client can opt in to these receivers at pairing. Application deliveries
include a device identifier and only the allowed chat event metadata.

For operator-managed accounts, complete `setup` or `login` first. For a named account, use the same account
selection on every command, for example `octogram --account work webhook list`.
The service verifies the Telegram user ID on both the saved configuration and
the delivery database. Copying files between accounts will fail that check.

## Configure two receivers for one chat

Run this Bash example as the OctoGram service user, with tracing disabled.
It replaces the complete configuration. The first endpoint receives only
new incoming message IDs. The second receives signed new messages, edits
and deletions. Generate a unique secret with `openssl rand -hex 32` and
provide that exact text to the second receiver through its secret store.

```bash
(
set -euo pipefail
umask 077
read -rp 'Signed chat ID: ' chat
read -rp 'HTTPS event receiver: ' event_url
read -rsp 'Event receiver bearer token: ' bearer
printf '\n'
read -rp 'HTTPS message receiver: ' message_url
read -rsp 'Shared message signing secret: ' secret
printf '\n'
printf '%s\n' "$event_url" "$bearer" "$message_url" "$secret" |
  jq -Rn --argjson chat "$chat" '
    [inputs] as $v |
    [{name:"notify",chat:$chat,url:$v[0],bearer:$v[1]},
     {name:"archive",chat:$chat,url:$v[2],payload:"message",
      events:["new","edited","deleted"],secret:$v[3]}]' |
  octogram webhook configure
octogram webhook list
)
```

For a single destination submit an array with one object. With the packaged
service, run `systemctl --user restart octogram.service` after a successful
change. For Compose, pipe the JSON into
`docker compose run --rm -T --no-deps octogram webhook configure`, then use
`docker compose restart octogram`. Stop the service first for immediate
withdrawal. **The running process uses its startup configuration until
restarted.** Remove an entry by submitting the remaining array. Remove
everything with `printf '[]\n' | octogram webhook configure` and restart.

| Setting | Meaning |
| --- | --- |
| `name` | Unique label of 1–64 ASCII letters, digits, periods, underscores or hyphens. |
| `chat` | Signed JSON integer from `octogram chats`. No wildcard or Telegram sign-in chat. |
| `account_updates` | Set to `true` only for account-wide events and omit `chat`. |
| `url` | Public HTTPS endpoint without embedded credentials or fragment, or a signed local socket route. No redirects or proxies. Each HTTPS attempt resolves and pins public addresses. |
| `events` | Chat only. Any nonempty subset of `["new","edited","deleted"]`. Defaults to `["new"]`. |
| `include_outgoing` | Chat only. Defaults to false. Set true for new outgoing messages. Edits and deletions have no direction filter. |
| `payload` | `event` by default. Choose `message` for normalized chat messages or `update` for filtered TDLib updates on an account subscription. |
| `bearer` | Optional receiver credential sent in `Authorization: Bearer …`. Use a separate secret for each receiver. |
| `secret` | Optional HMAC key of 32–4096 bytes. Use an independent random value. Can be combined with `bearer`. |

Configure at most 64 subscriptions in 1 MiB of JSON. A failed validation
preserves the previous file. `webhook list` shows each policy and queue key
without the URL or credentials. The private state directory contains
`webhooks.json` with receiver secrets and `webhooks.sqlite3` with pending
payloads. Both use file mode 0600. Named accounts store these files on the
encrypted account filesystem. The service can read them while mounted.
Protect the volume of an unnamed installation separately. Keep backups and
the original configuration in protected storage.

## Account-wide subscriptions

Use this mode only for a trusted client of the entire account. It includes
outgoing changes and can describe chats beyond any one API grant. To get
event names only, use `"payload":"event"`. For the filtered TDLib object,
configure `"payload":"update"`. The example replaces the full subscription
array for the named account.

```bash
(
set -euo pipefail
read -rp 'HTTPS receiver: ' url
read -rsp 'Shared signing secret: ' secret
printf '\n'
printf '%s\n' "$url" "$secret" |
  jq -Rn '[inputs] as $v | [{name:"updates",account_updates:true,
    url:$v[0],secret:$v[1],payload:"update"}]' |
  octogram --account work webhook configure
)
```

An account event includes the account ID as a decimal string and the TDLib
update name. A full delivery also includes `update`, or
`update_unavailable:true` if the payload is too large or restricted.

```json
{"type":"account_update","event_id":"7ab9a01d4ad34ac7a8e77b3a970ad2cf","account_id":"42","update_type":"updateNewMessage"}
```

OctoGram uses the TDLib catalog's event policy. Authorization state, secret
chats, login messages, raw files and private fields are excluded. Only a
permitted `updateNewMessage` may carry a message body. This stream covers
what TDLib emits while connected. For dedicated channel monitoring, configure
the chat explicitly so OctoGram opens that chat in TDLib.

## Signed local receiver

For a co-located process, use a URL such as `http+unix://localhost/events`
and provide a signing `secret`. Bind the receiver to `receiver.sock` inside
the account's private directory. With the default Docker volume layout, use
`state/receiver.sock` for interactive setup or `state/session/receiver.sock`
for an [imported session](sessions.md). The service sends an HTTP POST to `/events`
over that Unix socket, with the same headers, payloads and retries as HTTPS.
There is no TCP fallback. A missing socket leaves the delivery queued.

The route may contain one name of 1–64 ASCII letters, digits, underscores,
hyphens or periods, excluding `.` and `..`. The host must be `localhost`.
The operator cannot supply a filesystem path, port, query or fragment.
Use a short state directory so the complete socket path fits the host limit.
Run only a trusted receiver under the service account and verify signatures.

## Payloads and authentication

Every request is a JSON POST. An event-only delivery looks like this.

```json
{"type":"new","event_id":"ef7827dce9394a6b9ee656e6be39ed8b","chat_id":"-1001234567890","message_ids":["1048576"]}
```

In message mode, new and edited events also include `message`, the same
object returned by `GET /v1/chats/{id}/messages/{mid}`. Protected content
stays redacted. Media URLs are relative and require a separately authorized
client. Edits use the latest readable version. If the message became
unavailable, enrichment timed out or the body exceeded 256 KiB,
`message_unavailable:true` replaces the object. Use the IDs to fetch the
message directly. Expiring content and sign-in messages are withheld.
Deleted events contain IDs only. For recovery signals see below.

All destinations selected by the same observed update receive the same
`event_id`. The `X-Octogram-Delivery` header identifies a particular
recipient's queued delivery. Both IDs are 32 lowercase hexadecimal characters
and stay fixed on retry. A second TDLib update about the same edit gets a new
event ID. Use chat and message IDs for application-level reconciliation.

Use the exact HTTP body bytes for signature verification. The signed input
is ASCII timestamp, a dot, delivery ID, a dot and the raw body. HMAC-SHA256
uses the UTF-8 secret as supplied. The signature is `sha256=` followed by
64 lowercase hexadecimal characters. The following PHP 8.1+ example
verifies a **signed** request before JSON decoding.

```php
<?php
declare(strict_types=1);

function verifyOctogramDelivery(string $secret, array $headers, string $body): array
{
    $timestamp = $headers['HTTP_X_OCTOGRAM_TIMESTAMP'] ?? '';
    $id = $headers['HTTP_X_OCTOGRAM_DELIVERY'] ?? '';
    $signature = $headers['HTTP_X_OCTOGRAM_SIGNATURE'] ?? '';
    if (strlen($secret) < 32 || !preg_match('/^[0-9]{1,12}$/D', $timestamp)
        || abs(time() - (int) $timestamp) > 300
        || !preg_match('/^[a-f0-9]{32}$/D', $id)) {
        throw new RuntimeException('Invalid webhook headers');
    }
    $mac = hash_hmac('sha256', "$timestamp.$id." . $body, $secret);
    if (!hash_equals('sha256=' . $mac, $signature)) {
        throw new RuntimeException('Invalid webhook signature');
    }
    return [$id, json_decode($body, true, 64, JSON_THROW_ON_ERROR)];
}
```

Read the body from `php://input` before parsing. Check any configured bearer
credential as well. Reject verification failures. Store the delivery ID with
a unique constraint alongside accepted work, acknowledge duplicates with
2xx and retain IDs for the entire retry horizon, which has no time limit.
Use a separate read-only OctoGram
grant if the receiver needs to fetch history. Avoid automation loops when
the receiver also posts to the monitored chat.

## Monitor and recover

Run `octogram webhook status` to see pending counts, bytes and the oldest
queued timestamp. Match `pending_by_hook` keys to `webhook list`. Alert on
backlog growth or changes in the following counters.

| Counter | Meaning |
| --- | --- |
| `delivered` | Deliveries acknowledged with HTTP 2xx. |
| `failed` | Unsuccessful attempts. The delivery remains pending. |
| `dropped` | New jobs refused at the payload or queue limit. |
| `gaps` | Recovery notices queued for restart, interruption or capacity. |
| `suppressed` | Rows removed after a policy change, deletion, expiry or failed visibility check. |

### When a receiver goes offline

OctoGram commits the selected recipients for one chat or the account stream
in one SQLite transaction. Pending rows survive service restarts and have no
age or attempt cutoff. Each subscription proceeds in order. Up to eight
attempts can run concurrently across receivers. A receiver must acknowledge a
delivery with 2xx before the next one is sent.

Network failures and HTTP 408, 425, 429 and 5xx retry with exponential delay
starting at two seconds, plus jitter. Numeric `Retry-After` can extend the
wait. Configuration failures such as 401 wait at least 15 minutes. The delay
is capped at one hour and the transport timeout is ten seconds. Fix rejected
credentials or responses at the receiver. Rotating a credential within the
same authentication method preserves the backlog. Changing a destination,
subscription name, chat, events, direction, payload or authentication method
discards the previous queue on startup to prevent disclosure.

The body and delivery ID remain stable across attempts. Each attempt uses
a current timestamp and optional signature. A crash between acceptance and
local confirmation can repeat a delivery. Dispatch pauses while Telegram is
unavailable. Before sending message content, OctoGram rechecks visibility in
TDLib. Deletion and expiry updates remove pending bodies even if the receiver
did not subscribe to deletions. Requests already in flight and copies already
accepted by a receiver cannot be recalled.

### When the stream has gaps

OctoGram reserves room for recovery notices. A `resync` includes the chat ID
and an empty `message_ids` array, or the account ID for an account receiver.
The reason is `restart`, `stream_interrupted` or `capacity`. Consecutive
notices can be combined. A chat that cannot open is retried every 60 seconds.
On recovery, reconcile available history from your last durable checkpoint and
refresh affected account state. For a chat, read pages newest first until your
checkpoint and apply missing messages in chronological order.

Ordinary jobs are limited to 256 KiB each, 100,000 per destination, and
1,000,000 or 1 GiB of pending payloads per account. SQLite needs additional
space for indexes and journaling. Monitor free disk space. Capacity rejects
increment `dropped` and queue a recovery notice. A storage write failure stops
the monitor and is reported by the service.

Durability starts at the SQLite commit. A live update missed before that
commit, while disconnected or while stopped may never be replayed by TDLib.
Reconcile after restart even if a notice has not yet arrived. Deleted content
and transient account changes may be impossible to reconstruct.
