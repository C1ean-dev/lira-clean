# Lira Clean para Android

O primeiro APK Android usa o mesmo núcleo Rust do aplicativo Windows: identidade
Ed25519, salas privadas, convites `v1`/`v2`/`v3`, chat criptografado, TCP/QUIC/WS/WSS,
relay e cache de catálogos. A interface usa controles nativos Android acessíveis,
ligados ao Rust por uma pequena biblioteca JNI em `android/rust`.

## Funcionalidades desta versão

- Criar uma sala, entrar por convite e alternar entre salas.
- Enviar e receber mensagens de texto de participantes do computador e Android.
- Escolher e salvar o nome na primeira abertura; editar depois nas configurações.
- Compartilhar ou copiar convites e ver os participantes da sala automaticamente.
- Consultar os nós conhecidos, adicionar/remover/ativar catálogos e oferecer relay
  público quando houver um endereço externo alcançável.
- Sincronizar automaticamente quando o catálogo local mudar, com agrupamento
  de eventos e consulta remota a cada minuto.
- Guardar identidade, perfil, salas e cache no armazenamento privado do app.
- Aparência do Lira: Pixelify Sans nos títulos, Martian Mono no texto, painéis
  roxos e temas Noite, Dia e Natureza em Configurações.
- Entrar e sair da chamada da sala, ativar/silenciar o microfone e silenciar a
  saída. O áudio usa Opus a 48 kHz e o transporte criptografado do Windows.

O relay público começa desativado no celular para poupar bateria e dados. A
Render continua como catálogo inicial, sem ser um requisito quando há convites e
rotas conhecidas. Um catálogo sem nenhum relay alcançável não garante conexão
entre redes com NAT restritivo; a implantação do serviço Render é separada do APK.

O app mantém a conexão P2P em um serviço de primeiro plano, com notificação
persistente. **Receber chamadas com o app fechado**, nas configurações, controla
esse serviço. Android 13 ou posterior pede permissão para mostrar notificações.
Um aviso identifica a sala e quem iniciou a chamada; tocar nele reabre a sala.
Chamadas privadas só geram avisos para contatos aceitos. A mesma sessão não toca
repetidamente; o aviso é removido quando a chamada termina ou expira.

Fechar a tela ou remover a tarefa dos recentes mantém o serviço. O Android pode
reiniciá-lo após encerrar o processo por memória; ele restaura as salas e refaz
as conexões. **Forçar parada**, reiniciar o aparelho sem abrir o app e restrições
de bateria do fabricante podem interromper a recepção. Esta implementação usa
P2P com serviço persistente; não usa FCM/push para acordar um processo parado.

Ao tocar em **Entrar na chamada**, o app pede permissão de microfone e inicia o
serviço de áudio. O microfone entra silenciado; toque em **Ativar microfone**
para transmitir. O áudio pode continuar com a tela fechada enquanto a chamada
estiver ativa. Sair da chamada libera os dispositivos e restaura o modo de áudio.
O Android aplica as restrições de permissão e foco de áudio do sistema. A saída
inicial usa o modo de comunicação do aparelho, incluindo fones conectados.
Arquivos, câmera, transmissão de tela e chamadas privadas Android ficam fora
desta versão. O histórico de mensagens de grupo continua limitado à memória.

## Compilar

Requisitos: Rust estável, Node.js 22 ou posterior, JDK 17 ou posterior compatível com Gradle 8.11.1,
Android SDK API 35, build-tools 35.0.0 e NDK 28.2.13676358.
O Gradle Wrapper incluído baixa e verifica o Gradle 8.11.1.
Instale os componentes Android pelo SDK Manager e aceite as licenças indicadas.

```powershell
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
$env:ANDROID_HOME = 'C:\Android\sdk'
.\scripts\Build-Android.ps1
```

O comando gera `dist/android/Lira-Clean-Android-preview.apk` para ARM64, Android 8
ou posterior. O APK de desenvolvimento usa a chave de depuração do ambiente.
Mantenha essa chave para atualizá-lo sem reinstalar. Uma reinstalação apagando os
dados remove a identidade e os convites guardados.

Para uma distribuição definitiva, use `-UnsignedRelease` e assine o APK com a
chave de publicação do projeto, mantida fora do repositório. Não usamos a chave
de depuração como chave de publicação. O NDK e o empacotamento são configurados
para bibliotecas compatíveis com páginas de memória de 16 KB.

Compilação equivalente no Linux:

```sh
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
cargo ndk --platform 26 -t arm64-v8a -o android/app/src/main/jniLibs \
  build --release --locked --manifest-path android/rust/Cargo.toml
node scripts/android-notices.mjs
bash android/gradlew -p android --no-daemon assembleDebug
```

## Validação

```powershell
cargo test --release --locked --manifest-path android/rust/Cargo.toml
cargo clippy --locked --manifest-path android/rust/Cargo.toml --all-targets -- -D warnings
.\scripts\Build-Android.ps1 -Architectures arm64-v8a,x86_64 -Tests
cargo build --release --locked --bin lira-p2p-node
cargo build --release --locked --manifest-path android/rust/Cargo.toml --example test_peer
$env:ANDROID_SERIAL = 'emulator-5554'
node tests/android.e2e.mjs
```

