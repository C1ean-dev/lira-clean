const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');

const directory = process.argv[2];
let count = 0;
let storedFiles = {};
const helpers = import('../../services/report-attachments.mjs');
const download = helpers.then(({ createReportAttachmentHandler }) => createReportAttachmentHandler({ fetch: async () =>
  new Response(JSON.stringify({ description: 'Logs da Issue: native', files: storedFiles })) }));
const server = http.createServer(async (req, res) => {
  const match = req.url.match(/^\/report-issue\/lira-clean\/attachments\/([a-f0-9]+)\/([0-7])$/);
  if (match) {
    req.params = { gistId: match[1], index: match[2] };
    return (await download)(req, res);
  }
  if (req.method !== 'POST' || req.url !== '/report-issue/lira-clean') {
    res.writeHead(404).end();
    return;
  }
  let body = '';
  req.setEncoding('utf8');
  req.on('data', (chunk) => { body += chunk; if (body.length > 10 * 1024 * 1024) req.destroy(); });
  req.on('end', async () => {
    const current = ++count;
    fs.writeFileSync(path.join(directory, `request-${current}.json`), body);
    const payload = JSON.parse(body);
    storedFiles = Object.fromEntries(payload.rawFiles.map(file => [file.name.replace(/[^a-zA-Z0-9._-]/g, '_'), { content: file.content.slice(0, 500000) }]));
    const { buildAttachmentLinks, attachmentMarkdown } = await helpers;
    const attachments = buildAttachmentLinks('https://gist.github.com/lira-test/abcdef0123456789', payload.rawFiles,
      `http://127.0.0.1:${server.address().port}/report-issue/lira-clean/attachments`);
    fs.writeFileSync(path.join(directory, `issue-${current}.md`), attachmentMarkdown(attachments));
    // Slow enough to inspect the sending state and duplicate-click protection.
    setTimeout(() => {
      res.writeHead(current === 1 ? 503 : 201, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(current === 1 ? { ok: false, error: 'Simulated unavailable service' } : {
        ok: true,
        issueUrl: 'https://github.com/C1ean-dev/lira-clean/issues/987654321',
        gistUrl: 'https://gist.github.com/lira-test/abcdef0123456789',
        attachments,
      }));
    }, 1500);
  });
});
server.listen(0, '127.0.0.1', () => {
  fs.writeFileSync(path.join(directory, 'endpoint.txt'), `http://127.0.0.1:${server.address().port}/report-issue/lira-clean`);
});
