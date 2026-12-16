package dev.lira.clean;

import android.app.*;
import android.content.*;
import android.content.pm.ApplicationInfo;
import android.content.pm.ServiceInfo;
import android.media.AudioAttributes;
import android.media.RingtoneManager;
import android.os.*;
import org.json.*;
import java.io.File;
import java.util.*;
import java.util.concurrent.*;

/** Owns the foreground lifetime; closing an Activity never owns the P2P node. */
public final class BackgroundCallsService extends Service {
    static final String CONNECTION = "lira-connection", CALLS = "lira-calls";
    static final int CONNECTION_ID = 100;
    private final ScheduledExecutorService worker = Executors.newSingleThreadScheduledExecutor();
    private final Map<String,Integer> announced = new HashMap<>();
    private volatile boolean running;
    private int nextNotification = 1000;
    private NotificationManager notifications;
    private boolean inCall;

    static android.content.SharedPreferences preferences(Context context) { return context.getSharedPreferences("background-calls", MODE_PRIVATE); }
    static boolean enabled(Context context) { return preferences(context).getBoolean("enabled", true); }
    static boolean isDebuggable(Context context) { return (context.getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) != 0; }
    static String fixtureCatalog(Context context, Intent intent) {
        if (!isDebuggable(context)) return "";
        String supplied = intent == null ? null : intent.getStringExtra("fixture_catalog");
        return supplied != null ? supplied : preferences(context).getString("fixture", "");
    }
    static String fixtureUpdateUrl(Context context, Intent intent) {
        if (!isDebuggable(context) || intent == null) return "";
        String supplied = intent.getStringExtra("fixture_update_url");
        if (supplied == null) return "";
        String trimmed = supplied.trim();
        android.net.Uri uri = android.net.Uri.parse(trimmed);
        if (!"http".equals(uri.getScheme())) return "";
        String host = uri.getHost();
        if (!"127.0.0.1".equals(host) && !"::1".equals(host)) return "";
        return "/updates/lira-clean/latest".equals(uri.getPath()) ? trimmed : "";
    }
    static void begin(Context context, String fixture) {
        if (!enabled(context)) return;
        if ((context.getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) != 0 && fixture != null) preferences(context).edit().putString("fixture", fixture).apply();
        context.startForegroundService(new Intent(context, BackgroundCallsService.class));
    }

