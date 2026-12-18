# Compatibilidade com o Lira normal (100% Rust)

O Lira Clean conversa com usuários do Lira normal (Electron/mapa 2D) sem
Electron e sem mapa: cliente leve para PC fraco, primariamente 100% Rust.
O signaling é só o code.run (`https://p01--lira--tj9yvq5j5cgs.code.run`);
o Render está morto e nenhum default aponta para `onrender.com`. Nenhum
token é hardcoded no cliente — segredos (TURN, GitHub, Supabase) continuam
só em variáveis de ambiente do servidor, que devolve credenciais efêmeras.

## Arquitetura

- `src/lira_compat.rs` — núcleo de protocolo/cripto, sempre compilado:
  - identidade ECDSA P-256 persistível (pub bruta SEC1 65 B / 87 chars
    b64url, fingerprint SHA-256 hex, assinatura raw `r||s` 86 chars);
  - parser de convites `LIRA-ALL:`, `LIRA-DIRECT:` (offer, expiração
    ≤ 15 min), `lira://join?invite=`, link `/join#invite=` e código puro;
  - verificação de anúncio do Hub `/rooms` (assinatura, ±20 s,
    `hostKeyFp` derivado da chave, hash do avatar);
  - handshake E2EE init/ack assinado (skew ±300 s, binding DTLS a partir
    do SDP, conferência do `hostKeyFp` do convite/Hub);
  - sessão (transcript/root/chains HKDF), ratchet pairwise (skip ≤ 256,
    anti-replay, commit só após AEAD + parse), Sender Keys escopo `room`
    (distribuição assinada pinada na sessão, envelope assinado, epoch só
    cresce, rotação ao sair participante);
  - room-control (JSON canônico compatível com o JS, sequência
    anti-replay);
  - `PLAYER_JOIN` mínimo sem mapa (appVersion/e2eeVersion/identityKey,
    sem declarar autoridade/assets);
  - validação da resposta TURN e tipos de sinalização PeerJS.
- `src/lira_compat/transport.rs` — transporte convidado atrás da feature
  `lira-compat-transport`: WSS no PeerServer do code.run (soketto +
  rustls/webpki-roots, crates já presentes no `Cargo.lock`), oferta
  WebRTC (webrtc 0.14) com data channel reliable e serialização `json`,
  ICE com STUN padrão + TURN buscado de `/turn/credentials` e
  `/turn/metered-credentials`, handshake com o host antes do
  `PLAYER_JOIN`, roster/canais, heartbeat/ack, chat de grupo cifrado
  (handshake pairwise via relay do host com cada participante) e mídia
  mesh (abaixo).

  A entrada tenta os mesmos tiers de sinalização do Lira
  (`SIGNALING_TIERS = ['render', 'public']`): o host registra o peer id
  num único servidor ao criar a sala e pode ter caído do `render`
  (`p01--lira--…code.run`) para o `public` (`0.peerjs.com`) em
  `tryNextTier` (`PeerManager.ts:1497-1532`). Se o host não está no
  `render`, o OFFER fica numa fila de destino inexistente e o PeerServer
  devolve `EXPIRE` em ~5 s — sem fallback a entrada morria com "host não
  respondeu (EXPIRE do PeerServer)" mesmo com a sala viva no outro
  servidor. Só erros de "host ausente neste servidor" (EXPIRE, LEAVE,
  timeout de ANSWER) caem para o próximo tier; `ID-TAKEN`/TLS/SDP são
  definitivos. O `Host` do handshake leva a porta, mas o nome do
  certificado TLS vai sem ela: o SNI rejeita `host:porta` com "nome TLS
  inválido" antes de qualquer OFFER.
- `src/lira_compat/media.rs` — peças de mídia testáveis: SDP de voz
  Opus (FEC/DTX, porta do `opusVoiceSdp.ts`), preferência de vídeo
  H264 > VP9 > VP8, sinalização PeerJS `media` + embutida
  (`__liraSignal`), elegibilidade zona/proximidade, glare, tom/silêncio
  Opus 48 kHz, depacketização H264 (STAP-A/FU-A) e VP8, estatísticas.
- `src/bin/lira-guest.rs` — binário headless de referência
  (`--invite`, `--name`, `--identity-file`, `--channel`,
  `--signaling-url`, `--turn-url/--turn-user/--turn-pass`,
  `--ice-relay-only`, `--voice-tone <hz>`, `--screen-test`); linhas do
  stdin viram chat cifrado e estatísticas de mídia recebida saem como
  linhas parseáveis `MEDIA {json}` (mais `MEDIA_CONNECTED`/
  `MEDIA_CLOSED`). A UI nativa consome a mesma API (`connect_guest`,
  `GuestClient::send_group_chat`, `send_screen_frame`,
  `set_screen_sharing`, eventos) na próxima rodada.
