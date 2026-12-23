# Use OctoGram as a TDLib client

An operator-controlled backend can call `POST /v1/tdlib/{method}` as the signed-in **Telegram user**. Use the [scoped REST endpoints](api.md) for consumers that should read only one channel, post only to selected groups or download specific media. The bridge is an account-wide client with permission to read conversations, send, edit, delete, invite and administer chats wherever Telegram permits those actions.

## Choose a grant

The bridge requires `--all-chats` and explicit `tdlib:client`. A selected-chat grant cannot use the bridge. Even `--all-scopes` excludes this capability. For OIDC the local grant and the access token must both include it. Creating a new group, channel or community and upgrading a basic group also require `chats:create`. Ordinary REST routes retain their own scope checks.

On the service host, issue a short-lived grant for the account running this listener. The examples use a configured account named `work`. Omit `--account work` for the default account.

```bash
token=$(octogram --account work token create --name trusted-client \
  --all-chats --scope tdlib:client --expires 15m) || exit 1
```

This credential is powerful. Keep it in a backend secret store. Use HTTPS for remote requests. Operator configuration, login, phone verification, account credentials and grant management stay outside the bridge. The [permissions guide](permissions.md) covers revocation, account binding and rate limits.

## Discover the methods on this build

The installed binary lists the declarations for its [pinned TDLib version](tdlib.md). This local command needs no Telegram session.

```bash
octogram capabilities | jq '.sendMessage, .inputMessageText, .createNewSupergroupChat'
octogram capabilities | jq -r 'to_entries[] |
  select(.value.policy == "client" or .value.policy == "create") | .key'
```

`client` and `create` are the only callable policies. `type` entries describe data constructors. `event` entries are eligible for filtered [account updates](webhooks.md). Other entries document methods or updates reserved for the operator, the local device, bots, private state, value transfers or testing. The method name is case-sensitive. New TDLib methods remain inaccessible until reviewed.

## Make a call

Provide one JSON object with the method's named arguments. Use `{}` for a method with no arguments. The route supplies `@type`. If present at the top level, it must match the method. Include `@type` for nested values that have multiple possible constructors, such as `MessageSender` or `InputMessageContent`. The bridge fills in omitted constructor names for concrete types such as `formattedText`.

The following Bash function passes the credential and JSON through separate file descriptors. The first two calls are read-only.

```bash
base=http://127.0.0.1:8787/v1/tdlib
td_request() {
    local method="$1" payload="$2"
    curl --disable --silent --show-error --fail-with-body \
        --header @<(printf 'Authorization: Bearer %s\n' "$token") \
        --json @- "$base/$method" <<<"$payload"
}
td_request getMe '{}'
read -rp 'Signed cloud chat ID: ' chat
td_request getChatHistory "$(jq -nc --arg chat "$chat" \
  '{chat_id:$chat,from_message_id:0,offset:0,limit:10,only_local:false}')"
```

Use canonical decimal strings or integers for IDs. Output follows TDLib JSON conventions. In particular, 64-bit integers are normally decimal strings. Boolean values are JSON booleans. TDLib bytes use standard Base64. The request limit is 64 KiB, nesting is bounded to 24 levels and vectors and page limits are capped at 1000. Telegram may impose smaller limits.

## Create a channel and invite members

These examples change the live account. Run them only when you intend to create a channel and invite a consenting user. The grant in the first example excludes creation, so use a separate credential for this step.

```bash
token=$(octogram --account work token create --name trusted-creator \
  --all-chats --scope tdlib:client,chats:create --expires 15m) || exit 1
created=$(td_request createNewSupergroupChat \
  '{"title":"Project notices","is_channel":true,"description":"Team announcements"}') || exit 1
chat=$(jq -er '.id | tostring' <<<"$created") || exit 1
read -rp 'Telegram user ID to invite: ' user
td_request addChatMember "$(jq -nc --arg chat "$chat" --arg user "$user" \
  '{chat_id:$chat,user_id:$user,forward_limit:0}')"
```