    @Override public void onCreate() {
        super.onCreate(); notifications = getSystemService(NotificationManager.class);
        NotificationChannel connection = new NotificationChannel(CONNECTION, "Conexão em segundo plano", NotificationManager.IMPORTANCE_LOW);
        connection.setDescription("Mantém as salas P2P conectadas para receber chamadas com a tela fechada.");
        notifications.createNotificationChannel(connection);
        boolean quiet = !fixtureCatalog(this, null).isEmpty();
        NotificationChannel calls = new NotificationChannel(CALLS, "Chamadas recebidas", NotificationManager.IMPORTANCE_HIGH);
        calls.setDescription("Avisos de chamadas nas suas salas e de contatos aceitos.");
        calls.enableVibration(!quiet);
        calls.setSound(quiet ? null : RingtoneManager.getDefaultUri(RingtoneManager.TYPE_NOTIFICATION),
                new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_NOTIFICATION_COMMUNICATION_REQUEST).build());
        notifications.createNotificationChannel(calls);
        // A service restarted after process death must not leave old call
        // notifications whose sessions are no longer known to the new node.
        for (android.service.notification.StatusBarNotification previous : notifications.getActiveNotifications())
            if (CALLS.equals(previous.getNotification().getChannelId())) notifications.cancel(previous.getId());
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && "call".equals(intent.getAction())) inCall = true;
        if (intent != null && "end-call".equals(intent.getAction())) inCall = false;
        if (intent != null && "stop-call".equals(intent.getAction())) {
            CallAudio.stop(); worker.execute(()->NativeCore.request("{\"action\":\"stop_audio_call\"}")); inCall = false;
        }
        if ((intent != null && "stop".equals(intent.getAction())) || (!enabled(this) && !inCall)) {
            if (inCall) { CallAudio.stop(); NativeCore.request("{\"action\":\"stop_audio_call\"}"); inCall = false; }
            preferences(this).edit().putBoolean("enabled", false).apply();
            if (!MainActivity.visible) worker.execute(NativeCore::stop);
            stopSelf(); return START_NOT_STICKY;
        }
        Notification connected = new Notification.Builder(this, CONNECTION)
                .setSmallIcon(dev.lira.clean.R.drawable.lira_icon).setContentTitle("Lira Clean conectado")
                .setContentText(inCall ? "Chamada de voz ativa · toque para abrir" : "Recebendo chamadas e mensagens em segundo plano")
                .setOngoing(true).setCategory(Notification.CATEGORY_SERVICE)
                .setContentIntent(open("", false, CONNECTION_ID))
                .addAction(new Notification.Action.Builder(null, inCall ? "Encerrar chamada" : "Desativar segundo plano",
                        PendingIntent.getService(this, inCall ? 2 : 1, new Intent(this, BackgroundCallsService.class).setAction(inCall ? "stop-call" : "stop"), PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE)).build())
                .build();
        try {
            if (Build.VERSION.SDK_INT >= 34) startForeground(CONNECTION_ID, connected, ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING | (inCall ? ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE : 0));
            else startForeground(CONNECTION_ID, connected);
        } catch(SecurityException denied) {
            inCall=false;CallAudio.stop();worker.execute(()->NativeCore.request("{\"action\":\"stop_audio_call\"}"));
            android.util.Log.w("LiraAndroid","O Android não permitiu iniciar a chamada em segundo plano.");
            stopSelf();return START_NOT_STICKY;
        }
        if (!running) {
            running = true;
            worker.scheduleWithFixedDelay(this::pollCalls, 0, 1, TimeUnit.SECONDS);
        }
        return START_STICKY;
    }

    private void pollCalls() {
        if (!running) return;
        try {
            String fixture = fixtureCatalog(this, null);
            JSONObject started = new JSONObject(NativeCore.start(getApplicationContext(),
                    new File(getFilesDir(), "profile").getAbsolutePath(), fixture,
                    AvcDecoder.capabilities(), LiveNetwork.shouldForward(this) ? 1 : 0));
            if (!started.optBoolean("ok")) return;
            LiveNetwork.monitor(this, worker);
            JSONObject result = new JSONObject(NativeCore.request("{\"action\":\"call_alerts\"}"));
            if (!result.optBoolean("ok")) return;
            JSONArray calls = result.optJSONArray("data");
            if (calls == null) return;
            Set<String> active = new HashSet<>();
            for (int index = 0; index < calls.length(); index++) {
                JSONObject call = calls.getJSONObject(index); String key = call.getString("key"); active.add(key);
                if (!announced.containsKey(key) && notifications.areNotificationsEnabled()) {
                    int id = nextNotification++;
                    String title = call.optBoolean("private") ? "Chamada privada recebida" : "Chamada na sala " + call.optString("room");
                    Notification publicVersion = new Notification.Builder(this, CALLS).setSmallIcon(R.drawable.lira_icon).setContentTitle("Chamada no Lira Clean").build();
                    Notification notice = new Notification.Builder(this, CALLS).setSmallIcon(R.drawable.lira_icon)
                            .setContentTitle(title).setContentText(call.optString("caller") + " está chamando")
                            .setCategory(Notification.CATEGORY_CALL).setVisibility(Notification.VISIBILITY_PRIVATE)
                            .setPublicVersion(publicVersion).setOnlyAlertOnce(true).setAutoCancel(true)
                            .setContentIntent(open(call.optString("group"), call.optBoolean("private"), id)).build();
                    notifications.notify(id, notice); announced.put(key, id);
                }
            }
            for (Iterator<Map.Entry<String,Integer>> iterator = announced.entrySet().iterator(); iterator.hasNext();) {
                Map.Entry<String,Integer> old = iterator.next();
                if (!active.contains(old.getKey())) { notifications.cancel(old.getValue()); iterator.remove(); }
            }
        } catch (Exception | LinkageError failure) {
            // Network changes and revoked notification permission are retried;
            // no room secrets, endpoints, messages or invites enter logcat.
            android.util.Log.w("LiraAndroid", "Recepção de chamadas temporariamente indisponível.");
        }
    }
    private PendingIntent open(String group, boolean privateCall, int id) {
        Intent activity = new Intent(this, MainActivity.class).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP)
                .putExtra("call_group", group).putExtra("call_private", privateCall);
        String fixture = fixtureCatalog(this, null);
        if (!fixture.isEmpty()) activity.putExtra("fixture_catalog", fixture);
        return PendingIntent.getActivity(this, id, activity, PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE);
    }
    @Override public void onDestroy() {
        CallAudio.stop();
        if(inCall)worker.execute(()->NativeCore.request("{\"action\":\"stop_audio_call\"}"));
        running = false;
        worker.execute(() -> { for (int id : announced.values()) notifications.cancel(id); announced.clear(); });
        worker.shutdown();
        stopForeground(STOP_FOREGROUND_REMOVE); super.onDestroy();
    }
    @Override public IBinder onBind(Intent intent) { return null; }
}
