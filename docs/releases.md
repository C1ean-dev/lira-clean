# CI/CD e atualizações do Nativo

## Aprovar, testar, integrar e publicar

`Native releases` inicia quando um mantenedor aprova um PR ou o integra manualmente. O merge manual de um mantenedor humano conta como aprovação, inclusive em PR próprio, permitindo o uso por quem mantém o repositório sozinho. O workflow também pode ser reexecutado em Actions, informando o número do PR.

1. Confere uma aprovação de usuário com permissão `write`, `maintain` ou `admin`, para o head atual. Aprovação do autor, aprovação antiga, revisão dispensada e pedido de mudanças não autorizam a integração automática. Em um PR já integrado manualmente, confere a permissão do mantenedor humano que fez o merge; esse ato é sua aprovação explícita para testar e publicar. Um merge de bot não substitui uma revisão válida.
2. Confere os pais do candidato de merge e executa `Quality gates` no commit exato: Rust em Windows/Linux, navegador, dependências e testes nativos de interface em modo silencioso.
3. Confere novamente head, base e aprovação. Se o PR ainda está aberto, integra com squash somente após os testes passarem. Se você já fez o merge manual, testa o commit integrado antes de publicar. O conteúdo do merge precisa ter a mesma árvore Git testada; uma mudança concorrente interrompe a publicação e exige nova execução.
4. Calcula a próxima versão estável, compila o Nativo com essa versão, gera o instalador NSIS e `SHA256SUMS.txt`.
5. Confere a aprovação mais uma vez. Cria a release como rascunho, envia todos os arquivos e só então a publica. Reexecutar o mesmo merge não cria uma segunda release.

As credenciais de escrita ficam nos jobs de integração/publicação. Os jobs que compilam e executam código do PR recebem apenas leitura. Não há aprovação automática de PR nem publicação em resposta a um push direto na main.

No plano atual deste repositório privado, o GitHub não disponibiliza proteção de branches. O workflow impõe as condições para suas próprias integrações e releases; ele não impede um administrador de fazer um push ou merge manual fora desse fluxo. Um pedido de mudanças ou uma nova versão do PR bloqueia a integração automática até uma aprovação válida. O merge manual de um mantenedor continua sendo uma decisão explícita de integrar e publicar, sempre sujeita aos testes.

PRs de forks são integrados por um mantenedor; o evento de fechamento executa os mesmos testes e a publicação. Sem revisão válida ou merge manual de mantenedor, o workflow encerra sem publicar.

## Tempo de compilação e cache

Os caches Rust usam o prefixo `v1-rust-complete` e só são gravados quando o job termina com sucesso. Isso substitui os caches antigos incompletos: uma entrada exata do `rust-cache` é imutável e não recebe as dependências que faltavam, mesmo após uma compilação posterior bem-sucedida. A primeira execução com o novo prefixo precisa aquecer o cache; as seguintes podem reaproveitar as dependências compiladas.

Clippy, testes e build do Nativo usam o perfil release. O Clippy continua verificando todos os targets; o build para os testes de interface gera apenas `lira-native`, sem compilar também o protótipo. A validação mantém os testes Rust debug/release em Windows e Linux, os testes de navegador, a auditoria e os testes de interface nativa.

Os jobs nativos de validação e empacotamento compartilham a mesma configuração de cache. A versão da release ainda exige recompilar o aplicativo, mas não deveria exigir recompilar todas as dependências com um cache completo compatível. O escopo do evento do GitHub pode impedir a gravação do cache nos testes chamados pela release; uma execução bem-sucedida de `Quality gates` na `main` aquece o cache de referência.

Cada job de compilação publica relatórios HTML `*-build-timings`, mantidos por sete dias, para comparar os tempos por crate e o paralelismo. Pushes e revisões de PR substituídos são cancelados automaticamente; a validação chamada pelo workflow de release não usa esse cancelamento.

## Versões e instalador

A primeira versão estável automatizada é `0.1.1`, acima da base atual `0.1.0`. As seguintes incrementam o patch da última release estável. Aumentar a versão base em `src/native-prototype/Cargo.toml` permite planejar uma versão minor/major. Rascunhos e prévias não participam do cálculo.

O CI define `LIRA_RELEASE_VERSION` durante a compilação. O mesmo valor vai no aplicativo, nos diagnósticos, no registro do Windows e no instalador. Assim não é necessário criar um commit automático de versão para cada publicação.

O asset esperado é `Lira-Clean-Nativo-Windows-x64-Setup.exe`. O instalador aguarda o PID do aplicativo encerrar antes de substituir os arquivos e oferece reabrir o Lira ao concluir. Grupos e configurações em APPDATA não são removidos.

## Botão de atualização

O Nativo consulta as releases em segundo plano na abertura e a cada seis horas. Após falha de rede, tenta novamente em um minuto, inclusive quando a Render está iniciando. O botão **Atualizar para X.Y.Z** aparece apenas para uma release estável, publicada e com versão maior que a instalada, contendo o instalador Windows completo e SHA-256. Sem release nova, offline, em rascunhos ou prévias, o botão fica oculto.

Ao clicar, baixa o instalador e confere tamanho e SHA-256. **Instalar atualização** só fica disponível depois da verificação. O botão abre o instalador e fecha a janela atual; o processo a aguardar é passado pelo parâmetro `/WAITPID`.

Como o repositório é privado, os clientes não acessam sua API com um token. O serviço `lira-signaling` disponibiliza:

- `GET /updates/lira-clean/latest`: versão e URL pública de download, ou 204 quando não há release estável válida.
- `GET /updates/lira-clean/assets/:assetId`: transmite apenas o instalador selecionado da release válida.

O token fica no servidor: `GITHUB_RELEASES_TOKEN`, com fallback para `GITHUB_REPORT_TOKEN` ou `GITHUB_TOKEN`. Ele precisa de `Contents: read` em `C1ean-dev/lira-clean`. A credencial não é enviada ao cliente nem ao host de download para o qual o GitHub redireciona. O serviço guarda o resultado da consulta por um minuto.

`services/native-updates.mjs` é a implementação do proxy; ela também deve ser publicada no serviço Render junto das duas rotas.

## Validar

```powershell
npm run test:release-policy
npm run test:native-updates
```

O E2E abre perfis temporários com `--mute-audio --fixture-audio` e `[--muted]` no título. Verifica versão igual/antiga/prévia/offline, botão condicional, download, hash inválido e acionamento da instalação. O instalador do teste é uma fixture inofensiva e não é executado; a automação não move o mouse.

Os testes e releases automatizadas do instalador não substituem as condições de liberação pública da rede P2P descritas em `native-internet.md`, incluindo operadores independentes e validação entre redes distintas.

O runner Windows usa Mesa/llvmpipe fixado por versão e SHA-256 para renderizar os testes sem GPU. Essas DLLs ficam ao lado do executável de teste e não entram no instalador. O E2E legado de menus por eventos de ponteiro permanece disponível separadamente; o CI usa os testes de relatórios e atualização por UIA, sem depender do cursor.
