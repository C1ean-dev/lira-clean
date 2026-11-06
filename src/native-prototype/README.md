# Lira Clean Nativo

O pacote compila o aplicativo instalável e o protótipo de mídia. Na raiz do projeto, use o terminal **x64 Native Tools Command Prompt** do Visual Studio e execute:

~~~powershell
cargo build --locked --release --manifest-path src/native-prototype/Cargo.toml --target-dir target/native-prototype --bin lira-native
node scripts/windows-resources.cjs src/native-prototype/Cargo.toml target/native-prototype
makensis "/DROOT=$($PWD.Path)" /DNATIVE_APP src/native-prototype/installer.nsi
~~~

Abra **dist/Lira-Clean-Nativo-Windows-x64-Setup.exe** para instalar por usuário. **abrir-lira-nativo.bat** abre Mika e Nara a partir da compilação local, com o executável instalado como alternativa. **abrir-prototipo-nativo.bat** abre a bancada de mídia descrita abaixo.

Execute **npm run test:native-lira** em uma sessão gráfica do Windows para validar as duas contas da compilação local. O teste usa os controles da janela e verifica chat, perfil, grupos, canais, amizade, mensagem privada e chamada pela rede P2P. O sinal de teste é medido antes da saída física e as janelas mostram **[--muted]**.

## Protótipo de mídia

Experimento descartável para verificar duas contas Windows em chamada com a imagem e o som da janela compartilhada independentes do microfone. As duas janelas usam uma conexão local entre processos. O protótipo guarda os dados em memória e tem um executável separado da versão instalável do Lira.

### Abrir

Na raiz do projeto, em um terminal com as ferramentas C++ do Visual Studio para Windows x64, compile com:

~~~powershell
cargo build --locked --release --manifest-path src/native-prototype/Cargo.toml --target-dir target/native-prototype --bin lira-native-prototype
~~~

Abra **abrir-prototipo-nativo.bat**. Clique em **Entrar na chamada** nas duas janelas. Em Mika, deixe o microfone silenciado, selecione uma janela que reproduz áudio e clique em **Compartilhar janela com som**. Nara deve mostrar a imagem e o indicador **Som da janela recebido** quando o processo escolhido produzir som.

Para gerar o instalador separado do protótipo, rode os comandos abaixo na raiz após compilar, com o NSIS no PATH. O arquivo sai em **dist/Lira-Nativo-Prototipo-Windows-x64-Setup.exe**.

~~~powershell
node scripts/windows-resources.cjs src/native-prototype/Cargo.toml target/native-prototype
makensis "/DROOT=$($PWD.Path)" src/native-prototype/installer.nsi
~~~

O áudio vem do processo da janela e dos processos filhos. A captura por processo depende do Windows 11 ou Windows Server com build 20348 ou posterior. Use um aplicativo que reproduza áudio na própria janela selecionada.

### Teste de ponta a ponta

Execute **npm run test:native-prototype** a partir de uma sessão gráfica do Windows. O script usa os controles da interface, valida a imagem capturada e mede o recebimento de um sinal sintético em modo silencioso. Em uma segunda passagem ele confirma que a captura WASAPI real abre para a janela selecionada.

A comunicação do protótipo usa TCP local com um segredo temporário. O Lira Clean Nativo transmite JPEG e PCM pela conexão QUIC entre os participantes da chamada.

