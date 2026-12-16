# Lira Clean Nativo

Para grupos entre redes diferentes, consulte [Conexão pela internet](../../docs/native-internet.md).
Ela usa libp2p, relays próprios e convites `lira://join/v1/`. Todos os grupos do
Nativo são de internet, incluindo o grupo usado pelo modo de teste **Duas contas**.

O botão **Atualizar para X.Y.Z** aparece no cabeçalho somente quando há uma release estável mais nova. O download é verificado antes da instalação. Consulte [CI/CD e atualizações](../../docs/releases.md) para o fluxo de aprovação e publicação.

Em **Editar perfil → Voz e áudio**, ajuste **Ganho do microfone** e clique em **Salvar configurações**. O ajuste vale imediatamente, inclusive durante uma chamada ou em uma sala do Lira. Em 100% o nível é preservado. Para microfones baixos, aumente aos poucos até 200% (até +18 dB). O aplicativo limita os picos de voz e mantém o áudio da tela separado. Em 0% a voz fica sem sinal.

Se a voz soar oca ou abafada, compare a mesma frase com **Supressão de ruído RNNoise** ligada e desligada. Salve a cada mudança, mantendo o ganho e a distância do microfone iguais. A supressão muda durante a chamada. Se estiver usando fones, também é possível testar sem **Cancelamento de eco do Windows**. Para essa opção, salve e desligue e religue o microfone no Lira.

O pacote compila o aplicativo instalável e o protótipo de mídia. Na raiz do projeto, use o terminal **x64 Native Tools Command Prompt** do Visual Studio e execute:

~~~powershell
cargo build --locked --release --manifest-path src/native-prototype/Cargo.toml --target-dir target/native-prototype --bin lira-native
node scripts/windows-resources.cjs src/native-prototype/Cargo.toml target/native-prototype
makensis "/DROOT=$($PWD.Path)" /DNATIVE_APP src/native-prototype/installer.nsi
~~~

**abrir-lira-nativo.bat** compila o código local com **Cargo** a cada execução, reaproveitando o cache de compilação. Quando o build termina com sucesso, o script fecha normalmente as janelas do Lira instalado ou compilado neste projeto, atualiza o executável em **%LOCALAPPDATA%/Programs/lira-clean-native** e abre uma conta normal. Para abrir Mika e Nara no teste de duas contas, execute **abrir-lira-nativo.bat --duas-contas**; ambas entram no mesmo grupo de internet por convite. Uma falha de compilação interrompe a abertura e preserva as janelas em uso. Para criar os atalhos do menu Iniciar, use o instalador NSIS.

Execute **npm run test:native-lira** em uma sessão gráfica do Windows para validar as duas contas da compilação local. O teste usa os controles da janela e verifica chat, perfil, grupos, canais, amizade, mensagem privada e chamada pela rede P2P. O sinal de teste é medido antes da saída física e as janelas mostram **[--muted]**.

Para testar só o microfone, execute **testar-lira-nativo.bat -MicrophoneOnly**. Duas contas locais fazem uma chamada com um sinal estéreo em oposição de fase. A segunda conta mede a voz decodificada enquanto a primeira altera o ganho e o RNNoise e silencia o microfone.

A suíte padrão usa a automação de acessibilidade e os diálogos de arquivo. Para incluir os testes de cursores e de arrastar e soltar, execute **npm run test:native-lira -- -UseMouse**. Esse modo move o ponteiro do Windows durante o teste.

O botão direito abre ações do componente: edição nos campos de texto; cópia de mensagens e links; download de anexos; ações de grupos, canais, participantes e perfil. No grupo, **Sair do grupo** pede confirmação e remove a participação apenas deste perfil. A saída persiste ao reiniciar. Ao sair do último grupo, o aplicativo cria um novo **Meu grupo**, com outro convite.

O campo de mensagem e a descrição do perfil têm verificação ortográfica local em português do Brasil. O menu mostra sugestões para a palavra clicada, permite ignorá-la nesta sessão e ativar ou desativar a verificação. Os dados originais e a licença do dicionário VERO ficam em **ortografia/pt-BR** na instalação; o dicionário é embutido no executável.

