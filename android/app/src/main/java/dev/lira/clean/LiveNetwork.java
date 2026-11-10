package dev.lira.clean;

import android.content.Context;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.atomic.AtomicBoolean;

/** Controls live stream upload forwarding based on active network transport. */
final class LiveNetwork {
    private static final AtomicBoolean MONITORING = new AtomicBoolean();
    private static final AtomicBoolean LAST_FORWARDING = new AtomicBoolean(true);

    private LiveNetwork() {}

    static boolean shouldForward(Context context) {
        ConnectivityManager connectivity = context.getSystemService(ConnectivityManager.class);
        if (connectivity == null) return true;
        return shouldForwardCapabilities(connectivity.getNetworkCapabilities(connectivity.getActiveNetwork()));
    }

    static boolean shouldForwardCapabilities(NetworkCapabilities caps) {
        if (caps == null) return true;
        return shouldForwardTransports(
                caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR),
                caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI),
                caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET));
    }

    static boolean shouldForwardTransports(boolean cellular, boolean wifi, boolean ethernet) {
        return !(cellular && !wifi && !ethernet);
    }

    static void monitor(Context context, ExecutorService executor) {
        Context app = context.getApplicationContext();
        boolean initial = shouldForward(app);
        LAST_FORWARDING.set(initial);
        if (!MONITORING.compareAndSet(false, true)) return;
        ConnectivityManager connectivity = app.getSystemService(ConnectivityManager.class);
        if (connectivity == null) return;
        try {
            connectivity.registerDefaultNetworkCallback(new ConnectivityManager.NetworkCallback() {
                @Override public void onAvailable(Network network) { sync(app, executor); }
                @Override public void onCapabilitiesChanged(Network network, NetworkCapabilities caps) {
                    apply(shouldForwardCapabilities(caps), executor);
                }
                @Override public void onLost(Network network) { sync(app, executor); }
            });
        } catch (RuntimeException ignored) {
            MONITORING.set(false);
        }
    }

    private static void sync(Context app, ExecutorService executor) {
        apply(shouldForward(app), executor);
    }

    private static void apply(boolean enabled, ExecutorService executor) {
        if (LAST_FORWARDING.getAndSet(enabled) == enabled) return;
        executor.execute(() -> {
            try {
                NativeCore.request("{\"action\":\"live_forwarding\",\"enabled\":" + enabled + "}");
            } catch (RuntimeException | LinkageError ignored) {}
        });
    }
}
