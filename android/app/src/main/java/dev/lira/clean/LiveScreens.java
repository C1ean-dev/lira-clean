package dev.lira.clean;

import android.app.Activity;
import android.app.AlertDialog;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.widget.Button;
import android.widget.FrameLayout;
import android.widget.ImageButton;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.TextView;
import java.util.LinkedHashMap;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.Executor;
import java.util.function.Consumer;
import org.json.JSONArray;
import org.json.JSONObject;

/** Receives the native screen track. Decode happens on the activity's worker. */
final class LiveScreens {
    record Frame(Bitmap bitmap, String codec) {}
    interface WatchToggle { void toggle(String peerId, boolean watching); }

    private final Activity activity;
    private final LiraStyle style;
    private final LinearLayout root;
    private final FrameLayout fullscreenLayer;
    private final TextView title, waiting, stats;
    private final ImageView image;
    private final ImageButton fullscreenButton;
    private final LinearLayout promptBox;
    private final Button stopWatching;
    private final Executor frames;
    private final WatchToggle onWatchToggle;
    private final Consumer<Boolean> onFullscreenChanged;
    private final AvcDecoder avc = new AvcDecoder();
    private String codec = "JPEG";
    private boolean expanded, fullscreen, watching;
    private final FrameLayout video;
    private final Map<String, JSONObject> sources = new LinkedHashMap<>();
    private String selected;
    private int width, height;
    private long generation;

