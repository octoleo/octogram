// End-to-end pairing with a local TDLib fixture. No Telegram or identity provider required.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { deviceKey, proof, publicOrigin, thumbprint } from './dpop.mjs';
import { once } from 'node:events';
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

process.umask(0o077);
const root = fileURLToPath(new URL('..', import.meta.url));
const exe = resolve(process.argv[2] || join(process.env.CARGO_TARGET_DIR || join(root, 'target'), 'debug/octogram'));
const home = mkdtempSync(join(tmpdir(), 'octogram-applications-'));
const stateDir = join(home, 'state');
const fixture = join(home, 'tdjson.so');
const env = { PATH: process.env.PATH, HOME: home, OCTOGRAM_TDLIB: fixture };
const credentials = { TELEGRAM_API_ID: '12345', TELEGRAM_API_HASH: '0123456789abcdef0123456789abcdef' };
const phone = '+12345678901';
const password = 'fixture-password';
const email = 'test@example.invalid';
const reader = '/v1/applications/reader';
const digest = '/v1/applications/digest';
const receiver = {
  name: 'notify', url: 'https://example.org/private-notice', chat: -42, secret: randomBytes(32).toString('hex')
};
let manager, closed, logs, origin;

function checkPrivacy(text) {
  for (const secret of [credentials.TELEGRAM_API_HASH, phone, password, email, receiver.secret,
    '/private-notice', 'private-number', 'private-email', 'private-hint', 'private-error-details']) {
    assert(!text.includes(secret), 'private fixture data appeared in logs or an HTTP response');
  }
}

function cli(args, extra = {}) {
  const output = execFileSync(exe, ['--state-dir', stateDir, ...args], {
    env: { ...env, ...extra }, encoding: 'utf8', timeout: 15000, stdio: ['ignore', 'pipe', 'pipe']
  });
  checkPrivacy(output);
  return output.trim();
}

function registerReader() {
  const file = join(home, 'receivers.json');
  const scopes = 'chats:read,messages:read,messages:view,events:read,media:read';
  function create(hook, allowed = scopes) {
    writeFileSync(file, JSON.stringify([hook]), { mode: 0o600 });
    cli(['application', 'create', 'reader', '--name', 'Reader', '--public', '--chat', '-42',
      '--scope', allowed, '--webhooks', file]);
  }
  for (const [reason, changes, allowed] of [
    ['ungranted chat', { chat: 314 }],
    ['unsigned receiver', { secret: undefined }],
    ['account-wide updates', { chat: undefined, account_updates: true }],
    ['message content', { payload: 'message' }],
    ['missing events:read', {}, 'messages:read']
  ]) {
    assert.throws(() => create({ ...receiver, ...changes }, allowed), err => err.status === 1, reason);
  }
  create(receiver);
}

async function start(mode, enabled = true) {
  logs = '';
  manager = spawn(exe, ['--state-dir', stateDir, 'serve', '--managed', '--listen', '127.0.0.1:0'], {
    env: { ...env, OCTOGRAM_FIXTURE: mode, ...(enabled && { OCTOGRAM_APPLICATIONS_ORIGIN: publicOrigin }) },
    stdio: ['ignore', 'ignore', 'pipe']
  });
  closed = once(manager, 'close');
  manager.stderr.on('data', chunk => { logs += chunk; });
  for (let i = 0; i < 200 && manager.exitCode === null; i++) {
    const address = /OctoGram listening on (127\.0\.0\.1:[0-9]+)/.exec(logs);
    if (address) {
      origin = 'http://' + address[1];
      return;
    }
    await wait(50);
  }
  throw Error('managed listener failed to start');
}

async function stop() {
  if (!manager) return;
  manager.kill('SIGTERM');
  const kill = setTimeout(() => manager.kill('SIGKILL'), 45000);
  try {
    const [status] = await closed;
    checkPrivacy(logs);
    assert.equal(status, 0, 'managed listener failed');
  } finally {
    clearTimeout(kill);
    manager = undefined;
  }
}

async function request(path, {
  key, token, body, method = body === undefined ? 'GET' : 'POST', headers = {}, expected = 200
} = {}) {
  const response = await fetch(origin + path, {
    method, body: JSON.stringify(body), redirect: 'error', signal: AbortSignal.timeout(15000),
    headers: {
      ...(body && { 'Content-Type': 'application/json' }),
      ...(token && { Authorization: 'DPoP ' + token }),
      ...(key && { DPoP: proof(key, method, path, token) }),
      ...headers
    }
  });
  assert([expected].flat().includes(response.status),
    method + ' ' + path + ' expected ' + expected + ', got ' + response.status);
  assert.match(response.headers.get('cache-control') || '', /no-store/);
  if (response.headers.get('content-type')?.startsWith('text/event-stream')) return response;
  const text = await response.text();
  checkPrivacy(text);
  if (!response.ok) return;
  return text ? JSON.parse(text) : {};
}

