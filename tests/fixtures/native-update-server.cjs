const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const { createHash } = require('node:crypto');
const directory = process.argv[2];
const binary = Buffer.from('MZ-Lira-update-fixture-do-not-execute');
const apkBinary = Buffer.from('PK\x03\x04-Lira-Android-update-fixture-do-not-execute');
let retryRequests = 0;
let manualChecks = 0;
const installer = 'Lira-Clean-Nativo-Windows-x64-Setup.exe';
const apk = 'Lira-Clean-Android-ARM64-preview.apk';
const releases = 'https://github.com/C1ean-dev/lira-clean/releases';
fs.writeFileSync(path.join(directory, 'installer.bin'), binary);
fs.writeFileSync(path.join(directory, 'apk.bin'), apkBinary);
const server = http.createServer((req, res) => {
  const url = new URL(req.url, 'http://127.0.0.1');
  const scenario = url.searchParams.get('case');
  if (url.pathname === '/repos/C1ean-dev/lira-clean/releases/latest') {
    if (!['github', 'manual', 'bad-hash'].includes(scenario)) return res.writeHead(503).end();
    fs.writeFileSync(path.join(directory, 'checked-' + scenario), 'github');
    const tag = scenario === 'manual' && manualChecks++ === 0 ? 'v0.0.1' : 'v999.0.0';
    const asset = (name, data) => ({
      name, state: 'uploaded', size: data.length,
      browser_download_url: `${releases}/download/${tag}/${name}`,
      digest: 'sha256:' + (scenario === 'bad-hash' ? '0'.repeat(64) : createHash('sha256').update(data).digest('hex')),
    });
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({
      tag_name: tag, html_url: `${releases}/tag/${tag}`, draft: false, prerelease: false,
      assets: [asset(apk, apkBinary), asset(installer, binary)],
    }));
  } else if (url.pathname === '/updates/lira-clean/latest') {
    if (['github', 'manual', 'bad-hash'].includes(scenario)) return res.writeHead(503).end();
    fs.writeFileSync(path.join(directory, 'checked-' + scenario), 'checked');
    if (scenario === 'offline' || (scenario === 'retry' && retryRequests++ === 0)) { res.writeHead(503).end(); return; }
    const current = url.searchParams.get('installed') || '0.1.0';
    const version = scenario === 'current' ? current : scenario === 'older' ? '0.0.1' : scenario === 'preview' ? '999.0.0-beta.1' : '999.0.0';
    const hashFor = data => scenario === 'bad-hash' ? '0'.repeat(64) : createHash('sha256').update(data).digest('hex');
    const origin = `http://127.0.0.1:${server.address().port}`;
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({
      version,
      release_url: `https://github.com/C1ean-dev/lira-clean/releases/tag/v${version}`,
      installer: { url: `${origin}/updates/lira-clean/assets/42`, size: binary.length, sha256: hashFor(binary) },
      android: { url: `${origin}/updates/lira-clean/assets/43`, size: apkBinary.length, sha256: hashFor(apkBinary) },
    }));
  } else if (url.pathname === '/updates/lira-clean/assets/42' || url.pathname === '/download/v999.0.0/' + installer) {
    res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': binary.length }); res.end(binary);
  } else if (url.pathname === '/updates/lira-clean/assets/43' || url.pathname === '/download/v999.0.0/' + apk) {
    res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': apkBinary.length }); res.end(apkBinary);
  } else res.writeHead(404).end();
});
server.listen(0, '127.0.0.1', () => fs.writeFileSync(path.join(directory, 'endpoint.txt'), `http://127.0.0.1:${server.address().port}/updates/lira-clean/latest`));
