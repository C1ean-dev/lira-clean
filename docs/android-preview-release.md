APK de prévia para Android 8 ou posterior, em aparelhos **ARM64**.

Inclui perfil e salas persistentes, convites, chat P2P por relay, catálogos
automáticos e avisos de chamada com a tela fechada. Esta versão ainda não captura
nem reproduz áudio no Android. O serviço de chamadas exige permissão para
notificações; forçar a parada do app interrompe a recepção até abri-lo novamente.

Baixe `Lira-Clean-Android-ARM64-preview.apk` nos arquivos desta release.
`SHA256SUMS.txt` permite verificar a integridade do download. O APK passou pelos
testes do workflow Android, incluindo o percurso no emulador com um participante
Rust real por relay.

Esta prévia usa a chave de depuração do runner do CI. A assinatura pode mudar
entre execuções; nesse caso, uma instalação existente não aceita atualização
direta. Desinstalar apagando os dados remove a identidade e os convites salvos.
Uma versão definitiva precisa de uma chave de assinatura persistente.