// A newly committed profile is discovered asynchronously by the supervisor.
async function history(device) {
  const path = device.api_base + '/chats/-42/messages?limit=1';
  for (let i = 0; i < 80; i++) {
    const page = await request(path, { key: device.key, token: device.access_token, expected: [200, 404, 503] });
    if (page) {
      assert.equal(page.data[0].text, 'hello');
      return path;
    }
    await wait(250);
  }
  throw Error('paired worker did not become ready');
}

async function begin(app, method, key) {
  const info = await request(app);
  assert(info.registration_open);
  const pair = await request(app + '/pair', { key, body: { method, revision: info.revision } });
  assert.equal(pair.state, 'starting');
  assert(pair.expires_in > 0 && pair.interval > 0);
  assert(pair.pairing_token && !pair.access_token && !pair.refresh_token);
  return pair.pairing_token;
}

async function pairDevice(app, method, { key = deviceKey(), withEmail = false } = {}) {
  const token = await begin(app, method, key);
  const answers = { phone, email_address: email, email_code: '54321', code: '12345', password };
  const stages = method === 'qr' ? [] :
    withEmail ? ['phone', 'email_address', 'email_code', 'code', 'password'] : ['phone', 'code', 'code', 'password'];
  const codes = new Set();
  let body = {};
  for (let i = 0; i < 80; i++) {
    const reply = await request(app + '/next', { key, token, body });
    const { state } = reply;
    if (state === 'ready') {
      assert.deepEqual(stages, []);
      if (method === 'qr') {
        assert.deepEqual([...codes], ['tg://login?token=fixture_first', 'tg://login?token=fixture_second']);
      }
      assert.equal(reply.token_type, 'DPoP');
      assert(reply.device_id && reply.access_token && reply.refresh_token && reply.expires_in > 0);
      assert(reply.scope.includes('messages:read') && !reply.scope.includes('messages:send'));
      assert.match(reply.api_base, /^\/v1\/accounts\/dev_[a-zA-Z0-9_-]+$/);
      await request(app + '/next', { key, token, body: {}, expected: 401 });
      return { ...reply, key };
    }
    assert(!reply.access_token && !reply.refresh_token);
    body = {};
    if (state === 'qr') {
      assert.equal(method, 'qr');
      codes.add(reply.qr_url);
    } else if (state !== 'starting' && state !== 'pending') {
      assert.equal(state, stages.shift(), 'unexpected Telegram challenge');
      if (state === 'code') assert.equal(reply.delivery, 'telegram');
      if (state === 'code' || state === 'email_code') assert.equal(reply.length, 5);
      // Exercise a recoverable rejection before the correct code.
      const wrong = state === 'code' && stages[0] === 'code';
      if (state === 'code' && !wrong && !withEmail) assert.equal(reply.error, 'invalid_answer');
      body = { state, value: wrong ? '00000' : answers[state] };
    }
    await wait(250);
  }
  throw Error('pairing timed out');
}

async function cancelPairing(info) {
  const key = deviceKey();
  const body = { method: 'phone', revision: info.revision };
  await request(reader + '/pair', { body, expected: 401 });
  await request(reader + '/pair', { key, body, headers: { Authorization: 'Bearer og_test' }, expected: 401 });
  await request(reader + '/pair', { key, body: { ...body, revision: 'superseded' }, expected: 403 });
  const token = await begin(reader, 'phone', key);
  await request(reader + '/next', { key: deviceKey(), token, body: {}, expected: 401 });
  await request(reader + '/cancel', { key, token, body: {}, expected: 204 });
  await request(reader + '/next', { key, token, body: {}, expected: 401 });
  assert.deepEqual(JSON.parse(cli(['account', 'list'])), []);
}

async function permissions(device) {
  const { key, access_token: token, api_base: base } = device;
  const path = await history(device);
  const headers = { DPoP: proof(key, 'GET', path, token) };
  await request(path, { token, headers });
  await request(path, { token, headers, expected: 401 });
  await request(path, { token, key: deviceKey(), expected: 401 });
  await request(path, { headers: { Authorization: 'Bearer ' + token }, expected: 401 });
  await request(base + '/chats/314', { key, token, expected: 403 });
  await request(base + '/chats/-42/messages', { key, token, body: { text: 'denied' }, expected: 403 });
  await request(base + '/tdlib/getMe', { key, token, body: {}, expected: 403 });
  await request(base + '/chats/-42/messages/18/stream', { key, token, method: 'HEAD' });
  await request(base + '/chats/-42/messages/18/media/sign', { key, token, body: { kind: 'stream' }, expected: 403 });
  await request(base + '/chats/-42/viewed', { key, token, body: { message_ids: ['17'] }, expected: 204 });
}

async function rotate(device) {
  const { key, refresh_token } = device;
  const path = reader + '/refresh';
  const body = { refresh_token };
  await request(path, { body, key: deviceKey(), expected: 401 });
  const events = await request(device.api_base + '/chats/-42/events', { key, token: device.access_token });
  const rotated = await request(path, { key, body });
  assert(rotated.refresh_token && rotated.refresh_token !== refresh_token);
  assert(rotated.access_token && rotated.access_token !== device.access_token);
  assert.equal(rotated.device_id, device.device_id);
  await request(device.api_base + '/chats', { key, token: device.access_token, expected: 401 });
  await request(path, { key, body, expected: 401 });
  // No fixture messages arrive. Rotation must close even an idle stream.
  await events.text();
  const current = { ...device, ...rotated };
  await history(current);
  return current;
}

