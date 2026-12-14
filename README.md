# Lira Clean

Aplicativo de desktop para conversar entre pares com uma interface ASCII. Cada instalação do Lira executa o próprio nó Rust. O ícone, as fontes e as cores vêm do Lira Site. Use o botão circular no cabeçalho para alternar entre Noite, Dia e Natureza.

## Lira Clean Nativo para Windows

Execute **Lira-Clean-Nativo-Windows-x64-Setup.exe** da pasta **dist** e abra **Lira Clean Nativo** no menu Iniciar. **abrir-lira-nativo.bat** compila com o Cargo, instala o executável resultante e abre uma conta normal. Para testar Mika e Nara no mesmo computador, use **abrir-lira-nativo.bat --duas-contas**. As duas contas de teste têm perfis independentes e compartilham um grupo de internet por convite.

Na janela nativa, a lira abre **Amizades**. As bolhas da esquerda alternam entre grupos, e os dois botões abaixo delas criam um grupo ou entram com um convite. Abra **Usuários do grupo** pelo ícone no cabeçalho para mostrar os participantes na coluna de canais. O perfil fica no rodapé dessa coluna.

O Nativo usa somente grupos pela internet. Na primeira abertura, cria **Meu grupo**
com um convite próprio e mostra **Convite do grupo → Copiar convite** na coluna de
canais. **Criar grupo** pede somente o nome; **Entrar com convite** aceita o link
compartilhado por outro participante. Códigos de grupos locais não são aceitos.

A versão nativa usa Rust para a interface, a rede P2P e a mídia. As chamadas nativas funcionam entre instalações do Lira Clean Nativo. Em **Compartilhar tela**, escolha uma janela ou monitor. No Windows 11, **Compartilhar áudio da fonte** inclui o som do aplicativo da janela ou o som do sistema quando a fonte é um monitor. O microfone pode ficar silenciado durante a transmissão.

O Nativo também implementa grupos pela internet com convites `lira://join/v1/`,
descoberta Kademlia e conexão direta ou via relay. A configuração dos nós públicos,
a lista assinada do instalador e as condições de liberação estão em
[Grupos de internet no Nativo](docs/native-internet.md). O script
**testar-lira-nativo.bat -InternetOnly** valida esse fluxo com nós locais, sem mover o mouse.

Os dados da versão nativa ficam em **%APPDATA%/Lira Nativo**. Compartilhe o convite para que outra instalação entre no mesmo grupo. Os grupos e suas credenciais são restaurados ao reabrir o perfil. Para compilar, empacotar ou validar a interface com duas contas em modo silencioso, consulte [Compilação e testes nativos](src/native-prototype/README.md).

## Instalar a versão Electron no Windows

Execute **Lira-Clean-0.1.2-Windows-x64-Setup.exe** e abra **Lira Clean** pelo menu Iniciar. A instalação é por usuário e inclui o aplicativo e o nó P2P. Para testar em dois computadores, instale o Lira em ambos, conecte-os à mesma rede local e use o mesmo código de grupo.

O perfil instalado é independente das contas de teste do modo **--duas-contas**. Nome, preferências de áudio, amizades e histórico privado ficam em **%APPDATA%/Lira Clean/profile**. Para conectar manualmente a um nó alcançável, abra **Lira Clean.exe** com **--peer=<endereço QUIC completo>**.

Para testar duas contas no mesmo PC, abra **Lira Clean - Duas contas** pelo menu Iniciar. No projeto, execute **scripts/Abrir-Duas-Contas.ps1**, que usa a instalação ou o pacote atualizado em **dist/win-unpacked**. As janelas **Mika** e **Nara** abrem no mesmo grupo. O mesmo modo pode ser iniciado passando **--duas-contas** para **Lira Clean.exe**. Cada janela guarda seus dados de teste em **%APPDATA%/Lira Clean/duas-contas**.

Para gerar o instalador a partir do código, use Windows x64, Rust estável, as ferramentas de compilação C++ do Visual Studio com o redistribuível x64 e Node.js 22.12 ou posterior. Rode os comandos no **x64 Native Tools Command Prompt** do Visual Studio.

```powershell
npm ci
npm run dist:win
npm run test:desktop
```

O instalador é gerado na pasta **dist**. O teste de desktop abre a janela do Lira e exercita o seletor de tela em uma sessão do Windows com área de trabalho.

