# Lira Clean para Android

O primeiro APK Android usa o mesmo núcleo Rust do aplicativo Windows: identidade
Ed25519, salas privadas, convites `v1`/`v2`/`v3`, chat criptografado, TCP/QUIC/WS/WSS,
relay e cache de catálogos. A interface usa controles nativos Android acessíveis,
ligados ao Rust por uma pequena biblioteca JNI em `android/rust`.

## Funcionalidades desta versão

- Criar um grupo ou entrar por convite. Toque em um grupo na lateral para ver
  suas salas de texto e toque em uma sala para abrir a conversa.
- Criar salas de texto e trocar mensagens com participantes do computador e
  Android. Cada sala tem sua própria conversa.
- Escolher e salvar o nome na primeira abertura; editar depois nas configurações.
- Compartilhar ou copiar convites e consultar os participantes do grupo.
- Consultar os nós conhecidos, adicionar/remover/ativar catálogos e oferecer relay
  público quando houver um endereço externo alcançável.
- Sincronizar automaticamente quando o catálogo local mudar, com agrupamento
  de eventos e consulta remota a cada minuto.
- Guardar identidade, perfil, grupos e cache no armazenamento privado do app.
- Aparência do Lira: Pixelify Sans nos títulos, Martian Mono no texto, painéis
  roxos e temas Noite, Dia e Natureza em Configurações.
- Entrar e sair da chamada do grupo, ativar/silenciar o microfone e silenciar a
  saída. O áudio usa Opus a 48 kHz e o transporte criptografado do Windows.
- Entrar numa sala do **Lira normal** colando o convite dele (`LIRA-ALL:`,
  `lira://join?invite=` ou link `/join#invite=`) no mesmo campo de convite:
  presença, chat cifrado de ponta a ponta, voz Opus com microfone/saída reais
  do aparelho e tela recebida decodificada. O núcleo é o mesmo
  `src/lira_compat` validado no desktop (feature `lira-compat-transport`
  ligada em `android/rust/Cargo.toml`), com identidade P-256 própria
  persistida no perfil. A mídia usa SFrame E2EE quando a sala negocia
  (`e2ee_media` por par; a tela mostra “Mídia cifrada de ponta a ponta
  (SFrame)” ou avisa quando algum par está sem). Na sala dá para escolher
  o canal de voz (zonas/casas anunciadas) e o **canal de texto** (filtro e
  envio no canal escolhido), ajustar o **volume por usuário** e o **volume
  da live** (botão Volumes, 0–200%, mesmo roteamento de ganho do desktop),
  **adicionar amigo** a partir do roster, **ir até um participante**
  (teleporte) e conferir o **host verificado · SAS**. Na chamada do grupo
  Clean também há volume por usuário e da live por participante, e a
  descrição do perfil (bio) é editável em Configurações. Hospedar sala do
  Lira fica fora.
- **Salas disponíveis** (botão na tela inicial): mesma lista do desktop,
  das mesmas três fontes — relay JSON `/rooms` do code.run, MQTT EMQX e
  HiveMQ e `GET /published-rooms` do Servidor Lira — com badges de conexão
  dos três relays, busca local e entrada pela lista (sala publicada sem
  anfitrião ativo fica desabilitada com explicação). O Hub só conecta com a
  tela aberta, para poupar bateria/dados.
- **Amigos do Lira** (botão na tela inicial): código `u-…` próprio
  (copiar/compartilhar), enviar pedido por código ou pelo roster da sala,
  aceitar/recusar pedidos, presença online/na sala, DM cifrada com recibos
  de entrega/leitura, entrar na sala do amigo (pelo anúncio do Hub ou via
  `room-entry` cifrado) e remover amigo. O link de amigos é o mesmo do
  desktop (PeerServer + WebRTC `json`, handshake E2EE com pin); pedidos/DMs
  também chegam pela sala compat (`E2EE_DIRECT_ENVELOPE`) e pendências são
  reenviadas quando o link autentica, como no desktop.
- **Amigos Clean** (botão na tela inicial): amigos do grupo Clean
  (libp2p, mesmo núcleo social do desktop) — adicionar pela lista de
  Participantes de um grupo, aceitar pedidos, presença online/em chamada,
  DM com histórico, **chamada privada 1:1** (iniciar pelo botão Ligar,
  atender tocando no aviso de chamada privada, que abre a conversa do
  amigo) e arquivos na DM. Na chamada privada valem os mesmos controles
  da chamada do grupo (microfone, saída, volumes, live, tela e câmera).
