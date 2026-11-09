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
de 15 segundos e expira após 45 segundos sem atualização. O histórico offline,
cargos e revogação individual não fazem parte desta entrega.

O Windows consulta automaticamente `https://lira-signaling.onrender.com/p2p/catalog/v1`
ao abrir o perfil e a cada minuto. Atualizações de catálogo também disparam uma
sincronização automática. Em **Editar perfil → Rede P2P e catálogos**, é possível
ver os nós conhecidos, consultar o estado de cada fonte, adicionar ou remover
endpoints e escolher se o computador oferece relay público quando alcançável.
Os convites atualizados carregam rotas assinadas e informações públicas de
catálogo; a consulta HTTP não recebe o segredo nem o nome das salas.

Ter a sala na lista não confirma a conexão: aguarde o outro participante aparecer
e o estado indicar conexão direta ou via relay. **Só neste nó** identifica uma
mensagem sem destinatários conectados; ela não é uma confirmação de entrega.
As duas pontas precisam de versões que suportem o catálogo e o transporte WSS
atualizados. A release Windows `v0.1.1` não contém essa integração automática.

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

## Operar um nó público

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

## Lista assinada e instalador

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
