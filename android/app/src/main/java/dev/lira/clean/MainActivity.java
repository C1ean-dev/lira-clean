package dev.lira.clean;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.graphics.Color;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.provider.Settings;
import android.text.InputFilter;
import android.text.TextUtils;
import android.view.Gravity;
import android.view.View;
import android.view.WindowInsets;
import android.view.inputmethod.InputMethodManager;
import android.widget.*;
import org.json.*;
import java.io.File;
import java.util.HashMap;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.function.Consumer;

/** Platform UI only: validation, crypto, persistence and P2P are implemented in Rust. */
public final class MainActivity extends Activity {
    private static final int BROWSER = 0, SETTINGS = 1, FIRST_NAME = 2, CHAT = 3, COMPAT = 4, REQUEST_UNKNOWN_SOURCES = 401;
    static volatile boolean visible;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final ExecutorService network = Executors.newSingleThreadExecutor();
    private final ExecutorService frames = Executors.newSingleThreadExecutor();
    private LinearLayout page;
    private TextView status, groupTitle, profileName, profileAvatar, channelTitle, groupSubtitle;
    private LinearLayout groupTiles, channelRows, history;
    private ScrollView groupScroll, messageScroll;
    private EditText draft;
    private ImageButton sendButton;
    private String group, channel, localName = "", renderedMessages, renderedGroups, renderedChannels;
    private JSONArray groups = new JSONArray();
    private JSONObject snapshot;
    private final Map<String, String> drafts = new HashMap<>();
    private boolean active, ready, polling, starting, profileChecked, needsName;
    private int screen;
    private long navigation;
    private Object backCallback;
    private JSONObject catalogConfig;
    private LinearLayout sourceList;
    private TextView catalogSummary;
    private LiraStyle style;
    private TextView callStatus;
    private ImageButton joinCall;
    private Button micButton, muteButton, leaveCall;
    private JSONObject callState;
    private JSONObject compatSnapshot;
    private String renderedCompatMessages, compatDraft = "";
    private TextView compatRoster, compatMedia;
    private Button compatMicButton, compatVoiceArea;
    private boolean pendingCompatMic, leavingCompat;
    private LiveScreens liveScreens;
    private boolean loadingFrame;
    private final Runnable pollFrame = this::refreshFrame;
    private String pendingCall;
    private JSONObject updateStatus;
    private LinearLayout browserUpdateStrip;
    private Button browserUpdateButton, settingsUpdateButton;
    private TextView settingsUpdateSummary;
    private AlertDialog updateDialog;
    private TextView updateDialogVersions, updateDialogProgressText, updateDialogReadyText, updateDialogReadyHint, updateDialogTestText, updateDialogError;
    private ProgressBar updateDialogProgressBar;
    private Button updateDialogInstallButton, updateDialogRetryButton;
    private boolean pendingInstallAfterPermission;
    private String localInstallError = "";
    private final Runnable pollUpdate = new Runnable() {
        @Override public void run() {
            if (!active || !ready || updateDialog == null || !updateDialog.isShowing()) return;
            refreshUpdateStatus();
            main.postDelayed(this, 250);
        }
    };
    private final Runnable poll = new Runnable() {
        @Override public void run() {
            if (!active || !ready || !profileChecked || polling) return;
            polling = true;
            final int targetScreen = screen;
            final long requestedNavigation = navigation;
            JSONObject request = targetScreen == COMPAT
                    ? object("action", "compat_snapshot")
                    : object("action", targetScreen == SETTINGS ? "catalogs" : "snapshot", "group", group, "channel", channel);
            Consumer<JSONObject> success = data -> {
                polling = false;
                if (requestedNavigation != navigation) {
                    refresh();
                    return;
                }
                if (targetScreen == SETTINGS) updateCatalogSummary(data);
                else if (targetScreen == COMPAT) renderCompat(data);
                else { renderSnapshot(data); refreshCall(); }
                if ((targetScreen != CHAT && targetScreen != COMPAT) || (updateDialog != null && updateDialog.isShowing())) refreshUpdateStatus();
                if (active && requestedNavigation == navigation) main.postDelayed(this, 900);
            };
            if (targetScreen == COMPAT) {
                // Poll failures update the room status instead of toasting every cycle.
                callWithError(request, success, error -> {
                    polling = false;
                    if (requestedNavigation == navigation && screen == COMPAT && status != null) {
                        status.setText(error);
                        status.setTextColor(LiraStyle.ERROR);
                    }
                    if (active && requestedNavigation == navigation) main.postDelayed(this, 2000);
                });
            } else {
                call(request, success, () -> { polling = false; if (targetScreen != CHAT || (updateDialog != null && updateDialog.isShowing())) refreshUpdateStatus(); if (active) main.postDelayed(this, 2000); });
            }
        }
    };

    @Override public void onCreate(Bundle saved) {
        super.onCreate(saved);
        style = new LiraStyle(this);
        if (saved != null) {
            group = saved.getString("group"); channel = saved.getString("channel");
            pendingInstallAfterPermission = saved.getBoolean("pending_install");
            if (saved.getBoolean("chat")) drafts.put(draftKey(), saved.getString("draft", ""));
            if (saved.getBoolean("compat")) compatDraft = saved.getString("compat_draft", "");
        }
        if (saved != null && saved.getBoolean("compat")) showCompat(null);
        else if ((saved == null && openCall(getIntent())) || (saved != null && saved.getBoolean("chat"))) showChat();
        else showBrowser();
    }

