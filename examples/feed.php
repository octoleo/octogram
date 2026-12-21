<?php
declare(strict_types=1);

// PHP 8.1+ CLI with ext-curl. Each stdout line is one complete JSON page.
if (PHP_SAPI !== 'cli') {
    http_response_code(404);
    exit;
}
umask(0077);

/** Stream to an open file when provided, otherwise return the JSON body. */
function request(string $url, string $token, $file = null): string
{
    $curl = curl_init($url);
    curl_setopt_array($curl, [
        CURLOPT_HTTPHEADER => ["Authorization: Bearer $token"],
        CURLOPT_FOLLOWLOCATION => false,
        CURLOPT_CONNECTTIMEOUT => 10,
        CURLOPT_TIMEOUT => 180,
        CURLOPT_RETURNTRANSFER => $file === null,
    ]);
    if ($file !== null) {
        curl_setopt($curl, CURLOPT_FILE, $file);
    }
    $result = curl_exec($curl);
    $status = curl_getinfo($curl, CURLINFO_RESPONSE_CODE);
    if ($result === false || $status !== 200) {
        throw new RuntimeException('Request failed', $status);
    }
    return is_string($result) ? $result : '';
}

function download(string $endpoint, string $token, string $dir, string $chat, object $message): void
{
    // Keep both the URL and local filename independent of attachment metadata.
    $id = $message->id ?? null;
    if (($message->chat_id ?? null) !== $chat || !is_string($id) || !preg_match('/^[1-9]\d*$/D', $id)) {
        throw new RuntimeException('Invalid message');
    }
    $path = "$dir/{$chat}_{$id}.audio";
    $file = @fopen($path, 'xb');
    if ($file === false) {
        throw new RuntimeException('Output file unavailable');
    }
    try {
        request("$endpoint/$id/media", $token, $file);
        if (!fflush($file)) {
            throw new RuntimeException('Cannot write audio');
        }
    } catch (Throwable $failure) {
        fclose($file);
        unlink($path);
        throw $failure;
    }
    fclose($file);
}

try {
    $base = rtrim(getenv('OCTOGRAM_URL') ?: 'http://127.0.0.1:8787', '/');
    $token = (string) getenv('OCTOGRAM_TOKEN');
    $chat = (string) getenv('OCTOGRAM_CHAT');
    $kind = getenv('OCTOGRAM_KIND') === false ? 'audio' : getenv('OCTOGRAM_KIND');
    $pages = getenv('OCTOGRAM_PAGES') === false ? '1' : getenv('OCTOGRAM_PAGES');
    $directory = (string) getenv('OCTOGRAM_DOWNLOAD_DIR');

    if (!preg_match('~^(?:https://[a-zA-Z0-9.-]+|https?://\[::1\]|http://127\.0\.0\.1)(?::\d{1,5})?$~D', $base)
        || !preg_match('/^\S+$/D', $token) || !preg_match('/^-?[1-9]\d*$/D', $chat)
        || !in_array($kind, ['audio', 'voice', 'document', 'photo', 'video', 'all'], true)
        || !preg_match('/^(?:[1-9]\d?|100)$/D', $pages)
        || ($directory !== '' && (!is_dir($directory) || (fileperms($directory) & 0077) !== 0))) {
        throw new InvalidArgumentException('Invalid settings');
    }

    $endpoint = "$base/v1/chats/$chat/messages";
    $query = ['limit' => 25];
    if ($kind !== 'all') {
        $query['kind'] = $kind;
    }
    for ($i = 0; $i < (int) $pages; ++$i) {
        $json = request($endpoint . '?' . http_build_query($query), $token);
        $page = json_decode($json, false, 512, JSON_THROW_ON_ERROR);
        if (!is_array($page->data ?? null) || !property_exists($page, 'next_before')) {
            throw new RuntimeException('Invalid page');
        }
        foreach ($page->data as $message) {
            if ($directory !== '' && in_array($message->type ?? null, ['audio', 'voice'], true)) {
                download($endpoint, $token, $directory, $chat, $message);
            }
        }
        echo json_encode($page, JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR), PHP_EOL;
        if ($page->next_before === null) {
            break;
        }
        if (!is_string($page->next_before) || !preg_match('/^[1-9]\d*$/D', $page->next_before)) {
            throw new RuntimeException('Invalid cursor');
        }
        $query['before'] = $page->next_before;
    }
} catch (Throwable $failure) {
    $status = $failure->getCode();
    $detail = $status >= 100 && $status <= 599 ? " (HTTP $status)" : '';
    fwrite(STDERR, "Feed request failed$detail. Check settings, permissions and output files.\n");
    exit(1);
}
