# REST API

The default origin is `http://127.0.0.1:8787`. Use HTTPS for remote calls.
Import [openapi.yaml](openapi.yaml) into your API client for request and response schemas.
CLI and OIDC consumers use one `Authorization: Bearer` header per request. The three message media routes also accept a [temporary signed URL](media.md) in place of this header.

[Applications](applications.md) use the same account routes with `Authorization: DPoP` and a fresh `DPoP` proof. Start with the public `GET /v1/applications/{client}` on an enabled manager. Its pairing operations have their own proof and credential requirements. `GET /healthz` is public. All account data requires a grant. A valid token cannot access IDs outside that grant. The TDLib client route validates every operation against its pinned catalog.

In [managed mode](managed.md) replace `/v1` in every API path below with
`/v1/accounts/{account}`, for example `GET /v1/accounts/work/chats`.
Use the returned media links directly. `/healthz` stays at the root and
checks aggregate readiness. Unqualified paths require a configured default
account in managed mode. Single-account deployments keep their existing URLs.
Grants belong to the selected Telegram user. For an account-wide application, see [calling a reviewed TDLib method](bridge.md). The bridge requires both `--all-chats` and explicit `tdlib:client`. Creation methods also require `chats:create`.

## Read and paginate

Start with the [quick start](../README.md) to obtain an authorized chat ID and bearer token. This Bash function passes the token on stdin. It keeps the secret out of curl's command line.

```bash
read -rp 'Signed chat ID: ' chat
read -rsp 'Bearer token: ' token
printf '\n'
base=http://127.0.0.1:8787/v1
request_octogram() {
    printf 'Authorization: Bearer %s\n' "$token" |
        curl --disable --silent --show-error --fail-with-body --header @- "$@"
}
request_octogram "$base/chats/$chat/messages?limit=25&kind=audio"
```

| Request | Result |
| --- | --- |
| `GET /v1/chats` | Available granted chats, with no message previews |
| `GET /v1/chats/{id}` | Chat ID, title and type |
| `GET /v1/chats/{id}/messages` | Page with `data` and `next_before` |
| `GET /v1/chats/{id}/messages/{mid}` | One normalized message |
| `GET /v1/chats/{id}/messages/{mid}/media` | Original file as a download |
| `GET /v1/chats/{id}/messages/{mid}/stream` | Inline media for a browser player or image |
| `GET /v1/chats/{id}/messages/{mid}/thumbnail` | Available preview image |
| `POST /v1/chats/{id}/messages/{mid}/media/sign` | Temporary link to one download, stream or thumbnail |
| `GET /v1/chats/{id}/events` | Server-sent events for one chat |
| `POST /v1/chats/{id}/viewed` | Report messages actually displayed in chat history |
| `GET /v1/chats/{id}/sponsors` | [Channel display data and interactions](channel-display.md) |

- For account-wide discovery, pass `limit` (1–100) and `offset` (default 0) to `GET /v1/chats`. Follow `next_offset` until null. Explicit chat lists retain their unpaged default.
- IDs are decimal strings in normalized REST responses. Keep the sign. The TDLib bridge returns native JSON types. Message IDs are TDLib IDs, which can differ from numbers in public Telegram links. Always use the pair of chat ID and message ID.
- Results run newest to oldest. Request 1–100 entries with `limit` (default 30). Reuse `next_before` as the exclusive `before` cursor, keeping all other filters unchanged. Stop when the cursor is null. A short page can have a successor.
- Set `q` to URL-encoded search text and `kind` to `audio`, `voice`, `document`, `photo` or `video`. Omit both for normal history. A text attachment is a document.
- Message dates are Unix seconds. Plain text is in `text`, attachment descriptions in `caption`. The `media` object contains metadata, never a raw file ID or local path. The [PHP and Node.js clients](../examples/README.md) demonstrate paging and downloading files.
- `sender` can be a person, a channel or null. A public username permits a `profile_url`. Anonymous posts cannot be traced to the individual behind them. Sender identity in another chat is never resolved by following a forwarded message. `restricted` rows omit content and sender. Rich messages include visible text and button labels. Polls can include answer options, checklists include tasks and dice expose their value. Contact and location messages expose only the kind of content. Unsupported message types use `other`.