Set `is_channel:false` for a supergroup. A basic group uses `createNewBasicGroupChat` with `title` and `user_ids` and returns `chat_id`. Inspect `failed_to_add_members` after invitations. Privacy rules may prevent direct additions. To create an invitation requiring admin approval, use `createChatInviteLink` with `chat_id`, `name` and `creates_join_request:true`. Treat the returned invite link as private.

## Choose a sender and publish

```bash
td_request getChatAvailableMessageSenders "$(jq -nc --arg chat "$chat" '{chat_id:$chat}')" |
  jq '.senders[] | {sender, needs_premium}'
```

A sender choice belongs to **this account in this chat**. It affects subsequent posts from other consumers using that identity. Coordinate the change before using `setChatMessageSender`. Pass `chat_id` and `message_sender_id` equal to a returned `sender` object. OctoGram checks the available list again before changing it. Telegram applies eligibility and subscription checks. Restore the previous sender explicitly if needed. The bridge does not silently switch identities around a single send.

A regular user can publish text, rich blocks, polls and other supported inputs. This example sends one message.

```bash
td_request sendMessage "$(jq -nc --arg chat "$chat" '{
  chat_id:$chat,
  options:{disable_notification:true},
  input_message_content:{
    "@type":"inputMessageText",
    text:{text:"The agenda is ready.",entities:[]},
    link_preview_options:{is_disabled:true}
  }
}')"
```

A 200 indicates a TDLib result. A message with `sending_state` set to `messageSendingStatePending` has a temporary ID. Match `updateMessageSendSucceeded` or `updateMessageSendFailed` by chat and `old_message_id`. The [publishing endpoints](publishing.md) wait for final receipts and support multipart uploads and albums. Check history before retrying a write after a timeout.

For `forwardMessages`, send `chat_id`, `from_chat_id` and 1–100 strictly increasing `message_ids`. Other methods accept at most ten nested `inputMessageForwarded` references per call. OctoGram looks up the sources in batches and rejects the entire request if any source is missing, protected, expiring, pending or scheduled. This also applies when copying a message. Telegram checks final permissions and can return null for individual messages it could not forward.

Other operations use the same endpoint and credentials.

| Method | Arguments |
| --- | --- |
| `editMessageText` | `chat_id`, `message_id`, `input_message_content` with the same typed text shape as above |
| `addMessageReaction` | `chat_id`, `message_id`, `reaction_type` such as `{"@type":"reactionTypeEmoji","emoji":"👍"}` |
| `setPollAnswer` | `chat_id`, `message_id`, `option_ids` with zero-based option numbers |
| `stopPoll` | `chat_id`, `message_id` for a poll the user can close |
| `getCallbackQueryAnswer` | `chat_id`, `message_id`, `payload` with `@type` set to `callbackQueryPayloadData` and `data` copied from a visible button, or a matching game payload |
| `getCurrentState` | `{}` to inspect the current filtered update snapshot |

A callback **acts on a bot button**. OctoGram checks the original message and action and rejects password-protected, scheduled, pending or unavailable callbacks. Review the button before invoking it. Publishing bot keyboards uses a [separate bot identity](publishing.md). Unset the test token when finished.

```bash
unset token
```

## Filtering and errors

The bridge validates arguments against the bundled schema and rejects unknown fields, nested requests, client-supplied correlation IDs, paid actions and file inputs. Uploads go through the scoped media API. TDLib checks rights and method-specific constraints.

Only known result fields are returned. Telegram service and verification chats, secret chats, credentials, local paths, raw file handles, drafts, quoted message previews, phone numbers and raw upstream errors are filtered. Protected, expiring and sensitive messages may have only their IDs and delivery metadata. Callers must tolerate omitted fields. A filtered list can contain fewer items than Telegram's reported total.

`getCurrentState` and account webhooks use the same update policy. Only `updateNewMessage.message` may include a message body. Other change notifications provide metadata. Read the message again for the latest permitted content. Callback data and private invitation links are excluded from these updates.

A malformed request returns HTTP 400, 413, 415 or 422. Authentication failures return 401, denied actions 403, and unknown methods 404. Back off on 429 and respect `Retry-After`. A Telegram error or unavailable service can return 502 or 503. OctoGram returns its own error codes to avoid disclosing Telegram error details.
