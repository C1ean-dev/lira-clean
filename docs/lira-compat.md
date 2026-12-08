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
  `PLAYER_JOIN`, roster/canais, heartbeat/ack e chat de grupo cifrado
  (handshake pairwise via relay do host com cada participante).
- `src/bin/lira-guest.rs` — binário headless de referência
  (`--invite`, `--name`, `--identity-file`, `--channel`); linhas do stdin
  viram chat cifrado. A UI nativa consome a mesma API
  (`connect_guest`, `GuestClient::send_group_chat`, eventos) na próxima
  rodada.

## O que já conversa

Entrar numa sala do Lira normal por convite, provar/conferir identidade
(hostKeyFp + SAS), aparecer no roster, listar canais, receber e enviar
chat de grupo cifrado de ponta a ponta (Sender Keys), heartbeat e saída
limpa. Mensagens de mapa/assets/mídia são ignoradas com segurança (nada é
executado/renderizado), o que mantém memória e CPU baixos.

## O que falta

- Hospedar sala (host estrela, MAP_SYNC, moderação) — hoje só convidado.
- Voz/tela (SFrame/mídia E2EE) e zonas (`zone:<id>`).
- Amigos/DM, conta/sync (`/account`), histórico persistente da sala.
- Convite LAN/IPv6 e rota direta por SDP embutido (o parser já valida o
  `LIRA-DIRECT`, mas o transporte usa a rota PeerServer).
- Integração na UI nativa (a API já está pronta para consumir).
- BinaryPack: se um dia o host exigir, implementar codec; hoje o offer
  declara `json`, que o PeerJS do host aceita.

## Decisões de segurança e limites

- Sem `PLAYER_JOIN` antes do handshake E2EE com o host; com `hostKeyFp`
  no convite/Hub, divergência aborta (anti-MITM). Binding DTLS amarra a
  identidade ao certificado do SDP.
- Distribuição de Sender Key só é aceita com a chave pública pinada da
  sessão pairwise; epoch menor/igual é downgrade e cai. Chat em texto
  plano de participante é descartado (só sistema via host).
- Limites duros de payload de peer (tamanho, ids, nomes, conteúdo,
  skip de ratchet, filas) antes de trabalho cripto — PC fraco e anti-DoS.
- Armadilha PeerJS: o default do Lira é BinaryPack, mas quem oferece
  escolhe a serialização; o JSON do PeerJS viaja como frame **binário**
  SCTP e mensagens ≥ 16300 bytes são recusadas pelo serializer (sem
  chunking no modo json). Mapa/assets grandes do host não chegam — o que
  para o cliente leve é aceitável — e nosso envio respeita o teto.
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
```

Os testes do núcleo usam vetores cruzados gerados com Node WebCrypto
replicando as primitivas do Lira normal (constantes embutidas), cobrem
tamper/replay/downgrade, convites inválidos/expirados e anúncio forjado.
O transporte tem E2E em loopback: PeerServer WS local + host fake
webrtc-rs respondendo handshake/roster/canais e recebendo o chat cifrado.
