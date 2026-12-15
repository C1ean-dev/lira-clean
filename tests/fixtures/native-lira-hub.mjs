// Mock do servidor Lira Hub para testes E2E (zero dependências externas):
// serve simultaneamente o relay WebSocket `/rooms` (READY + QUERY_ROOMS)
// e a API HTTP `GET /published-rooms` (salas publicadas no Servidor Lira).
import crypto from 'node:crypto';
import http from 'node:http';

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';

function sendWsText(socket, text) {
  const payload = Buffer.from(text, 'utf8');
  let header;
  if (payload.length < 126) {
    header = Buffer.from([0x81, payload.length]);
  } else if (payload.length < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x81;
    header[1] = 126;
    header.writeUInt16BE(payload.length, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x81;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(payload.length), 2);
  }
  if (!socket.destroyed) socket.write(Buffer.concat([header, payload]));
}

function attachWs(socket, onMessage) {
  let buf = Buffer.alloc(0);
  socket.on('data', (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 2) {
      const opcode = buf[0] & 0x0f;
      const masked = (buf[1] & 0x80) !== 0;
      let len = buf[1] & 0x7f;
      let offset = 2;
      if (len === 126) {
        if (buf.length < 4) return;
        len = buf.readUInt16BE(2);
        offset = 4;
      } else if (len === 127) {
        if (buf.length < 10) return;
        len = Number(buf.readBigUInt64BE(2));
        offset = 10;
      }
      const maskLen = masked ? 4 : 0;
      if (buf.length < offset + maskLen + len) return;
      const payload = Buffer.alloc(len);
      if (masked) {
        const mask = buf.subarray(offset, offset + 4);
        const raw = buf.subarray(offset + 4, offset + 4 + len);
        for (let i = 0; i < len; i++) payload[i] = raw[i] ^ mask[i % 4];
      } else {
        buf.copy(payload, 0, offset, offset + len);
      }
      buf = buf.subarray(offset + maskLen + len);
      if (opcode === 0x08) {
        socket.end();
        return;
      }
      if (opcode === 0x09) {
        if (!socket.destroyed) socket.write(Buffer.from([0x8a, 0x00]));
        continue;
      }
      if (opcode === 0x01) {
        onMessage(payload.toString('utf8'));
      }
    }
  });
}

const now = Date.now();
const OWNER_FP = '041af95996e28e272a9b997e5259ee7b62000b07be59914009c2bb5d80622a00';

const publishedRooms = [
  {
    id: 'room-ROOM-0A06F583-E3AE-47F3-B274-78C6BDAF67C7',
    code: 'ROOM-0A06F583-E3AE-47F3-B274-78C6BDAF67C7',
    name: 'Espaço #1',
    description: 'Espaço virtual Lira',
    color: '#3b82f6',
    maxPlayers: 20,
    zonesCount: 1,
    furnitureCount: 1,
    createdAt: now - 10_000,
    updatedAt: now - 10_000,
    mapUpdatedAt: now - 10_000,
    revision: 1,
    ownerKeyFp: OWNER_FP,
    ownerName: 'Player',
    ownerColor: '#3b82f6',
    isServerPublished: true,
    hostId: '',
    hostName: 'Player',
    hostColor: '#3b82f6',
    hostKeyFp: OWNER_FP,
    playerCount: 0,
    lastHeartbeat: now - 10_000,
  },
  {
    id: 'room-ROOM-11111111-2222-3333-4444-555555555555',
    code: 'ROOM-11111111-2222-3333-4444-555555555555',
    name: 'Espaço Ativo',
    description: 'Sala publicada com anfitrião',
    color: '#22c55e',
    maxPlayers: 25,
    zonesCount: 2,
    furnitureCount: 0,
    createdAt: now - 20_000,
    updatedAt: now,
    mapUpdatedAt: now,
    revision: 1,
    ownerKeyFp: OWNER_FP,
    ownerName: 'Ana',
    ownerColor: '#22c55e',
    isServerPublished: true,
    hostId: 'lira-ROOM-11111111-2222-3333-4444-555555555555-s-0123456789abcdef0123456789abcdef-host',
    hostName: 'Ana',
    hostColor: '#22c55e',
    hostKeyFp: OWNER_FP,
    playerCount: 2,
    lastHeartbeat: now,
  },
];

const server = http.createServer((req, res) => {
  const url = new URL(req.url || '/', 'http://127.0.0.1');
  if (req.method === 'GET' && url.pathname === '/published-rooms') {
    res.writeHead(200, { 'content-type': 'application/json; charset=utf-8' });
    res.end(JSON.stringify({ rooms: publishedRooms }));
    return;
  }
  res.writeHead(404);
  res.end('not found');
});

server.on('upgrade', (req, socket) => {
  const url = new URL(req.url || '/', 'http://127.0.0.1');
  if (url.pathname !== '/rooms') {
    socket.destroy();
    return;
  }
  const key = req.headers['sec-websocket-key'];
  if (!key) {
    socket.destroy();
    return;
  }
  const accept = crypto.createHash('sha1').update(key + WS_GUID).digest('base64');
  socket.write(
    'HTTP/1.1 101 Switching Protocols\r\n' +
      'Upgrade: websocket\r\n' +
      'Connection: Upgrade\r\n' +
      `Sec-WebSocket-Accept: ${accept}\r\n\r\n`,
  );
  sendWsText(socket, JSON.stringify({ type: 'READY', protocolVersion: 1 }));
  attachWs(socket, (raw) => {
    let msg;
    try {
      msg = JSON.parse(raw);
    } catch {
      return;
    }
    if (msg.type === 'QUERY_ROOMS') {
      const ts = Date.now();
      sendWsText(
        socket,
        JSON.stringify({
          type: 'ANNOUNCE_ROOM',
          timestamp: ts,
          roomInfo: {
            id: 'room-ROOM-8E7179E9-4F94-418C-A9F5-528003E89C24',
            code: 'ROOM-8E7179E9-4F94-418C-A9F5-528003E89C24',
            name: 'Vila.Friends',
            description: 'Espaço virtual Lira',
            hostId: 'lira-ROOM-8E7179E9-4F94-418C-A9F5-528003E89C24-host',
            hostName: 'hacidade',
            playerCount: 1,
            maxPlayers: 20,
            color: '#4c6ef5',
            createdAt: ts - 5_000,
            lastHeartbeat: ts,
            zonesCount: 1,
          },
        }),
      );
    }
  });
});

server.listen(0, '127.0.0.1', () => {
  const { port } = server.address();
  process.stdout.write(`READY ws://127.0.0.1:${port}/rooms\n`);
});
