# Publicação local e atualizações

Dê um duplo clique em **Publicar-Atualizacao.cmd**, na raiz do projeto.
O processo não depende de GitHub Actions. Os três workflows foram removidos.

## O que o clique faz

1. Confere as ferramentas, autenticação do `gh`, permissão no repositório e a base da branch `main`.
2. Calcula a próxima versão, reservando também números usados por rascunhos. Windows recebe `vX.Y.Z`; Android recebe `android-vX.Y.Z` como prévia.
3. Executa formatação em modo de verificação, Clippy, testes Rust do núcleo/rede/mobile/desktop, testes Node e lint Android. Inclui o teste de distribuição para 32 espectadores.
4. Compila o instalador Windows x64 e abre o executável que será distribuído. Os testes percorrem primeiro acesso, perfil, salas, canais, chat, anexos, amizades, mensagens privadas, chamadas, compartilhamento, menus, relatórios, atualizações, catálogos, reconexão e bandeja.
5. Cria um emulador exclusivo para a execução, instala a variante de teste do APK e percorre perfil, temas, convites, salas, mensagens, notificações, chamadas e restauração após reiniciar. Em seguida gera o APK ARM64 e confere assinatura, alinhamento e checksums.
6. Confere que os fontes não mudaram durante os testes. Cria o commit dos arquivos rastreados e de novos fontes nas pastas do projeto. Envia o commit para `main` e reserva as duas tags em um único push.
7. Envia os pacotes como dois rascunhos, baixa os arquivos e verifica SHA-256. Só depois publica a prévia Android e a atualização estável Windows.

Qualquer falha interrompe as etapas seguintes. Releases publicadas não são
sobrescritas; rascunhos de uma tentativa interrompida ficam disponíveis para
inspeção. A próxima execução usa uma versão nova se a anterior já reservou as tags. O script não usa o avatar
pessoal não rastreado da raiz nem adiciona `release.local.json`. Recusa arquivos
de credenciais e chaves encontrados no conjunto de fontes. Arquivos pessoais e
segredos também devem estar no `.gitignore`.

Execute o publicador com a sessão do Windows desbloqueada. Os testes abrem
instâncias próprias com perfis temporários, acionam os controles de interface e
usam áudio sintético. O emulador Android roda em segundo plano e é encerrado ao
fim do teste. O publicador exige a aprovação dos dois percursos antes do commit.

## Preparação da máquina

É necessário Windows x64 com Git, GitHub CLI autenticado (`gh auth login`),
Node.js 22.12+, Rust com rustfmt e Clippy, Visual Studio Build Tools com C++ x64,
Java 17+, NSIS e Android SDK com API 35, build-tools 35.0.0, NDK 28.2.13676358,
platform-tools, command-line tools, Android Emulator e a imagem
`system-images;android-35;google_apis;x86_64`. Prepare `cargo-ndk 4.1.2` e os dois
destinos Android:

```powershell
rustup component add rustfmt clippy
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
```

As ferramentas são procuradas no PATH e nos locais usuais. Se necessário, copie
`release.local.example.json` para **release.local.json** e ajuste os caminhos.
Esse arquivo é local e ignorado pelo Git. A máquina deste projeto já pode usar os
caches existentes por meio dessa configuração. O Gradle wrapper continua
servindo como alternativa quando não há Gradle configurado.

Para conferir a configuração sem compilar ou publicar:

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
`WindowsUI:*` e `AndroidUI`. Os pacotes, diagnósticos do emulador em `android-ui/` e downloads conferidos
ficam em `dist/releases/<versão>/<execução>/`, com diretórios separados para
Windows e Android. Builds reutilizam os diretórios de cache, o perfil release e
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

O Nativo consulta as releases em segundo plano na abertura e a cada seis horas. Após falha de rede, tenta novamente em um minuto, inclusive quando a Render está iniciando. O botão **Atualizar para X.Y.Z** aparece apenas para uma release estável, publicada e com versão maior que a instalada, contendo o instalador Windows completo e SHA-256. Sem release nova, offline, em rascunhos ou prévias, o botão fica oculto.

Ao clicar, baixa o instalador e confere tamanho e SHA-256. **Instalar atualização** só fica disponível depois da verificação. O botão abre o instalador e fecha a janela atual; o processo a aguardar é passado pelo parâmetro `/WAITPID`.

Como o repositório é privado, os clientes não acessam sua API com um token. O serviço `lira-signaling` disponibiliza:

- `GET /updates/lira-clean/latest`: versão e URL pública de download, ou 204 quando não há release estável válida.
- `GET /updates/lira-clean/assets/:assetId`: transmite apenas o instalador selecionado da release válida.

O token fica no servidor: `GITHUB_RELEASES_TOKEN`, com fallback para `GITHUB_REPORT_TOKEN` ou `GITHUB_TOKEN`. Ele precisa de `Contents: read` em `C1ean-dev/lira-clean`. A credencial não é enviada ao cliente nem ao host de download para o qual o GitHub redireciona. O serviço guarda o resultado da consulta por um minuto.

`services/native-updates.mjs` é a implementação do proxy; ela também deve ser publicada no serviço Render junto das duas rotas.