## Abrir a sala em desenvolvimento

No Windows, se o executável já estiver compilado, abra o PowerShell na pasta do projeto e execute.

```powershell
.\target\debug\lira-clean.exe --name Mika --room sala-lira
```

Para compilar e executar a partir do código, use Rust estável.

```sh
cargo run --locked -- --name Mika --room sala-lira
```

Abra **http://127.0.0.1:4317**. Em outro computador da mesma rede, use o mesmo código de sala e outro nome. Se estiver testando dois nós no mesmo computador, use uma porta diferente para a segunda interface.

```sh
cargo run --locked -- --name Nara --room sala-lira --port 4318
```

A descoberta local usa mDNS. Para conectar por endereço, abra **Conexão P2P** e copie o endereço QUIC do primeiro nó que seja alcançável a partir do segundo computador. O endereço com `127.0.0.1` serve para dois nós na mesma máquina. Passe o endereço completo em `--peer "<endereço>"` ao iniciar o segundo nó. Use `--udp-port` para fixar a porta P2P e `--no-discovery` para desativar o mDNS.

## Grupos na versão Electron

As bolhas à esquerda alternam entre os grupos abertos no nó. Use **Criar grupo** para escolher um nome e código. Outra pessoa pode abrir **Entrar com código** e usar o mesmo código no próprio nó. Os códigos são públicos e o nome escolhido na criação é local. Cada grupo tem sua conversa, presença e rascunho.

A lista de grupos e o histórico ficam em memória enquanto o nó está aberto. A opção `--room` seleciona o grupo inicial.

## Canais de texto

Use **+** na coluna de canais para criar um canal no grupo atual. Os outros participantes recebem o novo canal pela rede P2P. Cada canal tem sua conversa e seu rascunho. As chamadas de voz pertencem ao grupo inteiro, e a lista de usuários fica no painel direito. Os canais e as mensagens ficam em memória enquanto o nó está aberto.

## Chamada de voz e tela

Abra o mesmo grupo nos dois nós. Em cada janela, clique em **Entrar na chamada** e autorize o microfone. Aguarde os participantes conectarem. O avatar de cada pessoa aparece abaixo do canal de texto de onde ela entrou na chamada e desaparece quando ela sai. Se o microfone estiver indisponível, ainda é possível ouvir e tentar abri-lo depois.

No aplicativo instalado, clique em **Compartilhar tela**, selecione uma tela ou janela e marque **Compartilhar som do sistema** se quiser transmitir também o áudio do Windows. No modo de desenvolvimento no navegador, use as fontes e opções oferecidas pelo seletor dele. O Lira mostra **Tela com áudio** ou **Tela sem áudio** de acordo com a captura. Use **Parar tela** para encerrar a transmissão. Trocar de grupo ou sair da chamada encerra a captura naquela janela.

