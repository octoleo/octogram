# Publish from a remote application

Use the signed chat ID returned by `octogram chats` for a user, group or channel. A Telegram **user account** sends messages from `/messages`, `/media`, `/albums` and `/forwards`. Telegram checks that account's rights, subscription, privacy settings, chat type and current limits. With a separate bot identity, [the bot route](api.md) can publish bot keyboards and callback actions.

Issue a short-lived token for a disposable test chat. Run these commands on the OctoGram host.

```bash
read -rp 'Test chat ID: ' chat
token=$(octogram token create --name publisher --chat "$chat" \
  --scope messages:send,media:send --expires 1h) || exit 1
```

For a remote client store the token in its secret manager and set the API base URL to your HTTPS deployment. The Bash examples below use the local listener. **Every successful request publishes a real message.** Skip any examples you do not want to send.

```bash
base=http://127.0.0.1:8787/v1
publish_octogram() {
    local route="$1"
    shift
    printf 'Authorization: Bearer %s\n' "$token" |
        curl --disable --silent --show-error --fail-with-body --header @- \
        "$@" "$base/chats/$chat/$route"
}
```

A successful send returns HTTP 201 with decimal strings `chat_id` and `id`. Albums return `chat_id` and ordered `ids`. OctoGram waits for final Telegram IDs before reporting success. A timeout, interrupted connection or failed album can leave the outcome uncertain. Check history before retrying. The write-only grant above cannot read history.

## Text, formatting and buttons

`POST /v1/chats/{id}/messages` requires `messages:send`. Supply either `text` or a structured `content` object. These examples are independent.

```bash
publish_octogram messages --json '{"text":"The session is open.","silent":true}'
publish_octogram messages --json '{
  "text":"<b>Agenda</b>\n<a href=\"https://example.org/agenda\">Read it here</a>",
  "format":"html",
  "link_preview":true
}'
publish_octogram messages --json '{
  "text":"Choose an action",
  "buttons":[[
    {"text":"Open agenda","url":"https://example.org/agenda","style":"primary"},
    {"text":"Copy code","copy_text":"OPEN24"}
  ]]
}'
```