Execute **npm run test:native-context** ou **testar-lira-nativo.bat -ContextOnly** para validar os menus pela interface sem mover o ponteiro do Windows. As instâncias de teste usam **--mute-audio**, um perfil temporário e **[--muted]** no título.

### Enviar logs

O botão **Enviar logs** fica no cabeçalho do chat e nas configurações do perfil. Informe o título e a descrição do problema, escolha os anexos e clique em **Enviar logs** no formulário. Esse clique prepara os diagnósticos e inicia o envio, sem etapa de revisão. A rota exclusiva **https://p01--lira--tj9yvq5j5cgs.code.run/report-issue/lira-clean** publica a issue em **C1ean-dev/lira-clean** e pode anexar os logs por Gist. O aplicativo mostra os links quando o serviço confirma o envio. Esse envio é independente do transporte P2P dos grupos.

Os logs registram início e encerramento, falhas capturadas e mudanças no estado de conexão e mídia. Ficam em **logs/** dentro da pasta do perfil, com dois arquivos de aproximadamente 512 KiB cada. O relatório reúne até 256 eventos recentes e limita o log anexado a 128 KiB. O coletor não lê conversas, arquivos transferidos, convites nem o arquivo de identidade; também oculta credenciais, endereços e caminhos locais reconhecidos em mensagens de erro. Revise o relato, pois o texto informado por você será publicado.

Se o serviço falhar, o texto fica preservado para tentar novamente. **Salvar relatório** grava o JSON do envio; **Concluir pelo GitHub** prepara um formulário em **C1ean-dev/lira-clean** com um resumo, sujeito ao limite do link. O formulário web requer que você conclua a publicação e anexe os dados adicionais manualmente. Abrir a janela não envia dados; o botão **Enviar logs** dentro do formulário inicia o envio.

Execute **npm run test:native-reports** ou **testar-lira-nativo.bat -ReportsOnly**. A suíte usa controles acessíveis e um servidor HTTP em 127.0.0.1 para validar envio direto, ausência de conversas no relatório, erro, exportação, nova tentativa e confirmação no repositório correto, sem publicar issues reais ou mover o mouse. A opção interna **--fixture-report-url** só aceita esse endereço local e exige **--fixture-audio --mute-audio**.

Para anexar evidências, arraste arquivos para qualquer área da janela **Enviar logs** ou use **Anexar arquivos**. A lista permite remover arquivos antes do envio. São aceitos até oito arquivos, com 2 MiB por arquivo e 5 MiB no total. Os arquivos escolhidos vão completos, sem anonimização. Soltar arquivos enquanto essa janela estiver aberta nunca os envia ao chat.

Cada arquivo aparece na issue com um link **Baixar nome-do-arquivo**. Imagens PNG, JPEG, GIF e WebP também aparecem incorporadas ao corpo da issue. A confirmação no Nativo mostra os links dos arquivos originais; nome e tamanho sozinhos não confirmam a entrega dos anexos.

O armazenamento permanece no Gist, em partes Base64 abaixo do limite de truncamento do serviço, com manifesto, tamanho e SHA-256. A rota **GET /report-issue/lira-clean/attachments/:gistId/:index** reconstrói o arquivo, verifica sua integridade e devolve os bytes originais, com o tipo correto para imagens e download para outros arquivos. A cópia JSON salva também preserva todas as partes; o script **restaurar-anexos.ps1** continua disponível para recuperação offline. Se o serviço não confirmar os links dos arquivos, o Nativo informa entrega parcial e permite salvar a cópia.

A suíte de relatórios verifica anexar, remover, limite, exportação e recuperação dos bytes recebidos. Os testes Rust injetam o evento de drop real da interface. Para incluir o arraste OLE pelo Windows, use **testar-lira-nativo.bat -ReportsOnly -UseMouse**; somente essa opção movimenta o ponteiro.

## Protótipo de mídia

Experimento descartável para verificar duas contas Windows em chamada com a imagem e o som da janela compartilhada independentes do microfone. As duas janelas usam uma conexão local entre processos. O protótipo guarda os dados em memória e tem um executável separado da versão instalável do Lira.

### Abrir

Na raiz do projeto, em um terminal com as ferramentas C++ do Visual Studio para Windows x64, compile com:

~~~powershell
cargo build --locked --release --manifest-path src/native-prototype/Cargo.toml --target-dir target/native-prototype --bin lira-native-prototype
~~~

Abra **target/native-prototype/release/lira-native-prototype.exe**. Clique em **Entrar na chamada** nas duas janelas. Em Mika, deixe o microfone silenciado, selecione uma janela que reproduz áudio e clique em **Compartilhar janela com som**. Nara deve mostrar a imagem e o indicador **Som da janela recebido** quando o processo escolhido produzir som.

Para gerar o instalador separado do protótipo, rode os comandos abaixo na raiz após compilar, com o NSIS no PATH. O arquivo sai em **dist/Lira-Nativo-Prototipo-Windows-x64-Setup.exe**.

~~~powershell
node scripts/windows-resources.cjs src/native-prototype/Cargo.toml target/native-prototype
makensis "/DROOT=$($PWD.Path)" src/native-prototype/installer.nsi
~~~

O áudio vem do processo da janela e dos processos filhos. A captura por processo depende do Windows 11 ou Windows Server com build 20348 ou posterior. Use um aplicativo que reproduza áudio na própria janela selecionada.

### Teste de ponta a ponta

Execute **npm run test:native-prototype** a partir de uma sessão gráfica do Windows. O script usa os controles da interface, valida a imagem capturada e mede o recebimento de um sinal sintético em modo silencioso. Em uma segunda passagem ele confirma que a captura WASAPI real abre para a janela selecionada.

A comunicação do protótipo usa TCP local com um segredo temporário. O Lira Clean Nativo usa JPEG e Opus em trilhas separadas, com o transporte e a distribuição descritos na documentação de internet.


## Sala do Lira normal

A UI nativa entra em salas do Lira normal sem mapa 2D, mantendo o layout
existente. Cole o convite do Lira (`LIRA-ALL:`, `LIRA-DIRECT:`,
`lira://join?invite=` ou link `/join#invite=`) no mesmo diálogo **Entrar
com convite** dos grupos; convites próprios do Clean
(`lira://join/v1|v2|v3/...`) continuam entrando como grupo. Na sala, o
botão **LN** aparece no rail, a sidebar mostra canais e participantes e o
centro mostra chat cifrado, prévia da tela compartilhada recebida
(H.264 decodificado), indicador de voz recebida e os botões de
microfone, compartilhar tela e sair. Chat é cifrado de ponta a ponta;
voz e tela ainda **não** têm E2EE (sem SFrame) e a UI avisa isso. A
identidade P-256 fica em `lira-compat-identity.bin` no perfil (0600),
como no Android. Microfone e compartilhamento reusam a captura
existente da chamada do grupo.

Fora do Windows a UI compila e roda com stubs honestos: captura de
microfone/tela e bandeja reportam indisponibilidade em vez de fingir
funcionar; o restante (grupos, chat, sala do Lira, prévia de tela
recebida) funciona. O patch vendorizado do `webrtc-ice` (TURN/TCP)
também é declarado neste `Cargo.toml`, porque o patch da raiz não vale
quando `lira-clean` é dependência.

Flags de teste (exigem `--fixture-audio --mute-audio`, signaling só
`ws://127.0.0.1`): `--fixture-lira-invite <convite>`,
`--fixture-lira-chat <texto>`, `--fixture-lira-signaling <ws>`,
`--fixture-lira-turn <url>`, `--fixture-lira-turn-user`,
`--fixture-lira-turn-pass` e `--fixture-lira-relay-only`. Servem para o
harness local de captura; não use com convite real de uso único fora de
teste controlado.
