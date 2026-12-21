# Displaying Telegram channels

Telegram requires clients that display channels to support [official sponsored messages](https://core.telegram.org/api/terms#3-advertising-amp-monetization). OctoGram retrieves these separately from history. The client rendering the feed knows which posts a person actually saw. Polling OctoGram, prefetching a file or scrolling past an unseen post must never record a view or click.

## Grant access to one channel

A channel display client needs `messages:read` for posts, `media:read` for attachments and `sponsors:report` for genuine impressions and clicks. A service that only reads messages cannot report interactions. Use your channel ID from `octogram chats` and keep the bearer token on your server.

```bash
export OCTOGRAM_URL=http://127.0.0.1:8787
export CHAT_ID=-1001234567890
OCTOGRAM_TOKEN=$(octogram token create --name channel-display --chat "$CHAT_ID" \
  --scope messages:read,media:read,sponsors:report --expires 30d)
printf 'Authorization: Bearer %s\n' "$OCTOGRAM_TOKEN" | \
  curl --fail --silent --show-error --header @- \
  "$OCTOGRAM_URL/v1/chats/$CHAT_ID/sponsors"
```

An OIDC client uses the same scopes in both its access token and its local grant. Use HTTPS beyond loopback.

## Render and report

All paths below are relative to `/v1/chats/{id}`. Treat every identifier as a decimal string.

| Request | Scope | Purpose |
| --- | --- | --- |
| `GET /sponsors` | `messages:read` | Get the channel's current advertisements and spacing rules. |
| `GET /sponsors/{mid}/media` | `media:read` | Download a photo, animation or video attached to the advertisement. |
| `GET /sponsors/{mid}/photo` | `media:read` | Download the sponsor's profile photo. |
| `POST /sponsors/{mid}` | `sponsors:report` | Record an actual view or click. |

1. Fetch sponsors when opening a channel. The response includes `data` and `messages_between`. An empty array means there are no ads to show. If spacing is zero, show just one advertisement when the reader scrolls beyond the last post. Otherwise keep at least that many ordinary messages between ads.
2. For each entry, use its `id` as `{mid}` and display `label` as **Sponsored** or **Recommended**. Render `title`, `text` or `caption`, and `button_text` as plain text. Use `accent_color_id` if specified. Include a **Sponsor info** menu for any `sponsor.info` or `additional_info`. Open `sponsor.url` only after a user action, confirming external destinations as described in Telegram's display rules.
3. If `has_media` or `sponsor.has_photo` is true, fetch the corresponding attachment completely before displaying the entry. The `type` field indicates text, photo, video or animation. Provide a separate video expand control that opens fullscreen without following the sponsor's link.
4. Once the entire ad text is on screen, send `{"action":"view"}` with `Content-Type: application/json`. For a genuine click send `{"action":"click"}`. The optional booleans `is_media_click` and `from_fullscreen` default to false. Use the former for a media click and the latter only when the viewer expanded a video fullscreen before clicking.
5. If the advertisement expires, the media and interaction routes return HTTP 404. Refresh the list. Never substitute an ordinary message ID or replay a past interaction.

See Telegram's [sponsored message documentation](https://core.telegram.org/api/sponsored-messages) for the display and click rules. This API covers channel feeds. Separate placements in fullscreen channel video players and global search results are outside this endpoint. OctoGram's interaction endpoint records impressions and clicks only. It does not file moderation complaints.
