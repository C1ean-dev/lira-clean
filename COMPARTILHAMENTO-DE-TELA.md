# Compartilhamento de tela e distribuição de mídia

- [x] Mapear captura, codecs, áudio, transporte e distribuição. O Windows captura via Windows Graphics Capture e codifica JPEG na origem. O núcleo Rust encaminha bytes comprimidos em streams libp2p. A versão inicial do Android usava esse núcleo para áudio e não apresentava os quadros na interface.
- [x] Redesenhar o seletor no Windows. Abas de telas e janelas, prévia local antes de habilitar o envio, resolução ajustada à fonte dentro do limite do JPEG e FPS ajustado ao tamanho dos quadros. Confirmado no teste de interface com duas instâncias.
- [x] Habilitar a visualização da tela compartilhada no Android. A chamada recebe vídeo JPEG e áudio da fonte pelo núcleo Rust. Ao parar, trocar de fonte ou sair, limpa imagem e estatísticas e descarta decodificações e callbacks antigos. A decodificação usa um executor separado das operações de salas e chat.
- [x] Adicionar um botão **i** no canto superior esquerdo do vídeo no Windows e no Android. Exibe a resolução decodificada, FPS e bitrate de vídeo recebidos no último segundo, codec JPEG e estado de conexão. Falhas de transporte também sinalizam reconexão à transmissão.
- [ ] Integrar H.264 High com aceleração de vídeo quando o hardware suportar. Negociar capacidades com os espectadores e manter uma opção interoperável quando a aceleração estiver indisponível.
- [ ] Implementar entrega seletiva por camadas. Negociar o suporte a SVC e adaptar a camada encaminhada à capacidade do espectador, preservando as dependências de decodificação.
- [x] Reaproveitar a árvore ALM nativa. Por trilha, limitar o encaminhamento a três filhos e repassar o pacote comprimido e assinado da origem. O teste de rede confirmou a distribuição para 32 espectadores e a recuperação após a queda de um retransmissor.
- [ ] Usar a mesma atribuição de filhos para áudio e vídeo da live. Hoje cada trilha tem sua própria árvore. A nova rota deve limitar a três o total de filhos por nó na transmissão.
- [ ] Adicionar ao cliente nativo uma trilha WebRTC com DataChannels `ordered: false` e `maxRetransmits: 0`. Validar os limites de mensagem e a fragmentação antes de substituir o transporte atual.
- [x] Reduzir carga por filho. Ao estourar a fila de vídeo de um filho, fechar só a conexão dele e deixar a recuperação solicitar outra rota. Testes confirmaram a entrega ao filho restante e a volta do espectador afetado para uma vaga direta.
- [ ] Recuperar vídeo interquadro por solicitação de quadro-chave após perda ou troca de rota. O JPEG atual já decodifica cada imagem de forma independente.
- [ ] Sincronizar o áudio da fonte com o vídeo usando uma linha do tempo comum, filas limitadas e correção de deriva. Medir o desvio e a recuperação sob perda, jitter e troca de rota. Registrar os limites verificados.
- [x] Atualizar os testes de ponta a ponta com `--mute-audio` e `[--muted]`. Os testes de interface verificam o painel, as taxas recebidas e sua remoção ao parar. O Android também verifica a posição do botão **i**, a troca de dimensões da fonte e a saída e reentrada na chamada com vídeo ativo. As fixtures medem áudio sintético antes da saída silenciada.

Os clientes nativos do EXE e do APK usam libp2p. Uma alteração isolada no WebRTC da interface Electron não altera o transporte desses clientes. O painel só deve exibir métricas medidas pelo cliente e identificar o codec em uso. A sincronia precisa de um limite verificável e de um comportamento de recuperação sob perda.

## Validação desta etapa

O teste de rede do núcleo usa dois clientes reais por relay e verifica vídeo JPEG,
voz e áudio da fonte em trilhas independentes, taxas recebidas, parada, retomada
com a mesma identidade e limpeza ao sair. Não abre dispositivos de áudio.
Validados por CLI: esse teste de mídia, quatro testes de roteamento e reconexão,
Clippy do núcleo e dos clientes Windows/Android, compilação Java do app e da
instrumentação Android e lint Android. A regressão de transporte verifica o
aviso após o prazo de cinco segundos e o encerramento da tarefa ao cancelar.

Os testes de interface foram ampliados em `tests/native-lira.e2e.ps1` e
`android/app/src/androidTest/java/dev/lira/clean/LiraJourney.java`. A execução
destes fluxos no desktop e no emulador fica pendente para o usuário, conforme a
preferência de não controlar o computador. Compilar os testes não comprova sua
execução na interface.

H.264 acelerado, SVC, uma árvore comum para áudio/vídeo, DataChannels sem
retransmissão, recuperação interquadro e sincronia medida continuam pendentes.
O transporte atual e o codec exibido permanecem libp2p e JPEG.

## Validação das próximas etapas

- No Windows, enumerar os encoders de hardware e confirmar o perfil nos parâmetros produzidos pelo encoder. Escolher um codec comum por transmissão para manter uma só codificação. Usar JPEG como compatibilidade quando a negociação exigir e verificar H.264 no Android ARM64 e no Windows. [Media Foundation H.264](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder)
- Negociar as camadas oferecidas. Começar por escalabilidade temporal em H.264 onde o encoder oferecer suporte. Para camadas espaciais, avaliar um codec escalável negociado. Manter um encoder ativo por transmissão e encaminhar a camada base junto com as dependências escolhidas pelo espectador. [W3C WebRTC-SVC](https://www.w3.org/TR/webrtc-svc/#scalability-modes)
- Marcar áudio e vídeo na origem usando o mesmo relógio monotônico. No receptor, programar os quadros com base no relógio do áudio, descartar vídeo vencido e recalibrar após reconexão. Medir o desvio com pulsos de áudio e flashes de vídeo sincronizados antes da saída física. Registrar percentis em rede local, com jitter e durante troca de rota.
