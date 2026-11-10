# Compartilhamento de tela e distribuição de mídia

- [x] Mapear captura, codecs, áudio, transporte e distribuição. A versão inicial usava Windows Graphics Capture com JPEG na origem e encaminhava os bytes comprimidos em streams libp2p. O Android recebia áudio e não apresentava os quadros na interface.
- [x] Redesenhar o seletor no Windows. Abas de telas e janelas, prévia local antes de habilitar o envio, resolução ajustada à fonte dentro do limite do JPEG e FPS ajustado ao tamanho dos quadros. Confirmado no teste de interface com duas instâncias.
- [x] Habilitar a visualização da tela compartilhada no Android. A chamada recebe vídeo JPEG e áudio da fonte pelo núcleo Rust. Ao parar, trocar de fonte ou sair, limpa imagem e estatísticas e descarta decodificações e callbacks antigos. A decodificação usa um executor separado das operações de salas e chat.
- [x] Adicionar um botão **i** no canto superior esquerdo do vídeo no Windows e no Android. Exibe a resolução decodificada, FPS e bitrate de vídeo recebidos no último segundo, codec efetivamente decodificado e estado de conexão. Falhas de transporte também sinalizam reconexão à transmissão.
- [x] Integrar H.264 High com aceleração de vídeo no Windows. O modo requer FFmpeg no PATH e um encoder de hardware compatível. O app usa JPEG se faltar um requisito ou se algum espectador não anunciar suporte. Validados a codificação e a decodificação em Windows com Radeon e a reprodução no Android emulado, incluindo retorno a JPEG.
- [x] Implementar entrega seletiva por camadas. VP9 SVC temporal L1T2 negociado, com uma codificação na origem e duas trilhas na mesma árvore ALM. Miniaturas recebem a base; a visualização ampliada recebe a camada adicional. Retransmissores abrem a camada adicional somente quando necessário e a fecham sem interromper áudio, base ou os filhos restantes. Validado com encoder real, rede por retransmissor e interface Android.
- [x] Reaproveitar a árvore ALM nativa e repassar o pacote comprimido e assinado da origem.
- [x] Usar a mesma atribuição de filhos para áudio e vídeo da live, com até três filhos por nó da transmissão. As trilhas mantêm conexões separadas, mas cada espectador ocupa uma única vaga. O vídeo orienta a troca de rota, e o áudio segue o mesmo pai. O teste de rede recebeu as duas trilhas em 32 espectadores e verificou sua recuperação após a queda de um retransmissor.
- [x] Adicionar DataChannels WebRTC à árvore nativa, com `ordered: false` e `maxRetransmits: 0`. Oferta e resposta usam a conexão autenticada. A remontagem limita memória e reordena fragmentos por até 60 ms. O receptor volta ao stream com o mesmo pai quando o UDP falha. Validados dois DataChannels reais, a continuidade de áudio e vídeo após desligar o UDP, a distribuição para 32 espectadores e a jornada Android pelo painel da transmissão.
- [x] Reduzir carga por filho. Ao estourar a fila de vídeo de um filho, fechar só a conexão dele e deixar a recuperação solicitar outra rota. Testes confirmaram a entrega ao filho restante e a volta do espectador afetado para uma vaga direta.
- [x] Recuperar H.264 interquadro nas lives pela internet após perda ou troca de rota. O receptor descarta quadros dependentes fora de sequência e faz um pedido autenticado de IDR. A origem emite um novo IDR com SPS e PPS e conserva as conexões de distribuição. Clientes anteriores continuam com H.264 de quadros independentes ou JPEG.
- [x] Sincronizar a reprodução da live pela internet com um relógio comum, filas limitadas e correção de deriva. O receptor parte de um buffer de 160 ms e limpa as filas quando o vídeo perde a rota. Os marcadores ficaram a até 3 ms um do outro antes da saída física, em simulação com atraso variável, perda nas duas trilhas e reinício do relógio após desconexão.
- [ ] Medir a sincronia da captura até a tela e o alto-falante em Windows e Android físicos. Incluir os atrasos do dispositivo de áudio, da exibição e da recuperação após mudança real de rota.
- [x] Preparar a medição física: referência audiovisual conhecida, análise local de uma gravação com preservação dos timestamps, percentis de desvio, perdas e observações após troca de rota. O analisador passou em 16 testes, incluindo a CLI com arquivos codificados e desvios conhecidos. O guia e as incertezas estão em `docs/live-sync.md`.
- [x] Atualizar os testes de ponta a ponta com `--mute-audio` e `[--muted]`. Os testes de interface verificam o painel, as taxas recebidas e sua remoção ao parar. O Android também verifica a posição do botão **i**, a troca de dimensões da fonte e a saída e reentrada na chamada com vídeo ativo. As fixtures medem áudio sintético antes da saída silenciada.

Os clientes nativos do EXE e do APK usam libp2p. Uma alteração isolada no WebRTC da interface Electron não altera o transporte desses clientes. O painel só deve exibir métricas medidas pelo cliente e identificar o codec em uso. A sincronia precisa de um limite verificável e de um comportamento de recuperação sob perda.

