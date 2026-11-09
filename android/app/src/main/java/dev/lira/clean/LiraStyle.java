package dev.lira.clean;

import android.content.Context;
import android.content.res.ColorStateList;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.graphics.drawable.RippleDrawable;
import android.widget.TextView;
import android.widget.Button;

/** Same palette, fonts and compact rounded controls as the desktop. */
final class LiraStyle {
    static final int GROUND = 0xff100c18, PANEL = 0xff151020, SURFACE = 0xff1e162b;
    static final int ONLINE = 0xffb9e99f, ERROR = 0xffffb0bd;
    final int ink, accent, muted, rule;
    final Typeface display, body;
    final int index;
    LiraStyle(Context context) {
        index = Math.max(0, Math.min(2, context.getSharedPreferences("appearance", 0).getInt("theme", 0)));
        int[][] palettes = {{0xfff3ecff,0xffd1b5ff,0xffc1b0d2,0xff826998},{0xfffff3df,0xfff5cc85,0xffd2bea0,0xffa18460},{0xffeef8e9,0xffb9e99f,0xffb4c8ad,0xff6b8862}};
        ink = palettes[index][0]; accent = palettes[index][1]; muted = palettes[index][2]; rule = palettes[index][3];
        display = Typeface.createFromAsset(context.getAssets(), "fonts/pixelify.ttf");
        body = Typeface.createFromAsset(context.getAssets(), "fonts/martian.ttf");
    }
    int dp(Context context, int value) { return Math.round(value * context.getResources().getDisplayMetrics().density); }
    GradientDrawable surface(Context context, int color) {
        GradientDrawable shape = new GradientDrawable(); shape.setColor(color);
        shape.setCornerRadius(dp(context, 8)); shape.setStroke(dp(context, 1), rule); return shape;
    }
    void text(TextView view, boolean heading) { view.setTypeface(heading ? display : body); view.setTextColor(heading ? accent : ink); view.setIncludeFontPadding(false); }
    void button(Button view) {
        text(view, false); view.setTextSize(11); view.setAllCaps(false); view.setMinHeight(dp(view.getContext(), 42));
        view.setMinimumHeight(dp(view.getContext(), 42)); view.setMinWidth(0); view.setMinimumWidth(0);
        view.setPadding(dp(view.getContext(), 8),dp(view.getContext(), 5),dp(view.getContext(), 8),dp(view.getContext(), 5));
        view.setTextColor(accent);
        view.setBackground(new RippleDrawable(ColorStateList.valueOf(0x33d1b5ff),surface(view.getContext(), SURFACE),null));
    }
}