    private void startNetwork() {
        if (starting) return;
        starting = true; ready = false; profileChecked = false;
        final String fixture = BackgroundCallsService.fixtureCatalog(this, getIntent());
        network.execute(() -> {
            try {
                JSONObject result = new JSONObject(NativeCore.start(getApplicationContext(),
                        new File(getFilesDir(), "profile").getAbsolutePath(), fixture == null ? "" : fixture,
                        AvcDecoder.supported() ? 1 : 0, LiveNetwork.shouldForward(this) ? 1 : 0));
                main.post(() -> {
                    if (isDestroyed()) return;
                    starting = false;
                    ready = result.optBoolean("ok");
                    if (ready) {
                        LiveNetwork.monitor(this, network);
                        if (screen == BROWSER || screen == CHAT) status.setText("Rede iniciada");
                        if (active) {
                            try { BackgroundCallsService.begin(this, fixture); }
                            catch (RuntimeException unavailable) { notice("Não foi possível manter a conexão em segundo plano."); }
                            if (android.os.Build.VERSION.SDK_INT >= 33 && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) != android.content.pm.PackageManager.PERMISSION_GRANTED
                                    && !BackgroundCallsService.preferences(this).getBoolean("permission_requested", false)) {
                                BackgroundCallsService.preferences(this).edit().putBoolean("permission_requested", true).apply();
                                requestPermissions(new String[]{android.Manifest.permission.POST_NOTIFICATIONS}, 2);
                            }
                        }
                        configureUpdates(getIntent());
                        checkFirstName();
                    }
                    else {
                        android.util.Log.e("LiraAndroid", result.optString("diagnostic", result.optString("error")));
                        showStartFailure(result.optString("error", "Não foi possível iniciar a rede."));
                    }
                });
            } catch (Exception | LinkageError error) {
                android.util.Log.e("LiraAndroid", "Falha ao iniciar a ponte Rust", error);
                main.post(() -> { starting = false; showStartFailure("Não foi possível iniciar o aplicativo. Confira a instalação e a conexão."); });
            }
        });
    }

    private void showStartFailure(String message) {
        if (isDestroyed()) return;
        status.setText(message);
        Button retry = new Button(this); retry.setText("Tentar novamente"); page.addView(retry);
        style.button(retry);
        retry.setOnClickListener(view -> { finish(); startActivity(new Intent(this, MainActivity.class)); });
    }

    @Override protected void onStart() { super.onStart(); active = true; visible = true; startNetwork(); }
    @Override protected void onStop() {
        active = false; visible = false; main.removeCallbacks(poll);
        main.removeCallbacks(pollUpdate);
        main.removeCallbacks(pollFrame);
        if (liveScreens != null) liveScreens.reset();
        if (!BackgroundCallsService.enabled(this) && !CallAudio.isRunning()) { ready = false; network.execute(NativeCore::stop); }
        super.onStop();
    }
    @Override protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent); setIntent(intent);
        rememberDraft();
        if (ready) configureUpdates(intent);
        if (openCall(intent)) showChat();
    }
    @Override protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQUEST_UNKNOWN_SOURCES) resumePendingInstall();
    }
    private boolean openCall(Intent intent) {
        String selected = intent.getStringExtra("call_group");
        if (selected == null || selected.isEmpty()) return false;
        group = selected; channel = "geral"; return true;
    }
    @Override protected void onDestroy() {
        main.removeCallbacks(pollUpdate);
        if (updateDialog != null && updateDialog.isShowing()) updateDialog.dismiss();
        frames.shutdown(); network.shutdown(); super.onDestroy();
    }
    @Override protected void onSaveInstanceState(Bundle out) {
        out.putString("group", group);
        out.putString("channel", channel);
        out.putBoolean("pending_install", pendingInstallAfterPermission);
        out.putBoolean("chat", screen == CHAT);
        if (screen == CHAT) out.putString("draft", draft.getText().toString());
        out.putBoolean("compat", screen == COMPAT);
        if (screen == COMPAT && draft != null) out.putString("compat_draft", draft.getText().toString());
        super.onSaveInstanceState(out);
    }

    private void refresh() { main.removeCallbacks(poll); if (active && ready && !polling) main.post(poll); }
    private void setScreen(int next) {
        main.removeCallbacks(pollFrame);
        if (liveScreens != null) liveScreens.reset();
        liveScreens = null;
        screen = next;
        navigation++;
        if (android.os.Build.VERSION.SDK_INT >= 33) {
            if (backCallback != null) {
                getOnBackInvokedDispatcher().unregisterOnBackInvokedCallback((android.window.OnBackInvokedCallback)backCallback);
                backCallback = null;
            }
            if (next == CHAT || next == SETTINGS || next == COMPAT) {
                android.window.OnBackInvokedCallback callback = this::handleBack;
                getOnBackInvokedDispatcher().registerOnBackInvokedCallback(android.window.OnBackInvokedDispatcher.PRIORITY_DEFAULT, callback);
                backCallback = callback;
            }
        }
        setFullscreenInsets(false);
    }
    private void handleBack() {
        if (screen == CHAT && liveScreens != null && liveScreens.isFullscreen()) {
            liveScreens.exitFullscreen();
            return;
        }
        if (screen == COMPAT) leaveCompat();
        else if (screen == CHAT || screen == SETTINGS) showBrowser();
    }
    @Override public void onBackPressed() {
        if (screen == CHAT && liveScreens != null && liveScreens.isFullscreen()) {
            liveScreens.exitFullscreen();
        } else if (screen == COMPAT) leaveCompat();
        else if (screen == CHAT || screen == SETTINGS) showBrowser();
        else super.onBackPressed();
    }
    private int dp(int value) { return Math.round(value * getResources().getDisplayMetrics().density); }
    private TextView text(LinearLayout parent, String value, int size) {
        TextView view = new TextView(this); view.setText(value); view.setTextSize(size);
        style.text(view, size >= 18); view.setPadding(0, dp(5), 0, dp(5));
        parent.addView(view); return view;
    }
    private Button button(LinearLayout parent, String label, Runnable action) {
        Button view = new Button(this); view.setText(label); view.setAllCaps(false);
        style.button(view); view.setContentDescription(label);
        view.setOnClickListener(ignored -> { if (ready && (profileChecked || screen == FIRST_NAME)) action.run(); });
        LinearLayout.LayoutParams params = parent.getOrientation() == LinearLayout.HORIZONTAL ? new LinearLayout.LayoutParams(0,-2,1) : new LinearLayout.LayoutParams(-1,-2);
        params.setMargins(dp(2),dp(3),dp(2),dp(3)); parent.addView(view,params); return view;
    }
    private EditText input(LinearLayout parent, String label, int max, boolean multiline) {
        text(parent, label, 14);
        EditText editor = new EditText(this); editor.setContentDescription(label); editor.setHint(label);
        style.text(editor, false); editor.setTextSize(13); editor.setHintTextColor(style.muted);
        editor.setBackground(style.surface(this,LiraStyle.GROUND)); editor.setPadding(dp(10),dp(8),dp(10),dp(8));
        editor.setSingleLine(!multiline); editor.setFilters(new InputFilter[]{new InputFilter.LengthFilter(max)});
        parent.addView(editor, new LinearLayout.LayoutParams(-1, -2)); return editor;
    }
    private LinearLayout shell(String title, int horizontal, int vertical, int color) {
        setTitle(audioFixture() ? title + " [--muted]" : title);
        LinearLayout shell = new LinearLayout(this); shell.setOrientation(LinearLayout.VERTICAL);
        shell.setPadding(dp(horizontal), dp(vertical), dp(horizontal), dp(vertical)); shell.setBackgroundColor(color);
        shell.setOnApplyWindowInsetsListener((view, insets) -> {
            if (android.os.Build.VERSION.SDK_INT >= 30) {
                android.graphics.Insets edges = insets.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout() | WindowInsets.Type.ime());
                view.setPadding(dp(horizontal) + edges.left, dp(vertical) + edges.top, dp(horizontal) + edges.right, dp(vertical) + edges.bottom);
            } else {
                view.setPadding(dp(horizontal) + insets.getSystemWindowInsetLeft(), dp(vertical) + insets.getSystemWindowInsetTop(),
                        dp(horizontal) + insets.getSystemWindowInsetRight(), dp(vertical) + insets.getSystemWindowInsetBottom());
            }
            return insets;
        });
        return shell;
    }
    private void layout(String title, boolean scroll) {
        LinearLayout shell = shell(title, 16, 10, LiraStyle.PANEL);
        LinearLayout brand = new LinearLayout(this); brand.setOrientation(LinearLayout.HORIZONTAL); brand.setGravity(android.view.Gravity.CENTER_VERTICAL); shell.addView(brand);
        ImageView logo = new ImageView(this); logo.setImageResource(R.drawable.lira_icon); logo.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO); brand.addView(logo,new LinearLayout.LayoutParams(dp(36),dp(36)));
        TextView heading = text(brand, title, 28); heading.setPadding(dp(10),dp(4),0,dp(8));
        heading.setContentDescription(title);
        page = new LinearLayout(this); page.setOrientation(LinearLayout.VERTICAL);
        if (scroll) { ScrollView scroller = new ScrollView(this); scroller.setFillViewport(true); scroller.addView(page); shell.addView(scroller, new LinearLayout.LayoutParams(-1, 0, 1)); }
        else shell.addView(page, new LinearLayout.LayoutParams(-1, 0, 1));
        setContentView(shell);
    }

    private LinearLayout column() {
        LinearLayout column = new LinearLayout(this); column.setOrientation(LinearLayout.VERTICAL);
        return column;
    }
    private LinearLayout row() {
        LinearLayout row = new LinearLayout(this); row.setGravity(Gravity.CENTER_VERTICAL);
        return row;
    }
    private TextView label(String value, int size, boolean heading, int color) {
        TextView label = new TextView(this); style.text(label, heading);
        label.setText(value); label.setTextSize(size); label.setTextColor(color);
        return label;
    }
    private void markHeading(TextView view) {
        if (android.os.Build.VERSION.SDK_INT >= 28) view.setAccessibilityHeading(true);
    }
    private void divider(LinearLayout parent) {
        View line = new View(this); line.setBackgroundColor((style.rule & 0xffffff) | 0x40000000);
        parent.addView(line, new LinearLayout.LayoutParams(-1, dp(1)));
    }
    private ImageButton iconButton(LinearLayout parent, LiraStyle.Icon icon, String description, Runnable action) {
        ImageButton button = new ImageButton(this);
        button.setImageDrawable(style.icon(icon, style.accent)); button.setContentDescription(description);
        button.setPadding(dp(12), dp(12), dp(12), dp(12));
        button.setBackground(style.touch(this, Color.TRANSPARENT, 12));
        button.setOnClickListener(view -> action.run());
        parent.addView(button, new LinearLayout.LayoutParams(dp(48), dp(48)));
        return button;
    }
    private ImageView mark(int size) {
        ImageView mark = new ImageView(this); mark.setImageResource(R.drawable.lira_icon);
        mark.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
        mark.setLayoutParams(new LinearLayout.LayoutParams(dp(size), dp(size)));
        return mark;
    }
    private String initials(String name, int limit) {
        StringBuilder result = new StringBuilder();
        for (String word : name.trim().split("\\s+")) {
            if (!word.isEmpty()) result.appendCodePoint(word.codePointAt(0));
            if (result.codePointCount(0, result.length()) == limit) break;
        }
        return result.length() == 0 ? "L" : result.toString().toUpperCase(java.util.Locale.ROOT);
    }
    private TextView avatar(String name, int size) {
        TextView avatar = label(initials(name, 2), 13, false, style.accent);
        avatar.setGravity(Gravity.CENTER); avatar.setBackground(style.fill(this, LiraStyle.SURFACE, size / 2));
        avatar.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
        avatar.setLayoutParams(new LinearLayout.LayoutParams(dp(size), dp(size)));
        return avatar;
    }
    private String groupName() {
        for (int index = 0; index < groups.length(); index++) {
            JSONObject item = groups.optJSONObject(index);
            if (item.optString("code").equals(group)) return item.optString("name");
        }
        return "Seus grupos";
    }
    private boolean hasCurrentSnapshot() {
        return snapshot != null && Objects.equals(group, snapshot.optString("room"));
    }
    private String draftKey() { return group + "\n" + channel; }
    private void rememberDraft() {
        if (screen != CHAT || draft == null) return;
        String value = draft.getText().toString();
        if (value.isEmpty()) drafts.remove(draftKey());
        else drafts.put(draftKey(), value);
    }

    private void showBrowser() {
        if (needsName) { showFirstName(); return; }
        rememberDraft(); setScreen(BROWSER);
        renderedGroups = null; renderedChannels = null;
        LinearLayout shell = shell("Lira Clean", 0, 0, LiraStyle.GROUND);
        LinearLayout browser = row(); browser.setGravity(Gravity.TOP);
        shell.addView(browser, new LinearLayout.LayoutParams(-1, 0, 1));

        groupScroll = new ScrollView(this);
        groupScroll.setBackgroundColor(LiraStyle.GROUND);
        groupScroll.setFillViewport(true);
        groupScroll.setVerticalScrollBarEnabled(false);
        browser.addView(groupScroll, new LinearLayout.LayoutParams(dp(70), -1));
        LinearLayout rail = column(); rail.setGravity(Gravity.CENTER_HORIZONTAL);
        rail.setPadding(dp(7), dp(9), dp(7), dp(12)); groupScroll.addView(rail);
        rail.addView(mark(44));
        View space = new View(this); rail.addView(space, new LinearLayout.LayoutParams(1, dp(9)));
        divider(rail);
        groupTiles = column(); groupTiles.setGravity(Gravity.CENTER_HORIZONTAL);
        rail.addView(groupTiles, new LinearLayout.LayoutParams(-1, -2));
        iconButton(rail, LiraStyle.Icon.ADD, "Criar grupo", this::createGroup);

        ScrollView rooms = new ScrollView(this); rooms.setFillViewport(true);
        rooms.setBackgroundColor(LiraStyle.PANEL); rooms.setClipToPadding(false);
        browser.addView(rooms, new LinearLayout.LayoutParams(0, -1, 1));
        page = column(); page.setPadding(dp(15), dp(14), dp(15), dp(20)); rooms.addView(page);
        FrameLayout banner = new FrameLayout(this);
        banner.setBackground(style.fill(this, LiraStyle.SURFACE, 14));
        page.addView(banner, new LinearLayout.LayoutParams(-1, -2));
        ImageView ornament = mark(76); ornament.setAlpha(0.19f);
        FrameLayout.LayoutParams ornamentLayout = new FrameLayout.LayoutParams(dp(76), dp(76), Gravity.END | Gravity.CENTER_VERTICAL);
        ornamentLayout.setMarginEnd(dp(8)); banner.addView(ornament, ornamentLayout);
        LinearLayout heading = column(); heading.setPadding(dp(14), dp(16), dp(14), dp(16));
        banner.addView(heading, new FrameLayout.LayoutParams(-1, -2));
        groupTitle = text(heading, groupName(), 24); markHeading(groupTitle);
        status = label("", 11, false, style.muted);
        heading.addView(status, new LinearLayout.LayoutParams(-1, -2));

        LinearLayout actions = row();
        LinearLayout.LayoutParams actionsLayout = new LinearLayout.LayoutParams(-1, -2);
        actionsLayout.topMargin = dp(8); actionsLayout.bottomMargin = dp(12);
        page.addView(actions, actionsLayout);
        button(actions, "Entrar com convite", this::joinGroup);
        iconButton(actions, LiraStyle.Icon.PEOPLE, "Participantes", this::showParticipants);
        iconButton(actions, LiraStyle.Icon.SHARE, "Compartilhar convite", this::shareInvite);
        divider(page);

        LinearLayout title = row(); page.addView(title, new LinearLayout.LayoutParams(-1, -2));
        TextView roomsLabel = label("Salas de texto", 14, false, style.ink);
        markHeading(roomsLabel);
        title.addView(roomsLabel, new LinearLayout.LayoutParams(0, -2, 1));
        iconButton(title, LiraStyle.Icon.ADD, "Criar sala", this::createChannel);
        channelRows = column(); page.addView(channelRows, new LinearLayout.LayoutParams(-1, -2));

        browserUpdateStrip = row(); browserUpdateStrip.setPadding(dp(14), dp(6), dp(14), dp(6));
        browserUpdateStrip.setVisibility(View.GONE);
        browserUpdateButton = button(browserUpdateStrip, "", this::openUpdateDialog);
        shell.addView(browserUpdateStrip, new LinearLayout.LayoutParams(-1, -2));

        divider(shell);
        LinearLayout footer = row(); footer.setPadding(dp(14), dp(6), dp(8), dp(6));
        profileAvatar = avatar(localName, 38); footer.addView(profileAvatar);
        profileName = label(localName.isEmpty() ? "Seu perfil" : localName, 14, false, style.ink);
        profileName.setMaxLines(1); profileName.setEllipsize(TextUtils.TruncateAt.END);
        LinearLayout.LayoutParams profileLayout = new LinearLayout.LayoutParams(0, -2, 1);
        profileLayout.setMarginStart(dp(12)); footer.addView(profileName, profileLayout);
        iconButton(footer, LiraStyle.Icon.SETTINGS, "Configurações", () -> { if (profileChecked) showSettings(); });
        shell.addView(footer, new LinearLayout.LayoutParams(-1, -2));
        setContentView(shell);
        renderGroups(); renderChannels();
        renderUpdateControls();
        refresh();
    }

    private void renderGroups() {
        String key = groups + "\n" + group;
        if (key.equals(renderedGroups)) return;
        renderedGroups = key;
        int offset = groupScroll.getScrollY();
        groupTiles.removeAllViews();
        for (int index = 0; index < groups.length(); index++) {
            JSONObject item = groups.optJSONObject(index);
            String code = item.optString("code"), name = item.optString("name");
            boolean selected = code.equals(group);
            Button tile = new Button(this); style.button(tile);
            tile.setText(initials(name, 2)); tile.setTextSize(14);
            tile.setContentDescription("Grupo " + name); tile.setSelected(selected);
            tile.setTextColor(selected ? LiraStyle.GROUND : style.accent);
            tile.setBackground(style.touch(this, selected ? style.accent : LiraStyle.SURFACE, selected ? 14 : 24));
            LinearLayout.LayoutParams dimensions = new LinearLayout.LayoutParams(dp(48), dp(48));
            dimensions.topMargin = dp(9); groupTiles.addView(tile, dimensions);
            tile.setOnClickListener(view -> selectGroup(code));
        }
        ScrollView scroll = groupScroll;
        scroll.post(() -> scroll.scrollTo(0, offset));
    }
    private void selectGroup(String code) {
        if (Objects.equals(group, code)) return;
        group = code; channel = null; navigation++;
        renderGroups(); renderChannels(); refresh();
    }
    private void renderChannels() {
        groupTitle.setText(groupName());
        profileName.setText(localName.isEmpty() ? "Seu perfil" : localName);
        profileAvatar.setText(initials(localName, 2));
        boolean loaded = hasCurrentSnapshot();
        status.setText(loaded ? connectionLabel() : ready ? "Carregando salas…" : "Iniciando a rede…");
        JSONArray channels = loaded ? snapshot.optJSONArray("channels") : null;
        String key = channels + "\n" + group + "\n" + channel;
        if (key.equals(renderedChannels)) return;
        renderedChannels = key;
        channelRows.removeAllViews();
        for (int index = 0; channels != null && index < channels.length(); index++) {
            String room = channels.optString(index);
            LinearLayout entry = row(); entry.setPadding(dp(11), dp(5), dp(10), dp(5));
            entry.setMinimumHeight(dp(48));
            entry.setBackground(style.touch(this, room.equals(channel) ? LiraStyle.SURFACE : Color.TRANSPARENT, 9));
            entry.setSelected(room.equals(channel));
            entry.setContentDescription("Abrir sala " + room);
            entry.setFocusable(true);
            ImageView hash = new ImageView(this); hash.setImageDrawable(style.icon(LiraStyle.Icon.HASH, style.accent));
            entry.addView(hash, new LinearLayout.LayoutParams(dp(20), dp(20)));
            TextView name = label(room, 14, false, style.ink);
            LinearLayout.LayoutParams nameLayout = new LinearLayout.LayoutParams(0, -2, 1);
            nameLayout.setMarginStart(dp(11)); entry.addView(name, nameLayout);
            name.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
            entry.setOnClickListener(view -> { channel = room; showChat(); });
            channelRows.addView(entry, new LinearLayout.LayoutParams(-1, -2));
        }
    }

    private void showChat() {
        if (needsName) { showFirstName(); return; }
        setScreen(CHAT); renderedMessages = null;
        LinearLayout shell = shell("Lira Clean", 0, 0, LiraStyle.GROUND);
        LinearLayout bar = row(); bar.setPadding(dp(5), dp(4), dp(5), dp(6));
        bar.setBackgroundColor(LiraStyle.PANEL);
        iconButton(bar, LiraStyle.Icon.BACK, "Voltar às salas", this::showBrowser);
        LinearLayout heading = column(); bar.addView(heading, new LinearLayout.LayoutParams(0, -2, 1));
        channelTitle = label("", 20, true, style.ink); markHeading(channelTitle);
        groupSubtitle = label("", 11, false, style.muted);
        status = label("", 10, false, style.muted);
        heading.addView(channelTitle); heading.addView(groupSubtitle); heading.addView(status);
        joinCall = iconButton(bar, LiraStyle.Icon.CALL, "Entrar na chamada", this::joinCall);
        iconButton(bar, LiraStyle.Icon.PEOPLE, "Participantes", this::showParticipants);
        shell.addView(bar, new LinearLayout.LayoutParams(-1, -2));
        divider(shell);
        FrameLayout fullscreenLayer = new FrameLayout(this);
        fullscreenLayer.setBackgroundColor(Color.BLACK);
        fullscreenLayer.setClickable(true);
        fullscreenLayer.setFocusable(true);
        fullscreenLayer.setVisibility(View.GONE);
        liveScreens = new LiveScreens(this, style, shell, fullscreenLayer, frames,
                (peerId, watch) -> call(object("action", "watch_live", "peer", peerId, "watching", watch), this::renderCall),
                this::setFullscreenInsets);

        messageScroll = new ScrollView(this); messageScroll.setFillViewport(true);
        history = column(); history.setPadding(dp(16), dp(14), dp(16), dp(12));
        messageScroll.addView(history); shell.addView(messageScroll, new LinearLayout.LayoutParams(-1, 0, 1));

        divider(shell);
        page = column(); page.setBackgroundColor(LiraStyle.PANEL); page.setPadding(dp(12), dp(8), dp(12), dp(8));
        shell.addView(page, new LinearLayout.LayoutParams(-1, -2));
        callStatus = text(page, "", 10); callStatus.setVisibility(View.GONE);
        LinearLayout callActions = row(); page.addView(callActions);
        leaveCall = button(callActions, "Sair da chamada", this::leaveCall);
        leaveCall.setVisibility(View.GONE); leaveCall.setTextColor(LiraStyle.ERROR);
        micButton = button(callActions, "Ativar microfone", this::toggleMicrophone); micButton.setVisibility(View.GONE);
        muteButton = button(callActions, "Silenciar saída", () -> {
            if (callState != null) call(object("action", "output_muted", "muted", !callState.optBoolean("output_muted")), this::renderCall);
        });
        muteButton.setVisibility(View.GONE);

        LinearLayout composer = row(); composer.setPadding(dp(4), 0, dp(1), 0);
        composer.setBackground(style.fill(this, LiraStyle.SURFACE, 18));
        page.addView(composer, new LinearLayout.LayoutParams(-1, -2));
        draft = new EditText(this); style.text(draft, false);
        draft.setTextSize(14); draft.setSingleLine(true); draft.setHint("Mensagem");
        draft.setContentDescription("Mensagem"); draft.setHintTextColor(style.muted);
        draft.setFilters(new InputFilter[]{new InputFilter.LengthFilter(500)});
        draft.setBackgroundColor(Color.TRANSPARENT); draft.setPadding(dp(10), dp(10), dp(5), dp(10));
        draft.setText(drafts.getOrDefault(draftKey(), ""));
        composer.addView(draft, new LinearLayout.LayoutParams(0, dp(48), 1));
        sendButton = iconButton(composer, LiraStyle.Icon.SEND, "Enviar mensagem", this::sendMessage);
        shell.setFocusableInTouchMode(true); shell.requestFocus();
        FrameLayout chatRoot = new FrameLayout(this);
        chatRoot.addView(shell, new FrameLayout.LayoutParams(-1, -1));
        chatRoot.addView(fullscreenLayer, new FrameLayout.LayoutParams(-1, -1));
        setContentView(chatRoot);
        renderChat(); renderCall(callState); refresh(); refreshCall();
    }

    @SuppressWarnings("deprecation")
    private void setFullscreenInsets(boolean fullscreen) {
        if (getWindow() == null || getWindow().peekDecorView() == null) return;
        if (android.os.Build.VERSION.SDK_INT >= 30) {
            android.view.WindowInsetsController controller = getWindow().getInsetsController();
            if (controller != null) {
                if (fullscreen) {
                    controller.hide(WindowInsets.Type.systemBars());
                    controller.setSystemBarsBehavior(android.view.WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
                } else {
                    controller.show(WindowInsets.Type.systemBars());
                }
            }
        } else {
            View decor = getWindow().getDecorView();
            if (fullscreen) {
                decor.setSystemUiVisibility(View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                        | View.SYSTEM_UI_FLAG_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_LAYOUT_STABLE);
            } else {
                decor.setSystemUiVisibility(View.SYSTEM_UI_FLAG_VISIBLE);
            }
        }
    }

    private void sendMessage() {
        if (!profileChecked || !hasCurrentSnapshot() || !Objects.equals(channel, snapshot.optString("channel"))) return;
        final EditText editor = draft;
        final ImageButton button = sendButton;
        final String message = editor.getText().toString(), key = draftKey();
        if (message.trim().isEmpty()) return;
        button.setEnabled(false);
        call(object("action", "send", "group", group, "channel", channel, "text", message), ignored -> {
            button.setEnabled(true);
            if (Objects.equals(drafts.get(key), message)) drafts.remove(key);
            if (screen == CHAT && editor == draft && editor.getText().toString().equals(message)) {
                editor.setText("");
                ((InputMethodManager)getSystemService(INPUT_METHOD_SERVICE)).hideSoftInputFromWindow(editor.getWindowToken(), 0);
            }
            refresh();
        }, () -> button.setEnabled(true));
    }

    private void showParticipants() {
        if (!hasCurrentSnapshot()) return;
        StringBuilder names = new StringBuilder(localName).append(" (você)");
        JSONArray members = snapshot.optJSONArray("members");
        String id = snapshot.optJSONObject("local").optString("id");
        for (int index = 0; index < members.length(); index++) {
            JSONObject member = members.optJSONObject(index);
            if (!id.equals(member.optString("id"))) names.append('\n').append(member.optString("name"));
        }
        new AlertDialog.Builder(this).setTitle("Participantes").setMessage(names)
                .setPositiveButton("Fechar", null).show();
    }

    private void shareInvite() {
        if (!profileChecked || group == null) return;
        call(object("action", "invite", "group", group), data -> {
            String invite = data.optString("invite");
            new AlertDialog.Builder(this).setTitle("Convite do grupo")
                .setMessage("Compartilhe com quem você quer convidar para o grupo.")
                .setPositiveButton("Compartilhar", (dialog, which) -> startActivity(Intent.createChooser(new Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, invite), "Enviar convite")))
                .setNeutralButton("Copiar convite", (dialog, which) -> {
                    ((ClipboardManager)getSystemService(CLIPBOARD_SERVICE)).setPrimaryClip(ClipData.newPlainText("Convite Lira", invite));
                    notice("Convite copiado.");
                }).setNegativeButton("Cancelar", null).show();
        });
    }


    private void checkFirstName() {
        call(object("action", "profile"), data -> {
            needsName = !data.optBoolean("name_selected");
            profileChecked = !needsName;
            if (needsName) {
                if (screen != FIRST_NAME) showFirstName();
            } else {
                if (screen == FIRST_NAME) showBrowser();
                refresh();
            }
        }, () -> {
            if (active) main.postDelayed(this::checkFirstName, 2000);
        });
    }

    private void showFirstName() {
        setScreen(FIRST_NAME); main.removeCallbacks(poll);
        layout("Seu nome no Lira", true);
        text(page, "Como você quer ser chamado?", 24);
        text(page, "Escolha o nome que as pessoas verão nas salas e chamadas.", 14);
        EditText name = input(page, "Seu nome", 24, false);
        button(page, "Continuar", () -> call(object("action", "save_name", "name", name.getText().toString()), ignored -> {
            needsName = false; profileChecked = true;
            ((InputMethodManager)getSystemService(INPUT_METHOD_SERVICE)).hideSoftInputFromWindow(name.getWindowToken(), 0);
            showBrowser();
        }));
    }

    private void renderSnapshot(JSONObject data) {
        if (data == null) return;
        String actualGroup = data.optString("room");
        String actualChannel = data.optString("channel");
        boolean unavailable = screen == CHAT && (!Objects.equals(group, actualGroup) || !Objects.equals(channel, actualChannel));
        if (unavailable) { rememberDraft(); draft = null; }
        snapshot = data;
        group = actualGroup;
        channel = actualChannel;
        groups = data.optJSONArray("groups");
        localName = data.optJSONObject("local").optString("name");
        if (unavailable) showBrowser();
        else if (screen == BROWSER) { renderGroups(); renderChannels(); }
        else if (screen == CHAT) renderChat();
    }

    private String connectionLabel() {
        int count = 1 + snapshot.optJSONArray("members").length();
        return snapshot.optString("internet_status", "Buscando participantes") + " · " + count
                + (count == 1 ? " participante" : " participantes");
    }

    private void renderChat() {
        channelTitle.setText("# " + (channel == null ? "geral" : channel));
        groupSubtitle.setText(groupName());
        boolean loaded = hasCurrentSnapshot() && Objects.equals(channel, snapshot.optString("channel"));
        status.setText(loaded ? connectionLabel() : "Carregando mensagens…");
        JSONArray messages = loaded ? snapshot.optJSONArray("messages") : null;
        String key = messages == null ? "" : messages.toString();
        if (key.equals(renderedMessages)) return;
        boolean atBottom = renderedMessages == null || !messageScroll.canScrollVertically(1);
        int offset = messageScroll.getScrollY();
        renderedMessages = key;
        history.removeAllViews();
        if (messages == null || messages.length() == 0) {
            history.setGravity(Gravity.BOTTOM);
            ImageView hash = new ImageView(this); hash.setImageDrawable(style.icon(LiraStyle.Icon.HASH, style.accent));
            hash.setBackground(style.fill(this, LiraStyle.SURFACE, 22));
            hash.setPadding(dp(10), dp(10), dp(10), dp(10));
            history.addView(hash, new LinearLayout.LayoutParams(dp(44), dp(44)));
            text(history, "Ainda sem mensagens", 22).setVisibility(loaded ? View.VISIBLE : View.GONE);
            TextView hint = text(history, loaded ? "Dê um oi para começar a conversa nesta sala." : "Buscando mensagens desta sala…", 12);
            hint.setTextColor(style.muted);
            return;
        }
        history.setGravity(Gravity.TOP);
        for (int index = 0; index < messages.length(); index++) {
            JSONObject message = messages.optJSONObject(index);
            String author = message.optJSONObject("author").optString("name");
            LinearLayout entry = row(); entry.setGravity(Gravity.TOP);
            entry.setPadding(0, dp(7), 0, dp(7));
            entry.addView(avatar(author, 36));
            LinearLayout content = column();
            LinearLayout.LayoutParams contentLayout = new LinearLayout.LayoutParams(0, -2, 1);
            contentLayout.setMarginStart(dp(10)); entry.addView(content, contentLayout);
            TextView name = label(author, 13, false, style.accent);
            name.setTypeface(style.body, android.graphics.Typeface.BOLD); content.addView(name);
            String body = message.optString("text");
            JSONObject attachment = message.optJSONObject("attachment");
            if (attachment != null) body = body.isEmpty() ? attachment.optString("name") : body + "\n" + attachment.optString("name");
            TextView text = label(body, 14, false, style.ink);
            text.setLineSpacing(dp(3), 1); text.setTextIsSelectable(true);
            text.setPadding(0, dp(3), 0, 0); content.addView(text);
            if (message.optBoolean("local_only")) content.addView(label("Só neste nó", 10, false, style.muted));
            history.addView(entry, new LinearLayout.LayoutParams(-1, -2));
        }
        ScrollView scroll = messageScroll;
        LinearLayout content = history;
        scroll.post(() -> scroll.scrollTo(0, atBottom ? content.getHeight() : offset));
    }


    // Sala do Lira (compat): o convite do Lira normal entra pelo fluxo "join"
    // existente e o núcleo devolve snapshot com "compat":true. A partir daí a
    // UI usa compat_snapshot (no poll comum), compat_send, compat_microphone
    // e compat_leave. Grupos Clean não passam por aqui.
    private void showCompat(JSONObject initial) {
        if (needsName) { showFirstName(); return; }
        setScreen(COMPAT); renderedCompatMessages = null; leavingCompat = false;
        LinearLayout shell = shell("Lira Clean", 0, 0, LiraStyle.GROUND);
        LinearLayout bar = row(); bar.setPadding(dp(5), dp(4), dp(5), dp(6));
        bar.setBackgroundColor(LiraStyle.PANEL);
        iconButton(bar, LiraStyle.Icon.BACK, "Sair da sala Lira", this::leaveCompat);
        LinearLayout heading = column(); bar.addView(heading, new LinearLayout.LayoutParams(0, -2, 1));
        channelTitle = label("Sala do Lira", 20, true, style.ink); markHeading(channelTitle);
        groupSubtitle = label("Sala do Lira", 11, false, style.muted);
        status = label("Conectando à sala Lira…", 10, false, style.muted);
        heading.addView(channelTitle); heading.addView(groupSubtitle); heading.addView(status);
        shell.addView(bar, new LinearLayout.LayoutParams(-1, -2));
        divider(shell);

        LinearLayout participants = column();
        participants.setPadding(dp(16), dp(10), dp(16), dp(6));
        TextView participantsTitle = label("Participantes", 14, false, style.ink);
        markHeading(participantsTitle);
        participants.addView(participantsTitle);
        compatRoster = label("Carregando participantes…", 13, false, style.muted);
        compatRoster.setPadding(0, dp(4), 0, 0);
        compatRoster.setMaxLines(8);
        compatRoster.setEllipsize(TextUtils.TruncateAt.END);
        participants.addView(compatRoster);
        compatVoiceArea = button(participants, "Canal de voz", this::chooseCompatVoiceArea);
        compatVoiceArea.setVisibility(View.GONE);
        compatMedia = label("", 12, false, style.muted);
        compatMedia.setPadding(0, dp(6), 0, 0);
        participants.addView(compatMedia);
        shell.addView(participants, new LinearLayout.LayoutParams(-1, -2));
        divider(shell);

        messageScroll = new ScrollView(this); messageScroll.setFillViewport(true);
        history = column(); history.setPadding(dp(16), dp(14), dp(16), dp(12));
        messageScroll.addView(history); shell.addView(messageScroll, new LinearLayout.LayoutParams(-1, 0, 1));

        divider(shell);
        page = column(); page.setBackgroundColor(LiraStyle.PANEL); page.setPadding(dp(12), dp(8), dp(12), dp(8));
        shell.addView(page, new LinearLayout.LayoutParams(-1, -2));
        LinearLayout compatActions = row(); page.addView(compatActions);
        Button leave = button(compatActions, "Sair da sala", this::leaveCompat);
        leave.setTextColor(LiraStyle.ERROR);
        compatMicButton = button(compatActions, "Ativar microfone", this::toggleCompatMicrophone);

        LinearLayout composer = row(); composer.setPadding(dp(4), 0, dp(1), 0);
        composer.setBackground(style.fill(this, LiraStyle.SURFACE, 18));
        page.addView(composer, new LinearLayout.LayoutParams(-1, -2));
        draft = new EditText(this); style.text(draft, false);
        draft.setTextSize(14); draft.setSingleLine(true); draft.setHint("Mensagem para a sala Lira");
        draft.setContentDescription("Mensagem para a sala Lira"); draft.setHintTextColor(style.muted);
        draft.setFilters(new InputFilter[]{new InputFilter.LengthFilter(2000)});
        draft.setBackgroundColor(Color.TRANSPARENT); draft.setPadding(dp(10), dp(10), dp(5), dp(10));
        draft.setText(compatDraft);
        composer.addView(draft, new LinearLayout.LayoutParams(0, dp(48), 1));
        sendButton = iconButton(composer, LiraStyle.Icon.SEND, "Enviar mensagem", this::sendCompatMessage);
        shell.setFocusableInTouchMode(true); shell.requestFocus();
        setContentView(shell);
        // Voz compat usa a mesma captura/saída PCM da chamada Clean
        // (NativeCore.capture/playback); o núcleo roteia para a sessão
        // compat quando ela está ativa. Sem permissão ainda, o áudio só
        // abre ao ativar o microfone (setCompatMicrophone).
        startCompatAudio();
        if (initial != null) renderCompat(initial);
        refresh();
    }

    private void startCompatAudio() {
        if (CallAudio.isRunning()) return;
        if (!audioFixture() && checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) != android.content.pm.PackageManager.PERMISSION_GRANTED) return;
        try { CallAudio.start(this, null, audioFixture()); }
        catch (RuntimeException error) { notice("Não foi possível abrir o áudio da sala Lira. O chat continua disponível."); }
    }

    private void renderCompat(JSONObject data) {
        if (data == null || screen != COMPAT || compatRoster == null) return;
        compatSnapshot = data;
        boolean activeRoom = data.optBoolean("active");
        boolean connecting = data.optBoolean("connecting");
        String error = optText(data, "error");
        channelTitle.setText(compatRoomLabel(data));
        JSONArray roster = data.optJSONArray("roster");
        int count = roster == null ? 0 : roster.length();
        groupSubtitle.setText("Sala do Lira · " + count + (count == 1 ? " participante" : " participantes"));
        if (!error.isEmpty()) { status.setText(error); status.setTextColor(LiraStyle.ERROR); }
        else if (connecting) { status.setText("Conectando à sala Lira…"); status.setTextColor(style.muted); }
        else if (activeRoom) { status.setText("Conectado à sala Lira"); status.setTextColor(LiraStyle.ONLINE); }
        else { status.setText("Desconectado da sala Lira"); status.setTextColor(style.muted); }
        compatRoster.setText(compatRosterLabel(data, roster, connecting));
        JSONArray areas = data.optJSONArray("voice_areas");
        compatVoiceArea.setVisibility(activeRoom && areas != null && areas.length() > 1 ? View.VISIBLE : View.GONE);
        if (areas != null) for (int i = 0; i < areas.length(); i++) {
            JSONObject area = areas.optJSONObject(i);
            if (area != null && area.optBoolean("selected")) {
                compatVoiceArea.setText("Voz · " + area.optString("name"));
                compatVoiceArea.setContentDescription(compatVoiceArea.getText());
            }
        }
        compatMedia.setText(compatMediaLabel(data, activeRoom, connecting));
        boolean microphone = data.optBoolean("microphone");
        compatMicButton.setText(microphone ? "Silenciar microfone" : "Ativar microfone");
        compatMicButton.setContentDescription(compatMicButton.getText());
        compatMicButton.setEnabled(activeRoom);
        if (sendButton != null) sendButton.setEnabled(activeRoom);
        renderCompatMessages(data, activeRoom, connecting);
    }

    private void chooseCompatVoiceArea() {
        JSONArray areas = compatSnapshot.optJSONArray("voice_areas");
        if (areas == null) return;
        String[] labels = new String[areas.length()];
        for (int i = 0; i < labels.length; i++) {
            JSONObject area = areas.optJSONObject(i);
            StringBuilder label = new StringBuilder(area.optString("name"));
            JSONArray people = area.optJSONArray("occupants");
            if (people != null) for (int j = 0; j < people.length(); j++) {
                label.append(j == 0 ? " · " : ", ").append(people.optString(j));
            }
            labels[i] = label.toString();
        }
        new AlertDialog.Builder(this).setTitle("Canais de voz").setItems(labels, (dialog, index) -> {
            JSONObject area = areas.optJSONObject(index);
            call(object("action", "compat_voice_area", "zone_id", area.opt("zone_id"),
                    "house_id", area.opt("house_id")), this::renderCompat);
        }).show();
    }

    private String compatRoomLabel(JSONObject data) {
        JSONObject room = data.optJSONObject("room");
        if (room != null) {
            String name = optText(room, "name");
            if (!name.isEmpty()) return name;
            String code = optText(room, "code");
            if (!code.isEmpty()) return code;
            String id = optText(room, "id");
            return id.isEmpty() ? "Sala do Lira" : id;
        }
        String label = optText(data, "room");
        return label.isEmpty() ? "Sala do Lira" : label;
    }

    private String compatRosterLabel(JSONObject data, JSONArray roster, boolean connecting) {
        if (roster == null || roster.length() == 0)
            return connecting ? "Aguardando participantes…" : "Nenhum participante na sala.";
        String self = optText(data, "peer_id");
        StringBuilder names = new StringBuilder();
        for (int index = 0; index < roster.length(); index++) {
            JSONObject member = roster.optJSONObject(index);
            if (member == null) continue;
            String name = optText(member, "name");
            if (names.length() > 0) names.append('\n');
            names.append(name.isEmpty() ? "Participante" : name);
            if (!self.isEmpty() && self.equals(optText(member, "id"))) names.append(" (você)");
            if (member.optBoolean("is_host")) names.append(" · host");
            if (member.optBoolean("is_screen_sharing")) names.append(" · compartilhando tela");
        }
        return names.length() == 0 ? "Nenhum participante na sala." : names.toString();
    }

    private String compatMediaLabel(JSONObject data, boolean activeRoom, boolean connecting) {
        boolean voice = false, screenShared = false, plainMedia = false;
        JSONArray stats = data.optJSONArray("media_stats");
        for (int index = 0; stats != null && index < stats.length(); index++) {
            JSONObject stat = stats.optJSONObject(index);
            if (stat == null || stat.optLong("packets") <= 0) continue;
            String kind = (optText(stat, "kind") + " " + optText(stat, "codec")).toLowerCase(java.util.Locale.ROOT);
            if (isCompatVoiceKind(kind)) voice = true;
            if (isCompatScreenKind(kind)) screenShared = true;
        }
        JSONArray peers = data.optJSONArray("media_peers");
        for (int index = 0; peers != null && index < peers.length(); index++) {
            JSONObject peer = peers.optJSONObject(index);
            if (peer == null) continue;
            if (peer.has("e2ee_media") && !peer.optBoolean("e2ee_media")) plainMedia = true;
            // Sem estatísticas ainda, a presença do par de mídia indica recebimento.
            if (stats != null && stats.length() > 0) continue;
            String direction = optText(peer, "direction").toLowerCase(java.util.Locale.ROOT);
            if (direction.contains("out") || direction.contains("send") || direction.contains("local")) continue;
            String kind = optText(peer, "kind").toLowerCase(java.util.Locale.ROOT);
            if (isCompatVoiceKind(kind)) voice = true;
            if (isCompatScreenKind(kind)) screenShared = true;
        }
        StringBuilder label = new StringBuilder();
        if (voice && screenShared) label.append("Voz recebida • Tela recebida");
        else if (voice) label.append("Voz recebida");
        else if (screenShared) label.append("Tela recebida");
        else if (activeRoom && !connecting) label.append("Sem voz ou tela recebida no momento");
        if (plainMedia && (voice || screenShared)) {
            if (label.length() > 0) label.append('\n');
            label.append("Mídia sem criptografia de ponta a ponta nesta sala.");
        }
        return label.toString();
    }
    private boolean isCompatVoiceKind(String kind) {
        return kind.contains("audio") || kind.contains("voice") || kind.contains("opus") || kind.contains("mic");
    }
    private boolean isCompatScreenKind(String kind) {
        return kind.contains("video") || kind.contains("screen") || kind.contains("h264")
                || kind.contains("vp8") || kind.contains("vp9") || kind.contains("av1");
    }

    private void renderCompatMessages(JSONObject data, boolean activeRoom, boolean connecting) {
        JSONArray messages = data.optJSONArray("messages");
        JSONArray channels = data.optJSONArray("channels");
        String key = (messages == null ? "" : messages.toString()) + "\n" + activeRoom + "\n" + connecting
                + "\n" + (channels == null ? "" : channels.toString());
        if (key.equals(renderedCompatMessages)) return;
        boolean atBottom = renderedCompatMessages == null || !messageScroll.canScrollVertically(1);
        int offset = messageScroll.getScrollY();
        renderedCompatMessages = key;
        history.removeAllViews();
        if (messages == null || messages.length() == 0) {
            history.setGravity(Gravity.BOTTOM);
            text(history, "Ainda sem mensagens", 22);
            TextView hint = text(history, connecting ? "Conectando à sala Lira…" : "Dê um oi para começar a conversa nesta sala.", 12);
            hint.setTextColor(style.muted);
            return;
        }
        history.setGravity(Gravity.TOP);
        for (int index = 0; index < messages.length(); index++) {
            JSONObject message = messages.optJSONObject(index);
            if (message == null) continue;
            String author = optText(message, "sender_name");
            if (author.isEmpty()) author = "Participante";
            LinearLayout entry = row(); entry.setGravity(Gravity.TOP);
            entry.setPadding(0, dp(7), 0, dp(7));
            entry.addView(avatar(author, 36));
            LinearLayout content = column();
            LinearLayout.LayoutParams contentLayout = new LinearLayout.LayoutParams(0, -2, 1);
            contentLayout.setMarginStart(dp(10)); entry.addView(content, contentLayout);
            TextView name = label(author, 13, false, style.accent);
            name.setTypeface(style.body, android.graphics.Typeface.BOLD); content.addView(name);
            String channelName = channels != null && channels.length() > 1
                    ? compatChannelName(channels, optText(message, "channel_id")) : "";
            if (!channelName.isEmpty()) content.addView(label("# " + channelName, 10, false, style.muted));
            TextView body = label(optText(message, "content"), 14, false, style.ink);
            body.setLineSpacing(dp(3), 1); body.setTextIsSelectable(true);
            body.setPadding(0, dp(3), 0, 0); content.addView(body);
            history.addView(entry, new LinearLayout.LayoutParams(-1, -2));
        }
        ScrollView scroll = messageScroll;
        LinearLayout historyContent = history;
        scroll.post(() -> scroll.scrollTo(0, atBottom ? historyContent.getHeight() : offset));
    }
    private String compatChannelName(JSONArray channels, String channelId) {
        if (channelId.isEmpty()) return "";
        for (int index = 0; index < channels.length(); index++) {
            JSONObject entryChannel = channels.optJSONObject(index);
            if (entryChannel != null && channelId.equals(optText(entryChannel, "id")))
                return optText(entryChannel, "name");
        }
        return "";
    }

    private void sendCompatMessage() {
        if (!profileChecked || screen != COMPAT || draft == null) return;
        if (compatSnapshot == null || !compatSnapshot.optBoolean("active")) {
            notice(compatSnapshot != null && compatSnapshot.optBoolean("connecting")
                    ? "Ainda conectando à sala Lira…" : "Você não está conectado à sala Lira.");
            return;
        }
        final EditText editor = draft;
        final ImageButton button = sendButton;
        final String message = editor.getText().toString();
        if (message.trim().isEmpty()) return;
        button.setEnabled(false);
        // JSONObject.NULL: object() omite valores null, mas o contrato pede "channel":null.
        call(object("action", "compat_send", "text", message, "channel", JSONObject.NULL), data -> {
            button.setEnabled(true);
            if (screen == COMPAT && editor == draft && editor.getText().toString().equals(message)) {
                editor.setText("");
                ((InputMethodManager)getSystemService(INPUT_METHOD_SERVICE)).hideSoftInputFromWindow(editor.getWindowToken(), 0);
            }
            if (data != null) renderCompat(data);
            refresh();
        }, () -> button.setEnabled(true));
    }

    private void toggleCompatMicrophone() {
        if (screen != COMPAT || compatSnapshot == null) return;
        boolean enabled = !compatSnapshot.optBoolean("microphone");
        if (enabled && checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
            pendingCompatMic = true;
            requestPermissions(new String[]{android.Manifest.permission.RECORD_AUDIO}, 4);
            return;
        }
        setCompatMicrophone(enabled);
    }
    private void setCompatMicrophone(boolean enabled) {
        if (screen != COMPAT) return;
        if (enabled) startCompatAudio();
        CallAudio.microphone(enabled);
        final Button button = compatMicButton;
        if (button != null) button.setEnabled(false);
        call(object("action", "compat_microphone", "enabled", enabled), data -> {
            if (data != null) renderCompat(data);
            else if (button != null) button.setEnabled(true);
        }, () -> { if (button != null) button.setEnabled(true); });
    }

    private void leaveCompat() {
        if (screen != COMPAT || leavingCompat) return;
        leavingCompat = true;
        // Sair da tela mesmo se o núcleo recusar: o poll compat para ao trocar
        // de tela e o erro já foi mostrado pelo call().
        CallAudio.microphone(false); CallAudio.stop();
        Runnable exit = () -> {
            compatSnapshot = null; renderedCompatMessages = null; compatDraft = "";
            if (screen == COMPAT) showBrowser();
        };
        call(object("action", "compat_leave"), ignored -> exit.run(), exit);
    }

    private void createGroup() {
        if (!profileChecked) return;
        LinearLayout form = new LinearLayout(this); form.setOrientation(LinearLayout.VERTICAL); form.setPadding(dp(20), dp(8), dp(20), dp(8));
        EditText name = input(form, "Nome do grupo", 34000, false);
        text(form, "Para entrar numa sala do Lira ou grupo existente, use “Entrar com convite” e cole o link lá. Se colar um convite aqui, entramos nele.", 12);
        AlertDialog dialog = new AlertDialog.Builder(this).setTitle("Criar grupo").setView(form)
            .setPositiveButton("Criar", null).setNegativeButton("Cancelar", null).create();
        dialog.setOnShowListener(ignored -> dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener(view -> {
            String value = name.getText().toString().trim();
            boolean invite = value.startsWith("LIRA-ALL:") || value.startsWith("LIRA-DIRECT:")
                || value.startsWith("lira://join") || value.contains("/join#invite=")
                || value.contains("/join/#invite=");
            if (invite) {
                call(object("action", "join", "invite", value), data -> {
                    dialog.dismiss();
                    if (data != null && data.optBoolean("compat")) { compatDraft = ""; showCompat(data); }
                    else if (data != null && !data.optString("group").isEmpty()) selectGroup(data.optString("group"));
                    else notice("Não foi possível entrar com este convite.");
                });
            } else {
                call(object("action", "create", "name", value), data -> { dialog.dismiss(); selectGroup(data.optString("group")); });
            }
        }));
        dialog.show();
    }
    private void createChannel() {
        if (!profileChecked || group == null || !hasCurrentSnapshot()) return;
        String currentGroup = group;
        LinearLayout form = column(); form.setPadding(dp(20), dp(8), dp(20), dp(8));
        EditText name = input(form, "Nome da sala", 32, false);
        text(form, "Use letras minúsculas, números ou hífens.", 12);
        AlertDialog dialog = new AlertDialog.Builder(this).setTitle("Criar sala").setView(form)
                .setPositiveButton("Criar", null).setNegativeButton("Cancelar", null).create();
        dialog.setOnShowListener(ignored -> dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener(view ->
                call(object("action", "add_channel", "group", currentGroup, "name", name.getText().toString()), data -> {
                    dialog.dismiss(); refresh();
                })));
        dialog.show();
    }
    private void joinGroup() {
        LinearLayout form = new LinearLayout(this); form.setOrientation(LinearLayout.VERTICAL); form.setPadding(dp(20), dp(8), dp(20), dp(8));
        EditText invite = input(form, "Link de convite", 34000, true); invite.setMaxLines(5);
        text(form, "Cole o link/convite completo: sala do Lira normal (LIRA-ALL:, lira://join ou link /join) ou grupo do Lira Clean. Pode ser longo.", 12);
        AlertDialog dialog = new AlertDialog.Builder(this).setTitle("Entrar com convite").setView(form)
            .setPositiveButton("Entrar", null).setNegativeButton("Cancelar", null).create();
        dialog.setOnShowListener(ignored -> dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener(view ->
            call(object("action", "join", "invite", invite.getText().toString()), data -> {
                dialog.dismiss();
                if (data != null && data.optBoolean("compat")) { compatDraft = ""; showCompat(data); }
                else if (data != null && !data.optString("group").isEmpty()) selectGroup(data.optString("group"));
                else notice("Não foi possível entrar com este convite.");
            })));
        dialog.show();
    }

    private void showSettings() {
        setScreen(SETTINGS); layout("Configurações", true);
        button(page, "Voltar aos grupos", this::showBrowser);
        text(page,"Aparência",20);
        LinearLayout themes = new LinearLayout(this); themes.setOrientation(LinearLayout.HORIZONTAL); page.addView(themes);
        String[] themeNames = {"Noite","Dia","Natureza"};
        for(int index=0;index<themeNames.length;index++) { final int chosen=index; Button theme=button(themes,themeNames[index],()-> {getSharedPreferences("appearance",MODE_PRIVATE).edit().putInt("theme",chosen).apply();style=new LiraStyle(this);showSettings();});if(index==style.index)theme.setText("✓ "+themeNames[index]); }
        text(page, "Perfil", 18);
        EditText name = input(page, "Seu nome", 24, false);
        call(object("action", "profile"), data -> { if (screen == SETTINGS) name.setText(data.optString("name")); });
        button(page, "Salvar nome", () -> call(object("action", "save_name", "name", name.getText().toString()), ignored -> notice("Nome salvo.")));
        CheckBox background = new CheckBox(this); background.setText("Receber chamadas com o app fechado"); background.setTextColor(Color.WHITE);
        background.setTypeface(style.body); background.setTextColor(style.ink); background.setButtonTintList(android.content.res.ColorStateList.valueOf(style.accent));
        background.setChecked(BackgroundCallsService.enabled(this)); page.addView(background);
        background.setOnCheckedChangeListener((view, checked) -> {
            BackgroundCallsService.preferences(this).edit().putBoolean("enabled", checked).apply();
            if (checked) {
                BackgroundCallsService.begin(this, null);
                if (android.os.Build.VERSION.SDK_INT >= 33 && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) != android.content.pm.PackageManager.PERMISSION_GRANTED)
                    requestPermissions(new String[]{android.Manifest.permission.POST_NOTIFICATIONS}, 2);
            } else stopService(new Intent(this, BackgroundCallsService.class));
        });
        if (!getSystemService(android.app.NotificationManager.class).areNotificationsEnabled()) button(page, "Permitir notificações", () -> startActivity(new Intent(android.provider.Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(android.provider.Settings.EXTRA_APP_PACKAGE, getPackageName())));
        text(page, "Atualizações", 20);
        settingsUpdateSummary = text(page, "", 13);
        LinearLayout updateActions = new LinearLayout(this); updateActions.setOrientation(LinearLayout.HORIZONTAL); page.addView(updateActions);
        button(updateActions, "Verificar atualizações", () -> call(object("action", "check_updates"), data -> {
            renderUpdateStatus(data);
            notice("Consulta de atualização solicitada.");
        }));
        settingsUpdateButton = button(updateActions, "", this::openUpdateDialog);
        settingsUpdateButton.setVisibility(View.GONE);
        renderUpdateControls();
        text(page, "Rede P2P e catálogos", 20);
        text(page, "A sincronização é automática quando o catálogo muda.", 14);
        catalogSummary = text(page, "Carregando catálogos…", 13);
        sourceList = new LinearLayout(this); sourceList.setOrientation(LinearLayout.VERTICAL); page.addView(sourceList);
        call(object("action", "catalogs"), data -> {
            if (screen != SETTINGS) return;
            catalogConfig = data.optJSONObject("config"); renderSources(); updateCatalogSummary(data);
            button(page, "Ver nós conhecidos", () -> call(object("action", "catalogs"), view -> {
                StringBuilder description = new StringBuilder(); JSONArray nodes = view.optJSONArray("nodes");
                for (int index = 0; index < nodes.length(); index++) {
                    JSONObject node = nodes.optJSONObject(index);
                    description.append(node.optString("peer_id")).append(node.optBoolean("relay") ? "\nCapacidade: relay\n" : "\nCapacidade: descoberta\n");
                    JSONArray addresses = node.optJSONArray("addresses");
                    for (int position = 0; position < addresses.length(); position++) description.append(addresses.optString(position)).append('\n');
                    description.append('\n');
                }
                if (description.length() == 0) description.append("Nenhum nó público conhecido.");
                new AlertDialog.Builder(this).setTitle("Nós conhecidos").setMessage(description.toString()).setPositiveButton("Fechar", null).show();
            }));
            CheckBox relay = new CheckBox(this); relay.setText("Oferecer relay público quando acessível"); relay.setTextColor(Color.WHITE);
            relay.setTypeface(style.body); relay.setTextColor(style.ink); relay.setButtonTintList(android.content.res.ColorStateList.valueOf(style.accent));
            relay.setChecked(catalogConfig.optBoolean("offer_relay")); page.addView(relay);
            relay.setOnCheckedChangeListener((view, checked) -> { put(catalogConfig, "offer_relay", checked); saveCatalogs(); });
            text(page, "Oferecer relay usa bateria e dados enquanto o aplicativo estiver em execução.", 13);
            EditText endpoint = input(page, "Novo endpoint de catálogo", 512, false);
            button(page, "Adicionar catálogo", () -> {
                JSONArray sources = catalogConfig.optJSONArray("sources");
                if (sources.length() >= 8) { notice("Use até oito catálogos."); return; }
                JSONObject candidate = cloneJson(catalogConfig); candidate.optJSONArray("sources").put(object("url", endpoint.getText().toString().trim(), "enabled", true));
                call(object("action", "configure", "config", candidate), ignored -> { catalogConfig = candidate; endpoint.setText(""); renderSources(); notice("Catálogo salvo. Sincronização automática solicitada."); refresh(); });
            });
            button(page, "Consultar catálogos agora", () -> call(object("action", "sync"), ignored -> notice("Consulta solicitada.")));
            button(page, "Licenças de código aberto", this::showLicenses);
            text(page, "O serviço mantém as chamadas disponíveis com a tela fechada. Forçar parada interrompe a recepção até abrir o aplicativo novamente.", 13);
            button(page, "Sair deste grupo", () -> new AlertDialog.Builder(this).setTitle("Sair do grupo?")
                .setMessage("Você precisará de um convite para entrar novamente.").setNegativeButton("Cancelar", null)
                .setPositiveButton("Sair", (dialog, which) -> call(object("action", "leave", "group", group), ignored -> { group = null; channel = null; snapshot = null; showBrowser(); })).show());
        });
        refresh();
    }
    private boolean audioFixture() { return !BackgroundCallsService.fixtureCatalog(this, getIntent()).isEmpty(); }
    private void joinCall() {
        if(!profileChecked || group == null || !hasCurrentSnapshot())return;
        pendingCall = group;
        if(checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
            requestPermissions(new String[]{android.Manifest.permission.RECORD_AUDIO}, 3); return;
        }
        startAudioCall();
    }
    private void startAudioCall() {
        final String requested = pendingCall; pendingCall = null;
        if(requested == null || !active)return;
        call(object("action","start_call","group",requested), data -> {
            if(!active) {call(object("action","end_call","group",requested),ignored -> {});return;}
            try {
                startForegroundService(new Intent(this,BackgroundCallsService.class).setAction("call"));
                CallAudio.start(this,requested,audioFixture()); renderCall(data);
            } catch (RuntimeException unavailable) {
                CallAudio.stop(); call(object("action","end_call","group",requested),ignored -> {});
                startService(new Intent(this,BackgroundCallsService.class).setAction("end-call"));
                notice("Não foi possível iniciar o áudio. Confira a permissão do microfone.");
            }
        });
    }
    @Override public void onRequestPermissionsResult(int request, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(request,permissions,results);
        if(request == 3) {
            if(results.length > 0 && results[0] == android.content.pm.PackageManager.PERMISSION_GRANTED)startAudioCall();
            else {pendingCall=null;notice("Permita o microfone para entrar na chamada. Você pode continuar usando o chat.");}
        }
        if(request == 4) {
            boolean wanted = pendingCompatMic; pendingCompatMic = false;
            if(wanted && results.length > 0 && results[0] == android.content.pm.PackageManager.PERMISSION_GRANTED) setCompatMicrophone(true);
            else if(wanted) notice("Permita o microfone para falar na sala Lira. Você pode continuar usando o chat.");
        }
    }
    private void leaveCall() {
        if(callState==null)return;
        final String current=callState.optString("group");
        CallAudio.stop();
        call(object("action","end_call","group",current),data -> {renderCall(data);startService(new Intent(this,BackgroundCallsService.class).setAction("end-call"));});
    }
    private void toggleMicrophone() {
        if(callState==null)return;
        final boolean enabled=!callState.optBoolean("microphone");
        if(!enabled)CallAudio.microphone(false);
        call(object("action","microphone","enabled",enabled),data -> {CallAudio.microphone(enabled);renderCall(data);});
    }
    private void refreshCall() {
        if(!ready || screen!=CHAT)return;
        String failure=CallAudio.takeFailure(); if(failure!=null)notice(failure);
        call(object("action","call_state"),this::renderCall);
    }
    private void renderCall(JSONObject data) {
        callState=data;
        if(screen!=CHAT || data==null || callStatus==null)return;
        boolean joined=data.optBoolean("active");
        joinCall.setVisibility(joined ? View.GONE : View.VISIBLE);
        callStatus.setVisibility(joined ? View.VISIBLE : View.GONE);
        leaveCall.setVisibility(joined ? View.VISIBLE : View.GONE);
        micButton.setVisibility(joined ? View.VISIBLE : View.GONE);muteButton.setVisibility(joined ? View.VISIBLE : View.GONE);
        micButton.setText(data.optBoolean("microphone") ? "Silenciar microfone" : "Ativar microfone");micButton.setContentDescription(micButton.getText());
        muteButton.setText(data.optBoolean("output_muted") ? "Ativar saída" : "Silenciar saída");muteButton.setContentDescription(muteButton.getText());
        StringBuilder description=new StringBuilder(joined ? "Chamada conectada · "+data.optInt("connected")+" pares" : "Chamada de voz · microfone desligado ao entrar");
        JSONArray peers=data.optJSONArray("peers");
        for(int index=0;peers!=null && index<peers.length();index++)description.append("\n").append(peers.optJSONObject(index).optString("name")).append(peers.optJSONObject(index).optDouble("level")>0.01 ? " · voz recebida" : "");
        callStatus.setText(description);callStatus.setTextColor(joined ? LiraStyle.ONLINE : style.muted);
        if (liveScreens != null) {
            liveScreens.render(active && joined && Objects.equals(group, data.optString("group")) ? peers : null);
            if (!loadingFrame) {
                main.removeCallbacks(pollFrame);
                main.post(pollFrame);
            }
        }
    }
    private void refreshFrame() {
        LiveScreens target = liveScreens;
        if (!active || target == null || loadingFrame || !target.isWatching()) return;
        String id = target.selected();
        int detail = target.detail();
        if (id == null) return;
        long requestedGeneration = target.generation();
        loadingFrame = true;
        frames.execute(() -> {
            LiveScreens.Frame frame = target.decode(NativeCore.picture(id, detail), id);
            main.post(() -> {
                loadingFrame = false;
                if (frame != null) {
                    if (active && liveScreens == target) target.show(frame, requestedGeneration);
                    else frame.bitmap().recycle();
                }
                if (active && liveScreens != null) main.postDelayed(pollFrame, 32);
            });
        });
    }
    private void renderSources() {
        sourceList.removeAllViews(); JSONArray sources = catalogConfig.optJSONArray("sources");
        for (int index = 0; index < sources.length(); index++) {
            final int position = index; final JSONObject source = sources.optJSONObject(index);
            CheckBox enabled = new CheckBox(this); enabled.setText("Ativar catálogo " + (index + 1)); enabled.setTextColor(Color.WHITE); enabled.setChecked(source.optBoolean("enabled")); sourceList.addView(enabled);
            enabled.setTypeface(style.body); enabled.setTextColor(style.ink); enabled.setButtonTintList(android.content.res.ColorStateList.valueOf(style.accent));
            text(sourceList, source.optString("url"), 13).setTextIsSelectable(true);
            enabled.setOnCheckedChangeListener((view, checked) -> { put(source, "enabled", checked); saveCatalogs(); });
            button(sourceList, "Remover catálogo " + (index + 1), () -> {
                JSONObject candidate = cloneJson(catalogConfig); candidate.optJSONArray("sources").remove(position);
                call(object("action", "configure", "config", candidate), ignored -> { catalogConfig = candidate; renderSources(); refresh(); });
            });
        }
    }
    private void saveCatalogs() {
        call(object("action", "configure", "config", catalogConfig), ignored -> { notice("Configurações salvas."); refresh(); }, () -> call(object("action", "catalogs"), data -> { if (screen == SETTINGS) { catalogConfig = data.optJSONObject("config"); renderSources(); } }));
    }
    private void updateCatalogSummary(JSONObject data) {
        if (data == null || catalogSummary == null) return;
        StringBuilder summary = new StringBuilder("Nós no catálogo local: ").append(data.optJSONArray("nodes").length());
        JSONArray states = data.optJSONArray("status");
        for (int index = 0; states != null && index < states.length(); index++) summary.append("\n").append(states.optJSONObject(index).optString("result"));
        catalogSummary.setText(summary.toString());
    }
    private void showLicenses() {
        try (java.io.BufferedReader reader = new java.io.BufferedReader(new java.io.InputStreamReader(getAssets().open("open-source-notices.txt"), java.nio.charset.StandardCharsets.UTF_8))) {
            StringBuilder content = new StringBuilder(); String line;
            while ((line = reader.readLine()) != null) content.append(line).append('\n');
            ScrollView scroll = new ScrollView(this); TextView licenses = new TextView(this);
            licenses.setText(content.toString()); licenses.setTextIsSelectable(true); licenses.setPadding(dp(16), dp(8), dp(16), dp(8)); scroll.addView(licenses);
            new AlertDialog.Builder(this).setTitle("Licenças de código aberto").setView(scroll).setPositiveButton("Fechar", null).show();
        } catch (java.io.IOException unavailable) { notice("Os avisos de licença não estão disponíveis nesta compilação."); }
    }
    private String installedVersion() {
        try {
            PackageInfo info = android.os.Build.VERSION.SDK_INT >= 33
                    ? getPackageManager().getPackageInfo(getPackageName(), PackageManager.PackageInfoFlags.of(0))
                    : getPackageManager().getPackageInfo(getPackageName(), 0);
            return info.versionName == null ? "" : info.versionName;
        } catch (PackageManager.NameNotFoundException ignored) {
            return "";
        }
    }

    private void configureUpdates(Intent intent) {
        String catalog = BackgroundCallsService.fixtureCatalog(this, intent);
        String updateUrl = BackgroundCallsService.fixtureUpdateUrl(this, intent);
        boolean testMode = !catalog.isEmpty() || !updateUrl.isEmpty();
        JSONObject request = object("action", "configure_updates", "version", installedVersion(), "test_mode", testMode);
        if (!updateUrl.isEmpty()) put(request, "endpoint", updateUrl);
        call(request, data -> {
            renderUpdateStatus(data);
            resumePendingInstall();
        });
    }

    private void refreshUpdateStatus() {
        if (!active || !ready) return;
        call(object("action", "update_status"), this::renderUpdateStatus, () -> {});
    }

    private void renderUpdateStatus(JSONObject data) {
        if (data == null || isDestroyed()) return;
        updateStatus = data;
        renderUpdateControls();
        renderUpdateDialog();
    }

    private static String optText(JSONObject data, String key) {
        return data == null || data.isNull(key) ? "" : data.optString(key, "");
    }

    private void renderUpdateControls() {
        JSONObject data = updateStatus;
        JSONObject available = data == null || data.isNull("available") ? null : data.optJSONObject("available");
        String remoteVersion = optText(available, "version");
        String installedText = optText(data, "installed_version");
        String installed = installedText.isEmpty() ? installedVersion() : installedText;
        String error = optText(data, "error");
        boolean hasOffer = available != null && !remoteVersion.isEmpty();
        String offerLabel = hasOffer ? "Atualizar para " + remoteVersion : "";
        if (browserUpdateStrip != null && browserUpdateButton != null) {
            int nextVisibility = hasOffer ? View.VISIBLE : View.GONE;
            if (!offerLabel.equals(browserUpdateButton.getText().toString())) {
                browserUpdateButton.setText(offerLabel);
                browserUpdateButton.setContentDescription(offerLabel);
            }
            if (browserUpdateStrip.getVisibility() != nextVisibility) browserUpdateStrip.setVisibility(nextVisibility);
        }
        if (settingsUpdateSummary != null) {
            String summary;
            if (hasOffer) summary = "Versão " + installed + " · Nova versão disponível: " + remoteVersion;
            else if (data != null && data.optBoolean("checking")) summary = "Versão " + installed + " · Verificando atualizações…";
            else if (!error.isEmpty()) summary = "Versão " + installed + " · " + error;
            else if (data != null && data.optBoolean("up_to_date")) summary = "Versão " + installed + " · Aplicativo atualizado.";
            else summary = "Versão " + installed;
            if (!summary.equals(settingsUpdateSummary.getText().toString())) settingsUpdateSummary.setText(summary);
        }
        if (settingsUpdateButton != null) {
            int nextVisibility = hasOffer ? View.VISIBLE : View.GONE;
            if (!offerLabel.equals(settingsUpdateButton.getText().toString())) {
                settingsUpdateButton.setText(offerLabel);
                settingsUpdateButton.setContentDescription(offerLabel);
            }
            if (settingsUpdateButton.getVisibility() != nextVisibility) settingsUpdateButton.setVisibility(nextVisibility);
        }
    }

    private void openUpdateDialog() {
        if (updateStatus == null || updateStatus.isNull("available") || updateStatus.optJSONObject("available") == null) return;
        localInstallError = "";
        if (updateDialog == null || !updateDialog.isShowing()) {
            LinearLayout content = column();
            content.setPadding(dp(20), dp(12), dp(20), dp(14));
            updateDialogVersions = text(content, "", 14);
            updateDialogProgressText = text(content, "", 13);
            updateDialogProgressBar = new ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal);
            updateDialogProgressBar.setMax(1000);
            content.addView(updateDialogProgressBar, new LinearLayout.LayoutParams(-1, -2));
            updateDialogReadyText = text(content, "Atualização baixada e verificada.", 14);
            updateDialogReadyHint = text(content, "A instalação atualizará o aplicativo preservando seus grupos e configurações.", 12);
            updateDialogInstallButton = button(content, "Instalar atualização", this::installReadyApk);
            updateDialogTestText = text(content, "Instalador de teste iniciado.", 13);
            updateDialogError = text(content, "", 13);
            updateDialogError.setTextColor(Color.rgb(228, 96, 86));
            updateDialogRetryButton = button(content, "Tentar baixar novamente", () -> {
                localInstallError = "";
                call(object("action", "download_update"), this::renderUpdateStatus);
            });
            button(content, "Fechar atualização", () -> {
                if (updateDialog != null) updateDialog.dismiss();
            });
            ScrollView scroller = new ScrollView(this); scroller.addView(content);
            updateDialog = new AlertDialog.Builder(this).setTitle("Atualizar o Lira").setView(scroller).create();
            updateDialog.setOnDismissListener(ignored -> {
                updateDialog = null;
                main.removeCallbacks(pollUpdate);
            });
            updateDialog.show();
        }
        if (optText(updateStatus, "ready_path").isEmpty() && !updateStatus.optBoolean("downloading")) {
            call(object("action", "download_update"), this::renderUpdateStatus);
        }
        renderUpdateDialog();
        main.removeCallbacks(pollUpdate);
        main.postDelayed(pollUpdate, 250);
    }

    private void renderUpdateDialog() {
        if (updateDialog == null || !updateDialog.isShowing() || updateStatus == null) return;
        JSONObject available = updateStatus.isNull("available") ? null : updateStatus.optJSONObject("available");
        if (available == null) {
            updateDialog.dismiss();
            return;
        }
        String installedText = optText(updateStatus, "installed_version");
        String installed = installedText.isEmpty() ? installedVersion() : installedText;
        String remoteVersion = optText(available, "version");
        boolean downloading = updateStatus.optBoolean("downloading");
        long downloadedBytes = updateStatus.optLong("downloaded_bytes");
        long totalBytes = updateStatus.optLong("total_bytes");
        String readyPath = optText(updateStatus, "ready_path");
        String error = localInstallError.isEmpty() ? optText(updateStatus, "error") : localInstallError;
        boolean testStarted = updateStatus.optBoolean("test_started");

        updateDialogVersions.setText("Versão " + installed + " → " + remoteVersion);
        updateDialogProgressText.setVisibility(downloading ? View.VISIBLE : View.GONE);
        updateDialogProgressBar.setVisibility(downloading ? View.VISIBLE : View.GONE);
        if (downloading) {
            int percent = totalBytes > 0 ? (int) Math.min(100, (downloadedBytes * 100) / totalBytes) : 0;
            int barProgress = totalBytes > 0 ? (int) Math.min(1000, (downloadedBytes * 1000) / totalBytes) : 0;
            updateDialogProgressText.setText("Baixando atualização… (" + percent + "%)");
            updateDialogProgressBar.setProgress(barProgress);
        }
        boolean readyToInstall = !downloading && !readyPath.isEmpty();
        updateDialogReadyText.setVisibility(readyToInstall ? View.VISIBLE : View.GONE);
        updateDialogReadyHint.setVisibility(readyToInstall ? View.VISIBLE : View.GONE);
        updateDialogInstallButton.setVisibility(readyToInstall ? View.VISIBLE : View.GONE);
        updateDialogTestText.setVisibility(testStarted ? View.VISIBLE : View.GONE);
        updateDialogError.setVisibility(error.isEmpty() ? View.GONE : View.VISIBLE);
        updateDialogError.setText(error);
        updateDialogRetryButton.setVisibility(!downloading && readyPath.isEmpty() && !error.isEmpty() ? View.VISIBLE : View.GONE);
    }

    private void installReadyApk() {
        if (updateStatus == null) return;
        String fileName = optText(updateStatus, "file_name");
        Uri apkUri = ApkProvider.contentUri(this, fileName);
        if (apkUri == null || !ApkProvider.verifyOpenable(this, apkUri)) {
            localInstallError = "Arquivo de atualização indisponível.";
            renderUpdateDialog();
            return;
        }
        Intent install = new Intent(Intent.ACTION_VIEW)
                .setDataAndType(apkUri, "application/vnd.android.package-archive")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_ACTIVITY_NEW_TASK);
        if (updateStatus.optBoolean("test_mode")) {
            if (!"application/vnd.android.package-archive".equals(getContentResolver().getType(apkUri))
                    || getPackageManager().resolveActivity(install, 0) == null) {
                localInstallError = "Instalador Android indisponível.";
                renderUpdateDialog();
                return;
            }
            call(object("action", "mark_update_installed", "uri", apkUri.toString()), this::renderUpdateStatus);
            return;
        }
        if (!getPackageManager().canRequestPackageInstalls()) {
            pendingInstallAfterPermission = true;
            try {
                startActivityForResult(new Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + getPackageName())), REQUEST_UNKNOWN_SOURCES);
            } catch (ActivityNotFoundException unavailable) {
                pendingInstallAfterPermission = false;
                localInstallError = "Permita instalar aplicativos desta fonte nas configurações do Android.";
                renderUpdateDialog();
            }
            return;
        }
        try {
            startActivity(install);
        } catch (RuntimeException error) {
            localInstallError = "Não foi possível abrir o instalador. Tente novamente.";
            renderUpdateDialog();
        }
    }

    private void resumePendingInstall() {
        if (!pendingInstallAfterPermission) return;
        pendingInstallAfterPermission = false;
        if (updateStatus == null || optText(updateStatus, "ready_path").isEmpty()) return;
        if (getPackageManager().canRequestPackageInstalls()) {
            installReadyApk();
        } else {
            localInstallError = "Permita instalar aplicativos desta fonte para concluir a atualização.";
            renderUpdateDialog();
        }
    }

    private void notice(String message) { if (!isDestroyed()) Toast.makeText(this, message, Toast.LENGTH_LONG).show(); }
    private void call(JSONObject request, Consumer<JSONObject> success) { call(request, success, () -> {}); }
    private void call(JSONObject request, Consumer<JSONObject> success, Runnable failed) {
        callWithError(request, success, error -> { notice(error); failed.run(); });
    }
    private void callWithError(JSONObject request, Consumer<JSONObject> success, Consumer<String> failed) {
        if (isDestroyed()) return;
        final String encoded = request.toString();
        network.execute(() -> {
            try {
                JSONObject response = new JSONObject(NativeCore.request(encoded));
                main.post(() -> {
                    if (isDestroyed()) return;
                    if (response.optBoolean("ok")) success.accept(response.optJSONObject("data"));
                    else failed.accept(response.optString("error", "Não foi possível concluir."));
                });
            } catch (Exception error) { main.post(() -> { if (!isDestroyed()) failed.accept("Não foi possível acessar a rede."); }); }
        });
    }
    private static JSONObject object(Object... items) { JSONObject value = new JSONObject(); for (int index = 0; index < items.length; index += 2) put(value, (String)items[index], items[index + 1]); return value; }
    private static void put(JSONObject value, String key, Object item) { try { if (item != null) value.put(key, item); } catch (JSONException error) { throw new IllegalArgumentException(error); } }
    private static JSONObject cloneJson(JSONObject value) { try { return new JSONObject(value.toString()); } catch (JSONException error) { throw new IllegalArgumentException(error); } }
}
