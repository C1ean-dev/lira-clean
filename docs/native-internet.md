# Grupos de internet no Lira Clean Nativo

Esta implementação usa uma rede libp2p própria. Não exige VPN. Os serviços
PeerJS e TURN do Lira Electron não falam Kademlia ou Circuit Relay v2 e não
podem ser usados como nós desta rede.

## Usar o aplicativo

O Nativo usa somente grupos pela internet. Na primeira abertura de um perfil,
cria **Meu grupo** com um convite próprio. Clique em **Copiar convite**, ou use
**Criar grupo** e informe apenas o nome para criar outro. A outra pessoa cola o link
em **Entrar com convite**. O convite dá acesso ao grupo; compartilhe-o somente
com quem deve participar. Ele fica no perfil local, sem ser publicado na DHT.
Códigos antigos de grupos locais são rejeitados. O modo **Duas contas** também
usa um grupo de internet: o lançador compartilha o convite entre os processos
pelo canal de entrada, sem colocá-lo na linha de comando.

Na primeira abertura, escolha seu nome antes de usar as salas. A escolha fica
salva; perfis existentes com nome personalizado continuam sem repetir essa tela.
Entrar pelo link anuncia o participante automaticamente. A presença e o estado
da chamada também usam uma troca direta autenticada pelo segredo do convite,
além do GossipSub. Clique em **Entrar na chamada** e ative o microfone para falar.
**Adicionar** na lista de usuários envia uma solicitação de amizade, que é
opcional para participar da chamada do grupo.

**Conexão P2P** informa a descoberta, a conexão direta, o relay ou a reconexão.
O chat e a presença são criptografados antes do GossipSub. A presença usa pulsos
de 15 segundos e expira após 45 segundos sem atualização. Ao entrar ou reconectar,
o aplicativo busca as mensagens que outros participantes atualizados ainda têm
em memória, incluindo as enviadas quando alguém estava sozinho. Cada sala retém
até 100 mensagens por nó. Se todos os participantes fecharem o app, esse histórico
se perde. Cargos e revogação individual não fazem parte desta entrega.

Anexos usam streams com prova de conhecimento do segredo, limite de 100 MiB,
verificação SHA-256 e retomada do arquivo parcial durante a reconexão. A versão
antiga do protocolo não permite baixar anexos de grupos de internet.

Microfone e som da tela usam Opus a 48 kHz, em trilhas separadas. O receptor
seleciona até oito microfones por atividade. A tela tem descarte de quadros e
orçamento de vídeo. Áudio da tela e vídeo usam a mesma árvore, com até
três filhos por nó da transmissão. Cada filho ocupa uma vaga, mesmo quando
recebe as duas trilhas. As trilhas mantêm streams separados. O vídeo orienta a
troca de rota e o áudio segue a nova rota quando está ativo.

O Windows pode codificar H.264 High por hardware quando encontra `ffmpeg.exe`
no PATH, um encoder de GPU responde e todos os espectadores anunciam suporte.
A origem tenta AMF, NVENC, Quick Sync e Media Foundation em modo de hardware.
O Android anuncia suporte quando encontra um decoder MediaCodec High
compatível. A origem volta para JPEG se entrar um espectador sem suporte ou se
o encoder de hardware não funcionar. O painel **i** mostra o codec do quadro
decodificado. O FFmpeg é uma dependência opcional do Windows e o instalador
continua podendo ser usado em modo JPEG sem ele.

