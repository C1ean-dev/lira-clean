package dev.lira.clean;

import android.app.Instrumentation;
import android.app.Activity;
import android.app.NotificationManager;
import android.service.notification.StatusBarNotification;
import android.content.Intent;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.os.SystemClock;
import android.view.accessibility.AccessibilityNodeInfo;
import android.graphics.Rect;
import android.graphics.Bitmap;
import android.view.InputDevice;
import android.view.MotionEvent;
import org.json.*;
import java.net.HttpURLConnection;
import java.net.URL;
import java.io.File;
import java.io.FileOutputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;

/** Exercises actual Android controls, against a real Rust peer through a local WS relay. */
public final class LiraJourney extends Instrumentation {
    private Bundle arguments;
    private String api;
    private Activity activity;
    @Override public void onCreate(Bundle args) { arguments = args; start(); }
    @Override public void onStart() {
        Bundle report = new Bundle();
        try {
            waitNetwork();
            String updateCase = arguments.getString("update_case");
            if (updateCase != null && !updateCase.isEmpty()) {
                runUpdateJourney(updateCase, report);
                finish(ActivityResult.OK, report);
                return;
            }
            if ("true".equals(arguments.getString("restore"))) {
                launch(); waitText("Abrir sala geral"); tap("Configurações");
                waitText("Mika Android"); tap("Voltar aos grupos");
                waitText("Grupo Minha sala Android"); waitText("Grupo Sala Android E2E");
                tap("Grupo Minha sala Android"); tap("Abrir sala geral"); waitText("Ainda sem mensagens");
                report.putString("stream", "Android: perfil e salas restaurados após reiniciar o processo.\n");
                finish(ActivityResult.OK, report); return;
            }
            api = arguments.getString("peer_api");
            peer(new JSONObject().put("action", "save_name").put("name", "Computador E2E"));
            JSONObject created = peer(new JSONObject().put("action", "create").put("name", "Sala Android E2E"));
            String group = created.getString("group");
            for (int index = 1; index <= 15; index++) {
                peer(new JSONObject().put("action", "send").put("group", group).put("text", "Histórico do PC " + index));
            }
            peer(new JSONObject().put("action", "add_channel").put("group", group).put("name", "arquivo"));
            peer(new JSONObject().put("action", "send").put("group", group).put("channel", "arquivo").put("text", "Mensagem anterior na sala arquivo"));
            JSONObject offline = peer(new JSONObject().put("action", "snapshot").put("group", group));
            if (!offline.getJSONArray("messages").getJSONObject(0).getBoolean("local_only"))
                throw new AssertionError("O PC precisa enviar a primeira mensagem antes da entrada do Android.");
            // Wait for the host's relay reservation before copying its entry routes.
            String invite = ""; long deadline = SystemClock.uptimeMillis() + 30000;
            while (SystemClock.uptimeMillis() < deadline) {
                JSONObject view = peer(new JSONObject().put("action", "snapshot").put("group", group));
                if (view.getJSONArray("addresses").toString().contains("p2p-circuit")) {
                    invite = peer(new JSONObject().put("action", "invite").put("group", group)).getString("invite"); break;
                }
                SystemClock.sleep(200);
            }
            if (invite.isEmpty()) throw new AssertionError("O participante Rust não reservou o relay.");
            launch();
            waitText("Como você quer ser chamado?");
            set("Seu nome", "   "); tap("Continuar"); SystemClock.sleep(400);
            waitText("Como você quer ser chamado?");
            set("Seu nome", "Mika Android"); tap("Continuar");
            waitText("Abrir sala geral");
            // Paridade com o desktop: salas do Hub, amigos e conta.
            tap("Salas disponíveis");
            waitText("Salas públicas do Lira normal. Salas privadas e casas entram por convite.");
            waitText("Buscar salas");
            tap("Voltar aos grupos"); waitText("Abrir sala geral");
            tap("Amigos do Lira");
            waitText("Seu código de amigo");
            set("Código u-… do amigo", "u-abcdefghijklmnopqrst");
            set("Nome do amigo (opcional)", "Nara E2E");
            tap("Enviar pedido");
            waitText("Pedidos enviados");
            waitText("Aguardando Nara E2E aceitar.");
            tap("Voltar aos grupos"); waitText("Abrir sala geral");
            tap("Conta");
            waitText("Conta e sincronização");
            tap("Criar conta"); waitText("Já tenho conta");
            tap("Já tenho conta"); waitText("Esqueci a senha");
            tap("Voltar aos grupos"); waitText("Abrir sala geral");
            // Lacunas restantes: amigos/DM do grupo Clean.
            tap("Amigos Clean");
            waitText("Amigos do grupo Clean. Para adicionar alguém, abra Participantes num grupo e toque em Adicionar.");
            waitText("Nenhum amigo aceito ainda.");
            tap("Voltar aos grupos"); waitText("Abrir sala geral");
            tap("Configurações"); waitText("Mika Android");
            waitText("Escolher avatar");
            waitText("Voz e áudio");
            waitText("Rota de áudio");
            tap("Natureza"); waitText("Aparência");
            if(getTargetContext().getSharedPreferences("appearance",0).getInt("theme",0)!=2)throw new AssertionError("O tema Natureza não persistiu.");
            tap("Noite"); waitText("Aparência");
            waitText("Nós no catálogo local: 1"); waitText("A sincronização é automática quando o catálogo muda.");
            tap("Voltar aos grupos"); tap("Criar grupo"); set("Nome do grupo", "Minha sala Android"); tap("Criar");
            waitGone("Nome do grupo"); waitText("Minha sala Android"); waitText("Abrir sala geral");
            tap("Criar sala"); set("Nome da sala", "ideias"); tap("Criar"); waitGone("Nome da sala");
            tap("Abrir sala ideias"); waitText("# ideias"); waitText("Ainda sem mensagens");
            set("Mensagem", "Mensagem só em ideias"); tap("Enviar mensagem"); waitText("Mensagem só em ideias");
            tap("Voltar às salas"); tap("Compartilhar convite"); tap("Copiar convite");
            tap("Entrar com convite"); set("Link de convite", invite); tap("Entrar");
            waitGone("Link de convite"); waitText("Sala Android E2E"); waitText("Conectado via relay");
            waitGone("Abrir sala ideias");
            tap("Participantes");
            waitText("Mika Android (você)");
            waitText("Computador E2E");
            tap("Fechar"); tap("Abrir sala geral"); waitText("# geral"); waitText("Histórico do PC 15");
            tap("Voltar às salas"); tap("Abrir sala arquivo"); waitText("Mensagem anterior na sala arquivo");
            waitGone("Histórico do PC 15");
            tap("Voltar às salas"); tap("Abrir sala geral"); waitText("Histórico do PC 15");
            long membersDeadline = SystemClock.uptimeMillis() + 20000;
            boolean memberVisible = false;
            do {
                JSONArray members = peer(new JSONObject().put("action", "snapshot").put("group", group)).getJSONArray("members");
                for (int index = 0; index < members.length(); index++) if ("Mika Android".equals(members.getJSONObject(index).optString("name"))) memberVisible = true;
                if (!memberVisible) SystemClock.sleep(200);
            } while (!memberVisible && SystemClock.uptimeMillis() < membersDeadline);
            if (!memberVisible) throw new AssertionError("Entrar pelo link não anunciou o participante automaticamente.");
            // Let GossipSub's mesh heartbeat finish after the reservation.
            SystemClock.sleep(1500);
            set("Mensagem", "Olá do Android pelo relay"); tap("Enviar mensagem");
            deadline = SystemClock.uptimeMillis() + 20000;
            boolean received = false;
            while (SystemClock.uptimeMillis() < deadline) {
                JSONObject view = peer(new JSONObject().put("action", "snapshot").put("group", group));
                if (view.getJSONArray("messages").toString().contains("Olá do Android pelo relay")) { received = true; break; }
                SystemClock.sleep(250);
            }
            if (!received) throw new AssertionError("O participante Rust não recebeu a mensagem Android.");
            peer(new JSONObject().put("action", "send").put("group", group).put("text", "Resposta do Rust no computador"));
            waitText("Resposta do Rust no computador");
            tap("Voltar às salas"); tap("Criar sala"); set("Nome da sala", "projetos"); tap("Criar");
            waitGone("Nome da sala"); waitText("Abrir sala projetos"); capture("grupos");
            tap("Abrir sala projetos"); waitText("# projetos"); waitText("Ainda sem mensagens");
            deadline = SystemClock.uptimeMillis() + 20000;
            boolean channelAnnounced = false;
            while (SystemClock.uptimeMillis() < deadline) {
                JSONObject view = peer(new JSONObject().put("action", "snapshot").put("group", group).put("channel", "projetos"));
                if ("projetos".equals(view.optString("channel"))) { channelAnnounced = true; break; }
                SystemClock.sleep(200);
            }
            if (!channelAnnounced) throw new AssertionError("A sala criada no Android não apareceu no participante Rust.");
            peer(new JSONObject().put("action", "send").put("group", group).put("channel", "projetos").put("text", "Mensagem do Rust em projetos"));
            waitText("Mensagem do Rust em projetos");
            set("Mensagem", "Resposta Android em projetos"); tap("Enviar mensagem"); waitText("Resposta Android em projetos");
            deadline = SystemClock.uptimeMillis() + 20000;
            boolean receivedInChannel = false;
            while (SystemClock.uptimeMillis() < deadline) {
                JSONObject view = peer(new JSONObject().put("action", "snapshot").put("group", group).put("channel", "projetos"));
                if (view.getJSONArray("messages").toString().contains("Resposta Android em projetos")) { receivedInChannel = true; break; }
                SystemClock.sleep(200);
            }
            if (!receivedInChannel) throw new AssertionError("O participante Rust não recebeu a mensagem na sala projetos.");
            waitGone("Resposta do Rust no computador"); capture("conversa");
            getUiAutomation().performGlobalAction(android.accessibilityservice.AccessibilityService.GLOBAL_ACTION_BACK);
            waitText("Abrir sala projetos");
            tap("Abrir sala geral"); waitText("Resposta do Rust no computador"); waitGone("Mensagem do Rust em projetos");
            tap("Voltar às salas"); tap("Grupo Minha sala Android");
            waitText("Abrir sala ideias"); waitGone("Abrir sala projetos");
            tap("Abrir sala ideias"); waitText("Mensagem só em ideias"); waitGone("Resposta Android em projetos");
            stage("Fechar a tela e remover dos recentes");
            runOnMainSync(() -> activity.finishAndRemoveTask());
            SystemClock.sleep(1000);
            peer(new JSONObject().put("action", "start_call").put("group", group));
            StatusBarNotification call = waitCall("Chamada na sala Sala Android E2E");
            int notification = call.getId();
            SystemClock.sleep(3000);
            if (waitCall("Chamada na sala Sala Android E2E").getId() != notification || callCount() != 1)
                throw new AssertionError("A chamada gerou notificações repetidas: first=" + notification + "; active=" + notificationDump());
            stage("Abrir chamada pela notificação");
            getUiAutomation().performGlobalAction(android.accessibilityservice.AccessibilityService.GLOBAL_ACTION_NOTIFICATIONS);
            tap("Chamada na sala Sala Android E2E");
            waitText("Sala Android E2E"); waitText("Conectado via relay");
            if(!BackgroundCallsService.fixtureCatalog(getTargetContext(),new Intent()).equals(arguments.getString("catalog")))
                throw new AssertionError("A reabertura sem extras perdeu a configuração de teste do serviço.");
            tap("Entrar na chamada"); waitText("Chamada conectada · 1 pares");
            waitText("Compartilhar tela");
            waitText("Câmera");
            if(!CallAudio.usesTestAudio())throw new AssertionError("A chamada reaberta precisa usar áudio sintético, sem abrir microfone nem alto-falante do emulador.");
            tap("Ativar microfone"); waitText("Silenciar microfone");
            deadline = SystemClock.uptimeMillis() + 20000;
            boolean voice = false;
            do {
                JSONArray peers = peer(new JSONObject().put("action","call_state")).getJSONArray("peers");
                for(int index=0;index<peers.length();index++) if(peers.getJSONObject(index).optDouble("level")>0.01)voice=true;
                if(!voice)SystemClock.sleep(200);
            } while(!voice && SystemClock.uptimeMillis()<deadline);
            if(!voice)throw new AssertionError("Áudio Android não chegou ao participante Rust antes da saída silenciada.");
            peer(new JSONObject().put("action","fixture_tone"));
            waitText("voz recebida");
            tap("Silenciar microfone"); waitText("Ativar microfone");
            // The isolated fixture starts with output muted. Exercise both states;
            // its audio driver must never open physical input/output devices.
            tap("Ativar saída"); waitText("Silenciar saída");
            tap("Silenciar saída"); waitText("Ativar saída");
            if(!CallAudio.usesTestAudio())throw new AssertionError("Alternar a saída abriu dispositivos físicos no teste silenciado.");
            stage("Confirmar política de distribuição automática na rede");
            if (LiveNetwork.shouldForward(getTargetContext()) != true)
                throw new AssertionError("No Wi-Fi/Ethernet do emulador, a distribuição da live deve ficar ativa.");
            JSONObject localCall = new JSONObject(NativeCore.request("{\"action\":\"call_state\"}")).getJSONObject("data");
            if (!localCall.optBoolean("live_forwarding"))
                throw new AssertionError("O núcleo Android deve iniciar distribuindo a live fora de redes móveis.");
            if (LiveNetwork.shouldForwardTransports(true, false, false)
                    || !LiveNetwork.shouldForwardTransports(false, true, false)
                    || !LiveNetwork.shouldForwardTransports(true, true, false))
                throw new AssertionError("Política de distribuição móvel/Wi-Fi inválida.");
            stage("Assistir à tela compartilhada pelo participante no computador");
            peer(new JSONObject().put("action", "fixture_screen").put("duration_ms", 60000));
            waitText("Tela de Computador E2E");
            waitText("Assistir à live");
            waitGone("Imagem da tela compartilhada");
            if (find("Tela cheia", false) != null)
                throw new AssertionError("O botão de tela cheia não deve aparecer antes de assistir à live.");
            tap("Assistir à live");
            waitText("Imagem da tela compartilhada");
            waitText("Tela cheia");
            assertInfoPosition();
            tap("Estatísticas da transmissão");
            waitText("JPEG · 96 × 64");
            waitScreenRates();
            waitText("Som da tela recebido");
            waitText("Relógio comum de áudio e vídeo");
            waitText("DataChannel · sem retransmissão");
            stage("Alternar modo tela cheia na transmissão");
            Rect inlineBounds = new Rect();
            find("Imagem da tela compartilhada", false).getBoundsInScreen(inlineBounds);
            tap("Tela cheia");
            waitText("Sair da tela cheia");
            if (find("Got it", false) != null) tap("Got it");
            waitText("Imagem da tela compartilhada");
            Rect fullBounds = new Rect();
            find("Imagem da tela compartilhada", false).getBoundsInScreen(fullBounds);
            if (fullBounds.width() <= inlineBounds.width() && fullBounds.height() <= inlineBounds.height())
                throw new AssertionError("A tela cheia não ampliou a imagem: inline=" + inlineBounds + "; full=" + fullBounds);
            tap("Sair da tela cheia");
            waitText("Tela cheia");
            stage("Continuar a transmissão após fechar o transporte UDP");
            peer(new JSONObject().put("action", "fixture_stream_media"));
            waitText("Stream de compatibilidade");
            waitText("Som da tela recebido");
            capture("transmissao");
            tap("Estatísticas da transmissão");
            waitGone("JPEG · 96 × 64");
            tap("Parar de assistir");
            waitText("Assistir à live");
            waitGone("Imagem da tela compartilhada");
            tap("Assistir à live");
            waitText("Imagem da tela compartilhada");
            peer(new JSONObject().put("action", "fixture_stop_screen"));
            waitGone("Imagem da tela compartilhada");
            waitGone("Tela de Computador E2E");
            waitGone("Assistir à live");
            waitGone("Som da tela recebido");
            waitGone("Relógio comum de áudio e vídeo");
            if (AvcDecoder.supported()) {
                stage("Perder um quadro H.264 e pedir um novo IDR");
                peer(new JSONObject().put("action", "fixture_screen").put("h264", true)
                        .put("interframe", true).put("duration_ms", 60000));
                waitText("Assistir à live");
                tap("Assistir à live");
                waitText("Imagem da tela compartilhada");
                tap("Estatísticas da transmissão");
                waitText("H.264 High · 96 × 64");
                peer(new JSONObject().put("action", "fixture_drop_avc"));
                waitText("Aguardando quadro-chave");
                waitText("H.264 High · 80 × 48");
                waitGone("Aguardando quadro-chave");
                peer(new JSONObject().put("action", "fixture_stop_screen"));
                waitGone("Imagem da tela compartilhada");
            }
            if (AvcDecoder.svcSupported()) {
                stage("Ampliar e recolher a transmissão para selecionar camadas SVC");
                peer(new JSONObject().put("action", "fixture_screen").put("svc", true).put("duration_ms", 60000));
                waitText("Assistir à live");
                tap("Assistir à live");
                waitText("Imagem da tela compartilhada");
                tap("Estatísticas da transmissão");
                waitText("VP9 SVC · 64 × 48");
                waitText("Camadas temporais: base");
                tap("Imagem da tela compartilhada");
                waitText("Camadas temporais: base + adicional");
                waitScreenRates();
                waitText("Som da tela recebido");
                tap("Imagem da tela compartilhada");
                waitGone("Camadas temporais: base + adicional");
                waitText("VP9 SVC · 64 × 48");
                waitGone("Aguardando quadro-chave");
                capture("transmissao-svc");
                peer(new JSONObject().put("action", "fixture_stop_screen"));
                waitGone("Imagem da tela compartilhada");
            }
            stage("Trocar a fonte e confirmar novas dimensões, sem restaurar o quadro anterior");
            peer(new JSONObject().put("action", "fixture_screen").put("width", 80).put("height", 48).put("duration_ms", 60000));
            waitText("Assistir à live");
            tap("Assistir à live");
            waitText("Imagem da tela compartilhada");
            tap("Estatísticas da transmissão");
            waitText("JPEG · 80 × 48");
            waitGone("H.264 High · 96 × 64");
            waitScreenRates();
            waitGone("JPEG · 96 × 64");
            stage("Sair e voltar à chamada durante a transmissão");
            tap("Sair da chamada"); waitText("Entrar na chamada");
            waitGone("Imagem da tela compartilhada");
            waitGone("Estatísticas da transmissão");
            tap("Entrar na chamada"); waitText("Chamada conectada · 1 pares");
            waitText("Compartilhar tela");
            waitText("Câmera");
            waitText("Assistir à live");
            waitGone("Imagem da tela compartilhada");
            tap("Assistir à live");
            waitText("Imagem da tela compartilhada");
            tap("Estatísticas da transmissão");
            waitText("JPEG · 80 × 48");
            waitScreenRates();
            peer(new JSONObject().put("action", "fixture_stop_screen"));
            waitGone("Imagem da tela compartilhada");
            waitGone("Estatísticas da transmissão");
            tap("Sair da chamada"); waitText("Entrar na chamada");
            peer(new JSONObject().put("action", "end_call").put("group", group));
            SystemClock.sleep(2500);
            if (callCount() != 0) throw new AssertionError("O aviso de chamada encerrada permaneceu ativo.");
            report.putString("stream", "Android [--muted]: perfil, salas, chat por relay, chamadas, voz e reprodução da tela com estatísticas e áudio medido antes da saída silenciada passaram.\n");
            finish(ActivityResult.OK, report);
        } catch (Throwable failure) {
            report.putString("stream", "FAIL: " + failure + "\nUI: " + dump() + "\n");
            finish(ActivityResult.FAIL, report);
        }
    }
    private void assertInfoPosition() {
        Rect video = new Rect(), info = new Rect();
        find("Imagem da tela compartilhada", false).getBoundsInScreen(video);
        find("Estatísticas da transmissão", false).getBoundsInScreen(info);
        if (!video.contains(info) || info.centerX() >= video.centerX() || info.centerY() >= video.centerY())
            throw new AssertionError("O botão i deve ficar no canto superior esquerdo do vídeo: " + info + "; vídeo=" + video);
    }
    private void waitScreenRates() {
        long deadline = SystemClock.uptimeMillis() + 12000;
        do {
            if (java.util.regex.Pattern.compile("(?:JPEG|H[.]264 High|VP9 SVC) · [0-9]+ × [0-9]+ · [1-9][0-9]* FPS · [1-9][0-9]* kbps").matcher(dump()).find()) return;
            SystemClock.sleep(150);
        } while (SystemClock.uptimeMillis() < deadline);
        throw new AssertionError("A transmissão não exibiu FPS e bitrate recebidos: " + dump());
    }
    private void capture(String name) throws Exception {
        Bitmap screenshot = getUiAutomation().takeScreenshot();
        if (screenshot == null) return;
        try (FileOutputStream output = new FileOutputStream(new File(getTargetContext().getCacheDir(), name + ".png"))) {
            screenshot.compress(Bitmap.CompressFormat.PNG, 100, output);
        } finally { screenshot.recycle(); }
    }
    private void waitNetwork() {
        stage("Aguardar rede e DNS do emulador");
        android.net.ConnectivityManager connectivity = getTargetContext().getSystemService(android.net.ConnectivityManager.class);
        long deadline = SystemClock.uptimeMillis() + 60000;
        do {
            android.net.Network network = connectivity.getActiveNetwork();
            android.net.LinkProperties link = network == null ? null : connectivity.getLinkProperties(network);
            if (link != null && !link.getDnsServers().isEmpty()) return;
            SystemClock.sleep(250);
        } while (SystemClock.uptimeMillis() < deadline);
        throw new AssertionError("O emulador não disponibilizou uma rede ativa com DNS para o app.");
    }
    private String installedReleaseVersion() {
        try {
            PackageInfo info = android.os.Build.VERSION.SDK_INT >= 33
                    ? getTargetContext().getPackageManager().getPackageInfo("dev.lira.clean", PackageManager.PackageInfoFlags.of(0))
                    : getTargetContext().getPackageManager().getPackageInfo("dev.lira.clean", 0);
            String version = info.versionName == null ? "0.1.0" : info.versionName;
            return version.endsWith("-preview") ? version.substring(0, version.length() - "-preview".length()) : version;
        } catch (PackageManager.NameNotFoundException error) {
            throw new AssertionError(error);
        }
    }
    private void runUpdateJourney(String updateCase, Bundle report) {
        String endpoint = arguments.getString("updates");
        if (endpoint == null || endpoint.isEmpty()) throw new AssertionError("Endpoint de atualização de teste ausente.");
        StringBuilder url = new StringBuilder(endpoint).append("?case=").append(updateCase);
        if ("current".equals(updateCase)) url.append("&installed=").append(installedReleaseVersion());
        launch(url.toString());
        waitText("Abrir sala geral");
        if ("current".equals(updateCase) || "older".equals(updateCase) || "preview".equals(updateCase) || "offline".equals(updateCase)) {
            if ("offline".equals(updateCase)) {
                SystemClock.sleep(1500);
                if (find("Atualizar para ", false) != null) throw new AssertionError("Botão de atualização apareceu no cenário: " + updateCase);
                tap("Configurações");
                waitText("Atualizações");
            } else {
                tap("Configurações");
                waitText("Aplicativo atualizado.");
            }
            if (find("Atualizar para ", false) != null) throw new AssertionError("Botão de atualização apareceu no cenário: " + updateCase);
            tap("Voltar aos grupos");
            waitText("Abrir sala geral");
        } else if ("bad-hash".equals(updateCase)) {
            waitText("Atualizar para 999.0.0");
            tap("Atualizar para 999.0.0");
            waitText("Atualizar o Lira");
            waitText("A verificação da atualização falhou. O instalador não será executado.");
            if (find("Instalar atualização", false) != null) throw new AssertionError("Instalação liberada mesmo com SHA-256 inválido.");
            waitText("Tentar baixar novamente");
            tap("Fechar atualização");
            waitGone("Atualizar o Lira");
        } else if ("signature".equals(updateCase)) {
            // A lógica de comparação é pura: mesma chave atualiza por cima,
            // outra chave exige desinstalar uma vez, sem certificado não dá
            // para conferir. O APK de fixture não é assinado, então a tela
            // mostra o aviso de assinatura não conferida e mantém o botão.
            if (UpdateSignature.compare(java.util.Collections.singleton("aa"), java.util.Collections.singleton("aa")) != UpdateSignature.COMPATIBLE
                    || UpdateSignature.compare(java.util.Collections.singleton("aa"), java.util.Collections.singleton("bb")) != UpdateSignature.DIFFERENT
                    || UpdateSignature.compare(java.util.Collections.singleton("aa"), java.util.Collections.emptySet()) != UpdateSignature.UNREADABLE) {
                throw new AssertionError("Comparação de assinatura da atualização incorreta.");
            }
            waitText("Atualizar para 999.0.0");
            tap("Atualizar para 999.0.0");
            waitText("Atualizar o Lira");
            waitText("Não foi possível conferir a assinatura do arquivo baixado.");
            waitText("Instalar atualização");
            tap("Fechar atualização");
            waitGone("Atualizar o Lira");
        } else if ("retry".equals(updateCase) || "new".equals(updateCase) || "github".equals(updateCase)) {
            waitText("Atualizar para 999.0.0");
            tap("Atualizar para 999.0.0");
            waitText("Atualizar o Lira");
            waitText("Atualização baixada e verificada.");
            tap("Instalar atualização");
            waitText("Instalador de teste iniciado.");
            tap("Fechar atualização");
            waitGone("Atualizar o Lira");
        } else {
            throw new AssertionError("Cenário de atualização desconhecido: " + updateCase);
        }
        report.putString("stream", "Android: cenário de atualização '" + updateCase + "' validado.\n");
    }
    private void launch() { launch(null); }
    private void launch(String updateUrl) {
        Intent launch = new Intent(Intent.ACTION_MAIN).setClassName("dev.lira.clean", "dev.lira.clean.MainActivity")
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK).putExtra("fixture_catalog", arguments.getString("catalog"));
        if (updateUrl != null && !updateUrl.isEmpty()) launch.putExtra("fixture_update_url", updateUrl);
        activity = startActivitySync(launch);
    }
    private int callCount() {
        int count = 0;
        for (StatusBarNotification notification : getTargetContext().getSystemService(NotificationManager.class).getActiveNotifications())
            if ("lira-calls".equals(notification.getNotification().getChannelId())
                    && (notification.getNotification().flags & android.app.Notification.FLAG_GROUP_SUMMARY) == 0) count++;
        return count;
    }
    private String notificationDump() { StringBuilder text = new StringBuilder(); for (StatusBarNotification item : getTargetContext().getSystemService(NotificationManager.class).getActiveNotifications()) text.append(item.getId()).append(':').append(item.getNotification().getChannelId()).append(':').append(item.getNotification().extras.getCharSequence(android.app.Notification.EXTRA_TITLE, "")).append(';'); return text.toString(); }
    private StatusBarNotification waitCall(String title) {
        long deadline = SystemClock.uptimeMillis() + 20000;
        do {
            for (StatusBarNotification notification : getTargetContext().getSystemService(NotificationManager.class).getActiveNotifications())
                if (title.contentEquals(notification.getNotification().extras.getCharSequence(android.app.Notification.EXTRA_TITLE, ""))) return notification;
            SystemClock.sleep(150);
        } while (SystemClock.uptimeMillis() < deadline);
        throw new AssertionError("Notificação ausente com a tela fechada: " + title);
    }
    private static final class ActivityResult { static final int OK = -1, FAIL = 0; }
    private JSONObject peer(JSONObject request) throws Exception {
        HttpURLConnection connection = (HttpURLConnection)new URL(api).openConnection();
        connection.setConnectTimeout(5000); connection.setReadTimeout(7000); connection.setRequestMethod("POST");
        connection.setRequestProperty("Content-Type", "application/json"); connection.setDoOutput(true);
        try {
            connection.getOutputStream().write(request.toString().getBytes(StandardCharsets.UTF_8));
            JSONObject reply = new JSONObject(new String(connection.getInputStream().readAllBytes(), StandardCharsets.UTF_8));
            if (!reply.getBoolean("ok")) throw new AssertionError(reply.toString());
            return reply.optJSONObject("data");
        } finally { connection.disconnect(); }
    }
    private List<AccessibilityNodeInfo> nodes() {
        List<AccessibilityNodeInfo> all = new ArrayList<>();
        AccessibilityNodeInfo root = getUiAutomation().getRootInActiveWindow();
        if (root != null) descend(root, all); return all;
    }
    private void descend(AccessibilityNodeInfo node, List<AccessibilityNodeInfo> all) {
        all.add(node); for (int i = 0; i < node.getChildCount(); i++) { AccessibilityNodeInfo child = node.getChild(i); if (child != null) descend(child, all); }
    }
    private AccessibilityNodeInfo find(String name, boolean editor) {
        for (AccessibilityNodeInfo node : nodes()) {
            String text = node.getText() == null ? "" : node.getText().toString();
            String label = node.getContentDescription() == null ? "" : node.getContentDescription().toString();
            if ((!editor || node.isEditable()) && (label.equalsIgnoreCase(name) || (editor ? text.equalsIgnoreCase(name) : text.toLowerCase(java.util.Locale.ROOT).contains(name.toLowerCase(java.util.Locale.ROOT))))) return node;
        }
        return null;
    }
    private void waitText(String name) {
        long deadline = SystemClock.uptimeMillis() + 35000;
        while (SystemClock.uptimeMillis() < deadline) {
            if (find(name, false) != null) return;
            if (find("Tentar novamente", false) != null)
                throw new AssertionError("O núcleo Rust não iniciou; consulte LiraAndroid em app.log.");
            SystemClock.sleep(150);
        }
        throw new AssertionError("Controle ausente: " + name);
    }
    private void tap(String name) {
        stage("Tocar: " + name);
        waitText(name); AccessibilityNodeInfo node = null;
        for (AccessibilityNodeInfo candidate : nodes()) {
            String text = candidate.getText() == null ? "" : candidate.getText().toString();
            String label = candidate.getContentDescription() == null ? "" : candidate.getContentDescription().toString();
            if (candidate.isClickable() && (text.equalsIgnoreCase(name) || label.equalsIgnoreCase(name))) { node = candidate; break; }
        }
        if (node == null) node = find(name, false);
        if (!node.performAction(AccessibilityNodeInfo.ACTION_CLICK)) {
            Rect bounds = new Rect(); node.getBoundsInScreen(bounds);
            long now = SystemClock.uptimeMillis();
            MotionEvent down = MotionEvent.obtain(now, now, MotionEvent.ACTION_DOWN, bounds.centerX(), bounds.centerY(), 0); down.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            MotionEvent up = MotionEvent.obtain(now, now + 30, MotionEvent.ACTION_UP, bounds.centerX(), bounds.centerY(), 0); up.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            getUiAutomation().injectInputEvent(down, true); getUiAutomation().injectInputEvent(up, true); down.recycle(); up.recycle();
        }
        SystemClock.sleep(250);
    }
    private void set(String name, String value) {
        stage("Preencher: " + name);
        long deadline = SystemClock.uptimeMillis() + 10000;
        do {
            AccessibilityNodeInfo node = find(name, true);
            if (node != null) { Bundle text = new Bundle(); text.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, value); if (node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, text)) return; }
            SystemClock.sleep(150);
        } while (SystemClock.uptimeMillis() < deadline);
        throw new AssertionError("Campo ausente: " + name);
    }
    private void waitGone(String name) {
        long deadline = SystemClock.uptimeMillis() + 12000;
        while (SystemClock.uptimeMillis() < deadline) { if (find(name, false) == null) return; SystemClock.sleep(100); }
        throw new AssertionError("A operação não fechou o formulário: " + name);
    }
    private void stage(String message) { Bundle status = new Bundle(); status.putString("stream", message + "\n"); sendStatus(1, status); }
    private String dump() { StringBuilder text = new StringBuilder(); for (AccessibilityNodeInfo node : nodes()) if (node.getText() != null) text.append(node.getText()).append(" | "); return text.toString(); }
}
