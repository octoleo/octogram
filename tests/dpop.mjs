import { createHash, generateKeyPairSync, randomUUID, sign } from 'node:crypto';

// This origin is signed only. Both suites connect to their loopback listener.
export const publicOrigin = 'https://example.org';
export const deviceKey = () => generateKeyPairSync('ec', { namedCurve: 'prime256v1' });
const encode = value => Buffer.from(JSON.stringify(value)).toString('base64url');

export function thumbprint(key) {
  const { crv, kty, x, y } = key.publicKey.export({ format: 'jwk' });
  return createHash('sha256').update(JSON.stringify({ crv, kty, x, y })).digest('base64url');
}

export function proof(key, method, path, token) {
  const jwk = key.publicKey.export({ format: 'jwk' });
  const header = { typ: 'dpop+jwt', alg: 'ES256', jwk };
  const claims = {
    htu: publicOrigin + path.split('?')[0], htm: method,
    jti: randomUUID(), iat: Math.floor(Date.now() / 1000)
  };
  if (token) claims.ath = createHash('sha256').update(token).digest('base64url');
  const message = encode(header) + '.' + encode(claims);
  const signature = sign('sha256', Buffer.from(message), { key: key.privateKey, dsaEncoding: 'ieee-p1363' });
  return message + '.' + signature.toString('base64url');
}