O teste de ponta a ponta exige um emulador isolado; recusa dispositivos físicos,
pois limpa os dados de `dev.lira.clean` nesse emulador. Usa os controles reais da
interface para salvar nome, criar sala, copiar convite, entrar na sala de outro
participante Rust e trocar mensagens nos dois sentidos por relay WS. Reinicia o
processo e confirma o perfil e as salas restaurados. Fecha a tela e remove a
tarefa dos recentes, inicia uma chamada real pelo participante Rust, verifica
o aviso sem duplicação e abre a sala tocando na notificação. Entra na chamada,
mede áudio sintético nos dois sentidos antes da saída física silenciada, testa
mute e saída da chamada. O modo de teste não abre o microfone nem o alto-falante
do emulador. Também troca e restaura o tema pela interface. Todos os serviços
de teste são locais e só seus próprios processos são encerrados.

`ADB`, `LIRA_P2P_NODE`, `LIRA_ANDROID_PEER` e `LIRA_ANDROID_APK` permitem escolher
ferramentas e executáveis já compilados. O catálogo de teste é aceito por intent
somente em APKs com `FLAG_DEBUGGABLE`; o APK release não usa esse parâmetro.

Para verificar o serviço Render real sem abrir interfaces nem usar perfis
pessoais, compile o exemplo `test_peer` acima e execute:

```powershell
$env:LIRA_TEST_LIVE_RENDER = '1'
node tests/render-relay.e2e.mjs
```

Esse teste é opcional e usa a rede pública. Dois clientes Rust temporários,
com conexão direta desativada, descobrem o relay pelo catálogo, reservam uma
rota WSS e confirmam chat nos dois sentidos. Os relatórios ficam em
`target/render-relay-e2e-*`. O transporte conserva o domínio original durante
TLS para enviar SNI e validar o certificado, mesmo quando TCP/QUIC usam DNS.
`LIRA_TEST_RENDER_VOICE=1` acrescenta a medição de voz sintética nos dois
sentidos pelo serviço público, sempre sem saída física de áudio.

O workflow **Android** compila o APK ARM64 e a variante x86_64 de teste, executa
o teste no emulador e guarda APKs e relatórios como artefatos. Após a aprovação
do job `apk`, pushes e execuções manuais na `main` também publicam uma prévia em
**Releases**, com o APK e `SHA256SUMS.txt`. Pull requests só geram artefatos.
A tag `android-preview-<run-id>-<attempt>` aponta para o commit testado. A prévia
não altera a release estável mais recente do Windows. Não há publicação em loja
nem chave privada de distribuição no repositório.

As verificações Rust/participantes locais, ARM64 e x86_64 compilam em três jobs
paralelos, cada um com seu cache. Os binários de teste reutilizam o mesmo diretório
de build, perfil release e conjunto de funcionalidades do núcleo mobile. Os
caches são salvos quando esses jobs terminam; uma falha posterior no emulador não
descarta as compilações já aprovadas. O job `apk` recebe os binários e bibliotecas
como artefatos, verifica seus checksums e executa o mesmo percurso completo de
interface, chat e voz. A publicação continua dependendo da aprovação desse teste.
Alterações exclusivas de `src/native-prototype/` não recompilam o Android.
Os artefatos `android-host-build-timings` e `android-build-timings-*` mostram o
tempo de cada compilação. A primeira execução de uma nova chave de cache ainda
precisa compilar as dependências; filas dos runners também afetam a duração.

O emulador do CI usa a imagem API 35 `google_apis`, quatro núcleos e renderização
por software em 720×1600, preservando o tamanho lógico da interface do Pixel 6.
O teste espera o Android e o gerenciador de pacotes
terminarem a inicialização e confirma uma rede ativa com servidores DNS antes
de abrir o app. O log `app.log` preserva as causas de falhas do núcleo Rust sem
depender do buffer geral de logcat. Em falhas, guarda logcat, o último ANR, atividades,
janelas e a árvore da interface junto dos relatórios do percurso.

Após uma execução aprovada na `main`, baixe o APK na prévia Android em **Releases**.
Também é possível baixar **lira-android-arm64-preview** em **Actions →
Android → Artifacts**. O arquivo contém o APK instalável e `SHA256SUMS.txt`;
os relatórios ficam no artefato separado **android-test-diagnostics**.
O job `publish` confere o checksum antes de publicar e executa
`tests/android-release.e2e.mjs` para baixar os arquivos publicados, verificar a
tag, o estado de prévia e o checksum novamente.
O APK de CI é uma versão de testes assinada com a chave de depuração do runner.
Para atualizar instalações sem reinstalar entre ambientes ou execuções, configure
uma chave de assinatura persistente antes de distribuir uma versão definitiva.

O empacotamento inclui os avisos de licença das dependências e o fonte original
de `attohttpc 0.30.1`, usado pelo UPnP sob MPL-2.0. Os avisos podem ser consultados
em **Configurações → Licenças de código aberto**; o fonte também está no APK em
`assets/open-source/attohttpc-0.30.1/`.