Nas lives pela internet, o Windows pode enviar quadros H.264 dependentes quando
todos os espectadores anunciam suporte ao formato interquadro. O app mantém
H.264 com imagens independentes para clientes que anunciam apenas H.264. O
receptor entrega os quadros dependentes em ordem. Ao detectar uma lacuna ou
trocar de rota, descarta os dependentes até chegar um novo IDR com os parâmetros
do codec. O pedido autenticado chega à origem pelo controle da live, com limite
de frequência. A origem reinicia o encoder ativo para produzir o IDR sem
alterar as conexões da árvore. Também envia IDRs periódicos. [RFC 6184](https://www.rfc-editor.org/rfc/rfc6184.html)

Quando todos anunciam suporte e a origem Windows tem o encoder `libvpx-vp9`
do FFmpeg, a live pela internet negocia VP9 SVC temporal L1T2. Um único encoder
produz a base e a camada adicional. A base usa a trilha 3; os quadros adicionais
usam a trilha 4. O retransmissor repassa os bytes comprimidos, cifrados e
assinados da origem. Abre a trilha 4 somente quando um consumidor local ou
um filho a solicita e a fecha ao perder o último consumidor, preservando as
conexões da base e do áudio e o limite de três filhos por nó.

No Android, tocar na imagem amplia a visualização e solicita ambas as camadas;
recolher a imagem retorna à base. No Windows, o espaço disponível da visualização
seleciona a camada adicional a partir de 480 pontos. A demanda expira após um
segundo sem atualização da interface. O painel informa camadas adicionais
realmente recebidas nos últimos 700 ms. Perder uma camada adicional não pede
quadro-chave; perder uma base bloqueia dependentes até a recuperação. As trilhas
são ordenadas pelo instante de captura antes de entrar no decoder.

Este modo VP9 usa CPU. O encoder AMF disponível não expõe camadas temporais
pela interface FFmpeg; não se descarta um quadro H.264 dependente para simular
SVC. Clientes sem VP9 continuam negociando H.264 High na GPU ou JPEG.
A configuração VP9 usa `error-resilient=1`, sem quadros alternativos ou atraso
de lookahead. Um teste do encoder compara os pixels da base com e sem toda a
camada adicional. [FFmpeg libvpx](https://www.ffmpeg.org/ffmpeg-codecs.html#libvpx)

A live tenta abrir um DataChannel WebRTC em cada trecho da árvore, com
`ordered: false` e `maxRetransmits: 0`. A oferta e a resposta passam pelo stream
libp2p autenticado e a admissão usa o mesmo bilhete assinado da transmissão.
Cada mensagem leva até 16 KiB do pacote cifrado da origem. A remontagem tem
limites de memória e uma janela de 60 ms para reordenar fragmentos e descartar
pacotes incompletos. Retransmissores encaminham os bytes comprimidos, cifrados
e assinados pela origem.

O ICE usa os candidatos das interfaces locais. Se o UDP não estabelecer a
conexão ou deixar de funcionar, o receptor tenta continuar por stream com o
mesmo pai. A instalação atual não configura serviços STUN ou TURN externos.
O painel **i** informa o transporte dos quadros recebidos. [W3C WebRTC](https://www.w3.org/TR/webrtc/#dom-rtcdatachannelinit)

Em clientes atualizados, o áudio da tela e o vídeo usam marcas de captura do
mesmo relógio monotônico. A reprodução pela internet parte de um buffer de
160 ms, corrige a deriva gradualmente e reinicia a fila quando o vídeo perde
a rota. A fila de vídeo admite até 64 quadros e 2 MiB, para não descartar
continuamente imagens antes do horário previsto quando a trilha de áudio abre
com um pacote atrasado. O painel **i** indica quando o relógio comum está ativo. Clientes e
pacotes antigos continuam usando a reprodução anterior.

Quando um participante inicia uma live, os demais clicam em **Assistir à live** para começar a receber vídeo e áudio da tela (e podem ampliar para **Tela cheia** ou usar **Parar de assistir**). A redistribuição na árvore da live fica sempre ativa no desktop e no Wi-Fi/Ethernet do celular, desativando-se automaticamente quando o celular usa redes móveis. Nós públicos com a função `media` também podem encaminhar. Sem uma vaga na árvore, o espectador aguarda. Os microfones usam streams autenticados entre os participantes e cada receptor sinaliza quais vozes deseja receber.

## Entrada pelo criador ou por outro participante

**Copiar convite** gera um link `lira://join/v3/` com as rotas assinadas do participante que o copiou, até três outros contatos de entrada, fontes públicas de catálogo e até quatro anúncios de nós conhecidos. Cada rota de entrada é vinculada ao PeerID e ao grupo. Os anúncios públicos são separados do segredo da sala. Convites `v1` e `v2` continuam sendo aceitos; todos os participantes precisam da nova versão para abrir convites `v3`.

Quem entra tenta esses endereços sem depender de mDNS ou do catálogo público. Os participantes compartilham suas rotas pelo canal criptografado do grupo e guardam os contatos no perfil. Qualquer membro pode copiar um convite atualizado. Se o criador sair, os participantes conectados continuam conversando e um convite copiado de quem permaneceu permite novas entradas. Um link antigo que só conhece computadores desligados precisa ser atualizado; não existe descoberta global sem nenhum ponto inicial alcançável.

O aplicativo escuta QUIC e TCP, tenta IPv6 quando disponível e usa UPnP para mapear suas próprias portas quando o roteador permite. O mapeamento tem concessão temporária e não altera regras do firewall do Windows. CGNAT, firewall e roteadores sem suporte podem impedir o acesso externo; nessa situação continua sendo necessário outro participante alcançável ou um relay. A interface informa quando o acesso externo ainda não foi confirmado.

Todo participante pode oferecer relay. Com **Oferecer relay público quando acessível** ativado e pelo menos um endereço público candidato, anuncia essa capacidade e permite reservas de outras identidades da rede, mesmo de outras salas. Sem endereço público ou com essa opção desativada, o relay integrado atende apenas membros autenticados dos grupos ativos. O limite permanece em 32 reservas, 64 circuitos simultâneos, oito por participante e 128 MiB/900 segundos por circuito, com limites de frequência. Anunciar um endereço não comprova sua acessibilidade: AutoNAT e os resultados das conexões continuam determinando a condição real. O encaminhamento da árvore de live continua respeitando sua opção própria. As rotas de entrada do convite expiram em até sete dias; copiar novamente atualiza as informações.

`npm run test:native-room-host -- -Executable CAMINHO_DO_EXE` valida convite, chat, voz e entrada por outro participante depois da saída do criador, pela interface, sem bootstrap nem mDNS e com áudio silenciado. `--p2p-listen /ip4/127.0.0.1/udp/0/quic-v1` mantém esse teste isolado da rede e desativa o mapeamento de portas; em operação normal a escuta usa as interfaces disponíveis.

## Catálogos compartilhados e configurações

No desktop, minimizar mantém as salas e chamadas conectadas e envia a janela
para a bandeja do sistema. O menu do ícone oferece **Abrir Lira Clean** e
**Sair do Lira Clean**. Fechar a janela ou escolher sair encerra o aplicativo
e suas conexões; o botão fechar não o deixa escondido em segundo plano.

O teste `tests/native-tray.e2e.ps1` verifica minimizar e fechar. Para conferir
o menu da bandeja manualmente, minimize, clique no ícone do Lira e escolha
**Abrir Lira Clean**; depois minimize novamente e escolha **Sair do Lira Clean**.

Em **Editar perfil → Rede P2P e catálogos**, a fonte padrão é
`https://p01--lira--tj9yvq5j5cgs.code.run/p2p/catalog/v1`. É possível consultar os nós,
editar ou adicionar endpoints, ativar/desativar fontes, removê-las e solicitar
sincronização. As alterações são aplicadas em **Salvar rede P2P**. Fontes públicas
usam HTTPS, sem credenciais, query ou fragmento; HTTP fica restrito a endereços
numéricos de loopback para instalações locais. A resolução das fontes remotas
filtra IPs privados, e o cliente não segue redirecionamentos.

Toda alteração no catálogo local aciona a sincronização automática: anúncios do
próprio computador, fontes salvas e registros recebidos por convites, participantes
ou outros catálogos. Mudanças próximas são agrupadas durante um segundo; se uma
atualização chegar durante um envio, outra rodada usa o estado mais recente.
O aplicativo também consulta as fontes habilitadas a cada minuto para descobrir
mudanças remotas e tentar novamente fontes indisponíveis, com até três fontes em
paralelo. Faz GET antes do POST para conferir se o endpoint responde ao protocolo
e envia apenas anúncios e fontes que o destino ainda precisa receber, evitando
ciclos de reenvio. Cada requisição tem prazo de cinco segundos. O botão de
sincronização continua disponível para solicitar uma consulta adicional.
O envio inclui anúncios públicos recentes conhecidos, nunca o convite, segredo,
nome da sala ou conteúdo das conversas. Um computador sem endereço público
continua buscando e compartilhando anúncios conhecidos; ele não é apresentado
como relay público alcançável.

Cada anúncio contém a chave pública, PeerID, endereços, capacidade e validade,
assinado pela identidade persistente do próprio nó. Anúncios duram dez minutos;
o cache guarda até 128 identidades e oito fontes. São armazenados no perfil em
`p2p-catalogs.json` e `p2p-catalog-cache.json`. Endereços assinados antigos podem
ser tentados por até sete dias como último caminho local, mas anúncios expirados
não são republicados. Os anúncios recebidos em convites e pelo canal criptografado
da sala alimentam o mesmo cache e acionam o envio automático ao serviço de sinalização e às demais
fontes habilitadas.
Uma fonte desativada não é reativada ao reaparecer em um convite.

O serviço aceita GET/POST em `/p2p/catalog/v1`, valida assinaturas e limites,
descarta anúncios expirados e limita registros por requisição, total de nós e
requisições por IP. O campo `sources` permite descobrir fontes alternativas.
Com `LIRA_P2P_CATALOG_FILE`, persiste o cache em disco; sem armazenamento
persistente, os clientes o recompõem após a recriação da instância.

## WSS e publicação no code.run

O cliente e o nó suportam WebSocket seguro, com verificação normal de certificado
TLS, autenticação Noise do PeerID e multiplexação Yamux. QUIC e TCP continuam
disponíveis. No code.run, TLS termina na borda; `/p2p/relay` encaminha a conexão
WebSocket a um nó Rust em `127.0.0.1:9001`. O proxy só aceita upstream local fixo,
mantém os dados binários e a contrapressão e não encaminha cookies do cliente.

No formato multiaddr desta versão de rust-libp2p, o caminho público é
`/dns4/SEU_HOST/tcp/443/tls/x-parity-ws/%2Fp2p%2Frelay/p2p/PEER_ID`.
`/tls/ws` representa o caminho `/`; `x-parity-ws` preserva `/p2p/relay`.
Operadores podem usar `--catalog-url URL` várias vezes para anunciar a identidade
do nó e aprender outros nós. Preserve a pasta `--data` para manter a identidade.

O serviço `lira-signaling` precisa receber os módulos `p2pCatalog.mjs` e
`p2pRelay.mjs` e o roteamento correspondente em `server.js`; a alteração completa
está em `patches/lira-signaling-p2p-catalog-wss.patch`.

O pacote publicado contém `Dockerfile`, `relay/` e o serviço Node na raiz, sem `.env`, chaves
privadas ou `node_modules`. Publique sua raiz como serviço Docker no code.run e use `/health`
no health check. O contêiner inicia Node e o relay Rust, reiniciando o relay se
ele parar. Configure `LIRA_P2P_RELAY_ADVERTISE` com o endereço WSS público
(`/dns4/p01--lira--tj9yvq5j5cgs.code.run/tcp/443/tls/x-parity-ws/%2Fp2p%2Frelay` no serviço atual);
catálogos independentes também definem `LIRA_P2P_CATALOG_URL` com a própria URL
pública, pois não há federação automática para um segundo catálogo. Guarde `/var/lib/lira`
em armazenamento persistente quando precisar preservar identidade e catálogo.
Os segredos de relatórios/atualizações continuam exclusivamente nas variáveis do
serviço. O relay não recebe chaves privadas de participantes nem segredos de salas.

O teste de TLS verifica aceitação com certificado confiável, recusa de certificado
não confiável e recusa de PeerID incorreto. `tests/native-catalogs.e2e.ps1` usa
duas fontes HTTP locais, o proxy WS real e um relay nativo: configura, consulta,
publica, interrompe os catálogos e comprova chat e recuperação pelo cache. TLS
público e a conectividade entre redes reais dependem da publicação e dos testes WAN.

## Operação direta de um nó público

Compile com Rust e as ferramentas C++ do Visual Studio no Windows, ou com o
toolchain Rust da plataforma do servidor:

```powershell
cargo build --locked --release --features native-media --bin lira-p2p-node
```

Cada operador precisa de um endereço público alcançável e de portas TCP e UDP
liberadas no servidor. A configuração de portas é responsabilidade do operador;
os usuários do aplicativo não precisam abrir portas.

```powershell
.\target\release\lira-p2p-node.exe --data C:\LiraNode\perfil `
  --listen /ip4/0.0.0.0/tcp/4001 --listen /ip4/0.0.0.0/udp/4001/quic-v1 `
  --advertise /dns4/SEU_DOMINIO/tcp/4001 `
  --advertise /dns4/SEU_DOMINIO/udp/4001/quic-v1 --media-forwarding
```

O nó acrescenta seu `/p2p/PEER_ID` aos endereços e mostra os endereços completos.
Preserve `--data`: essa pasta guarda a identidade persistente. Use
`--bootstrap ENDERECO_COMPLETO_DO_OUTRO_NO` para interligar operadores. A
reservação de relay no cliente usa até dois nós.

As cotas padrão são 512 circuitos no total, 64 por participante, 1 GiB e 900
segundos por circuito. Ajuste `--max-circuits`, `--max-circuits-per-peer`,
`--max-circuit-bytes` e `--max-circuit-seconds` à capacidade do servidor. A
reconexão permite substituir circuitos que alcançarem essas cotas. O
encaminhamento de mídia é opcional e tem capacidade limitada por nó.

## Lista assinada opcional e instalador

O catálogo compartilhado não exige uma chave central incorporada ao executável.
O manifesto abaixo continua disponível para operadores que também queiram fixar
uma lista administrativa inicial.

Gere a chave de assinatura fora do servidor de sinalização. Guarde a chave privada somente no
ambiente de publicação da lista:

```powershell
node scripts/sign-p2p-bootstrap.cjs keygen chave-privada.pem chave-publica.txt
```

Crie um catálogo JSON com este formato, substituindo os valores de exemplo por
identidades e endereços reais:

```json
{
  "version": 1,
  "revision": 1,
  "expires": 1800000000,
  "nodes": [
    {
      "peer_id": "PEER_ID",
      "addresses": ["/dns4/SEU_DOMINIO/tcp/4001/p2p/PEER_ID"],
      "roles": ["bootstrap", "relay", "media"]
    }
  ]
}
```

`expires` é um timestamp Unix futuro, com validade máxima de 30 dias. Aumente
`revision` a cada atualização. Assine sem enviar a chave privada ao backend:

```powershell
node scripts/sign-p2p-bootstrap.cjs sign chave-privada.pem catalogo.json manifesto.json
$env:LIRA_P2P_CATALOG_KEY = (Get-Content chave-publica.txt -Raw).Trim()
$env:LIRA_P2P_BOOTSTRAP_MANIFEST = Get-Content manifesto.json -Raw
cargo build --locked --release --manifest-path src/native-prototype/Cargo.toml --target-dir target/native-prototype --bin lira-native
```

Essas duas variáveis incorporam a chave pública e a lista inicial ao executável
usado pelo instalador existente. No serviço `lira-signaling`, configure as mesmas
variáveis com a chave **pública** e o manifesto assinado. A nova rota
`GET /p2p/bootstrap/v1` apenas entrega o documento. O cliente verifica assinatura,
validade, revisão e endereços, consulta em segundo plano e guarda uma cópia no
perfil. O serviço de sinalização não recebe convites ou contatos dos grupos. Um catálogo válido
já instalado ou em cache permite descoberta durante a indisponibilidade do serviço.

Para um ambiente de teste sem recompilar a chave, `--p2p-config ARQUIVO` aceita
`{"public_key":"CHAVE_PUBLICA", "manifest":{...}}`. Endereços explícitos podem
ser passados com `--p2p-bootstrap ENDERECO`. `--p2p-relay-only` bloqueia a seleção
de rotas diretas para validar o fallback; `--no-discovery` desliga mDNS.

## Testes e condição de liberação

### Recuperação de rede e mapeamento de portas

O cliente acompanha a rota IPv4 padrão e o endereço local a cada cinco segundos
(Windows e Linux). Ao mudar de rede, descarta candidatos externos antigos,
reinicia a descoberta UPnP, refaz reservas e busca os participantes novamente.
Uma porta de escuta fechada é reaberta em segundo plano. Convites e relays usam
espera progressiva limitada, com variação por participante, para não insistir
continuamente em um destino indisponível. Há até duas reservas simultâneas.

Além de UPnP, o app tenta PCP MAP no gateway IPv4 e NAT-PMP como alternativa,
somente para as portas TCP e QUIC que abriu. Os pedidos não usam THIRD_PARTY,
não criam mapeamentos globais e usam nonce aleatório no PCP. As concessões de
até dez minutos são renovadas na metade do período; candidatos expirados são
removidos. O processo tenta remover suas concessões ao encerrar normalmente;
após encerramento forçado, elas expiram no roteador. Mudanças no endereço externo
são aprendidas na renovação. PCP via servidor específico do provedor/DHCP,
anúncios multicast e PCP IPv6 não estão implementados. Relays continuam sendo
necessários quando o roteador/provedor bloqueia os protocolos ou há CGNAT sem
suporte. Uma concessão é um candidato de rota: AutoNAT ainda precisa confirmar
a acessibilidade. `--p2p-relay-only` e fixtures de áudio não criam mapeamentos.

### Relatos de conexão

O botão **Enviar logs** mantém o fluxo existente de descrição e envio para
`C1ean-dev/lira-clean/issues`. O pacote inclui `p2p-conectividade.jsonl`, com
eventos técnicos recentes de descoberta, entrada, transporte TCP/QUIC, rota
direta/relay, falhas, duração, reservas, NAT e mapeamentos de portas. Os mesmos
eventos ficam em `logs/lira-native.jsonl` no perfil, com rotação. Não são
coletados automaticamente convites, chaves, nomes de salas ou conteúdo de chat.
Os eventos da rede não incluem IPs nem identidades dos participantes. A issue
inclui o vínculo do pacote de logs mesmo quando não há anexos escolhidos.
Não há envio automático: o usuário aciona o botão. Falha no serviço mantém a
opção de salvar o relatório ou concluir pelo GitHub.

O teste `tests/native-room-host.e2e.ps1` também reinicia um participante com novas
portas e confirma a retomada do chat sem outro convite, verificando os registros
reais da queda e recuperação. `tests/native-reports.e2e.ps1` verifica o arquivo
P2P enviado pelo botão com e sem anexos, contra um serviço local de teste.

Na raiz, `testar-lira-nativo.bat -InternetOnly` executa o fluxo da interface com
dois relays locais e sem mover o mouse. Inclui convite inválido, chat, anexo,
queda de relay, retomada de 100 MiB com SHA-256, voz, tela com áudio e restauração
do grupo. As instâncias usam `--mute-audio`, e as trilhas são medidas antes da
saída física. `testar-lira-nativo.bat` mantém a suíte local. Com FFmpeg no PATH,
`testar-lira-nativo.bat -ScalableVideo` exige VP9 SVC e a camada adicional no
painel, e `testar-lira-nativo.bat -InternetOnly -HardwareVideo` exige H.264 High.
As fixtures normais mantêm JPEG para exercitar a compatibilidade. O modo `-UseMouse`
inclui operações reais de ponteiro e deve ser escolhido explicitamente.
O cenário de retomada limita a taxa dos processos de teste com
`--fixture-file-rate 8388608` para interromper uma transferência em andamento;
essa opção exige `--fixture-audio --mute-audio` e não altera o aplicativo normal.
Para verificar somente convite, chat, voz e persistência, use
`testar-lira-nativo.bat -InternetAudioOnly`. Esse modo não valida anexos nem
captura e não substitui a suíte completa exigida para a liberação.

```powershell
cargo test --locked --release --features native-media --test internet
cargo test --locked --release --manifest-path src/native-prototype/Cargo.toml --bin lira-native
```

Os testes de rede locais não substituem a validação em duas redes distintas.
A liberação pública depende de dois nós de operadores independentes na lista
distribuída, testes entre redes de rota direta e relay, falha de nó e do serviço de sinalização,
e validação de voz/live sob congestionamento real. Esta documentação não fornece
endereços públicos fictícios nem considera os relays TURN existentes compatíveis
com esta rede.

Se a captura real falhar, a interface mantém o erro retornado pelo Windows. Por
exemplo, `0x8007000E` indica falta de recursos ao criar a captura. Os testes de
transporte com JPEG e Opus não substituem o teste completo da captura pela
interface; uma falha nessa etapa continua impedindo a liberação.