- `vendor/webrtc-ice-0.14.0` — patch local via `[patch.crates-io]`: o
  webrtc-ice 0.14 stock não coleta candidato relay via TURN/TCP (gather
  só UDP; `transport=tcp` cai num TODO). O vendor muda só
  `src/agent/agent_gather.rs` (branch TCP + `TcpTurnConn` com framing
  RFC 4571 entregue ao `turn::client`), provado contra TURN/TCP local
  relay-only (Chromium × webrtc-rs e guest × host fake). Útil em rede
  restritiva (só TCP); manter ou não é decisão do Clean — remover é
  apagar o vendor e o `[patch.crates-io]` do `Cargo.toml`.

## O que já conversa

Entrar numa sala do Lira normal por convite, provar/conferir identidade
(hostKeyFp + SAS), aparecer no roster, listar canais, receber e enviar
chat de grupo cifrado de ponta a ponta (Sender Keys), heartbeat e saída
limpa. Do mapa sincronizado pelo host, o cliente nativo guarda apenas
os identificadores e nomes das áreas de voz. Não renderiza mapa nem assets.

### Entrar numa chamada em uma zona ou casa

No Windows, selecione a zona ou casa em **Canais de voz**. No Android,
toque em **Voz** e escolha o local. Os nomes dos ocupantes aparecem junto
ao local. Se a pessoa estiver num cômodo, escolha **Casa · Cômodo**. Para
voltar, selecione **Corredor Geral**. A escolha da voz é independente do
chat. Na interface web, escolha a zona ou casa na lista de canais e use
**Entrar na chamada**.

O canal de dados da sala usa `serialization: "binary"` (BinaryPack do
PeerJS com remontagem de chunks acima de 16.300 bytes), recebendo o
`MAP_SYNC` completo e edições ao vivo (`MAP_EDIT` e `ROOM_LOCK_TOGGLE`).
Para manter baixo consumo, apenas os metadados de voz (`zones`, casas em
`furniture` e `houseInteriors.{name, zones}`) são materializados; grades
de pisos/paredes e `CUSTOM_ASSETS_SYNC` são pulados no decoder. O Lira
identifica a casa por `currentHouseId` e sua área principal por
`currentZoneId = house-zone-<id>`, enquanto zonas comuns usam apenas
`currentZoneId`. Se a presença chegar antes do mapa, o cliente mostra as
zonas e casas ocupadas até o `MAP_SYNC` completar.

Voz/tela mesh: aceita e inicia chamadas PeerJS `media` com participantes
elegíveis (mesma casa e zona ou corredor a ≤10 tiles), negociação
OFFER/ANSWER/CANDIDATE embutida no data
channel do host (`__liraSignal`, com hello de registro do link; o host
encaminha entre convidados) e/ou pelo PeerServer, glare pela comparação
de ids do Lira e chamada auxiliar `live-voice` — aceita e também
discada ao compartilhar tela, porque o Lira move o microfone para ela
enquanto a tela viaja no `main` (`PeerManager.ts:3732-3750`). No Windows,
**Compartilhar áudio da fonte** envia o som da janela ou do monitor no
`main`. Com a opção desmarcada, essa trilha envia silêncio. Voz Opus
48 kHz FEC/DTX: envia tom sintético (`--voice-tone`) ou silêncio, recebe
decodificando e medindo RMS/pico. Tela: recebe vídeo (pacotes/frames/
keyframes, frames codificados H264 Annex-B/VP8 via
`GuestEvent::MediaVideoFrame` com `emit_video_frames`) e envia tela
sintética H264 (`--screen-test`, ffmpeg externo) ou frames codificados
da API (`send_screen_frame`; captura/encode de produção no
native-prototype), declarando `isScreenSharing` via `PLAYER_UPDATE`.
No Windows, a captura nas salas do Lira envia H.264 Annex-B diretamente
até 1920×1080 a 60 FPS, sem o envelope de 720p do transporte próprio
do Clean. Usa OpenH264 por software quando a codificação H.264 por
hardware via FFmpeg não está disponível. O bitrate começa em 8 Mbps
e se adapta ao menor REMB recente dos espectadores (500 kbps a 15 Mbps);
quedas de qualidade/FPS dependem de rede e capacidade de captura/encode.
O receptor preserva Full HD, solicita atualização em torno de 60 FPS
e informa resolução decodificada, FPS recebidos/exibidos, bitrate e
descartes locais na live.
O `fmtp` H.264 anunciado é High (`profile-level-id=64002a`), que é o
perfil que o codificador do Clean realmente produz e o que o
`getH264ProfileScore` do Lira prefere.
Estatísticas por trilha em `GuestEvent::MediaStats` / linhas `MEDIA`.

