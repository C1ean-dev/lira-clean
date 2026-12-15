# Salas públicas, amigos e conta do Lira normal no Clean

Implementação local (sem publicação) das três superfícies sociais do
Lira normal no cliente nativo egui do Lira Clean, sem mapa 2D e
100% Rust. Referência de protocolo: Lira `635bd297`
(`~/workspace/Lira-webp-328` na época do mapeamento). As amizades
antigas (libp2p) continuam funcionando; as telas novas são separadas
("Salas disponíveis" e "Amigos do Lira" no rail/sidebar) e a conta
fica em Configurações → Conta. Sem conta, tudo funciona local.

## Mapeamento resumido

### Salas (Hub)

- O Lira anuncia salas públicas em 3 relays: MQTT EMQX
  (`wss://broker.emqx.io:8084/mqtt`), MQTT HiveMQ
  (`wss://broker.hivemq.com:8884/mqtt`) e o relay JSON do próprio
  signaling (`wss://p01--lira--tj9yvq5j5cgs.code.run/rooms`, tópico
  MQTT equivalente `lira_public_hub/events`).
- O Clean implementa os **três relays** (JSON `/rooms` e os dois
  MQTT públicos) e também sincroniza as **salas publicadas no
  servidor Lira** (`GET https://p01--lira--tj9yvq5j5cgs.code.run/published-rooms`,
  mesmo endpoint de `PublishedRoomsService.listPublishedRooms`),
  mesclando-as no diretório (inclusive salas com `0 online`,
  exibidas com o badge `Servidor Lira`). Quando a sala publicada
  possui anfitrião ativo, `Entrar` conecta como convidado; quando
  está em `0 online`, a UI informa que ela precisa de um anfitrião
  ativo no Lira normal.
  Sondagem ao vivo em 2026-12-09: 1 sala pública (“Vila friends”)
  visível no JSON e no EMQX; HiveMQ deu timeout a partir da VM de
  desenvolvimento.
- Anúncios `ANNOUNCE_ROOM`/`HEARTBEAT`/`UNREGISTER_ROOM` são
  assinados com P-256 do host. A assinatura cobre
  `["lira:room-announcement:v1", type, timestamp, roomId|null,
  metadata|null, avatarHash|null]`, com metadata em ordem fixa
  (`id, code, name, description, hostId, hostName, hostColor,
  playerCount, maxPlayers, color, createdAt, lastHeartbeat,
  zonesCount, isOfficial, announcementId`); `hostAvatar`/`hostKeyFp`
  ficam fora da metadata (avatar entra pelo hash).
  `UNREGISTER_ROOM` não traz `roomInfo` (metadata/avatarHash nulos).
- Frescor ±20 s, heartbeat do host 4 s, prune em 20 s e pin do
  assinante por código de sala (rejeita timestamp menor que o
  último, assinante diferente e replay de fechamento; `UNREGISTER`
  de sala nunca vista não cria pin).
- Detalhe do relay JSON: o servidor do code.run remove
  `signature`/`hostAvatar`/`hostKeyFp`, sanitiza a metadata e
  amarra a sala à conexão do host. Como o Lira, o Clean aceita
  anúncio sem assinatura só quando não há assinante conhecido para
  o código (e ele nunca sobrescreve/fecha sala assinada); anúncio
  assinado que chega depois assume a sala e fixa o pin.
- Entrar monta `ParsedInvite { room: code, host_peer_id: hostId,
  host_key_fp: Some(fp), owner_key_fp: None, direct: None }` e usa o
  fluxo compat existente (chat cifrado; voz/tela sem SFrame, como já
  era).
- UI: busca por nome/host/código/descrição, ordem `createdAt` desc,
  card com nome, N online, descrição, "Criado por host", código,
  botão Entrar e badges de status dos três servidores.

### Amigos

- `userId` no formato `u-<20 [a-z0-9]>`, gerado e persistido em
  `<perfil>/lira-friends.json` (0600, escrita atômica). Ele virou o
  `gameId` do `PLAYER_JOIN` compat (antes `clean-<fp16>`), sem
  trocar a identidade P-256; o roster da sala expõe o `game_id`
  para adicionar participantes.
- Link PeerJS `lirafriend-<userId>` no code.run, discagem/redial
  com backoff (2, 5, 15, 30, 60, 120, 300 s), ping 5 s, link cai
  após 16 s sem ouvir.
