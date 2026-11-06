# Lira Clean

## Testes obrigatórios

- Para cada funcionalidade nova ou correção de comportamento, crie ou aprimore um teste automatizado de ponta a ponta seguindo os padrões de `tests/`. Use os controles da interface como o usuário faria e confirme o resultado na própria aplicação.
- A execução dos testes fica a critério da mudança. Consulte os comandos em [Quality gates](README.md#quality-gates) quando for útil validar o fluxo.
- Em testes que possam reproduzir som, inicie as instâncias com `--mute-audio` e inclua `[--muted]` no título exibido, para identificar o modo no relatório de falha. Valide as trilhas e meça o sinal antes da saída física. Aplique o silêncio apenas aos processos de teste.