O convidado começa no **Corredor Geral**. Se o host também estiver no
corredor, o Clean aproxima as coordenadas para a voz por proximidade.
A entrada em uma zona ou casa depende de seleção ou teleporte explícito.

## O que falta

- Hospedar sala (host estrela, MAP_SYNC, moderação) — hoje só convidado.
- **SFrame/mídia E2EE**: implementado em `src/lira_compat/sframe.rs` e
  integrado ao transporte (`e2eeMedia: true` com AES-256-GCM por frame —
  Opus, H.264 Annex-B com escape RBSP 0x03 e VP8/VP9 — + prova DTLS
  assinada `E2EE_CALL_SIGNAL` compatível com `mediaE2ee.ts` do Lira).
  Se algum par remoto negociar sem SFrame, o cliente sinaliza isso na UI.
- Áudio de tela separado (o áudio do sistema da tela ainda não é
  capturado/enviado; só a voz), VP9 só conta frames (sem reconstruir
  bitstream), tela enviada só H264.
- Controle adaptativo de tela via REMB; estimativa TWCC própria e
  ajuste dinâmico sem recriar o encoder de hardware ainda não disponíveis.
- Zonas (`zone:<id>`) para chat; mídia já respeita zona/proximidade.
- Amigos/DM, conta/sync (`/account`), histórico persistente da sala.
- Convite LAN/IPv6 e rota direta por SDP embutido (o parser já valida o
  `LIRA-DIRECT`, mas o transporte usa a rota PeerServer).
- Integração na UI nativa Windows (a API já está pronta para consumir).
  No Android já está ligada no código (2026-12-08, APK não compilado
  nesta rodada): `android/rust` com a feature ligada, ações JSON
  `compat_join/leave/send/snapshot/microphone` no `MobileCore`, convite
  do Lira normal reconhecido no campo existente, tela de sala na UI Java
  e voz com PCM real do aparelho (captura/saída existentes roteadas para
  a sessão compat). Falta compilar o APK (`scripts/Build-Android.ps1` /
  publicador) e validar no aparelho/rede real; deps nativas novas
  (`opus`, `webrtc`, `aws-lc-rs`) ainda não foram cross-compiladas para
  `aarch64-linux-android`.

## Decisões de segurança e limites

- Sem `PLAYER_JOIN` antes do handshake E2EE com o host; com `hostKeyFp`
  no convite/Hub, divergência aborta (anti-MITM). Binding DTLS amarra a
  identidade ao certificado do SDP.
- Distribuição de Sender Key só é aceita com a chave pública pinada da
  sessão pairwise; epoch menor/igual é downgrade e cai. Chat em texto
  plano de participante é descartado (só sistema via host).
- Limites duros de payload de peer (tamanho, ids, nomes, conteúdo,
  skip de ratchet, filas) antes de trabalho cripto — PC fraco e anti-DoS.
- Armadilha PeerJS: o canal da sala usa `serialization: "binary"`
  (BinaryPack + chunks `{ __peerData, n, total, data }` em
  `src/lira_compat/binarypack.rs`) para receber `MAP_SYNC` completo sem o
  teto de 16.300 bytes do modo `json` (que permanece no transporte de
  amigos em `friends_transport.rs`). O decoder impõe limites rígidos de
  memória (16 MiB / 1024 chunks), pula grades `floors`/`walls` e ignora
  `CUSTOM_ASSETS_SYNC`/`INDIVIDUAL_LIBRARY` sem alocar árvore JSON.
- Armadilha webrtc-rs: `set_local_description` recusa SDP transformado
  (`ErrSDPDoesNotMatchOffer`). O transform de voz/vídeo do Lira vai só
  no SDP enviado ao par (como o `sdpTransform` do PeerJS); localmente
  fica o SDP original.
- JSON canônico do room-control replica o `JSON.stringify` + chaves
  ordenadas do JS (ordem UTF-16, escapes e números no formato JS).