## Validação desta etapa

Em 10/11/2026, passaram os 50 testes do núcleo com `native-media` e o Clippy
do núcleo e do cliente Windows com avisos tratados como erros. O executável
Windows e o APK de teste Android, ARM64 e x86_64, foram compilados; o lint e
a instrumentação Android também passaram. Os binários são locais; esta etapa
não publicou uma release no GitHub.

A árvore entregou áudio e vídeo a 32 espectadores, respeitando três filhos por
nó e recuperando a transmissão após a queda de um retransmissor. O cenário de
quatro espectadores abriu a camada adicional somente no caminho até o
espectador interessado e a fechou em todo esse caminho ao cancelar a assinatura.
Áudio, base e as conexões dos três filhos permaneceram ativos. Também passou a
continuidade das duas trilhas ao desabilitar DataChannels e retornar aos streams.

As provas reais de FFmpeg e Radeon confirmaram H.264 High por hardware, quadros
dependentes e recuperação com novo IDR. O teste VP9 usou um único encoder e
comparou os pixels da base decodificada com e sem a camada adicional, incluindo
novo quadro-chave após pedido. Uma amostra estática de 24 quadros também
conservou o formato temporal esperado. VP9 SVC usa CPU; AMF instalado não expõe
camadas temporais pela interface FFmpeg. H.264 High na GPU e JPEG permanecem
como alternativas negociadas. Não se descartam quadros H.264 dependentes para
simular SVC. [FFmpeg libvpx](https://www.ffmpeg.org/ffmpeg-codecs.html#libvpx)

A reprodução usa marcas monotônicas autenticadas, um buffer inicial de 160 ms
e correção gradual de deriva. Os marcadores simulados permaneceram a até 3 ms
antes da saída física, com jitter, perda e reconexão. Uma regressão reproduziu
um primeiro pacote de áudio atrasado que fazia a fila antiga descartar todas
as imagens antes de apresentá-las. A fila agora cobre a janela de admissão,
com limites de 64 quadros e 2 MiB. O teste determinístico passou após falhar com
a fila antiga; o cenário original de parada e retomada passou em três repetições.

A jornada Android pelo aplicativo passou, com áudio silenciado nos processos
de teste: JPEG, DataChannel, retorno a stream, H.264 High, perda e pedido de IDR,
VP9 SVC, ampliar para receber a camada adicional e recolher para retornar à
base, troca de fonte, saída/reentrada e restauração do perfil. As estatísticas
refletem camadas realmente recebidas. Relatório local:
`target/android-svc-20261110-112530/android-e2e-l1IJjP/`.

Os cenários Windows por interface foram ampliados em
`tests/native-lira.e2e.ps1`: `-HardwareVideo` exige H.264 High e `-ScalableVideo`
exige VP9 SVC com a camada adicional no painel. Esses cenários específicos
aguardam execução pelo desktop; a prova de encoder não substitui a captura
real pela interface. A jornada Android foi executada em emulador exclusivo.

## Validação física pendente

A ferramenta `scripts/live-sync.mjs` gera uma referência de flashes e pulsos e
analisa arquivos locais. Os 16 testes de `tests/live-sync.test.mjs` passaram,
incluindo áudio atrasado em 240 ms, vídeo atrasado em 120 ms, offsets iniciais,
lacunas, rotação de celular, intervalos variáveis, perdas e preservação dos
relatórios existentes. Um cenário de duas telas confirmou trânsito de vídeo
de 150 ms e áudio 70 ms depois da imagem recebida. Um quadro capturado antes
da troca de rota não é contado como recuperação quando a origem aparece na
filmagem. Perdas simultâneas são verificadas contra a origem.

Foi corrigida uma diferença de um quadro no gerador: os flashes agora começam
por índice inteiro do quadro, sem comparação imprecisa de segundos fracionários.
A referência pronta de 30 segundos está em
`target/live-sync-ready-20261110-142448/referencia.mp4`, acompanhada da análise
`referencia.json`, identificada como sintética. Os nove marcadores do arquivo
ficaram alinhados, com cobertura completa e incerteza de amostragem de até
17,667 ms. Isso valida o arquivo e a ferramenta, não os aparelhos físicos.

Consulte [Medição de sincronia](docs/live-sync.md) para a montagem e os comandos.
Ainda falta uma filmagem externa real da tela do receptor com seu áudio;
enquadrar também a origem permite medir trânsito e perdas das duas trilhas.

Medir a captura até a tela e o alto-falante em Windows e Android reais, incluindo
atrasos de captura, decoder, apresentação, saída de áudio, congestionamento e
mudanças de rota. Comparar flashes e pulsos originados no mesmo instante e
registrar desvio, percentis e tempo de recuperação. O teste antes da saída
física não mede esses atrasos. Não há garantia de sincronia física total com
base somente em testes de software; esta caixa permanece aberta até a medição.