- **Arquivos** (botão + no compositor da sala e da DM Clean): enviar e
  baixar anexos de até 100 MB pelo seletor do Android (SAF), com o mesmo
  protocolo do desktop (`src/files.rs` no núcleo compartilhado,
  `/lira-clean/chat-file/1` e `/2` com prova do convite e retomada).
  Tocar em **Baixar** numa mensagem com anexo salva no destino escolhido.
- **Compartilhar tela e câmera do aparelho**: na chamada do grupo/DM
  Clean e na sala do Lira, **Compartilhar tela** (MediaProjection +
  encoder AVC do aparelho, serviço de primeiro plano próprio) e
  **Câmera** (frontal/traseira, permissão pedida na hora) publicam
  H.264 até 640×480. Na sala do Lira a câmera é declarada como câmera
  (`isCameraOff: false`, sem `isScreenSharing`); no grupo Clean tela e
  câmera viajam na mesma trilha live do desktop, que não tem trilha de
  câmera separada — quem recebe vê como transmissão ao vivo. Tela e
  câmera são mutuamente exclusivas (uma trilha de vídeo).
- **Assistir à tela na sala do Lira**: **Assistir à live** mostra a tela
  compartilhada (H.264 decodificado no aparelho, tela cheia igual à live
  do grupo). Tela em VP8/VP9 continua só no indicador textual, porque o
  decodificador de vídeo do app é AVC.
- **Avatar do perfil** (Configurações): escolher imagem (PNG/JPG/WebP
  reduzida a 96×96 PNG; GIF até 512 KB como está, animado onde o
  Android suporta), remover e ver o avatar próprio e dos amigos Clean
  (rodapé, configurações e lista de amigos), nos mesmos limites do
  desktop (`social::Avatar`, PNG/GIF até 512 KB).
- **Voz e áudio** (Configurações): rota de áudio (automática,
  alto-falante, ouvido, Bluetooth, fone com fio), volume da saída e
  ganho do microfone (0–200%), supressão de ruído e cancelamento de eco
  do aparelho e atenuação enquanto fala — mesmas preferências do perfil
  do desktop (`social::Audio`), aplicadas na chamada atual e nas
  próximas. Efeitos sonoros do desktop não têm equivalente no Android.
- **Conta** (botão na tela inicial): entrar, criar conta com confirmação
  por código de e-mail, recuperar senha (código + nova senha), sair e
  sincronizar agora, pelo mesmo proxy `/account` do desktop. O sync toca só
  `profile` e `friend:*`; outros itens da conta e chaves E2EE nunca são
  lidos nem apagados. Nome e código de amigo restaurados da conta são
  adotados no perfil local.

O relay público começa desativado no celular para poupar bateria e dados. A
O serviço de sinalização no code.run continua como catálogo inicial, sem ser um requisito quando há convites e
rotas conhecidas. Um catálogo sem nenhum relay alcançável não garante conexão
entre redes com NAT restritivo; a implantação do serviço de sinalização é separada do APK.

O app mantém a conexão P2P em um serviço de primeiro plano, com notificação
persistente. **Receber chamadas com o app fechado**, nas configurações, controla
esse serviço. Android 13 ou posterior pede permissão para mostrar notificações.
Um aviso identifica a sala e quem iniciou a chamada; tocar nele reabre a sala.
Chamadas privadas só geram avisos para contatos aceitos. A mesma sessão não toca
repetidamente; o aviso é removido quando a chamada termina ou expira.

Fechar a tela ou remover a tarefa dos recentes mantém o serviço. O Android pode
reiniciá-lo após encerrar o processo por memória; ele restaura as salas e refaz
as conexões. **Forçar parada**, reiniciar o aparelho sem abrir o app e restrições
de bateria do fabricante podem interromper a recepção. Esta implementação usa
P2P com serviço persistente; não usa FCM/push para acordar um processo parado.