async function verify() {
  execFileSync('cc', ['-shared', '-fPIC', '-pthread', '-Wall', '-Wextra', '-Werror',
    join(root, 'tests/tdjson.c'), '-o', fixture]);
  cli(['application', 'credentials'], credentials);
  registerReader();
  const digestKey = deviceKey();
  cli(['application', 'create', 'digest', '--name', 'Digest', '--key-thumbprint', thumbprint(digestKey), '--chat', '-42',
    '--scope', 'chats:read,messages:read']);
  assert.equal(JSON.parse(cli(['application', 'list'])).length, 2);

  await start('pair', false);
  await request(reader, { expected: 404 });
  await stop();

  await start('pair');
  const info = await request(reader);
  assert.equal(info.client_id, 'reader');
  assert.equal(info.name, 'Reader');
  assert.deepEqual(info.webhook_origins, ['https://example.org']);
  assert(info.allowed.includes('messages:read') && info.denied.includes('messages:send'));
  assert(!info.chat_ids && !info.profile && !info.keys && !info.api_id);
  cli(['application', 'create', 'gated', '--name', 'Gated', '--oauth-client-id', 'trusted',
    '--chat', '-42', '--scope', 'messages:read']);
  await request('/v1/applications/gated', { expected: 503 });
  const gated = JSON.parse(cli(['application', 'list'])).find(p => p.client_id === 'gated');
  await request('/v1/applications/gated/pair', {
    key: deviceKey(), body: { method: 'qr', revision: gated.revision }, expected: 401
  });
  await cancelPairing(info);
  console.log('Applications - opt-in, metadata and cancellation verified');

  const first = await pairDevice(reader, 'phone');
  await permissions(first);
  // The operator's configuration alone must never subscribe this device.
  assert(!existsSync(join(stateDir, 'managed', first.device_id, 'state', 'webhooks.json')));
  const current = await rotate(first);
  console.log('Applications - phone, retry, password, signed API and refresh verified');

  const second = await pairDevice(reader, 'qr');
  await history(second);
  assert.notEqual(current.api_base, second.api_base);
  const devices = JSON.parse(cli(['application', 'devices', 'reader']));
  const active = devices.filter(d => !d.pending && !d.revoked);
  assert.deepEqual(active.map(d => d.device_id).sort(), [current.device_id, second.device_id].sort());
  cli(['application', 'pause', 'reader']);
  assert.equal((await request(reader)).registration_open, false);
  await request(reader + '/pair', {
    key: deviceKey(), body: { method: 'phone', revision: info.revision }, expected: 403
  });
  await history(current);
  cli(['application', 'resume', 'reader']);
  assert.equal((await request(reader)).registration_open, true);
  cli(['application', 'revoke', 'reader', second.device_id]);
  await request(second.api_base + '/chats', {
    key: second.key, token: second.access_token, expected: [401, 404]
  });
  await history(current);
  await stop();
  console.log('Applications - QR renewal, registration pause and device revocation verified');

  // A second app signs in to the same Telegram user with narrower permissions.
  await start('pair-email');
  const currentPath = await history(current);
  const registered = await request(digest);
  assert.equal(registered.enrollment, 'registered_keys');
  await request(digest + '/pair', {
    body: { method: 'phone', revision: registered.revision }, key: deviceKey(), expected: 403
  });
  await request(digest + '/pair', {
    body: { method: 'phone', revision: registered.revision, webhooks: true }, key: digestKey, expected: 400
  });
  const other = await pairDevice(digest, 'phone', { key: digestKey, withEmail: true });
  const otherPath = await history(other);
  const auth = { key: other.key, token: other.access_token };
  assert.notEqual(other.api_base, current.api_base);
  await request(currentPath, { ...auth, expected: [401, 403] });
  await request(other.api_base + '/chats/-42/viewed', {
    ...auth, body: { message_ids: ['17'] }, expected: 403
  });
  cli(['application', 'disable', 'reader']);
  await request(reader, { expected: 404 });
  await request(currentPath, { key: current.key, token: current.access_token, expected: [401, 404] });
  await history(other);
  await request(digest + '/revoke', { ...auth, body: {}, expected: 204 });
  await request(otherPath, { ...auth, expected: [401, 404] });
  // Access stops immediately. The manager logs out and erases each session asynchronously.
  const erased = () => [current, second, other].every(({ device_id: id }) =>
    !existsSync(join(stateDir, 'managed', id)) && !existsSync(join(stateDir, 'applications', id + '.json')));
  for (let i = 0; i < 80 && !erased(); i++) await wait(250);
  assert(erased(), 'revoked device retained its Telegram data or key');
  console.log('Applications - restart, email verification, app isolation, disconnect and cleanup verified');
}

try {
  await verify();
} finally {
  try { await stop(); }
  finally { rmSync(home, { recursive: true, force: true }); }
}
