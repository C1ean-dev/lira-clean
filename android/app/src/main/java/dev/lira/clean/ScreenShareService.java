package dev.lira.clean;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Consumer;

/**
 * Foreground service que sustenta o compartilhamento de tela e/ou câmera.
 * O Android 14+ exige o tipo mediaProjection já rodando antes de criar o
 * VirtualDisplay, então quem chama espera o onReady (main thread) para só
 * então iniciar o VideoShare.
 *
 * Pública porque o Android instancia o serviço por reflexão; classe ou
 * construtor package-private quebraria na criação.
 */
public final class ScreenShareService extends Service {
    private static final String CHANNEL = "lira-share";
    private static final int NOTIFICATION_ID = 101;
    private static final String ACTION_START = "dev.lira.clean.action.START_SHARE";
    private static final String ACTION_STOP = "dev.lira.clean.action.STOP_SHARE";
    private static final String EXTRA_PROJECTION = "projection";
    private static final String EXTRA_CAMERA = "camera";
    private static final String EXTRA_REQUEST = "request_id";
    private static final String EXTRA_GENERATION = "generation";

    private static final class Pending {
        final int generation;
        final Runnable onReady;
        final Consumer<String> onError;
        Pending(int generation, Runnable onReady, Consumer<String> onError) {
            this.generation = generation;
            this.onReady = onReady;
            this.onError = onError;
        }
    }

    // Callbacks por requisição; removidos ao disparar para não segurar Activity.
    private static final Map<Integer, Pending> PENDING = new HashMap<>();
    private static final AtomicInteger NEXT_REQUEST = new AtomicInteger();
    // stop() avança a geração: um start ainda em trânsito se encerra sozinho
    // ao chegar, em vez de deixar um foreground service órfão rodando.
    private static final AtomicInteger GENERATION = new AtomicInteger();
    private static final Handler MAIN = new Handler(Looper.getMainLooper());

    private boolean projection;
    private boolean camera;
    private boolean foreground;

    /**
     * Sobe o serviço com os tipos pedidos (união com os já ativos, para tela
     * e câmera poderem entrar em momentos diferentes) e chama onReady na
     * main thread depois do startForeground. Falhas vão para onError, também
     * na main thread.
     */
    static void start(Context context, boolean projection, boolean camera,
            Runnable onReady, Consumer<String> onError) {
        Objects.requireNonNull(context, "context");
        Runnable ready = onReady != null ? onReady : () -> { };
        Consumer<String> error = onError != null ? onError : message -> { };
        if (!projection && !camera) {
            postError(error, "Nenhum tipo de compartilhamento foi informado.");
            return;
        }
        // applicationContext: o Intent não pode segurar a Activity chamadora.
        Context app = context.getApplicationContext();
        int request = NEXT_REQUEST.incrementAndGet();
        int generation = GENERATION.get();
        synchronized (PENDING) { PENDING.put(request, new Pending(generation, ready, error)); }
        Intent intent = new Intent(app, ScreenShareService.class)
                .setAction(ACTION_START)
                .putExtra(EXTRA_PROJECTION, projection)
                .putExtra(EXTRA_CAMERA, camera)
                .putExtra(EXTRA_REQUEST, request)
                .putExtra(EXTRA_GENERATION, generation);
        try {
            // minSdk 26: startForegroundService sempre existe.
            app.startForegroundService(intent);
        } catch (RuntimeException failure) {
            // Ex.: Android 12+ barra foreground service iniciado do fundo.
            synchronized (PENDING) { PENDING.remove(request); }
            android.util.Log.w("LiraAndroid",
                    "Não foi possível iniciar o serviço de compartilhamento.", failure);
            postError(error, "Não foi possível iniciar o compartilhamento em segundo plano.");
        }
    }

    /** Encerra o serviço inteiro; quem chama para as sessões de vídeo antes. */
    static void stop(Context context) {
        Objects.requireNonNull(context, "context");
        int generation = GENERATION.incrementAndGet();
        failPendingBefore("Serviço de compartilhamento interrompido.", generation);
        Context app = context.getApplicationContext();
        app.stopService(new Intent(app, ScreenShareService.class).setAction(ACTION_STOP));
    }