    LiveScreens(
            Activity activity,
            LiraStyle style,
            LinearLayout parent,
            FrameLayout fullscreenLayer,
            Executor frames,
            WatchToggle onWatchToggle,
            Consumer<Boolean> onFullscreenChanged) {
        this.activity = activity;
        this.style = style;
        this.fullscreenLayer = fullscreenLayer;
        this.frames = frames;
        this.onWatchToggle = onWatchToggle;
        this.onFullscreenChanged = onFullscreenChanged;

        root = new LinearLayout(activity);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setPadding(dp(12), dp(8), dp(12), dp(8));
        root.setBackgroundColor(LiraStyle.PANEL);
        parent.addView(root, new LinearLayout.LayoutParams(-1, -2));

        LinearLayout headerRow = new LinearLayout(activity);
        headerRow.setOrientation(LinearLayout.HORIZONTAL);
        headerRow.setGravity(Gravity.CENTER_VERTICAL);
        headerRow.setPadding(0, 0, 0, dp(6));
        root.addView(headerRow, new LinearLayout.LayoutParams(-1, -2));

        title = new TextView(activity);
        style.text(title, true);
        title.setTextSize(14);
        headerRow.addView(title, new LinearLayout.LayoutParams(0, -2, 1));
        title.setOnClickListener(view -> chooseScreen());

        stopWatching = new Button(activity);
        style.button(stopWatching);
        stopWatching.setText("Parar de assistir");
        stopWatching.setContentDescription("Parar de assistir");
        stopWatching.setOnClickListener(view -> {
            if (selected != null) {
                exitFullscreen();
                onWatchToggle.toggle(selected, false);
            }
        });
        headerRow.addView(stopWatching, new LinearLayout.LayoutParams(-2, -2));

        promptBox = new LinearLayout(activity);
        promptBox.setOrientation(LinearLayout.VERTICAL);
        promptBox.setGravity(Gravity.CENTER_HORIZONTAL);
        promptBox.setPadding(dp(12), dp(10), dp(12), dp(10));
        promptBox.setBackground(style.fill(activity, LiraStyle.GROUND, 12));
        root.addView(promptBox, new LinearLayout.LayoutParams(-1, -2));

        TextView promptLabel = new TextView(activity);
        style.text(promptLabel, false);
        promptLabel.setText("Transmissão ao vivo disponível");
        promptLabel.setTextColor(style.muted);
        promptLabel.setTextSize(12);
        promptLabel.setGravity(Gravity.CENTER);
        promptLabel.setPadding(0, 0, 0, dp(6));
        promptBox.addView(promptLabel, new LinearLayout.LayoutParams(-1, -2));

        Button watchButton = new Button(activity);
        style.button(watchButton);
        watchButton.setText("Assistir à live");
        watchButton.setContentDescription("Assistir à live");
        watchButton.setOnClickListener(view -> {
            if (selected != null) onWatchToggle.toggle(selected, true);
        });
        promptBox.addView(watchButton, new LinearLayout.LayoutParams(-1, -2));

        video = new FrameLayout(activity);
        video.setBackground(style.fill(activity, LiraStyle.GROUND, 12));
        video.setClipToOutline(true);
        root.addView(video, new LinearLayout.LayoutParams(-1, dp(164)));
        image = new ImageView(activity);
        image.setScaleType(ImageView.ScaleType.FIT_CENTER);
        image.setTooltipText("Ampliar ou recolher transmissão");
        image.setOnClickListener(view -> {
            if (fullscreen) return;
            expanded = !expanded;
            video.setLayoutParams(new LinearLayout.LayoutParams(-1, dp(expanded ? 320 : 164)));
            updateStats();
        });
        video.addView(image, new FrameLayout.LayoutParams(-1, -1));
        waiting = new TextView(activity);
        style.text(waiting, false);
        waiting.setText("Aguardando imagem");
        waiting.setGravity(Gravity.CENTER);
        video.addView(waiting, new FrameLayout.LayoutParams(-1, -1));

        TextView info = new TextView(activity);
        style.text(info, true);
        info.setText("i");
        info.setTextSize(16);
        info.setGravity(Gravity.CENTER);
        info.setBackground(style.fill(activity, 0xd81e162b, 20));
        info.setContentDescription("Estatísticas da transmissão");
        FrameLayout.LayoutParams button = new FrameLayout.LayoutParams(dp(48), dp(48), Gravity.TOP | Gravity.START);
        button.setMargins(dp(4), dp(4), 0, 0);
        video.addView(info, button);

        fullscreenButton = new ImageButton(activity);
        fullscreenButton.setBackground(style.touch(activity, 0xd81e162b, 20));
        fullscreenButton.setPadding(dp(12), dp(12), dp(12), dp(12));
        FrameLayout.LayoutParams fullParams = new FrameLayout.LayoutParams(dp(48), dp(48), Gravity.TOP | Gravity.END);
        fullParams.setMargins(0, dp(4), dp(4), 0);
        video.addView(fullscreenButton, fullParams);
        updateFullscreenButton();
        fullscreenButton.setOnClickListener(view -> {
            if (fullscreen) exitFullscreen();
            else enterFullscreen();
        });

        stats = new TextView(activity);
        style.text(stats, false);
        stats.setTextSize(12);
        stats.setPadding(0, dp(6), 0, 0);
        root.addView(stats);
        info.setOnClickListener(view -> {
            stats.setVisibility(stats.getVisibility() == View.VISIBLE ? View.GONE : View.VISIBLE);
            updateStats();
        });
        reset();
    }

    String selected() { return selected; }
    boolean isWatching() { return selected != null && watching; }
    boolean isFullscreen() { return fullscreen; }
    int detail() { return (expanded || fullscreen) ? 1 : 0; }
    long generation() { return generation; }

    void render(JSONArray peers) {
        sources.clear();
        for (int index = 0; peers != null && index < peers.length(); index++) {
            JSONObject peer = peers.optJSONObject(index);
            if (peer != null && peer.optBoolean("sharing")) sources.put(peer.optString("id"), peer);
        }
        if (sources.isEmpty()) { reset(); return; }
        select(sources.containsKey(selected) ? selected : sources.keySet().iterator().next());
        root.setVisibility(View.VISIBLE);
    }

    void reset() {
        exitFullscreen();
        selected = null;
        watching = false;
        sources.clear();
        clearFrame();
        root.setVisibility(View.GONE);
    }

