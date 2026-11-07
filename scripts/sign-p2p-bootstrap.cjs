const { generateKeyPairSync, createPrivateKey, sign } = require('node:crypto');
const { readFileSync, writeFileSync } = require('node:fs');

const [command, first, second, third] = process.argv.slice(2);
if (command === 'keygen' && first && second && !third) {
  const { privateKey, publicKey } = generateKeyPairSync('ed25519');
  writeFileSync(first, privateKey.export({ format: 'pem', type: 'pkcs8' }), { mode: 0o600, flag: 'wx' });
  const rawKey = publicKey.export({ format: 'der', type: 'spki' }).subarray(-32).toString('base64url');
  writeFileSync(second, rawKey + '\n', { flag: 'wx' });
} else if (command === 'sign' && first && second && third) {
  const key = createPrivateKey(readFileSync(first));
  if (key.asymmetricKeyType !== 'ed25519') throw new Error('Use uma chave Ed25519.');
  const bytes = readFileSync(second);
  if (bytes.length > 32 * 1024) throw new Error('Catálogo muito grande.');
  const catalog = JSON.parse(bytes.toString('utf8'));
  const current = Math.floor(Date.now() / 1000);
  if (catalog.version !== 1 || !Number.isSafeInteger(catalog.revision) || catalog.revision < 1 ||
      !Number.isSafeInteger(catalog.expires) || catalog.expires <= current ||
      catalog.expires > current + 30 * 86400 || !Array.isArray(catalog.nodes) || catalog.nodes.length > 32) {
    throw new Error('Catálogo inválido.');
  }
  for (const node of catalog.nodes) {
    if (!node.peer_id || !Array.isArray(node.addresses) || !node.addresses.length || node.addresses.length > 8 ||
        !node.addresses.every(address => typeof address === 'string' && address.length <= 1024 && address.endsWith('/p2p/' + node.peer_id)) ||
        !Array.isArray(node.roles) || !node.roles.includes('bootstrap') || !node.roles.includes('relay')) {
      throw new Error('Nó público inválido.');
    }
  }
  const envelope = { payload: bytes.toString('base64url'), signature: sign(null, bytes, key).toString('base64url') };
  writeFileSync(third, JSON.stringify(envelope) + '\n');
} else {
  process.stderr.write('Use keygen <chave-privada.pem> <chave-publica.txt> ou sign <chave.pem> <catalogo.json> <manifesto.json>\n');
  process.exitCode = 1;
}