- Text accepts up to 4096 characters including markup. `format` defaults to `plain`. TDLib parses Telegram `html` or `markdown_v2` and validates entities. `link_preview` defaults to false. Text edits with `PATCH /messages/{mid}` accept `text`, `format` and `link_preview` and require `messages:edit`.
- Optional `reply_to` is a positive TDLib message ID string from this chat. A reply inherits the original topic. Optional `topic_id` is a positive 32-bit forum topic ID string. Conflicting IDs fail. Use `silent:true` to disable notifications or `effect_id` with a positive decimal ID string for a supported private-chat effect.
- A set of `buttons` turns plain text or a supported upload into a Telegram rich message. It also works with `content.type` set to `rich`. Use 1–10 rows with 1–8 buttons per row. Each needs `text` (1–64 characters) and **one** action. Choose an HTTPS `url` without embedded credentials, `copy_text` (1–256 characters) or a positive decimal `user_id` string to open a profile. Optional `style` is `default`, `primary`, `success` or `danger`.
- Rich messages use [TDLib blocks and user-account buttons](https://github.com/tdlib/td/blob/ba53e6aefe05047ca11c476bfad519c5d580e7d5/td/generate/scheme/td_api.tl#L5013-L5020). Use plain text with buttons and leave link previews off. A URL opens in the recipient's client. A copy button copies text there. Neither sends a callback to OctoGram. For bot-only callbacks use `/bot-messages` with the appropriate bot grant.

## Structured messages

```bash
publish_octogram messages --json '{
  "content":{"type":"rich","blocks":[
    {"type":"heading","size":2,"text":"Field report"},
    {"type":"paragraph","text":"Full results are available."},
    {"type":"divider"},
    {"type":"footer","text":"Research team"}
  ]},
  "buttons":[[{"text":"Read report","url":"https://example.org/report"}]]
}'
publish_octogram messages --json '{
  "content":{"type":"poll","question":"Choose a meeting day",
             "options":["Monday","Tuesday"],"multiple":true}
}'
```

Use one of the following shapes in `content`. The [OpenAPI schema](openapi.yaml) lists field bounds. Telegram may impose tighter limits.

| Type | Required fields and optional behavior |
| --- | --- |
| `rich` | 1–64 `blocks`. Each uses `type` equal to `paragraph`, `quote`, `footer`, `heading`, `preformatted` or `divider`. All except dividers take `text`. Headings also need `size` from 1 to 6. Preformatted blocks take `language`, which may be empty. |
| `poll` | `question` and 2–12 strings in `options`. Defaults to anonymous and single-choice. Optional `anonymous`, `multiple`, `shuffle`, `open_period` in seconds. For quizzes provide `correct_option_ids` as increasing zero-based integers and optionally `explanation`. Several correct answers require `multiple:true`. Channels require anonymous voting. |
| `checklist` | `title`, 1–30 single-line `tasks`, optional `allow_add` and `allow_mark`. Requires Premium and a supported chat. |
| `location` | Numeric `latitude` and `longitude`. Optional `live_period` from 60 to 86400 seconds starts a live location with the given coordinates. OctoGram does not track a device or update its position automatically. |
| `venue` | Numeric `latitude`, `longitude`, string `title` and `address`. |
| `contact` | `phone_number`, `first_name` and optional `last_name`. Supply the contact details directly. |
| `dice` | `emoji` equal to 🎲, 🎯, 🏀, ⚽, 🎳 or 🎰. |
| `game` | `bot_user_id` as a positive decimal string and the game's `short_name`. Telegram excludes channels. |

## Upload a file or an album

`POST /v1/chats/{id}/media` and `POST /v1/chats/{id}/albums` both require `messages:send` and `media:send`. Both accept multipart fields `reply_to` and `topic_id`. Send actual file bytes and a plain filename of up to 200 UTF-8 bytes. The combined file limit is 50 MiB per request. OctoGram checks the grant again after receiving the files.

```bash
read -rp 'Photo path: ' photo
publish_octogram media --form "file=@$photo" --form-string 'kind=photo' \
  --form-string 'caption=Today’s report' \
  --form-string 'options={"silent":true,"buttons":[[{"text":"Open","url":"https://example.org/"}]]}'

read -rp 'Second photo path: ' second
publish_octogram albums --form "file=@$photo" --form "file=@$second" \
  --form-string 'options={"items":[{"kind":"photo","caption":"Before"},{"kind":"photo","caption":"After"}]}'
unset token
```

For **one file**, use a single `file`, optional `kind`, `caption` (up to 1024 characters) and a JSON string in `options` (up to 4096 bytes). Options include `silent`, `effect_id` and these kind-specific fields.

| Kind | Media options |
| --- | --- |
| `document` (default) | Original file, with optional caption. |
| `audio` | `duration` in seconds, `title`, `performer`. |
| `photo` | `width`, `height`, `spoiler`, `caption_above`. |
| `video` | Photo options plus `duration` and `streaming`. Use a suitable H.264 MP4. |
| `animation` | Photo options plus `duration`. |
| `voice` | `duration`. Use mono OGG/Opus, MP3 or M4A. |
| `video_note` | Required square side `length` from 1 to 640 pixels, optional `duration` up to 60 seconds. Use a prepared circular H.264 MP4. |
| `sticker` | `width`, `height`, `emoji`. |

Stickers and video notes have no caption or buttons. Other kinds accept caption `format` or rich `buttons`. Buttons require a plain caption and disable above-media caption placement. Clients should prepare the original files in the correct format. OctoGram does no transcoding.

For **an album**, repeat `file` 2–10 times and send one `options` JSON string up to 48 KiB. Supply an `items` array in file order. Each item has `kind`, optional `caption` and optional media `options`. Combine photos and videos, or use all audio or all documents. Use the same `caption_above` for every item. Set `silent` and `effect_id` once at album level. Albums do not accept buttons.

## Forward within authorized chats

`POST /v1/chats/{id}/forwards` requires `messages:forward`, `messages:read` and `media:read` on the source plus `messages:send` and `media:send` on the destination. The same token must cover both chats. Send a signed decimal string `from_chat_id` and exactly one of `message_id` or `story_id` as a string. Set `copy:true` for a permitted message copy without attribution. Stories only support forwarding. Optional `silent` and `topic_id` apply to the destination.

Protected content stays restricted. OctoGram does not accept arbitrary TDLib operations, server paths, raw media IDs, paid sends, wagers or purchases through these user-account endpoints.

## Publish callback buttons as a bot

Configure `OCTOGRAM_BOT_TOKEN` on the serving process from a secret store and
restart. Without it, the endpoint is disabled. The existing TDLib user
session is still required. The **bot** must have permission in the destination
and can have a different set of chats from the user. Choose an explicit chat
grant whenever possible. A bot may have access to chats the user cannot see.

Use the Bash function above and a separate grant for this example.

```bash
token=$(octogram token create --name reviews --chat "$chat" \
  --scope messages:send,bots:send --expires 1h) || exit 1
publish_octogram bot-messages --json '{
  "method":"sendMessage",
  "params":{"text":"Accept review 17?",
    "reply_markup":{"inline_keyboard":[[
      {"text":"Accept","callback_data":"accept:17"},
      {"text":"Details","url":"https://example.org/reviews/17"}
    ]]}}
}'
unset token
```

`POST /v1/chats/{id}/bot-messages` accepts a JSON `method` and `params`
using [Telegram Bot API field names](https://core.telegram.org/bots/api).
OctoGram supplies the only `chat_id`. Use a JSON object for `reply_markup`
and, for a same-chat reply, `reply_parameters` with a positive numeric
Bot API `message_id`. The reply to a successful request is
`{"chat_id":"-42","bot_message_ids":["17"]}`. Bot API message IDs are
distinct from TDLib IDs. This endpoint never falls back to the user account.

| Required permissions on the destination | Supported methods |
| --- | --- |
| `messages:send` and `bots:send` | `sendMessage`, `sendContact`, `sendLocation`, `sendVenue`, `sendDice`, `sendPoll` without media |
| Both above plus `media:send` | `sendPoll` with media, `sendRichMessage`, `sendPhoto`, `sendVideo`, `sendLivePhoto`, `sendVideoNote`, `sendAnimation`, `sendAudio`, `sendVoice`, `sendDocument`, `sendSticker`, `sendMediaGroup`, `sendGame`, `sendWidget`, `sendSharedWidget` |

Supply existing bot file IDs or Telegram-supported URLs for bot media.
Bot uploads via multipart, paid broadcasts, invoices, paid content,
business identities, ephemeral recipients, cross-chat replies, and
arbitrary API methods are excluded. Telegram validates content, markup,
message types, target capabilities and bot rights.

A callback button sends a callback query to the **bot's own update handler**.
Use your existing bot handler to validate the actor and action and answer
the callback. OctoGram leaves the bot's polling or Telegram webhook setup
untouched. [OctoGram webhooks](webhooks.md) monitor the user account's chat
messages and do not capture bot callback queries.
