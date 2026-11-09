APK de prévia para Android 8 ou posterior, em aparelhos **ARM64**.

Inclui escolha do nome na primeira abertura, participantes anunciados pelo convite
e sincronização direta da chamada da sala sem adicionar amizades. Também inclui
perfil e salas persistentes, convites, chat P2P por relay, catálogos
automáticos, temas Noite/Dia/Natureza e chamadas de voz com microfone e saída
silenciáveis. Usa as fontes e a paleta do Lira desktop. O serviço exige permissão para
notificações; forçar a parada do app interrompe a recepção até abri-lo novamente.

Baixe `Lira-Clean-Android-ARM64-preview.apk` nos arquivos desta release.
`SHA256SUMS.txt` permite verificar a integridade do download. O APK passou pelos
testes do workflow Android, incluindo o percurso no emulador com um participante
Rust real por relay, com medição de voz nos dois sentidos antes da saída
silenciada. Ao entrar na chamada, autorize o microfone; ele começa silenciado.

Esta prévia usa a chave de depuração do runner do CI. A assinatura pode mudar
entre execuções; nesse caso, uma instalação existente não aceita atualização
direta. Desinstalar apagando os dados remove a identidade e os convites salvos.
Uma versão definitiva precisa de uma chave de assinatura persistente.
