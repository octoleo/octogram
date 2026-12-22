# Play media and show previews

OctoGram serves the bytes. Your website chooses how to present them. A backend can read files directly with its bearer token. For a browser, have the backend issue a short-lived link and pass that link to an HTML player, image or download button. The browser never needs your OctoGram token.

## Choose a file

With `messages:read`, a message in history or a single-message response can contain the following `media` object.

```json
{
  "size": 24576000,
  "file_name": "sermon.mp3",
  "mime_type": "audio/mpeg",
  "duration": 1536,
  "height": null,
  "width": null,
  "title": "The Power of Faith",
  "performer": "John Smith",
  "download_url": "/v1/chats/-1001234567890/messages/10485760/media",
  "stream_url": "/v1/chats/-1001234567890/messages/10485760/stream",
  "thumbnail_url": null
}
```

The paths are relative to the OctoGram origin and contain no credentials. A null path means the requested version is unavailable. Text-only and restricted messages have `media: null`. Keep both IDs as strings.

| Field | Signing `kind` | What the browser receives |
| --- | --- | --- |
| `download_url` | `download` | Original bytes as an attachment, including documents |
| `stream_url` | `stream` | Audio, voice, video, video notes, animations or a full-size photo |
| `thumbnail_url` | `thumbnail` | A smaller photo, video cover, album art or other available preview image |

OctoGram selects the largest Telegram photo for the original and the smallest distinct, lower-resolution photo for the preview. A video can supply a cover or a static thumbnail. Audio can supply album art. Documents, animations and video notes may have a thumbnail. A voice note has none. If there is no preview, hide the image or use a local icon. OctoGram does not download the original to generate a preview.

## Issue a browser link

After authorizing the viewer, send an authenticated `POST` to `/v1/chats/{id}/messages/{mid}/media/sign`. The backend needs **both** `media:read` and `media:sign` for that chat. The JSON body requires `kind`. Optional `expires_in` is a whole number from 1 to 900 seconds and defaults to 300. The response contains `url`, a relative path with an opaque `ticket` query parameter, and `expires_at`, an absolute Unix timestamp in seconds. The earlier expiry of the grant or access token caps the lifetime.

Here is a local test using Bash, curl and jq. Choose a chat with an audio file. For a voice recording, change `kind=audio` to `kind=voice`. Run as the service user with shell tracing off. For [OIDC](oidc.md), use an access token with the same scopes.

```bash
(
  set -euo pipefail
  origin=http://127.0.0.1:8787
  read -rp 'Chat ID from octogram chats: ' chat
  token=$(octogram token create --name browser-test --chat "$chat" \
    --scope messages:read,media:read,media:sign --expires 1h)
  request_octogram() {
    printf 'Authorization: Bearer %s\n' "$token" |
      curl --disable --fail --silent --show-error --header @- "$@"
  }
  feed="$origin/v1/chats/$chat/messages"
  mid=$(request_octogram "$feed?kind=audio&limit=25" |
    jq -er 'first(.data[] | select(.media.stream_url != null) | .id)')
  result=$(request_octogram --json '{"kind":"stream","expires_in":300}' \
    "$feed/$mid/media/sign")
  unset token
  path=$(jq -er '.url' <<<"$result")
  printf 'url = "%s%s"\n' "$origin" "$path" |
    curl --disable --config - --fail --silent --show-error --range 0-1023 \
      --output /dev/null --dump-header -
)
```

The last request uses only the signed link. Expect `206 Partial Content` and a `Content-Range` header. A browser may reuse the same link for `HEAD` and subsequent seeks. Signing a thumbnail grants access to that preview alone.

## Render the result in PHP

