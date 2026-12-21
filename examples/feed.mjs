// Node.js 20+. Each stdout line is one complete JSON page.
import { open, stat, unlink } from 'node:fs/promises';
import { join } from 'node:path';
import { pipeline } from 'node:stream/promises';

const {
  OCTOGRAM_URL: base = 'http://127.0.0.1:8787',
  OCTOGRAM_TOKEN: token = '',
  OCTOGRAM_CHAT: chat = '',
  OCTOGRAM_KIND: kind = 'audio',
  OCTOGRAM_PAGES: pages = '1',
  OCTOGRAM_DOWNLOAD_DIR: directory,
} = process.env;

function check(ok, reason) {
  if (!ok) throw new Error(reason);
}

async function get(url) {
  const response = await fetch(url, {
    headers: { Authorization: `Bearer ${token}` },
    redirect: 'error',
    signal: AbortSignal.timeout(180_000),
  });
  check(response.status === 200 && response.body, `HTTP ${response.status}`);
  return response;
}

async function download(endpoint, message) {
  // Never trust an attachment's original filename or a URL in the feed.
  check(message.chat_id === chat && typeof message.id === 'string' && /^[1-9]\d*$/.test(message.id), 'Invalid message.');
  const path = join(directory, `${chat}_${message.id}.audio`);
  const file = await open(path, 'wx', 0o600);
  try {
    const response = await get(`${endpoint}/${message.id}/media`);
    await pipeline(response.body, file.createWriteStream());
  } catch (error) {
    await file.close();
    await unlink(path);
    throw error;
  }
}

async function main() {
  const url = new URL(base);
  const local = ['127.0.0.1', '[::1]'].includes(url.hostname);
  check(url.protocol === 'https:' || (local && url.protocol === 'http:'), 'Use HTTPS or loopback.');
  check(!url.username && !url.password && !url.search && !url.hash && url.pathname === '/', 'Use an origin URL.');
  check(/^\S+$/.test(token) && /^-?[1-9]\d*$/.test(chat), 'Set OCTOGRAM_TOKEN and OCTOGRAM_CHAT.');
  check(['audio', 'voice', 'document', 'photo', 'video', 'all'].includes(kind), 'Invalid kind.');
  check(/^(?:[1-9]\d?|100)$/.test(pages), 'Choose 1 to 100 pages.');
  if (directory) {
    const info = await stat(directory);
    check(info.isDirectory() && !(info.mode & 0o077), 'Use a private directory.');
  }

  const endpoint = `${url.origin}/v1/chats/${chat}/messages`;
  const params = new URLSearchParams({ limit: '25' });
  if (kind !== 'all') params.set('kind', kind);
  for (let i = 0; i < Number(pages); i++) {
    const response = await get(`${endpoint}?${params}`);
    const page = await response.json();
    check(Array.isArray(page.data), 'Invalid page.');
    for (const message of page.data) {
      if (directory && ['audio', 'voice'].includes(message.type)) {
        await download(endpoint, message);
      }
    }
    console.log(JSON.stringify(page));
    if (page.next_before === null) break;
    check(typeof page.next_before === 'string' && /^[1-9]\d*$/.test(page.next_before), 'Invalid cursor.');
    params.set('before', page.next_before);
  }
}

main().catch(error => {
  // Avoid emitting response bodies, user IDs, local paths or authorization headers.
  const status = /^HTTP \d{3}$/.test(error.message) ? ` (${error.message})` : '';
  console.error(`Feed request failed${status}. Check settings, permissions and output files.`);
  process.exitCode = 1;
});
