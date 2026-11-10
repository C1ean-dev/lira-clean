package dev.lira.clean;

import android.content.Context;
import android.content.res.ColorStateList;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.ColorFilter;
import android.graphics.Paint;
import android.graphics.PixelFormat;
import android.graphics.Typeface;
import android.graphics.drawable.Drawable;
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
    enum Icon { BACK, HASH, ADD, SEND, PEOPLE, SHARE, SETTINGS, CALL, FULLSCREEN, EXIT_FULLSCREEN }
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
    GradientDrawable fill(Context context, int color, int radius) {
        GradientDrawable shape = new GradientDrawable();
        shape.setColor(color); shape.setCornerRadius(dp(context, radius)); return shape;
    }
    RippleDrawable touch(Context context, int color, int radius) {
        return new RippleDrawable(ColorStateList.valueOf((accent & 0xffffff) | 0x30000000),
                fill(context, color, radius), fill(context, Color.WHITE, radius));
    }
    Drawable icon(Icon icon, int color) {
        return new Drawable() {
            final Paint paint = new Paint(Paint.ANTI_ALIAS_FLAG);
            @Override public void draw(Canvas canvas) {
                canvas.save(); canvas.translate(getBounds().left, getBounds().top);
                canvas.scale(getBounds().width() / 24f, getBounds().height() / 24f);
                paint.setColor(color); paint.setStyle(Paint.Style.STROKE);
                paint.setStrokeWidth(1.8f); paint.setStrokeCap(Paint.Cap.ROUND);
                switch (icon) {
                    case BACK -> { line(canvas, 20, 12, 5, 12); line(canvas, 5, 12, 11, 6); line(canvas, 5, 12, 11, 18); }
                    case HASH -> { line(canvas, 10, 4, 6, 20); line(canvas, 18, 4, 14, 20); line(canvas, 4, 9, 21, 9); line(canvas, 3, 15, 20, 15); }
                    case ADD -> { line(canvas, 5, 12, 19, 12); line(canvas, 12, 5, 12, 19); }
                    case SEND -> { line(canvas, 4, 12, 20, 12); line(canvas, 20, 12, 14, 6); line(canvas, 20, 12, 14, 18); }
                    case PEOPLE -> {
                        canvas.drawCircle(9, 8, 3, paint); canvas.drawArc(3, 13, 15, 22, 180, 180, false, paint);
                        canvas.drawArc(13, 5, 19, 11, -80, 160, false, paint); canvas.drawArc(12, 13, 21, 22, 265, 95, false, paint);
                    }
                    case SHARE -> {
                        canvas.drawCircle(6, 12, 2.4f, paint); canvas.drawCircle(18, 5, 2.4f, paint);
                        canvas.drawCircle(18, 19, 2.4f, paint); line(canvas, 8.2f, 10.8f, 15.8f, 6.2f); line(canvas, 8.2f, 13.2f, 15.8f, 17.8f);
                    }
                    case SETTINGS -> {
                        line(canvas, 4, 7, 20, 7); line(canvas, 4, 17, 20, 17);
                        paint.setStyle(Paint.Style.FILL); canvas.drawCircle(9, 7, 2.7f, paint); canvas.drawCircle(15, 17, 2.7f, paint);
                    }
                    case CALL -> {
                        canvas.drawArc(4, 4, 20, 20, 180, 180, false, paint);
                        canvas.drawRoundRect(3, 11, 7, 19, 1.4f, 1.4f, paint);
                        canvas.drawRoundRect(17, 11, 21, 19, 1.4f, 1.4f, paint);
                    }
                    case FULLSCREEN -> {
                        line(canvas, 4, 9, 4, 4); line(canvas, 4, 4, 9, 4);
                        line(canvas, 15, 4, 20, 4); line(canvas, 20, 4, 20, 9);
                        line(canvas, 4, 15, 4, 20); line(canvas, 4, 20, 9, 20);
                        line(canvas, 15, 20, 20, 20); line(canvas, 20, 20, 20, 15);
                    }
                    case EXIT_FULLSCREEN -> {
                        line(canvas, 4, 9, 9, 9); line(canvas, 9, 9, 9, 4);
                        line(canvas, 15, 4, 15, 9); line(canvas, 15, 9, 20, 9);
                        line(canvas, 4, 15, 9, 15); line(canvas, 9, 15, 9, 20);
                        line(canvas, 15, 20, 15, 15); line(canvas, 15, 15, 20, 15);
                    }
                }
                canvas.restore();
            }
            private void line(Canvas canvas, float x, float y, float endX, float endY) { canvas.drawLine(x, y, endX, endY, paint); }
            @Override public void setAlpha(int alpha) {}
            @Override public void setColorFilter(ColorFilter filter) {}
            @Override public int getOpacity() { return PixelFormat.TRANSLUCENT; }
        };
    }
    void text(TextView view, boolean heading) { view.setTypeface(heading ? display : body); view.setTextColor(heading ? accent : ink); view.setIncludeFontPadding(false); }
    void button(Button view) {
        text(view, false); view.setTextSize(11); view.setAllCaps(false); view.setMinHeight(dp(view.getContext(), 48));
        view.setMinimumHeight(dp(view.getContext(), 48)); view.setMinWidth(0); view.setMinimumWidth(0);
        view.setPadding(dp(view.getContext(), 8),dp(view.getContext(), 5),dp(view.getContext(), 8),dp(view.getContext(), 5));
        view.setTextColor(accent);
        view.setBackground(new RippleDrawable(ColorStateList.valueOf(0x33d1b5ff),surface(view.getContext(), SURFACE),null));
    }
}
