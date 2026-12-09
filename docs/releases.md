# Publicação local e atualizações

Dê um duplo clique em **Publicar-Atualizacao.cmd**, na raiz do projeto, para
publicar uma versão estável pela máquina local.

Ao integrar um PR à `main`, o workflow GitHub Actions `Release packages`
compila o commit integrado e publica os dois pacotes e `SHA256SUMS.txt` em uma
release `pr-<número>-<sha>`. Os pacotes incorporam a versão da release estável
mais recente. O GitHub destaca a publicação mais recente como **Latest**. O
atualizador do aplicativo usa as releases versionadas com tags `vX.Y.Z`.
Para acompanhar a publicação, abra **Actions → Release packages** e, quando
os dois builds concluírem, procure **Lira Clean - PR #<número>** em **Releases**.

Após a publicação de uma release estável, o mesmo workflow
recompila o instalador Windows e o APK Android ARM64 do commit marcado e atualiza
esses dois arquivos e `SHA256SUMS.txt` na release.
O APK gerado pelo runner é uma prévia assinada por uma chave de depuração nova;
instalações existentes só podem ser atualizadas por um APK com a mesma chave de
assinatura que já usam.

## O que o clique faz

1. Confere e instala as ferramentas que faltam. Depois verifica a autenticação do `gh`, a permissão no repositório e a base da branch `main`.
2. Calcula a próxima versão, reservando também os números usados por rascunhos e pelas tags Android antigas. A release usa a tag `vX.Y.Z`.
3. Executa formatação em modo de verificação, Clippy, testes Rust do núcleo/rede/mobile/desktop, testes Node e lint Android. Inclui o teste de distribuição para 32 espectadores.
4. Compila o instalador Windows x64 e abre o executável que será distribuído. Os testes percorrem primeiro acesso, perfil, salas, canais, chat, anexos, amizades, mensagens privadas, chamadas, compartilhamento, menus, relatórios, atualizações, catálogos, reconexão e bandeja.
5. Cria um emulador exclusivo para a execução, instala a variante de teste do APK e percorre perfil, temas, convites, salas, mensagens, notificações, chamadas e restauração após reiniciar. Em seguida gera o APK ARM64 e confere assinatura, alinhamento e checksums.
6. Confere que os fontes não mudaram durante os testes. Cria o commit dos arquivos rastreados e de novos fontes nas pastas do projeto. Envia o commit para `main` e reserva a tag em um único push.
7. Envia o instalador Windows e o APK de prévia Android para o mesmo rascunho, junto de um `SHA256SUMS.txt` com os hashes dos dois arquivos. Baixa e verifica os arquivos antes de publicar a release estável.

Qualquer falha interrompe as etapas seguintes. Releases publicadas não são
sobrescritas; rascunhos de uma tentativa interrompida ficam disponíveis para
inspeção. A próxima execução usa uma versão nova se a anterior já reservou a tag. O script não usa o avatar
pessoal não rastreado da raiz nem adiciona `release.local.json`. Recusa arquivos
de credenciais e chaves encontrados no conjunto de fontes. Arquivos pessoais e
segredos também devem estar no `.gitignore`.

Execute o publicador com a sessão do Windows desbloqueada. Os testes abrem
instâncias próprias com perfis temporários, acionam os controles de interface e
usam áudio sintético. O emulador Android roda em segundo plano e é encerrado ao
fim do teste. O publicador exige a aprovação dos dois percursos antes do commit.

## Preparação da máquina

Em Windows x64, o publicador reaproveita as ferramentas compatíveis que encontra.
Quando necessário, usa o WinGet para instalar Git, GitHub CLI, Node.js LTS,
JDK 17, Visual Studio Build Tools com C++ x64, CMake, Ninja e NSIS. O publicador
aproveita o CMake e o Ninja incluídos no Visual Studio quando disponíveis. Também prepara Rust e Cargo,
rustfmt, Clippy, `cargo-ndk 4.1.2`, os destinos Rust para Android, a distribuição do
Gradle e os componentes do Android SDK. O SDK usa API 35, build-tools 35.0.0,
NDK 28.2.13676358 e um emulador com a imagem
`system-images;android-35;google_apis;x86_64`.

Na primeira execução, o Windows pode pedir permissão de administrador e o SDK
pode pedir que você leia e aceite as licenças do Android. Para publicar, autentique
o GitHub CLI com `gh auth login` se ele ainda estiver desconectado.

