# Send Telegram changes to an HTTPS receiver

REST and server-sent events work without subscriptions. The operator can also
monitor one or more chats from the same signed-in TDLib session. Each
subscription selects one signed numeric chat ID, an HTTPS endpoint, its
own credentials and the information the receiver should see. Several
subscriptions can use the same chat. No API token can register a destination.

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
| `chat` | Signed JSON integer from `octogram chats`. No wildcard. |
| `url` | Public HTTPS URL without embedded credentials or fragment. No redirects or proxy. DNS is checked and pinned per attempt. |
| `events` | Any nonempty subset of `["new","edited","deleted"]`. Defaults to `["new"]`. |
| `include_outgoing` | Defaults to false. Set true to include new messages marked outgoing by TDLib. Edits and deletions have no direction filter. |
| `payload` | `event` by default, or `message` for the same normalized projection as GET. |
| `bearer` | Optional receiver credential sent in `Authorization: Bearer …`. Use a separate secret for each receiver. |
| `secret` | Optional HMAC key of 32–4096 bytes. Use an independent random value. Can be combined with `bearer`. |

Configure at most 64 subscriptions in 1 MiB of JSON. A failed validation
preserves the previous file. `webhook list` shows each policy and queue key
without the URL or credentials. The private state directory contains
`webhooks.json` with receiver secrets and `webhooks.sqlite3` with queued
payloads. Both files are mode 0600 and contain plaintext. Protect the
volume, backups and any source configuration. Keep the original complete
configuration in a secret store for future replacements.

## Payloads and authentication

Every request is a JSON POST. An event-only delivery looks like this.

```json
{"type":"new","chat_id":"-1001234567890","message_ids":["1048576"]}
```

In message mode, new and edited events also include `message`, the same
object returned by `GET /v1/chats/{id}/messages/{mid}`. Protected content
stays redacted. Media URLs are relative and require a separately authorized
client. Edits use the latest readable version. If the message became
unavailable, enrichment timed out or the body exceeded 256 KiB,
`message_unavailable:true` replaces the object. Use the IDs to fetch the
message directly. Deleted events contain IDs only. A `resync` event with an
empty ID array signals a gap in the live stream, including recovery after
OctoGram could not open a chat. Reconcile against history.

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
2xx and keep IDs for at least 24 hours. Use a separate read-only OctoGram
grant if the receiver needs to fetch history. Avoid automation loops when
the receiver also posts to the monitored chat.

## Monitor and recover

Run `octogram webhook status` to see pending count and bytes, oldest Unix
timestamp, pending counts by key and cumulative delivered, failed and
dropped totals. Match keys to `webhook list`. Alert on failure increases
or a growing backlog. Service logs report unavailable chats and queue
errors. A chat that cannot open is retried every 60 seconds.

- Each receiver processes its queue in order. Up to eight deliveries can run concurrently. A 2xx response acknowledges delivery. Each attempt times out in 10 seconds.
- Network failures and 408, 425, 429 and 5xx responses retry with exponential delays from 2 to 128 seconds plus jitter, up to eight attempts. A numeric `Retry-After` can extend the wait up to one hour. Other failures are terminal.
- Retries preserve `X-Octogram-Delivery` and the body. Each attempt generates a current `X-Octogram-Timestamp` and optional `X-Octogram-Signature`. A crash between receiver acceptance and local confirmation can repeat a delivery. Several Telegram updates may also describe the same edit.
- The queue accepts 256 KiB per job, 1,000 pending jobs per subscription and 10,000 jobs or 64 MiB of pending payloads overall. Excess jobs are dropped and counted. Jobs expire after 24 hours. Changing the URL, name, chat, events, direction, payload or authentication methods discards the old queue at startup. Rotating a credential within the same method preserves it.
- Durable retries begin after local enqueue. There is no guarantee of replay for events missed while stopped, during reconnection or before enqueue. Reconcile history on restart, `resync`, delivery failures or drops. Deleted content cannot be reconstructed from an ID.