This PHP 8.1+ example uses the cURL extension and a local OctoGram service. Set `OCTOGRAM_TOKEN` in the backend environment. Set `OCTOGRAM_MEDIA_ORIGIN` to the browser-facing HTTPS origin of your [reverse proxy](operations.md#http-boundary), for example `https://media.example.org`. Configure the origin on the server and keep it independent of the incoming Host header. For a browser on the same machine, `http://127.0.0.1:8787` also works.

Pass `octogramMediaHtml` a message decoded with `json_decode($json, true)` from a server-side OctoGram request. Check that the viewer is allowed to see that message first. Never sign arbitrary chat and message IDs supplied by visitors.

```php
<?php
function octogramMediaHtml(array $message): string
{
    $media = $message['media'] ?? null;
    if (empty($media['download_url'])) {
        return '';
    }
    if (!preg_match('~^/v1/chats/-?[0-9]+/messages/[0-9]+/media$~D', $media['download_url'])) {
        throw new RuntimeException('Unexpected OctoGram media path');
    }
    $origin = rtrim((string) getenv('OCTOGRAM_MEDIA_ORIGIN'), '/');
    $token = getenv('OCTOGRAM_TOKEN');
    if (!$token || ($origin !== 'http://127.0.0.1:8787'
        && !preg_match('~^https://[a-zA-Z0-9.-]+(:[0-9]+)?$~D', $origin))) {
        throw new RuntimeException('Check OctoGram media settings');
    }
    $url = static function (string $kind) use ($media, $origin, $token): string {
        $endpoint = 'http://127.0.0.1:8787' . $media['download_url'] . '/sign';
        $request = curl_init($endpoint);
        curl_setopt_array($request, [
            CURLOPT_RETURNTRANSFER => true,
            CURLOPT_FOLLOWLOCATION => false,
            CURLOPT_NOPROXY => '127.0.0.1',
            CURLOPT_TIMEOUT => 15,
            CURLOPT_HTTPHEADER => ["Authorization: Bearer $token", 'Content-Type: application/json'],
            CURLOPT_POSTFIELDS => json_encode(['kind' => $kind], JSON_THROW_ON_ERROR),
        ]);
        $json = curl_exec($request);
        if ($json === false || curl_getinfo($request, CURLINFO_RESPONSE_CODE) !== 200) {
            throw new RuntimeException('Cannot issue media link');
        }
        $path = json_decode($json, true, 512, JSON_THROW_ON_ERROR)['url'];
        if (!str_starts_with($path, $media[$kind . '_url'] . '?ticket=')) {
            throw new RuntimeException('Unexpected media link');
        }
        return htmlspecialchars($origin . $path, ENT_QUOTES | ENT_SUBSTITUTE, 'UTF-8');
    };

    if (!$media['stream_url']) {
        return '<a href="' . $url('download') . '">Download file</a>';
    }
    $src = $url('stream');
    $mime = strtolower(trim(explode(';', $media['mime_type'] ?? '', 2)[0]));
    if ($message['type'] === 'photo'
        || ($message['type'] === 'animation' && $mime === 'image/gif')) {
        $alt = htmlspecialchars($message['caption'] ?? '', ENT_QUOTES | ENT_SUBSTITUTE, 'UTF-8');
        return "<img src=\"$src\" alt=\"$alt\">";
    }
    if (in_array($message['type'], ['audio', 'voice'], true)) {
        return "<audio controls preload=\"none\" src=\"$src\"></audio>";
    }
    $poster = $media['thumbnail_url'] ? ' poster="' . $url('thumbnail') . '"' : '';
    return "<video controls preload=\"none\" src=\"$src\"$poster></video>";
}
```

A signed URL is a temporary credential. Keep the issuing response and HTML private, use `Cache-Control: private, no-store` and `Referrer-Policy: no-referrer`, and exclude query strings from logs. A restart, grant replacement or revocation invalidates links. A replaced file cannot be retrieved with the original ticket.

For long recordings and lazy loading, sign close to playback time. An existing response can finish after the URL expires, but each new request, including a seek, needs a valid link. OctoGram continues to check the issuing grant and access token deadline as it sends chunks. If the link expires, ask your backend for a fresh one, replace `src` and restore the previous playback position after metadata loads.

## Seek and troubleshoot

- Use one bearer header with `media:read` on an unsigned path **or** use the exact signed URL without an Authorization header. A media ticket cannot read messages or issue other tickets.
- `GET` returns `200` for a whole file. Single byte ranges such as `bytes=0-1023`, `bytes=1024-` or `bytes=-512` return `206`. OctoGram ignores unknown range units. `HEAD` ignores ranges and returns full-file headers without a body. `If-Range` selects the whole file because OctoGram supplies no validators.
- For streaming and seeking, OctoGram requests bounded chunks from TDLib when the file size is known. If Telegram omits the exact size, OctoGram must fetch the file first. No transcoding takes place. Unknown or unsafe inline formats fall back to a binary attachment. Offer a download link if a browser cannot decode a recording.
- `401` indicates an invalid or expired credential. `403` can mean missing scopes, a different chat or restricted content. `404` can mean a missing file or preview. Invalid, multiple or unsatisfiable ranges return `416` with `Content-Range: bytes */N`, where `N` is the actual length.

For a channel feed, also follow the [channel display requirements](channel-display.md). Sponsored attachments use separate endpoints.