Para instalar e verificar as ferramentas sem compilar, acessar o repositório no
GitHub ou publicar, execute:

```powershell
.\Publicar-Atualizacao.cmd -SetupOnly
```

As ferramentas são procuradas no PATH e nos locais usuais. Se necessário, copie
`release.local.example.json` para **release.local.json** e ajuste os caminhos.
Esse arquivo é local e ignorado pelo Git. A máquina deste projeto já pode usar os
caches existentes por meio dessa configuração. O Gradle wrapper continua
servindo como alternativa quando não há Gradle configurado.
Se a rede interromper os downloads do Cargo com HTTP/2, defina
`"CargoHttpMultiplexing": false` nesse arquivo para usar HTTP/1.1 no publicador.

Para conferir a configuração e o acesso ao GitHub sem instalar ferramentas,
compilar ou publicar:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/Publicar-Atualizacao.ps1 -CheckOnly
```

Para compilar e testar sem commit, push ou release:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/Publicar-Atualizacao.ps1 -BuildOnly
```

`-Version 0.2.0` permite escolher uma versão futura; o padrão incrementa o patch.
`-Branch` permite escolher outra branch de destino. O `origin` precisa ser um
repositório github.com por HTTPS ou SSH. A branch remota precisa ser ancestral
do código local; se avançou durante a compilação, o push falha em vez de forçar
a atualização. Não há merge automático nem descarte de alterações locais.

## Caches, versões e arquivos

O log principal fica em `target/local-release/logs/` e mostra cada etapa
`WindowsUI:*` e `AndroidUI`. A pasta `dist/releases/<versão>/<execução>/` contém
os pacotes e seus checksums em `artifacts/`, os diagnósticos do emulador em
`android-ui/` e os downloads conferidos em `verified/`. Builds reutilizam os diretórios de cache, o perfil release e
as dependências existentes. Não há limitação de threads imposta pelo script.

`LIRA_RELEASE_VERSION` informa a versão ao app Windows. O instalador recebe o
mesmo valor. O Gradle recebe `liraVersionName` e `liraVersionCode` sem alterar os
fontes rastreados. O código Android cresce com a versão; minor e patch usam até
999. A chave de depuração permanece na máquina para as próximas prévias Android;
configure um `AndroidUserHome` persistente se quiser definir seu local. Não
publique nem apague essa chave: trocar a assinatura pode impedir atualizar um
APK instalado. A assinatura definitiva de distribuição continua sendo uma
configuração separada.

## Botão de atualização

O Nativo e o aplicativo Android consultam as releases em segundo plano na abertura e a cada seis horas. Após falha de rede, tentam novamente em um minuto, inclusive quando o serviço de sinalização está iniciando. O botão **Atualizar para X.Y.Z** aparece apenas para uma release estável, publicada e com versão maior que a instalada (ignorando `-preview` na versão local Android), contendo o pacote da plataforma com tamanho e SHA-256 válidos. Sem release nova, offline, em rascunhos ou prévias, o botão fica oculto.

Ao clicar, baixa o pacote, confere tamanho, cabeçalho e SHA-256 no núcleo Rust e libera **Instalar atualização** somente após a verificação. No Windows, o botão abre o instalador com `/WAITPID` e fecha a janela atual; no Android, solicita `REQUEST_INSTALL_PACKAGES` quando necessário e abre o instalador do sistema via `ApkProvider` (`content://`).

Como o repositório é privado, os clientes não acessam sua API com um token. O serviço `lira-signaling` disponibiliza:

- `GET /updates/lira-clean/latest`: versão e URLs públicas de download (`installer` para Windows e `android` quando o APK de prévia está presente com SHA-256), ou 204 quando não há release estável válida.
- `GET /updates/lira-clean/assets/:assetId`: transmite apenas o instalador ou APK selecionado da release válida.

O token fica no servidor: `GITHUB_RELEASES_TOKEN`, com fallback para `GITHUB_REPORT_TOKEN` ou `GITHUB_TOKEN`. Ele precisa de `Contents: read` em `C1ean-dev/lira-clean`. A credencial não é enviada ao cliente nem ao host de download para o qual o GitHub redireciona. O serviço guarda o resultado da consulta por um minuto.

`services/native-updates.mjs` é a implementação do proxy; ela também deve ser publicada no serviço de sinalização (code.run) junto das duas rotas.
