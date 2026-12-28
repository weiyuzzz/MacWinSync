// Run after both platform jobs and before checksums / attestation.
import assert from 'node:assert/strict';
import { createHash, verify } from 'node:crypto';
import { readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

const config = JSON.parse(readFileSync(new URL('../apps/desktop/src-tauri/tauri.conf.json', import.meta.url)));
const base = 'https://github.com/weiyuzzz/MacWinSync/releases';

// Tauri v2 emits prehashed Minisign signatures. Fail the release before
// publishing if the signing secret, installer or signed version is wrong.
function verifyPackage(bytes, signature, publicKey, version) {
  const decode = value => Buffer.from(value, 'base64');
  const lines = value => decode(value).toString('utf8').trim().split(/\r?\n/);
  const key = decode(lines(publicKey)[1]);
  const [, encoded, comment, globalSignature] = lines(signature);
  const packet = decode(encoded);
  assert.equal(key.length, 42);
  assert.equal(packet.length, 74);
  assert.equal(packet.toString('ascii', 0, 2), 'ED');
  assert(packet.subarray(2, 10).equals(key.subarray(2, 10)), 'Updater signing key changed');
  const signingKey = {
    key: { kty: 'OKP', crv: 'Ed25519', x: key.subarray(10).toString('base64url') },
    format: 'jwk',
  };
  const sig = packet.subarray(10);
  const digest = createHash('blake2b512').update(bytes).digest();
  assert(verify(null, digest, signingKey, sig), 'Invalid installer signature');
  assert(comment.startsWith('trusted comment: '));
  const trusted = comment.slice('trusted comment: '.length);
  assert(verify(null, Buffer.concat([sig, Buffer.from(trusted)]), signingKey, decode(globalSignature)),
    'Invalid signed metadata');
  assert(trusted.split('\t').includes('version:' + version), 'Signed version mismatch');
}

export function createManifest(dir, tag, { version, plugins } = config) {
  assert.equal(tag, 'v' + version);
  assert.equal(plugins.updater.endpoints[0], base + '/latest/download/latest.json');
  const names = readdirSync(dir);
  function asset(suffix) {
    const matches = names.filter(name => name.endsWith(suffix));
    assert.equal(matches.length, 1, 'Expected exactly one ' + suffix);
    const name = matches[0];
    const signature = readFileSync(join(dir, name + '.sig'), 'utf8').trim();
    verifyPackage(readFileSync(join(dir, name)), signature, plugins.updater.pubkey, version);
    return { signature, url: base + '/download/' + tag + '/' + encodeURIComponent(name) };
  }
  const mac = asset('.app.tar.gz');
  const windows = asset('_x64-setup.exe');
  if (version.includes('-')) return;
  assert.match(version, /^\d+\.\d+\.\d+$/);
  const manifest = { version, platforms: {
    'darwin-aarch64': mac, 'darwin-x86_64': mac, 'windows-x86_64': windows,
  } };
  writeFileSync(join(dir, 'latest.json'), JSON.stringify(manifest, null, 2) + '\n', { flag: 'wx' });
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) {
  createManifest(process.argv[2], process.argv[3]);
}