Ao tocar em **Entrar na chamada**, o app pede permissão de microfone e inicia o
serviço de áudio. O microfone entra silenciado; toque em **Ativar microfone**
para transmitir. O áudio pode continuar com a tela fechada enquanto a chamada
estiver ativa. Sair da chamada libera os dispositivos e restaura o modo de áudio.
O Android aplica as restrições de permissão e foco de áudio do sistema. A saída
inicial usa o modo de comunicação do aparelho, incluindo fones conectados.
O Android pode assistir às telas compartilhadas pelos participantes da chamada:
toque em **Assistir à live** para começar a receber o vídeo e o áudio da fonte
pelo mesmo núcleo Rust do desktop, e use o botão **Tela cheia** para ampliar a
reprodução por toda a tela (ou **Parar de assistir** para encerrar a recepção).
O botão **i** no canto superior esquerdo mostra a resolução decodificada, FPS e
bitrate de vídeo recebidos no último segundo, codec e estado de reconexão.
Parar a transmissão, trocar a fonte ou sair da chamada limpa a imagem e as
estatísticas; quadros de uma decodificação anterior são descartados.
A distribuição da live pela árvore P2P permanece ativa automaticamente fora de
redes móveis (Wi-Fi/Ethernet) e é desativada automaticamente em dados móveis.
Ressalvas honestas: compartilhar tela/câmera, rota Bluetooth e o
decodificador da tela compat dependem do aparelho (MediaProjection,
MediaCodec, Camera2) e precisam de validação em aparelho real; o
encoder prefere H.264 High (exigido pela trilha live do grupo Clean) e
aparelhos sem esse perfil podem não publicar no grupo, embora a sala do
Lira aceite o H.264 codificado. Ao entrar em um grupo, o Android recebe o histórico que os outros
participantes atualizados ainda têm em memória, com até 100 mensagens por sala
em cada nó.

## Compilar

Requisitos: Rust estável, Node.js 22 ou posterior, JDK 17 ou posterior compatível com Gradle 8.11.1,
Android SDK API 35, build-tools 35.0.0 e NDK 28.2.13676358.
O Gradle Wrapper incluído baixa e verifica o Gradle 8.11.1.
Instale os componentes Android pelo SDK Manager e aceite as licenças indicadas.

```powershell
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
$env:ANDROID_HOME = 'C:\Android\sdk'
.\scripts\Build-Android.ps1
```

O comando gera `dist/android/Lira-Clean-Android-preview.apk` para ARM64, Android 8
ou posterior. O APK de desenvolvimento usa a chave de depuração do ambiente.
Mantenha essa chave para atualizá-lo sem reinstalar. Uma reinstalação apagando os
dados remove a identidade e os convites guardados.

Para uma distribuição definitiva, use `-UnsignedRelease` e assine o APK com a
chave de publicação do projeto, mantida fora do repositório. Não usamos a chave
de depuração como chave de publicação. O NDK e o empacotamento são configurados
para bibliotecas compatíveis com páginas de memória de 16 KB.

Compilação equivalente no Linux:

```sh
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
cargo ndk --platform 26 -t arm64-v8a -o android/app/src/main/jniLibs \
  build --release --locked --manifest-path android/rust/Cargo.toml
node scripts/android-notices.mjs
bash android/gradlew -p android --no-daemon assembleDebug
```

## Validação

```powershell
cargo test --release --locked --manifest-path android/rust/Cargo.toml
cargo clippy --locked --manifest-path android/rust/Cargo.toml --all-targets -- -D warnings
.\scripts\Build-Android.ps1 -Architectures arm64-v8a,x86_64 -Tests
cargo build --release --locked --bin lira-p2p-node
cargo build --release --locked --manifest-path android/rust/Cargo.toml --example test_peer
$env:ANDROID_SERIAL = 'emulator-5554'
node tests/android.e2e.mjs
```