    void enterFullscreen() {
        if (fullscreen || !isWatching()) return;
        fullscreen = true;
        detachFromParent(video);
        detachFromParent(stats);
        fullscreenLayer.addView(video, new FrameLayout.LayoutParams(-1, -1));
        stats.setBackground(style.fill(activity, 0xd8100c18, 10));
        stats.setPadding(dp(12), dp(8), dp(12), dp(8));
        FrameLayout.LayoutParams statsParams = new FrameLayout.LayoutParams(-2, -2, Gravity.BOTTOM | Gravity.START);
        statsParams.setMargins(dp(12), dp(12), dp(12), dp(12));
        fullscreenLayer.addView(stats, statsParams);
        fullscreenLayer.setVisibility(View.VISIBLE);
        updateFullscreenButton();
        updateStats();
        onFullscreenChanged.accept(true);
    }

    void exitFullscreen() {
        if (!fullscreen) return;
        fullscreen = false;
        detachFromParent(video);
        detachFromParent(stats);
        root.addView(video, root.indexOfChild(promptBox) + 1, new LinearLayout.LayoutParams(-1, dp(expanded ? 320 : 164)));
        stats.setBackground(null);
        stats.setPadding(0, dp(6), 0, 0);
        root.addView(stats, new LinearLayout.LayoutParams(-1, -2));
        fullscreenLayer.setVisibility(View.GONE);
        updateFullscreenButton();
        updateStats();
        onFullscreenChanged.accept(false);
    }

    private void updateFullscreenButton() {
        fullscreenButton.setImageDrawable(style.icon(fullscreen ? LiraStyle.Icon.EXIT_FULLSCREEN : LiraStyle.Icon.FULLSCREEN, style.accent));
        String label = fullscreen ? "Sair da tela cheia" : "Tela cheia";
        fullscreenButton.setContentDescription(label);
        fullscreenButton.setTooltipText(label);
    }

    private static void detachFromParent(View view) {
        if (view.getParent() instanceof ViewGroup parent) parent.removeView(view);
    }

    private void select(String id) {
        if (!id.equals(selected)) clearFrame();
        selected = id;
        JSONObject peer = sources.get(id);
        boolean nowWatching = peer != null && peer.optBoolean("watching");
        if (watching && !nowWatching) clearFrame();
        watching = nowWatching;
        title.setText("Tela de " + peer.optString("name") + (sources.size() > 1 ? "  ▾" : ""));
        title.setClickable(sources.size() > 1);
        promptBox.setVisibility(watching ? View.GONE : View.VISIBLE);
        video.setVisibility(watching ? View.VISIBLE : View.GONE);
        stopWatching.setVisibility(watching ? View.VISIBLE : View.GONE);
        if (!watching) {
            exitFullscreen();
            stats.setVisibility(View.GONE);
        }
        updateStats();
    }

    private void chooseScreen() {
        if (sources.size() < 2) return;
        String[] ids = sources.keySet().toArray(new String[0]);
        String[] names = new String[ids.length];
        for (int index = 0; index < ids.length; index++) names[index] = sources.get(ids[index]).optString("name");
        new AlertDialog.Builder(activity).setTitle("Telas compartilhadas").setItems(names, (dialog, index) -> {
            if (!sources.containsKey(ids[index]) || ids[index].equals(selected)) return;
            if (selected != null && watching) onWatchToggle.toggle(selected, false);
            exitFullscreen();
            select(ids[index]);
        }).show();
    }

    private void clearFrame() {
        exitFullscreen();
        generation++;
        frames.execute(avc::close);
        codec = "JPEG";
        expanded = false;
        if (!fullscreen) video.setLayoutParams(new LinearLayout.LayoutParams(-1, dp(164)));
        width = height = 0;
        image.setImageDrawable(null);
        image.setContentDescription(null);
        waiting.setVisibility(View.VISIBLE);
        stats.setText("");
        stats.setVisibility(View.GONE);
    }