- Pacotes JSON `t`: `ping`, `bye`, `presence`, `dm` (claro só no
  bootstrap), `receipt`, `e2ee-hello`,
  `e2ee { kind: dm|receipt|room-entry, envelope }`.
- Presença só para amigos mútuos:
  `{userId, gameId, name, status, statusText, statusEmoji, roomCode,
  roomName, inRoom, lastHeartbeat}`. Avatar/foto de presença do Lira
  é ignorado e não é guardado.
- Pedido de amizade é uma DM com `friendRequest {requestId,
  fromUserId, fromUserName, toUserId, toUserName, status}` com
  `pending|accepted|declined`. Ao responder, o Lira ecoa a mensagem
  original (sender continua quem pediu); o parser aceita esse caso.
- Adicionar: a partir dos participantes da sala compat atual
  (botão "+ Amigo" na sidebar da sala e seção "Na sala atual") e por
  `userId` digitado (disca direto; o Lira não tem busca). Remover é
  só local (gera tombstone para a conta).
- DM cifrada com o ratchet pairwise existente, handshake com
  binding DTLS e pin de fingerprint por amigo; DM claro nunca após
  sessão E2EE/pin (anti-downgrade). Recibos `delivered`/`read`.
- Entrar na sala do amigo: se a sala estiver no Hub, entra direto
  pelo anúncio assinado; senão pede `room-entry` cifrado
  (`{type:"request", requestId, roomCode}` → convite `LIRA-ALL`
  curto com signaling/hostKeyFp, sem direct/ipv6, ou erro
  `not-friends|room-changed|route-unavailable`), timeout 6 s.
- Presença online/offline + `lastSeen` e sala atual do amigo. Sem
  chamada 1:1 (não existe no Lira).

### Conta

- Supabase Auth + PostgREST via proxy do code.run:
  base `https://p01--lira--tj9yvq5j5cgs.code.run/account`, apikey
  placeholder pública `sb_publishable_lira_proxy` (não é segredo; o
  servidor troca pela real). Nenhum segredo hardcoded.
- Endpoints: `POST /auth/v1/signup`, `POST /auth/v1/verify`
  (`type: email|recovery`), `POST /auth/v1/token?grant_type=password`,
  `POST /auth/v1/recover`, `PUT /auth/v1/user` (Bearer),
  `POST /auth/v1/token?grant_type=refresh_token`,
  `POST /auth/v1/logout?scope=local`.
- Dados: `GET /rest/v1/lira_account_items?select=item_key,revision
  &owner_id=eq.<uuid>`, GET do payload do item e
  `POST /rest/v1/rpc/lira_write_account_item
  {p_owner,p_key,p_revision,p_payload}` (retorno `null` = conflito
  CAS; payload `null` = tombstone).
- Itens do Lira: `profile`, `preferences`, `digimon`, `notes`,
  `friend:<id>`, `space:<id>`. O Clean sincroniza só `profile`
  (nome; campos desconhecidos do payload são preservados ao
  escrever, inclusive um `id` válido vindo da conta) e
  `friend:<id>` (amigos compat, preservando campos desconhecidos e
  o pin local). As demais chaves são ignoradas e nunca
  apagadas/sobrescritas.
- Reconcile com checkpoint `{digest sha256, revision}` por item:
  primeira sincronização a conta vence nos itens existentes; mudou
  um lado, esse vence; mudaram os dois, a escrita desta
  sincronização vence (decisão consciente: o Lira, nesse caso,
  puxa a conta). Itens não suportados nunca são tocados.
- Ao aplicar o perfil da conta, um `id u-…` diferente é adotado
  como `userId` local (como o restore do Lira) e o link de amigos
  religa com ele; o nome da conta é aplicado ao perfil do Clean.
- Sessão persistida em `<perfil>/lira-account-session.json`
  (0600, escrita atômica), junto de owner/checkpoints/última sync.
  Refresh se faltarem <90 s para expirar ou em 401 (uma vez);
  logout local (e `scope=local` no servidor). Perfil vinculado a
  outra conta não sincroniza.
- UI em Configurações → Conta: entrar, criar, confirmar e-mail,
  esqueci a senha, verificar código, nova senha; logado mostra
  e-mail, status, última sincronização, "Sincronizar agora" e
  "Sair da conta". Erros em pt-BR por código
  (`invalid_credentials`, `email_not_confirmed`, `otp_expired`,
  `weak_password`, `same_password`, rate limit, 503 indisponível).
  Senha só no campo próprio; token/senha nunca são logados.
  Chamadas bloqueantes (`ureq`) rodam em thread própria.