- Fontes de catálogo legadas salvas em perfil apontando para o Render são
  normalizadas para o code.run (ver `src/internet/directory.rs`); asset
  de update em host legado é rejeitado pela allowlist.
- Versão declarada (`1.1.218`, mínimo `1.1.211`, e2eeVersion 2) precisa
  acompanhar o Lira normal quando o mínimo subir, senão o host rejeita
  o convidado como desatualizado.

## Testes

```sh
cargo test --lib lira_compat
cargo test --lib --features lira-compat-transport lira_compat
cargo test --lib --features lira-compat-transport guest_joins_occupied_house -- --ignored
cargo test --lib --features lira-compat-transport -- --include-ignored --test-threads=1
```

Os testes do núcleo usam vetores cruzados gerados com Node WebCrypto
replicando as primitivas do Lira normal (constantes embutidas), cobrem
tamper/replay/downgrade, convites inválidos/expirados e anúncio forjado.
Mídia tem unitários de SDP/metadata/glare/elegibilidade, encode-decode
do tom Opus e depacketização H264/VP8/Annex-B. O transporte tem E2E em
loopback (`--ignored`): PeerServer WS local + host fake webrtc-rs
respondendo handshake/roster/canais, recebendo o chat cifrado e
atendendo a chamada de mídia (tom + tela sintética nos dois sentidos,
sinalização embutida). Três cenários de sala: corredor
(`guest_talks_to_fake_lira_host_over_loopback`), host dentro de casa com
a área escolhida na interface
(`guest_joins_occupied_house_without_map_over_loopback`) e mapa fragmentado
(`guest_receives_chunked_map_sync_zones_and_houses_over_loopback`).
Os dois últimos verificam o corredor antes da escolha. Há também um
teste de fallback de sinalização sem UDP
(`guest_falls_back_to_next_signaling_tier_on_expire`): dois PeerServers
locais, o primeiro devolve `EXPIRE` e o segundo tem de receber o mesmo
OFFER. Sem UDP, roda relay-only contra TURN/TCP local:

```sh
node ~/workspace/lira-local-e2e/turn/turn-server.mjs --port 3479 &
LIRA_TEST_TURN_URL='turn:127.0.0.1:3479?transport=tcp' \
  cargo test -j 2 --lib --features lira-compat-transport \
  guest_talks_to_fake_lira_host_over_loopback -- --ignored --nocapture
```

### Validação local contra o Lira real (2026-12-08)

Harness em `~/workspace/lira-local-e2e/` (fora do repo): signaling local,
TURN/TCP local relay-only (a VM bloqueia UDP `sendto`, então ICE host não
fecha; o relay valida protocolo/mídia, **não** NAT/WAN), 1 host Lira real
(Electron) + 2 `lira-guest` na mesma sala. Resultado `EXIT=0`, 18/18 PASS:
presença dos três, chat cifrado nos três sentidos, voz Opus Clean→host
(host ouve RMS ≈0,177 dos dois), voz do host→Clean (RMS ≈0,18), tela dos
Clean exibida no host (640×360, >330 frames decodificados por guest) e
tela do host recebida nos dois Clean (frames H264 com keyframes). O
convidado sem mapa se posiciona junto ao host no corredor (posição do
roster dele, no `PLAYER_JOIN` ou `PLAYER_UPDATE`) para a chamada de
proximidade ser elegível; host em zona/casa não é seguido. Falta validar
fora da LAN (NAT/TURN de produção) e SFrame continua pendente.

### UI nativa integrada (2026-12-08)

A UI nativa (`src/native-prototype`, egui/eframe) integra a sala do Lira
normal na tela existente, sem mapa 2D: convite colado no diálogo
**Entrar com convite**, botão **LN** no rail, canais/participantes na
sidebar, chat cifrado, prévia da tela recebida (H.264 via decoder
existente), indicador de voz recebida, aviso de mídia sem SFrame,
microfone e compartilhamento reusando a captura da chamada do grupo, e
identidade P-256 persistida no perfil como no Android. Validação local
com host Lira real compartilhando tela sintética + UI nativa na mesma
sala via TURN/TCP (screenshot no harness local). Pendências: SFrame,
prévia só H.264 (VP8/VP9 sem decodificação na UI), build Windows e
mic/tela reais no Windows não verificados nesta VM (Linux usa stubs de
captura), NAT/WAN e TURN de produção. Achado: `android/rust/Cargo.toml`
também não declara o patch vendorizado do `webrtc-ice`, então o Android
provavelmente não coleta relay TURN/TCP até declarar o mesmo patch.
