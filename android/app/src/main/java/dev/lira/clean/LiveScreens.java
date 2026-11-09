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
import org.json.JSONArray;
import org.json.JSONObject;

/** Receiver for the native JPEG screen track. Decode happens on the activity's worker. */
final class LiveScreens {
    private final Activity activity;
    private final LinearLayout root;
    private final TextView title, waiting, stats;
    private final ImageView image;
    private final Map<String, JSONObject> sources = new LinkedHashMap<>();
    private String selected;
    private int width, height;
    private long generation;

    LiveScreens(Activity activity, LiraStyle style, LinearLayout parent) {
        this.activity = activity;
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

        FrameLayout video = new FrameLayout(activity);
        video.setBackground(style.fill(activity, LiraStyle.GROUND, 12));
        video.setClipToOutline(true);
        root.addView(video, new LinearLayout.LayoutParams(-1, dp(164)));
        image = new ImageView(activity);
        image.setScaleType(ImageView.ScaleType.FIT_CENTER);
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
        width = height = 0;
        image.setImageDrawable(null);
        image.setContentDescription(null);
        waiting.setVisibility(View.VISIBLE);
        stats.setText("");
        stats.setVisibility(View.GONE);
    }

    void show(Bitmap bitmap, long requestedGeneration) {
        // A decode may finish after stopping, switching source or leaving this
        // view, including a stop/start from the same peer. Never revive it.
        if (selected == null || requestedGeneration != generation) {
            bitmap.recycle();
            return;
        }
        width = bitmap.getWidth();
        height = bitmap.getHeight();
        image.setImageBitmap(bitmap);
        image.setContentDescription("Imagem da tela compartilhada");
        waiting.setVisibility(View.GONE);
        updateStats();
    }

    private void updateStats() {
        JSONObject peer = sources.get(selected);
        if (peer == null || stats.getVisibility() != View.VISIBLE) return;
        String resolution = width == 0 ? "Aguardando imagem" : width + " × " + height;
        stats.setText(String.format(Locale.getDefault(), "JPEG · %s · %d FPS · %d kbps\n%s%s",
                resolution, peer.optInt("fps"), peer.optInt("kbps"),
                peer.optBoolean("reconnecting") ? "Reconectando à transmissão" :
                        peer.optBoolean("connected") ? "Chamada conectada" : "Reconectando à chamada",
                peer.optDouble("screen_level") > 0.02 ? " · Som da tela recebido" : ""));
    }

    static Bitmap decode(byte[] jpeg) {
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