O teste de ponta a ponta exige um emulador isolado; recusa dispositivos físicos,
pois limpa os dados de `dev.lira.clean` nesse emulador. Usa os controles reais da
interface para salvar nome, criar sala, copiar convite, entrar na sala de outro
participante Rust e trocar mensagens nos dois sentidos por relay WS. Reinicia o
processo e confirma o perfil e as salas restaurados. Também valida a verificação
automática de atualizações contra um servidor local em cenários atual, antigo,
prévia, offline, SHA-256 inválido, nova tentativa após falha e download válido
com acionamento da interface **Instalar atualização**. Fecha a tela e remove a
tarefa dos recentes, inicia uma chamada real pelo participante Rust, verifica
o aviso sem duplicação e abre a sala tocando na notificação. Entra na chamada,
mede áudio sintético nos dois sentidos antes da saída física silenciada, testa
mute e saída da chamada. Recebe vídeo e áudio de uma fonte sintética no computador,
verifica as dimensões e as taxas recebidas no painel **i**, para a transmissão,
troca a fonte e sai e volta à chamada com o vídeo ainda ativo. O modo de teste
não abre o microfone nem o alto-falante do emulador. Também troca e restaura o
tema pela interface. Todos os serviços
de teste são locais e só seus próprios processos são encerrados.

`ADB`, `LIRA_P2P_NODE`, `LIRA_ANDROID_PEER` e `LIRA_ANDROID_APK` permitem escolher
ferramentas e executáveis já compilados. O catálogo de teste é aceito por intent
somente em APKs com `FLAG_DEBUGGABLE`; o APK release não usa esse parâmetro.

Para verificar o serviço de sinalização real (code.run) sem abrir interfaces nem usar perfis
pessoais, compile o exemplo `test_peer` acima e execute:

```powershell
$env:LIRA_TEST_LIVE_CODE_RUN = '1'
node tests/code-run-relay.e2e.mjs
```

Esse teste é opcional e usa a rede pública. Dois clientes Rust temporários,
com conexão direta desativada, descobrem o relay pelo catálogo, reservam uma
rota WSS e confirmam chat nos dois sentidos. Os relatórios ficam em
`target/code-run-relay-e2e-*`. O transporte conserva o domínio original durante
TLS para enviar SNI e validar o certificado, mesmo quando TCP/QUIC usam DNS.
`LIRA_TEST_CODE_RUN_VOICE=1` acrescenta a medição de voz sintética nos dois
sentidos pelo serviço público, sempre sem saída física de áudio.

A publicação é feita localmente por **Publicar-Atualizacao.cmd**, na raiz.
Ele compila ARM64, executa testes Rust e Node, Clippy e lint, empacota o APK,
confere assinatura e alinhamento de 16 KiB e publica o APK de prévia na mesma
release `vX.Y.Z` do instalador Windows. Baixe o APK e `SHA256SUMS.txt` nessa página.
O publicador baixa os dois pacotes e verifica seus checksums antes de publicar
a release.

A versão Android é injetada por `liraVersionName` e `liraVersionCode`, sem editar
os fontes entre build e commit. Os caches locais são reutilizados. O publicador
testa a interface em um emulador x86_64 criado para a execução. O roteiro abre o
app, cria o perfil, muda temas, usa salas e convites, troca mensagens e mede a
voz nos dois sentidos. Também verifica a notificação em segundo plano e a
restauração do perfil ao reabrir. O pacote para publicação contém apenas ARM64.
`tests/android-release.e2e.mjs` confere os dois pacotes em uma release publicada.
Veja [Publicação local](releases.md) para os pré-requisitos e logs.

As prévias usam a chave de depuração persistente da máquina local. Preserve a
chave para atualizar instalações sem troca de assinatura. Para distribuição
definitiva, configure uma chave de assinatura própria.

Quando há internet, o aplicativo consulta as releases em segundo plano ao
abrir e a cada seis horas (repetindo em um minuto após falha de rede), exibindo
**Atualizar para X.Y.Z** na tela inicial e em **Configurações → Atualizações**
apenas para uma release estável maior que a instalada (desconsiderando o sufixo
`-preview` da compilação local) com APK ARM64 e SHA-256 válidos. O download é
gravado de forma atômica, conferido por tamanho, cabeçalho APK (`PK`) e SHA-256
no núcleo Rust e entregue ao instalador do Android por `ApkProvider`,
solicitando permissão de fontes desconhecidas (`REQUEST_INSTALL_PACKAGES`)
quando necessária.

O empacotamento inclui os avisos de licença das dependências e o fonte original
de `attohttpc 0.30.1`, usado pelo UPnP sob MPL-2.0. Os avisos podem ser consultados
em **Configurações → Licenças de código aberto**; o fonte também está no APK em
`assets/open-source/attohttpc-0.30.1/`.