Send `{"message_ids":["27","28"]}` to `POST /v1/chats/{id}/viewed` with both `messages:read` and `messages:view` only for visible history items. Supply 1–100 distinct TDLib message IDs. A successful report returns 204 and may advance the account’s Telegram read position and view counts. Never report prefetches, notifications or [sponsored impressions](channel-display.md) here.

## Retrieve media

Read the relative paths from `media.download_url`, `media.stream_url` and `media.thumbnail_url`. A null path means that version is unavailable. Reading the message requires `messages:read`. The paths contain no credentials and accessing them requires `media:read`. The three file routes accept `HEAD` and a single byte range on `GET`. Invalid or unsatisfiable ranges return 416.

For a browser player, request a signed link on your backend with `media:read` and `media:sign`. The [media guide](media.md) covers signing, seeking, thumbnails and rendering in HTML. Sponsored media uses [separate routes](channel-display.md).

## Write with explicit permissions

Use a disposable chat and a separately authorized token for these examples. The [publishing guide](publishing.md) covers user-account posts and optional bot sends. Confirm the target first. The [permission matrix](permissions.md) names the required scopes.

```bash
# Send and capture the final Telegram message ID. This requires jq.
sent=$(request_octogram --json '{"text":"OctoGram test message"}' \
  "$base/chats/$chat/messages") || exit 1
mid=$(jq -er '.id' <<<"$sent") || exit 1

# Reply in this chat, then edit the original.
request_octogram --json "$(jq -nc --arg id "$mid" '{text:"Confirmed",reply_to:$id}')" \
  "$base/chats/$chat/messages"
request_octogram --request PATCH --json '{"text":"Updated test message"}' \
  "$base/chats/$chat/messages/$mid"

# Send a file chosen locally by the operator.
read -rp 'Path of a file to send: ' attachment
request_octogram --form "file=@$attachment" --form-string 'kind=document' \
  --form-string 'caption=Test document' "$base/chats/$chat/media"
```

| Operation under `/v1/chats/{id}` | Request body | Success |
| --- | --- | --- |
| `POST /messages` | JSON `text` or `content`, optional buttons, formatting, reply, topic and send options | 201 and receipt |
| `POST /albums` | Repeated multipart files and ordered JSON options | 201 and ordered IDs |
| `POST /forwards` | Source chat and message or story ID with both chats authorized | 201 and receipt |
| `POST /bot-messages` | Allowed Bot API method and parameters, separate bot required | 201 and Bot API message IDs |
| `POST /media` | Multipart `file`, optional `kind`, `caption` and `reply_to` | 201 and receipt |
| `PATCH /messages/{mid}` | JSON `text` | 200 and receipt |
| `DELETE /messages/{mid}` | Empty. Requests deletion for everyone. | 204 |
| `PATCH` on the chat itself | JSON with one of `title` or `description` | 204 |
| `PATCH /members/{user}` | JSON `action` set to `ban` or `unban` | 204 |

A receipt contains `chat_id` and `id`. Replies inherit the parent message's topic. A conflicting topic or unavailable reply target fails before sending. Deleting requires Telegram permission to delete for everyone. A ban can delete the user's message history. Unbanning does not add the user back.

Uploads accept one nonempty file up to 50 MiB with a plain filename. Select `document` (default), `photo`, `video`, `audio`, `voice`, `video_note`, `animation` or `sticker`. JSON bodies are limited to 64 KiB. Telegram can impose additional limits and rights checks.

## Listen for changes

For signed HTTP POST delivery, follow the [webhook guide](webhooks.md). To keep an SSE connection open instead, use the following command.

```bash
request_octogram --no-buffer "$base/chats/$chat/events"
```

Each SSE data frame has type `new`, `edited` or `deleted`, a string `chat_id` and an array of string `message_ids`. Fetch changed messages via the normal read routes. Multiple edits can generate more than one notification. Reconcile with history on a `resync` frame or reconnect. The live stream has no persistent replay queue. Expired or revoked grants close the stream on the next matching event or periodic access check. Use a server-side fetch client with a header, never a token in the query string.

## Error handling

Expect JSON such as `{"error":{"code":"access_denied"}}`. Invalid input returns 400, 413, 415 or 422. An invalid or expired token returns 401. Missing permissions return 403. Missing objects may return 404 or a Telegram request error. On 429, respect `Retry-After` and [request limits](permissions.md#request-limits). Upstream or availability failures return 502 or 503. A timeout after a write can leave delivery uncertain. **Check history before repeating any write.** OctoGram never retries a send automatically.
