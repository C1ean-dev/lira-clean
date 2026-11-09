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
seleciona até oito microfones por atividade. A tela mantém JPEG com descarte de
quadros e orçamento de vídeo. A live usa uma árvore com até três filhos por
encaminhador. Marque **Ajudar a distribuir a live (usa upload)** para autorizar o
uso do seu upload; nós públicos com a função `media` também podem encaminhar.
Sem capacidade de encaminhamento, o espectador aguarda. O áudio da tela tem
trilha própria, independente do microfone e do vídeo.
Os microfones usam streams autenticados separados entre os participantes; cada
receptor sinaliza quais vozes deseja receber. A árvore distribui vídeo e áudio
da tela, preservando a seleção dinâmica de voz.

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
`https://lira-signaling.onrender.com/p2p/catalog/v1`. É possível consultar os nós,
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
da sala alimentam o mesmo cache e acionam o envio automático à Render e às demais
fontes habilitadas.
Uma fonte desativada não é reativada ao reaparecer em um convite.

O serviço aceita GET/POST em `/p2p/catalog/v1`, valida assinaturas e limites,
descarta anúncios expirados e limita registros por requisição, total de nós e
requisições por IP. O campo `sources` permite descobrir fontes alternativas.
Com `LIRA_P2P_CATALOG_FILE`, persiste o cache em disco; sem armazenamento
persistente, os clientes o recompõem após a recriação da instância.

## WSS e publicação na Render

O cliente e o nó suportam WebSocket seguro, com verificação normal de certificado
TLS, autenticação Noise do PeerID e multiplexação Yamux. QUIC e TCP continuam
disponíveis. Na Render, TLS termina na borda; `/p2p/relay` encaminha a conexão
WebSocket a um nó Rust em `127.0.0.1:9001`. O proxy só aceita upstream local fixo,
mantém os dados binários e a contrapressão e não encaminha cookies do cliente.

No formato multiaddr desta versão de rust-libp2p, o caminho público é
`/dns4/SEU_HOST/tcp/443/tls/x-parity-ws/%2Fp2p%2Frelay/p2p/PEER_ID`.
`/tls/ws` representa o caminho `/`; `x-parity-ws` preserva `/p2p/relay`.
Operadores podem usar `--catalog-url URL` várias vezes para anunciar a identidade
do nó e aprender outros nós. Preserve a pasta `--data` para manter a identidade.

O serviço `lira-signaling` precisa receber os módulos `p2pCatalog.mjs` e
`p2pRelay.mjs` e o roteamento correspondente em `server.js`; a alteração completa
está em `patches/lira-signaling-p2p-catalog-wss.patch`. Para reunir os dois códigos:

```powershell
./scripts/Prepare-Render-P2P.ps1 -SignalingSource CAMINHO_DO_LIRA_SIGNALING_ATUALIZADO
```

O pacote produzido contém `Dockerfile`, `relay/` e o serviço Node na raiz, sem `.env`, chaves
privadas ou `node_modules`. Publique sua raiz como serviço Docker e use `/health`
no health check. O contêiner inicia Node e o relay Rust, reiniciando o relay se
ele parar. Na Render, `RENDER_EXTERNAL_HOSTNAME` fornece o endereço WSS público;
em outros provedores, configure `LIRA_P2P_RELAY_ADVERTISE`. Guarde `/var/lib/lira`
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

Gere a chave de assinatura fora da Render. Guarde a chave privada somente no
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
perfil. A Render não recebe convites ou contatos dos grupos. Um catálogo válido
já instalado ou em cache permite descoberta durante a indisponibilidade da Render.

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
saída física. `testar-lira-nativo.bat` mantém a suíte local. O modo `-UseMouse`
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
distribuída, testes entre redes de rota direta e relay, falha de nó e da Render,
e validação de voz/live sob congestionamento real. Esta documentação não fornece
endereços públicos fictícios nem considera os relays TURN existentes compatíveis
com esta rede.

Se a captura real falhar, a interface mantém o erro retornado pelo Windows. Por
exemplo, `0x8007000E` indica falta de recursos ao criar a captura. Os testes de
transporte com JPEG e Opus não substituem o teste completo da captura pela
interface; uma falha nessa etapa continua impedindo a liberação.
