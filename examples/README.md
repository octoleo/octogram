# Read a Telegram feed

Run either client from the repository root. Use PHP 8.1 or later with the cURL extension, or Node.js 20 or later. Neither client requires a package install. Both write one complete JSON page per line to standard output. Treat this output as private.

Use a signed chat ID from `octogram chats`. The following Bash commands create a one-hour local token for that chat. Run them as the service user with the same OctoGram state directory.

```bash
umask 077
read -rp 'Telegram chat ID to read? ' OCTOGRAM_CHAT
export OCTOGRAM_CHAT
OCTOGRAM_TOKEN=$(octogram token create --name audio-feed \
  --chat "$OCTOGRAM_CHAT" --scope messages:read,media:read --expires 1h)
export OCTOGRAM_TOKEN
php examples/feed.php > feed.jsonl
```

For an OIDC-only deployment, use an identity with a matching local chat grant. Obtain its access token with `OCTOGRAM_TOKEN=$(octogram oidc-login --scope messages:read,media:read)` and export it. To run the JavaScript client against the same chat, use the following command.

```bash
OCTOGRAM_PAGES=3 node examples/feed.mjs > older-and-recent.jsonl
```

Both clients request up to 25 messages per page, newest first, and pass the returned `next_before` cursor unchanged. They stop on a null cursor or after the requested number of pages. A short page can still have a successor.

| Environment variable | Purpose |
| --- | --- |
| `OCTOGRAM_URL` | Defaults to `http://127.0.0.1:8787`. Use an HTTPS origin for a remote instance. Redirects are refused. |
| `OCTOGRAM_CHAT` | Required signed decimal chat ID. |
| `OCTOGRAM_TOKEN` | Required bearer credential with `messages:read` for that chat. Keep credentials server-side and out of browser bundles. |
| `OCTOGRAM_KIND` | Defaults to `audio`. Also accepts `voice`, `photo`, `video`, `document` and `all` for unfiltered history. |
| `OCTOGRAM_PAGES` | Defaults to one page. Valid range is 1–100. |
| `OCTOGRAM_DOWNLOAD_DIR` | Optional private directory for audio and voice files. Downloads also require `media:read`. |

## Save audio

```bash
OCTOGRAM_DOWNLOAD_DIR=$(mktemp -d)
export OCTOGRAM_DOWNLOAD_DIR
node examples/feed.mjs > "$OCTOGRAM_DOWNLOAD_DIR/feed.jsonl"
unset OCTOGRAM_TOKEN
```

Downloads stream to a new file named `CHATID_MESSAGEID.audio` with the original bytes. No transcoding takes place. Use the message's media metadata to identify its format. Both clients refuse to overwrite files, so choose an empty directory for each run. HTTP errors cause a nonzero exit. Earlier pages and completed files remain available.

These examples retrieve data for server-side use. A client displaying channels must also implement [Telegram's sponsored-message presentation](../docs/channel-display.md) and report genuine interactions.