    @Override public void onCreate() {
        super.onCreate();
        NotificationManager notifications = getSystemService(NotificationManager.class);
        if (notifications == null) return;
        NotificationChannel channel = new NotificationChannel(
                CHANNEL, "Compartilhamento de vídeo", NotificationManager.IMPORTANCE_LOW);
        channel.setDescription("Mantém a tela ou a câmera compartilhada durante a conversa.");
        notifications.createNotificationChannel(channel);
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && ACTION_STOP.equals(intent.getAction())) {
            projection = false;
            camera = false;
            failPendingBefore("Serviço de compartilhamento interrompido.", GENERATION.get());
            stopForeground(STOP_FOREGROUND_REMOVE);
            foreground = false;
            stopSelf(startId);
            return START_NOT_STICKY;
        }
        int request = intent == null ? -1 : intent.getIntExtra(EXTRA_REQUEST, -1);
        int generation = intent == null ? GENERATION.get()
                : intent.getIntExtra(EXTRA_GENERATION, GENERATION.get());
        if (intent != null) {
            projection |= intent.getBooleanExtra(EXTRA_PROJECTION, false);
            camera |= intent.getBooleanExtra(EXTRA_CAMERA, false);
        }
        if (!projection && !camera) {
            Pending pending = takePending(request);
            if (pending != null) notifyError(pending,
                    "Nenhum tipo de compartilhamento foi informado.");
            stopSelf(startId);
            return START_NOT_STICKY;
        }
        try {
            // Mesmo um start já cancelado precisa chamar startForeground: o
            // sistema cobra isso de todo startForegroundService em ~5 s.
            // A variante com tipo só existe do Android 10 em diante.
            int type = serviceType();
            if (Build.VERSION.SDK_INT >= 29 && type != 0)
                startForeground(NOTIFICATION_ID, notification(), type);
            else
                startForeground(NOTIFICATION_ID, notification());
            foreground = true;
        } catch (RuntimeException failure) {
            android.util.Log.w("LiraAndroid",
                    "O Android não permitiu o compartilhamento em segundo plano.", failure);
            Pending pending = takePending(request);
            if (pending != null) notifyError(pending,
                    "O Android não permitiu iniciar o compartilhamento em segundo plano.");
            if (!foreground) stopSelf(startId);
            return START_NOT_STICKY;
        }
        if (generation != GENERATION.get()) {
            // stop() chegou enquanto este start estava em trânsito.
            projection = false;
            camera = false;
            stopForeground(STOP_FOREGROUND_REMOVE);
            foreground = false;
            stopSelf(startId);
            return START_NOT_STICKY;
        }
        Pending pending = takePending(request);
        if (pending != null) {
            try {
                pending.onReady.run();
            } catch (RuntimeException failure) {
                android.util.Log.w("LiraAndroid",
                        "Falha ao iniciar o compartilhamento após o serviço subir.", failure);
            }
        }
        return START_NOT_STICKY;
    }

    @Override public void onDestroy() {
        projection = false;
        camera = false;
        foreground = false;
        // Só callbacks de gerações antigas: um start novo já registrado tem
        // geração atual e será atendido pela próxima instância do serviço.
        failPendingBefore("Serviço de compartilhamento encerrado.", GENERATION.get());
        stopForeground(STOP_FOREGROUND_REMOVE);
        super.onDestroy();
    }

    @Override public IBinder onBind(Intent intent) { return null; }

    private int serviceType() {
        // Tipos do foregroundServiceType: mediaProjection existe do Android 10
        // e camera do Android 11; antes disso o manifesto decide sozinho.
        int type = 0;
        if (projection && Build.VERSION.SDK_INT >= 29)
            type |= ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION;
        if (camera && Build.VERSION.SDK_INT >= 30)
            type |= ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA;
        return type;
    }

    private Notification notification() {
        String text = projection && camera ? "Tela e câmera sendo compartilhadas"
                : projection ? "Tela sendo compartilhada"
                : "Câmera sendo compartilhada";
        Intent open = new Intent(this, MainActivity.class)
                .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        return new Notification.Builder(this, CHANNEL)
                .setSmallIcon(R.drawable.lira_icon)
                .setContentTitle("Lira Clean compartilhando")
                .setContentText(text)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setShowWhen(false)
                .setCategory(Notification.CATEGORY_SERVICE)
                .setContentIntent(PendingIntent.getActivity(this, 301, open,
                        PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE))
                .build();
    }

    private static Pending takePending(int request) {
        synchronized (PENDING) { return PENDING.remove(request); }
    }

    /** Falha só os callbacks anteriores à geração dada, preservando starts novos. */
    private static void failPendingBefore(String message, int generation) {
        List<Pending> pending = new ArrayList<>();
        synchronized (PENDING) {
            java.util.Iterator<Map.Entry<Integer, Pending>> iterator =
                    PENDING.entrySet().iterator();
            while (iterator.hasNext()) {
                Pending item = iterator.next().getValue();
                if (item.generation < generation) {
                    pending.add(item);
                    iterator.remove();
                }
            }
        }
        for (Pending item : pending) postError(item.onError, message);
    }

    private static void postError(Consumer<String> onError, String message) {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            notifyError(onError, message);
        } else {
            MAIN.post(() -> notifyError(onError, message));
        }
    }

    private static void notifyError(Pending pending, String message) {
        notifyError(pending.onError, message);
    }

    private static void notifyError(Consumer<String> onError, String message) {
        try {
            onError.accept(message);
        } catch (RuntimeException ignored) {
            // Erro do recebedor não pode derrubar o serviço.
        }
    }
}
