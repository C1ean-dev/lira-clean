package dev.lira.clean;

import android.app.Activity;
import android.app.AlertDialog;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.view.Gravity;
import android.view.View;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.TextView;
import java.util.LinkedHashMap;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.Executor;
import org.json.JSONArray;
import org.json.JSONObject;

/** Receives the native screen track. Decode happens on the activity's worker. */
final class LiveScreens {
    record Frame(Bitmap bitmap, String codec) {}

    private final Activity activity;
    private final LinearLayout root;
    private final TextView title, waiting, stats;
    private final ImageView image;
    private final Executor frames;
    private final AvcDecoder avc = new AvcDecoder();
    private String codec = "JPEG";
    private boolean expanded;
    private final FrameLayout video;
    private final Map<String, JSONObject> sources = new LinkedHashMap<>();
    private String selected;
    private int width, height;
    private long generation;

    LiveScreens(Activity activity, LiraStyle style, LinearLayout parent, Executor frames) {
        this.activity = activity;
        this.frames = frames;
        root = new LinearLayout(activity);
        root.setOrientation(LinearLayout.VERTICAL);
        root.setPadding(dp(12), dp(8), dp(12), dp(8));
        root.setBackgroundColor(LiraStyle.PANEL);
        parent.addView(root, new LinearLayout.LayoutParams(-1, -2));

        title = new TextView(activity);
        style.text(title, true);
        title.setTextSize(14);
        title.setPadding(0, 0, 0, dp(6));
        root.addView(title);
        title.setOnClickListener(view -> chooseScreen());

        video = new FrameLayout(activity);
        video.setBackground(style.fill(activity, LiraStyle.GROUND, 12));
        video.setClipToOutline(true);
        root.addView(video, new LinearLayout.LayoutParams(-1, dp(164)));
        image = new ImageView(activity);
        image.setScaleType(ImageView.ScaleType.FIT_CENTER);
        image.setTooltipText("Ampliar ou recolher transmissão");
        image.setOnClickListener(view -> {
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
        info.setBackground(style.fill(activity, LiraStyle.SURFACE, 20));
        info.setContentDescription("Estatísticas da transmissão");
        FrameLayout.LayoutParams button = new FrameLayout.LayoutParams(dp(48), dp(48), Gravity.TOP | Gravity.START);
        button.setMargins(dp(4), dp(4), 0, 0);
        video.addView(info, button);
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
    int detail() { return expanded ? 1 : 0; }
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
        selected = null;
        sources.clear();
        clearFrame();
        root.setVisibility(View.GONE);
    }

    private void select(String id) {
        if (!id.equals(selected)) clearFrame();
        selected = id;
        title.setText("Tela de " + sources.get(id).optString("name") + (sources.size() > 1 ? "  ▾" : ""));
        title.setClickable(sources.size() > 1);
        updateStats();
    }

    private void chooseScreen() {
        if (sources.size() < 2) return;
        String[] ids = sources.keySet().toArray(new String[0]);
        String[] names = new String[ids.length];
        for (int index = 0; index < ids.length; index++) names[index] = sources.get(ids[index]).optString("name");
        new AlertDialog.Builder(activity).setTitle("Telas compartilhadas").setItems(names, (dialog, index) -> {
            if (sources.containsKey(ids[index])) select(ids[index]);
        }).show();
    }

    private void clearFrame() {
        generation++;
        frames.execute(avc::close);
        codec = "JPEG";
        expanded = false;
        video.setLayoutParams(new LinearLayout.LayoutParams(-1, dp(164)));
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
        if (selected == null || requestedGeneration != generation) {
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
        if (peer == null || stats.getVisibility() != View.VISIBLE) return;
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
