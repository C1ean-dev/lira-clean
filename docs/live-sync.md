# Medição de sincronia em uma gravação

O analisador mede flashes e pulsos de uma gravação local. Ele não abre câmera,
microfone, tela nem saída de som. Gerar ou analisar um arquivo não o reproduz.
São necessários Node.js, FFmpeg com `libx264` e FFprobe no PATH.

## Preparar a referência

Na raiz do projeto, execute:

```powershell
New-Item -ItemType Directory -Force target/live-sync | Out-Null
node scripts/live-sync.mjs reference target/live-sync/referencia.mp4 --duration 30
```

O arquivo contém flashes brancos de aproximadamente 320 ms e pulsos de 880 Hz, com nove inícios
sincronizados em 30 segundos. Os intervalos variam entre 3,1 e 4,1 segundos.
O gerador não substitui um arquivo existente. Use outro nome para gerar novamente.

## Gravar os aparelhos reais

1. Reproduza a referência no computador que compartilha a janela do player,
   incluindo o áudio dessa janela. Use a transmissão normal do aplicativo.
2. No receptor Windows ou Android, abra a transmissão. No Android, teste tanto
   a imagem recolhida quanto a ampliada. Anote o codec e o transporte no painel
   **i**, a versão dos aplicativos e a rede utilizada.
3. Filme a tela do receptor com uma câmera externa que também grave o áudio
   do receptor. Use gravação normal com áudio, preferencialmente a 60 FPS ou mais;
   câmera lenta que remove ou retima o áudio não serve.
4. Para medir também o tempo da origem até a imagem recebida, enquadre as duas
   telas na mesma filmagem. A câmera deve ouvir somente o receptor; o som da
   origem pode sair por fones. Mantenha a câmera imóvel e ambas as telas legíveis.
5. Grave ao menos uma sequência completa. A análise aceita arquivos de até
   120 segundos. Para comparar estabilidade, use pelo menos oito marcadores.
   Registre separadamente rede estável, congestionamento e mudança de rota.
   Anote os instantes da mudança em segundos da filmagem.

Uma captura de tela por software não mede a apresentação física nem o atraso do
alto-falante. A filmagem externa inclui esses atrasos, mas também inclui o desvio
A/V da câmera, a exposição, a varredura da tela e o tempo de propagação do som.
Por isso ela precisa de calibração independente antes de sustentar uma conclusão
precisa sobre os aparelhos. A ferramenta não verifica essa calibração.

Os testes automatizados continuam usando processos identificados por
`--mute-audio` e `[--muted]` e medem sinais antes da saída física. Não se deve
retirar esse silêncio dos testes para realizar a montagem manual acima.

## Selecionar as regiões e analisar

Use somente a área da referência em cada tela, excluindo menus, legendas,
reflexos e o fundo. As regiões são `x:y:largura:altura`, em pixels da imagem
exibida, após aplicar a rotação declarada pelo vídeo. Para examinar um quadro:

```powershell
ffmpeg -nostdin -n -i target/live-sync/filmagem.mp4 -ss 1.2 -frames:v 1 target/live-sync/enquadramento.png
```

O exemplo abaixo supõe uma filmagem de 1280 × 360 com a origem na metade esquerda
e o receptor na direita. Substitua as regiões pelas da sua gravação:

```powershell
node scripts/live-sync.mjs analyze target/live-sync/filmagem.mp4 --source 0:0:640:360 --receiver 640:0:640:360 --evidence external-camera --limit-ms 80 --route-events 12.5 --output target/live-sync/resultado.json
```

Se só o receptor aparece na imagem, omita `--source` e informe sua região em
`--receiver`. O valor padrão `full` analisa todo o quadro. Sem a região da origem,
perder áudio e vídeo simultaneamente pode passar despercebido.

`--white-threshold` ajusta o limiar de brilho (padrão 180, entre 50 e 250).
`--audio-threshold` ajusta o RMS do áudio (padrão 0.025, entre 0 e 1).
Ajuste-os com um trecho conhecido da mesma montagem, sem escolher valores apenas
para obter aprovação. Marcadores muito fracos, cortados ou ambíguos reduzem a
evidência, em vez de serem interpretados automaticamente como sincronizados.

`--window-ms` limita a busca de pares (padrão 1000, máximo 1400 ms). Desvios
maiores não são identificados com segurança por este método. Registre-os como
medição insuficiente e use uma referência com identificadores de evento antes
de tentar quantificá-los. `--route-events` aceita vários instantes, separados por
vírgulas. Esses instantes devem existir na duração da filmagem.

## Ler o relatório

- `audioVideo.offsetMs`: áudio menos imagem recebida. Positivo significa áudio
  depois da imagem; negativo significa áudio antes da imagem.
- `audioVideo`: mediana, percentis 5 e 95, percentil 95 absoluto, maior desvio
  absoluto, incerteza de amostragem e marcadores sem par.
- `videoTransit`: quando a origem foi enquadrada, diferença entre o flash na
  origem e no receptor, cobertura e perdas. Inclui reprodução, captura, rede,
  decoder e apresentação; não isola o tempo de cada componente.
- `routeEvents`: primeiro marcador pareado observado após o instante informado
  e estatísticas posteriores. O intervalo entre marcadores limita a resolução
  dessa observação; não é o tempo exato de recuperação da conexão. Quando a
  origem está enquadrada, esse marcador também precisa ter começado na origem
  depois do evento; um quadro antigo não comprova recuperação. Sem um marcador
  posterior, o resultado geral é evidência insuficiente.
- `evidence`: declaração do operador. `external-camera` não comprova que o
  arquivo veio de uma câmera nem que ela foi calibrada. Testes usam `synthetic`.

O limite padrão de 80 ms é um critério configurável desta ferramenta, não uma
garantia do produto nem um padrão de aceitação universal. Para aprovar, todos os
pares observados precisam caber no limite, incluindo a incerteza de amostragem;
um percentil bom não esconde um valor isolado ruim. Exigem-se ao menos três pares
e cobertura de 80%. Com a origem informada, exige-se também essa cobertura de
trânsito do vídeo.

O código de saída é 0 somente para `within-limit`; 2 significa `outside-limit`,
`inconclusive` ou `insufficient-evidence`. O JSON é salvo em todos esses casos.
Erros de entrada ou execução retornam 1. Relatórios existentes são preservados;
use outro nome para repetir uma análise.

A incerteza relatada cobre a separação entre quadros observados e as janelas de
1 ms do áudio. Ela não cobre a calibração da câmera nem os demais efeitos
físicos. O analisador preserva a origem comum dos timestamps, inclusive início
de áudio atrasado, lacunas e intervalos variáveis de vídeo.
[FFmpeg: timestamps](https://www.ffmpeg.org/ffmpeg.html),
[FFmpeg: resampling](https://www.ffmpeg.org/ffmpeg-resampler.html).

## Verificar a ferramenta

```powershell
node --test tests/live-sync.test.mjs
```

Os testes comandam a ferramenta pela CLI, geram arquivos de referência e
confirmam o relatório salvo. Incluem desvio zero, áudio atrasado, vídeo atrasado,
offset inicial de áudio, origem de tempo diferente de zero, lacuna de áudio,
rotação de celular, intervalos variáveis, duas telas com trânsito conhecido,
perdas, pares ambíguos, valores isolados fora do limite e preservação de arquivos.
Eles não reproduzem som em dispositivos físicos. Sem FFmpeg, a parte de
arquivos codificados é explicitamente ignorada; isso não valida essa parte.
