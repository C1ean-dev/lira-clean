# Rota de relatórios do Lira Clean

Correção integrada no serviço pelo [PR #4](https://github.com/C1ean-dev/lira-signaling/pull/4), commit `a134e8cf132a66940e19a943d2c1cc1af3e74e3e`. A rota publicada foi verificada sem criar uma issue real. O patch abaixo fica disponível para instalações antigas ou independentes do serviço.

`lira-signaling-clean-reports.patch` atualiza o serviço `C1ean-dev/lira-signaling`:

- Acrescenta `POST /report-issue/lira-clean`, com destino fixo `C1ean-dev/lira-clean`.
- Mantém `/report-issue` e seu destino legado separados.
- Define o repositório no servidor, ignorando tentativas de trocá-lo no corpo da requisição.
- Inclui testes que verificam o destino da chamada à API do GitHub e o link do Gist.

Aplicar em um checkout do serviço:

```powershell
git apply --check C:/Users/clean/lira-clean/patches/lira-signaling-clean-reports.patch
git apply C:/Users/clean/lira-clean/patches/lira-signaling-clean-reports.patch
npm test
```

O serviço precisa ser publicado no code.run após aplicar o patch. Seu token de relatórios precisa ter permissão de criar issues em `C1ean-dev/lira-clean` e de criar Gists.

O Nativo não utiliza mais a rota legada como fallback. Antes da atualização do serviço, a rota nova retorna erro e o aplicativo preserva o relato, permitindo salvar o arquivo ou concluir pelo formulário web de `lira-clean`. Isso impede o envio acidental ao repositório `Lira`.

## Arquivos acessíveis e imagens na issue

O [PR #5](https://github.com/C1ean-dev/lira-signaling/pull/5), commit `608b00d01035ff385ee0cb334acb2802e10e6000`, acrescenta downloads dos originais e imagens incorporadas. `lira-signaling-attachment-downloads.patch` reproduz essa mudança para instalações independentes. A implementação também está em `services/report-attachments.mjs` no Lira Clean.

A rota `GET /report-issue/lira-clean/attachments/:gistId/:index` recupera o arquivo do Gist, valida tamanho e SHA-256, e entrega os bytes originais. A issue recebe links de download e imagens PNG, JPEG, GIF e WebP incorporadas. O Nativo confere os links recebidos antes de confirmar os anexos e mostra **Baixar nome-do-arquivo**.