A voz e o vídeo da tela usam WebRTC direto na rede local. O nó Rust troca a sinalização assinada no grupo. O áudio compartilhado é uma faixa separada do microfone e depende da fonte selecionada e do suporte do navegador. Redes que exigem um relay de mídia ficam fora deste escopo. [WebRTC](https://www.w3.org/TR/webrtc/) · [Captura de tela](https://www.w3.org/TR/screen-capture/).

O RNNoise processa o microfone localmente a 48 kHz. A distribuição [Jitsi RNNoise WASM 0.2.1](https://github.com/jitsi/rnnoise-wasm) é a mesma usada no Lira original. Em `ui/assets`, o binário foi extraído da versão síncrona e o carregador foi ajustado para receber o módulo separado. As licenças acompanham os arquivos. Se o RNNoise falhar, a chamada usa o microfone com o filtro disponível no navegador.

## Escopo atual

- Presença por anúncios assinados e chat em canais de texto, começando por `#geral`. A identidade Ed25519 é preservada nos perfis persistentes. A interface HTTP fica restrita ao próprio computador.
- A sala é identificada por um código público. Qualquer par com acesso à rede e ao código pode participar. O transporte QUIC protege cada conexão e o GossipSub valida a autoria dos eventos.
- Cada nó retém até 100 mensagens por grupo em memória. O histórico termina ao fechar o nó. Mensagens compostas sem pares inscritos aparecem com a marca **Só neste nó**.
- Descoberta pela internet, travessia de NAT, grupos privados, histórico persistente de grupo e relay de mídia ficam fora desta versão.

## Perfil e amizades

Clique no avatar no canto inferior esquerdo para editar o nickname, a descrição e as preferências de áudio. No grupo, clique com o botão direito em outro usuário (ou toque no nome) para convidá-lo. Abra **Amizades** pelo ícone do Lira e aceite o convite na outra conta. Na lista de amizades, selecione uma pessoa online para enviar uma mensagem ou iniciar uma chamada privada. O histórico continua acessível quando ela estiver offline.

As mensagens e a sinalização privadas passam pela conexão QUIC direta entre os dois nós. O status online acompanha a disponibilidade dessa conexão. Para guardar a mesma identidade ao iniciar pela linha de comando, adicione, por exemplo, **--profile .lira-data/Mika**. Use uma pasta diferente para cada conta.

## Quality gates

A versão inicial Android ARM64, seus recursos, compilação e testes estão em
[Lira Clean para Android](docs/android.md).

Para compilar, testar e publicar Windows e Android, dê um duplo clique em
**Publicar-Atualizacao.cmd**. O script cria o commit e envia o código automaticamente
depois dos testes. Consulte [Publicação local e atualizações](docs/releases.md).

A implementação de internet do **Lira Clean Nativo**, incluindo configuração dos
nós públicos, convites e testes, está em [Grupos de internet no Nativo](docs/native-internet.md).
As seções de rede local acima continuam descrevendo o fluxo legado e a versão Electron.

Para preparar uma referência audiovisual e medir uma filmagem externa dos
aparelhos, consulte [Medição de sincronia](docs/live-sync.md). A ferramenta mede
desvio, perdas e marcadores após troca de rota; testes sintéticos não substituem
a medição física.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked
cargo test --locked --release --all-features
cargo doc --locked --no-deps
cargo build --locked
npm ci
npm audit --audit-level=high
npm run check
node --test tests/*.test.mjs
npx playwright install chromium
npm test
cargo deny --locked check advisories licenses
```

Os testes Rust cobrem validação de mensagens, isolamento entre salas, troca assinada por QUIC e proteção da interface local. Os testes no Chromium usam o executável Rust e verificam o chat, a navegação por teclado, os três temas, a recuperação de conexão, a largura móvel, o fluxo de chamada com dois nós e regras automatizadas de acessibilidade. O comando `cargo deny --locked check advisories licenses` verifica as licenças e usa a base de alertas do [RustSec](https://rustsec.org/).

O workflow `Release packages` roda em pull requests para validar sua configuração
e pode ser iniciado manualmente em **Actions → Release packages → Run workflow**,
informando a versão X.Y.Z. A execução manual gera artefatos para baixar no resumo
do run. Cada PR integrado à `main` incrementa a versão e gera uma release
`vX.Y.Z` com o instalador Windows x64
(`.exe`), o APK Android ARM64 (`.apk`) e `SHA256SUMS.txt`. O GitHub destaca o build
mais recente como **Latest**. Quando uma release estável é publicada, o workflow
compila o instalador nativo do Windows e o APK Android ARM64 e atualiza os dois
pacotes e seus checksums na release. O APK é uma
prévia que exige a mesma chave da instalação anterior para atualizar. Configure
[a chave persistente no GitHub Actions](docs/releases.md#assinatura-da-prévia-android).

O Clean Nativo e o Android verificam as releases no GitHub ao abrir e a cada
seis horas. Use **Verificar atualizações** em **Editar perfil** no Windows ou
em **Configurações** no Android. O app confere o SHA-256 antes de oferecer a instalação.

A publicação local continua usando os testes do núcleo, rede, mobile, desktop e
Node, Clippy e lint Android. O publicador também
abre o executável Windows e o APK de teste em um emulador Android isolado, percorre
os controles da interface com perfis temporários e usa áudio sintético. Logs e
caches ficam em `target/`. Pacotes, checksums e relatórios Android ficam em
`dist/releases/`.

O teste Android usa um servidor ADB próprio em uma porta local temporária e o
encerra ao terminar, inclusive em falhas. Os logs `adb-server.log` e
`adb-server.err.log` ficam junto aos relatórios Android; o servidor ADB usado
fora da publicação permanece independente.