    void show(Frame frame, long requestedGeneration) {
        Bitmap bitmap = frame.bitmap();
        // A decode may finish after stopping, switching source or leaving this
        // view, including a stop/start from the same peer. Never revive it.
        if (selected == null || !watching || requestedGeneration != generation) {
            bitmap.recycle();
            return;
        }
        width = bitmap.getWidth();
        height = bitmap.getHeight();
        codec = frame.codec();
        image.setImageBitmap(bitmap);
        image.setContentDescription("Imagem da tela compartilhada");
        waiting.setVisibility(View.GONE);
        updateStats();
    }

    private void updateStats() {
        JSONObject peer = sources.get(selected);
        if (peer == null || !watching || stats.getVisibility() != View.VISIBLE) return;
        String resolution = width == 0 ? "Aguardando imagem" : width + " × " + height;
        stats.setText(String.format(Locale.getDefault(), "%s · %s · %d FPS · %d kbps\n%s%s%s%s\n%s",
                codec, resolution, peer.optInt("fps"), peer.optInt("kbps"),
                peer.optBoolean("reconnecting") ? "Reconectando à transmissão" :
                        peer.optBoolean("connected") ? "Chamada conectada" : "Reconectando à chamada",
                peer.optDouble("screen_level") > 0.02 ? " · Som da tela recebido" : "",
                width > 0 && peer.optBoolean("common_clock") ? "\nRelógio comum de áudio e vídeo" : "",
                peer.optBoolean("waiting_keyframe") ? "\nAguardando quadro-chave" : "",
                (peer.optBoolean("data_channel") ? "DataChannel · sem retransmissão" : "Stream de compatibilidade")
                    + ("VP9 SVC".equals(codec) ? (peer.optBoolean("enhancement") ? "\nCamadas temporais: base + adicional" : "\nCamadas temporais: base") : "")));
    }

    /** Tela recebida da sala do Lira: um único transmissor. */
    void renderCompat(JSONObject peer) {
        sources.clear();
        if (peer == null) { reset(); return; }
        sources.put(peer.optString("id"), peer);
        select(peer.optString("id"));
        root.setVisibility(View.VISIBLE);
    }

    Frame decodeCompat(byte[] bytes) {
        Bitmap bitmap = avc.decodeCompat(bytes);
        return bitmap == null ? null : new Frame(bitmap, "H.264");
    }

    Frame decode(byte[] bytes, String source) {
        if (AvcDecoder.isAvc(bytes) || AvcDecoder.isSvc(bytes)) {
            Bitmap bitmap = avc.decode(bytes);
            if (avc.needsKeyframe()) NativeCore.keyframe(source);
            return bitmap == null ? null : new Frame(bitmap, AvcDecoder.isSvc(bytes) ? "VP9 SVC" : "H.264 High");
        }
        if (bytes == null) return null;
        avc.close();
        Bitmap bitmap = decodeJpeg(bytes);
        return bitmap == null ? null : new Frame(bitmap, "JPEG");
    }

    private static Bitmap decodeJpeg(byte[] jpeg) {
        if (jpeg == null || jpeg.length == 0 || jpeg.length > 640 * 480 * 3) return null;
        BitmapFactory.Options options = new BitmapFactory.Options();
        options.inJustDecodeBounds = true;
        BitmapFactory.decodeByteArray(jpeg, 0, jpeg.length, options);
        if (!"image/jpeg".equals(options.outMimeType) || options.outWidth < 1 || options.outWidth > 640
                || options.outHeight < 1 || options.outHeight > 480) return null;
        options.inJustDecodeBounds = false;
        return BitmapFactory.decodeByteArray(jpeg, 0, jpeg.length, options);
    }

    private int dp(int value) { return Math.round(value * activity.getResources().getDisplayMetrics().density); }
}