## Onde está o código

- `src/lira_compat.rs` — `verify_hub_announcement` estendido
  (nome/descrição/cores/`createdAt`/`timestamp`, `UNREGISTER`).
- `src/lira_compat/hub.rs` — diretório de salas (pin/prune/busca),
  badges e cliente WS do relay JSON.
- `src/lira_compat/friends.rs` — modelo/pacotes/persistência de
  amigos, presença, pedidos, DM, room-entry, payloads de conta.
- `src/lira_compat/friends_transport.rs` — link PeerJS/WebRTC de
  amigos (presença/DM/room-entry cifrados).
- `src/account.rs` — cliente Supabase via proxy + reconcile.
- `src/native-prototype/src/bin/native/lira_social.rs` —
  controlador + telas Salas/Amigos/Conta da UI nativa.
- `src/native-prototype/src/bin/native/app.rs` — rail/sidebar/
  centro, aba Conta, "+ Amigo" nos participantes, poll por frame.
- `src/bin/lira-guest.rs` e `android/rust/src/compat.rs` —
  `gameId = userId` também no guest e no núcleo Android (snapshot
  expõe `game_id`).

## Validação

- Testes unitários novos: anúncio estendido, prune/pin, pacotes de
  amigos, friendRequest, payloads de conta, reconcile, erros pt-BR
  e cliente de conta contra fixture HTTP local simulando `/account`
  (sem conta nem credenciais reais).
- Teste de UI (accesskit, controles como usuário): rail → Salas
  disponíveis, sidebar → Amigos do Lira, Configurações → Conta.
- Teste de integração de amigos (ignorado por padrão): dois
  managers reais via PeerServer fake em loopback — presença, DM
  cifrada e room-entry; requer UDP loopback ou TURN/TCP local via
  `LIRA_TEST_TURN_URL/USER/PASS`.
- Harness local (`~/workspace/lira-local-e2e`): host Lira real
  anunciando sala pública aparecendo na lista do Clean e entrada a
  partir dela; capturas `13-salas-disponiveis.png`,
  `14-amigos-lira.png` e `15-conta-login.png`.
- Flags de fixture do binário nativo (exigem `--fixture-audio
  --mute-audio`, só loopback): `--fixture-lira-hub
  ws://127.0.0.1:<porta>/rooms`, `--fixture-lira-account
  http://127.0.0.1:<porta>/account`, `--fixture-lira-screen
  salas|amigos|conta` e `--fixture-lira-seed` (amiga/pedido/DM
  fictícios só para captura local documentada).

## Pendências e riscos

- **MQTT EMQX/HiveMQ não implementado**: os badges mostram
  "desconectado" honestamente; salas anunciadas só via MQTT não
  aparecem (o relay JSON do code.run cobre os hosts que anunciam
  nele, como o Lira atual).
- **Android**: núcleo pronto (`gameId = userId`, snapshot com
  `game_id`), mas sem UI de salas/amigos/conta no Android.
- **Conta real não testada**: validação foi com fixture local e
  testes de payload; só uma conta real confirma o proxy em produção
  (entrega de e-mail/OTP, limites e payloads reais de
  `space`/`digimon`).
- **NAT/WAN/TURN de produção** não validados localmente (a VM
  bloqueia UDP; validação local usa TURN/TCP em loopback).
- Reconcile com mudança simultânea nos dois lados diverge do Lira
  (aqui a escrita local desta sync vence; lá a conta vence).
- Mídia da sala continua sem SFrame (`e2eeMedia: false`), como já
  era antes desta entrega.
- Assets ausentes preexistentes no snapshot (`ui/assets/*`,
  fontes, dicionário pt-BR, `desktop/lira.ico`) não fazem parte
  desta entrega; placeholders locais de teste foram removidos.

## Casas e zonas

Para falar com alguém em uma zona ou casa, selecione o local em
**Canais de voz** no Windows ou em **Voz** no Android. Veja como
[entrar numa chamada em uma zona ou casa](lira-compat.md#entrar-numa-chamada-em-uma-zona-ou-casa).

O Clean usa a serialização `binary` (BinaryPack com chunks) do PeerJS no
canal da sala, recebendo `MAP_SYNC`, `MAP_EDIT` e `ROOM_LOCK_TOGGLE`
completos para listar zonas (inclusive vazias), casas e cômodos com seus
nomes reais. O Clean ainda não oferece a opção de bater na porta de uma
zona trancada (`ROOM_KNOCK_REQUEST/RESPONSE`).
