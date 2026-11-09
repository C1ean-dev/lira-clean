package dev.lira.clean;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.pm.ApplicationInfo;
import android.graphics.Color;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.text.InputFilter;
import android.view.View;
import android.view.WindowInsets;
import android.view.inputmethod.InputMethodManager;
import android.widget.*;
import org.json.*;
import java.io.File;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.function.Consumer;

/** Platform UI only: validation, crypto, persistence and P2P are implemented in Rust. */
public final class MainActivity extends Activity {
    static volatile boolean visible;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final ExecutorService network = Executors.newSingleThreadExecutor();
    private LinearLayout page;
    private TextView status, history, roomTitle, identity, participants;
    private EditText draft;
    private Spinner rooms;
    private String group, renderedMessages = "", renderedRooms = "";
    private JSONArray currentRooms = new JSONArray();
    private boolean active, ready, polling, selecting, starting, profileChecked, needsName;
    private int screen;
    private JSONObject catalogConfig;
    private LinearLayout sourceList;
    private TextView catalogSummary;
    private LiraStyle style;
    private TextView callStatus;
    private Button joinCall, micButton, muteButton, leaveCall;
    private JSONObject callState;
    private String pendingCall;
    private final Runnable poll = new Runnable() {
        @Override public void run() {
            if (!active || !ready || !profileChecked || polling) return;
            polling = true;
            final int targetScreen = screen;
            final String requestedGroup = group;
            call(object("action", targetScreen == 1 ? "catalogs" : "snapshot", "group", requestedGroup), data -> {
                polling = false;
                if (screen == targetScreen) {
                    if (screen == 1) updateCatalogSummary(data);
                    else if (java.util.Objects.equals(requestedGroup, group)) { renderSnapshot(data); refreshCall(); }
                }
                if (active) main.postDelayed(this, 900);
            }, () -> { polling = false; if (active) main.postDelayed(this, 2000); });
        }
    };

    @Override public void onCreate(Bundle saved) {
        super.onCreate(saved);
        style = new LiraStyle(this);
        if (saved != null) group = saved.getString("group");
        openCall(getIntent());
        showChat();
        status.setText("Iniciando a rede…");
    }

    private void startNetwork() {
        if (starting) return;
        starting = true; ready = false; profileChecked = false;
        final String fixture = BackgroundCallsService.fixtureCatalog(this, getIntent());
        network.execute(() -> {
            try {
                JSONObject result = new JSONObject(NativeCore.start(getApplicationContext(),
                        new File(getFilesDir(), "profile").getAbsolutePath(), fixture == null ? "" : fixture));
                main.post(() -> {
                    if (isDestroyed()) return;
                    starting = false;
                    ready = result.optBoolean("ok");
                    if (ready) {
                        status.setText("Rede iniciada");
                        if (active) {
                            try { BackgroundCallsService.begin(this, fixture); }
                            catch (RuntimeException unavailable) { notice("Não foi possível manter a conexão em segundo plano."); }
                            if (android.os.Build.VERSION.SDK_INT >= 33 && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) != android.content.pm.PackageManager.PERMISSION_GRANTED
                                    && !BackgroundCallsService.preferences(this).getBoolean("permission_requested", false)) {
                                BackgroundCallsService.preferences(this).edit().putBoolean("permission_requested", true).apply();
                                requestPermissions(new String[]{android.Manifest.permission.POST_NOTIFICATIONS}, 2);
                            }
                        }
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
        if (!BackgroundCallsService.enabled(this) && !CallAudio.isRunning()) { ready = false; network.execute(NativeCore::stop); }
        super.onStop();
    }
    @Override protected void onNewIntent(Intent intent) { super.onNewIntent(intent); setIntent(intent); openCall(intent); showChat(); }
    private void openCall(Intent intent) { String selected = intent.getStringExtra("call_group"); if (selected != null && !selected.isEmpty()) group = selected; }
    @Override protected void onDestroy() { network.shutdown(); super.onDestroy(); }
    @Override protected void onSaveInstanceState(Bundle out) {
        out.putString("group", group);
        super.onSaveInstanceState(out);
    }

    private void refresh() { main.removeCallbacks(poll); if (active && ready && !polling) main.post(poll); }
    private int dp(int value) { return Math.round(value * getResources().getDisplayMetrics().density); }
    private TextView text(LinearLayout parent, String value, int size) {
        TextView view = new TextView(this); view.setText(value); view.setTextSize(size);
        style.text(view, size >= 18); view.setPadding(0, dp(5), 0, dp(5));
        parent.addView(view); return view;
    }
    private Button button(LinearLayout parent, String label, Runnable action) {
        Button view = new Button(this); view.setText(label); view.setAllCaps(false);
        style.button(view); view.setContentDescription(label);
        view.setOnClickListener(ignored -> { if (ready && (profileChecked || screen == 2)) action.run(); });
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
    private void layout(String title, boolean scroll) {
        setTitle(audioFixture() ? title+" [--muted]" : title);
        LinearLayout shell = new LinearLayout(this); shell.setOrientation(LinearLayout.VERTICAL);
        shell.setPadding(dp(16), dp(10), dp(16), dp(10)); shell.setBackgroundColor(LiraStyle.PANEL);
        shell.setOnApplyWindowInsetsListener((view, insets) -> {
            if (android.os.Build.VERSION.SDK_INT >= 30) {
                android.graphics.Insets edges = insets.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.ime());
                view.setPadding(dp(16) + edges.left, dp(10) + edges.top, dp(16) + edges.right, dp(10) + edges.bottom);
            } else {
                view.setPadding(dp(16) + insets.getSystemWindowInsetLeft(), dp(10) + insets.getSystemWindowInsetTop(),
                        dp(16) + insets.getSystemWindowInsetRight(), dp(10) + insets.getSystemWindowInsetBottom());
            }
            return insets;
        });
        LinearLayout brand = new LinearLayout(this); brand.setOrientation(LinearLayout.HORIZONTAL); brand.setGravity(android.view.Gravity.CENTER_VERTICAL); shell.addView(brand);
        ImageView logo = new ImageView(this); logo.setImageResource(R.drawable.lira_icon); logo.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO); brand.addView(logo,new LinearLayout.LayoutParams(dp(36),dp(36)));
        TextView heading = text(brand, title, 28); heading.setPadding(dp(10),dp(4),0,dp(8));
        heading.setContentDescription(title);
        page = new LinearLayout(this); page.setOrientation(LinearLayout.VERTICAL);
        if (scroll) { ScrollView scroller = new ScrollView(this); scroller.setFillViewport(true); scroller.addView(page); shell.addView(scroller, new LinearLayout.LayoutParams(-1, 0, 1)); }
        else shell.addView(page, new LinearLayout.LayoutParams(-1, 0, 1));
        setContentView(shell);
    }

    private void showChat() {
        if (needsName) { showFirstName(); return; }
        screen = 0; renderedMessages = ""; renderedRooms = "";
        layout("Lira Clean", false);
        status = text(page, "Conectando…", 13);
        rooms = new Spinner(this); rooms.setContentDescription("Salas"); page.addView(rooms);
        rooms.setOnItemSelectedListener(new AdapterView.OnItemSelectedListener() {
            @Override public void onNothingSelected(AdapterView<?> parent) {}
            @Override public void onItemSelected(AdapterView<?> parent, View view, int position, long id) {
                if (!selecting && position < currentRooms.length()) {
                    String next = currentRooms.optJSONObject(position).optString("code");
                    if (!next.equals(group)) { group = next; renderedMessages = ""; refresh(); }
                }
            }
        });
        LinearLayout actions = new LinearLayout(this); actions.setOrientation(LinearLayout.HORIZONTAL); page.addView(actions);
        button(actions, "Criar sala", this::createRoom);
        button(actions, "Entrar com convite", this::joinRoom);
        roomTitle = text(page, "Sua sala", 18);
        participants = text(page, "Usuários da sala", 12);
        ScrollView messages = new ScrollView(this); history = new TextView(this);
        style.text(history,false); history.setTextSize(13); history.setTextIsSelectable(true);
        history.setPadding(dp(10),dp(10),dp(10),dp(10)); messages.setBackground(style.surface(this,LiraStyle.GROUND));
        history.setContentDescription("Histórico de mensagens"); messages.addView(history);
        page.addView(messages, new LinearLayout.LayoutParams(-1, 0, 1));
        callStatus = text(page, "", 11); callStatus.setTextColor(style.muted);
        LinearLayout callActions = new LinearLayout(this); callActions.setOrientation(LinearLayout.HORIZONTAL); page.addView(callActions);
        joinCall = button(callActions, "Entrar na chamada", this::joinCall);
        leaveCall = button(callActions, "Sair da chamada", this::leaveCall); leaveCall.setVisibility(View.GONE); leaveCall.setTextColor(LiraStyle.ERROR);
        LinearLayout soundActions = new LinearLayout(this); soundActions.setOrientation(LinearLayout.HORIZONTAL); page.addView(soundActions);
        micButton = button(soundActions,"Ativar microfone",this::toggleMicrophone); micButton.setVisibility(View.GONE);
        muteButton = button(soundActions,"Silenciar saída",()-> { if(callState!=null) call(object("action","output_muted","muted",!callState.optBoolean("output_muted")),this::renderCall); }); muteButton.setVisibility(View.GONE);
        LinearLayout composer = new LinearLayout(this); composer.setOrientation(LinearLayout.HORIZONTAL); page.addView(composer);
        draft = new EditText(this); style.text(draft,false); draft.setTextSize(13); draft.setSingleLine(true); draft.setHint("Mensagem"); draft.setContentDescription("Mensagem"); draft.setHintTextColor(style.muted); draft.setFilters(new InputFilter[]{new InputFilter.LengthFilter(500)});
        draft.setBackground(style.surface(this,LiraStyle.GROUND)); draft.setPadding(dp(8),dp(8),dp(8),dp(8)); composer.addView(draft,new LinearLayout.LayoutParams(0,-2,3));
        Button send = button(composer, "Enviar mensagem", () -> {
            final String message = draft.getText().toString();
            call(object("action", "send", "group", group, "text", message), ignored -> {
                if (draft.getText().toString().equals(message)) draft.setText("");
                ((InputMethodManager)getSystemService(INPUT_METHOD_SERVICE)).hideSoftInputFromWindow(draft.getWindowToken(), 0);
                refresh();
            });
        });
        send.setText("Enviar");
        LinearLayout footer = new LinearLayout(this); footer.setOrientation(LinearLayout.HORIZONTAL); page.addView(footer);
        button(footer, "Compartilhar convite", () -> call(object("action", "invite", "group", group), data -> {
            final String invite = data.optString("invite");
            new AlertDialog.Builder(this).setTitle("Convite da sala")
                .setMessage("O convite permite entrar nesta sala. Compartilhe com quem deseja convidar.")
                .setPositiveButton("Compartilhar", (dialog, which) -> startActivity(Intent.createChooser(new Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, invite), "Enviar convite")))
                .setNeutralButton("Copiar convite", (dialog, which) -> {
                    ((ClipboardManager)getSystemService(CLIPBOARD_SERVICE)).setPrimaryClip(ClipData.newPlainText("Convite Lira", invite));
                    notice("Convite copiado.");
                }).setNegativeButton("Cancelar", null).show();
        }));
        button(footer, "Configurações", this::showSettings);
        refresh();
        refreshCall();
    }

    private void checkFirstName() {
        call(object("action", "profile"), data -> {
            needsName = !data.optBoolean("name_selected");
            profileChecked = !needsName;
            if (needsName) {
                if (screen != 2) showFirstName();
            } else {
                if (screen == 2) showChat();
                refresh();
            }
        }, () -> {
            if (active) main.postDelayed(this::checkFirstName, 2000);
        });
    }

    private void showFirstName() {
        screen = 2; main.removeCallbacks(poll);
        layout("Seu nome no Lira", true);
        text(page, "Como você quer ser chamado?", 24);
        text(page, "Escolha o nome que as pessoas verão nas salas e chamadas.", 14);
        EditText name = input(page, "Seu nome", 24, false);
        button(page, "Continuar", () -> call(object("action", "save_name", "name", name.getText().toString()), ignored -> {
            needsName = false; profileChecked = true;
            ((InputMethodManager)getSystemService(INPUT_METHOD_SERVICE)).hideSoftInputFromWindow(name.getWindowToken(), 0);
            showChat(); refresh();
        }));
    }

    private void renderSnapshot(JSONObject data) {
        if (data == null) return;
        group = data.optString("room", group);
        JSONArray list = data.optJSONArray("groups");
        if (list != null && !list.toString().equals(renderedRooms)) {
            currentRooms = list; renderedRooms = list.toString(); selecting = true;
            String[] names = new String[list.length()]; int chosen = 0;
            for (int index = 0; index < list.length(); index++) {
                names[index] = list.optJSONObject(index).optString("name");
                if (list.optJSONObject(index).optString("code").equals(group)) chosen = index;
            }
            rooms.setAdapter(new ArrayAdapter<String>(this, android.R.layout.simple_spinner_dropdown_item, names) {
                private View themed(View view) { if(view instanceof TextView){style.text((TextView)view,false);((TextView)view).setTextSize(12);view.setBackgroundColor(LiraStyle.SURFACE);}return view; }
                @Override public View getView(int position, View recycled, android.view.ViewGroup parent){return themed(super.getView(position,recycled,parent));}
                @Override public View getDropDownView(int position, View recycled, android.view.ViewGroup parent){return themed(super.getDropDownView(position,recycled,parent));}
            });
            rooms.setSelection(chosen, false);
            rooms.post(() -> selecting = false);
        }
        for (int index = 0; index < currentRooms.length(); index++) if (currentRooms.optJSONObject(index).optString("code").equals(group)) {
            roomTitle.setText(currentRooms.optJSONObject(index).optString("name"));
            if (rooms.getSelectedItemPosition() != index) { selecting = true; rooms.setSelection(index, false); rooms.post(() -> selecting = false); }
        }
        status.setText(data.optString("internet_status", "Buscando participantes") + " · " + (1 + data.optJSONArray("members").length()) + " participantes");
        JSONArray members = data.optJSONArray("members");
        String localId = data.optJSONObject("local").optString("id");
        StringBuilder names = new StringBuilder("Usuários: ").append(data.optJSONObject("local").optString("name")).append(" (você)");
        for (int index = 0; members != null && index < members.length(); index++) {
            JSONObject member = members.optJSONObject(index);
            if (localId.equals(member.optString("id"))) continue;
            names.append(" · ");
            names.append(member.optString("name"));
        }
        participants.setText(names.toString());
        JSONArray messages = data.optJSONArray("messages"); StringBuilder content = new StringBuilder();
        for (int index = 0; messages != null && index < messages.length(); index++) {
            JSONObject message = messages.optJSONObject(index);
            content.append(message.optJSONObject("author").optString("name")).append(": ").append(message.optString("text"));
            if (message.optBoolean("local_only")) content.append(" · Só neste nó");
            content.append("\n\n");
        }
        String next = content.length() == 0 ? "Ainda sem mensagens" : content.toString();
        if (!next.equals(renderedMessages)) { history.setText(next); renderedMessages = next; }
    }

    private void createRoom() {
        LinearLayout form = new LinearLayout(this); form.setOrientation(LinearLayout.VERTICAL); form.setPadding(dp(20), dp(8), dp(20), dp(8));
        EditText name = input(form, "Nome da sala", 64, false);
        AlertDialog dialog = new AlertDialog.Builder(this).setTitle("Criar sala").setView(form)
            .setPositiveButton("Criar", null).setNegativeButton("Cancelar", null).create();
        dialog.setOnShowListener(ignored -> dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener(view ->
            call(object("action", "create", "name", name.getText().toString()), data -> { group = data.optString("group"); dialog.dismiss(); refresh(); })));
        dialog.show();
    }
    private void joinRoom() {
        LinearLayout form = new LinearLayout(this); form.setOrientation(LinearLayout.VERTICAL); form.setPadding(dp(20), dp(8), dp(20), dp(8));
        EditText invite = input(form, "Link de convite", 34000, true); invite.setMaxLines(5);
        AlertDialog dialog = new AlertDialog.Builder(this).setTitle("Entrar com convite").setView(form)
            .setPositiveButton("Entrar", null).setNegativeButton("Cancelar", null).create();
        dialog.setOnShowListener(ignored -> dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener(view ->
            call(object("action", "join", "invite", invite.getText().toString()), data -> { group = data.optString("group"); dialog.dismiss(); refresh(); })));
        dialog.show();
    }

    private void showSettings() {
        screen = 1; layout("Configurações", true);
        button(page, "Voltar ao chat", this::showChat);
        text(page,"Aparência",20);
        LinearLayout themes = new LinearLayout(this); themes.setOrientation(LinearLayout.HORIZONTAL); page.addView(themes);
        String[] themeNames = {"Noite","Dia","Natureza"};
        for(int index=0;index<themeNames.length;index++) { final int chosen=index; Button theme=button(themes,themeNames[index],()-> {getSharedPreferences("appearance",MODE_PRIVATE).edit().putInt("theme",chosen).apply();style=new LiraStyle(this);showSettings();});if(index==style.index)theme.setText("✓ "+themeNames[index]); }
        identity = text(page, "Perfil", 18);
        EditText name = input(page, "Seu nome", 24, false);
        call(object("action", "profile"), data -> { if (screen == 1) name.setText(data.optString("name")); });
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
        text(page, "Rede P2P e catálogos", 20);
        text(page, "A sincronização é automática quando o catálogo muda.", 14);
        catalogSummary = text(page, "Carregando catálogos…", 13);
        sourceList = new LinearLayout(this); sourceList.setOrientation(LinearLayout.VERTICAL); page.addView(sourceList);
        call(object("action", "catalogs"), data -> {
            if (screen != 1) return;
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
            button(page, "Sair desta sala", () -> new AlertDialog.Builder(this).setTitle("Sair da sala?")
                .setMessage("Você precisará de um convite para entrar novamente.").setNegativeButton("Cancelar", null)
                .setPositiveButton("Sair", (dialog, which) -> call(object("action", "leave", "group", group), ignored -> { group = null; showChat(); })).show());
        });
        refresh();
    }
    private boolean audioFixture() { return !BackgroundCallsService.fixtureCatalog(this, getIntent()).isEmpty(); }
    private void joinCall() {
        if(group == null)return;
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
        if(!ready || screen!=0)return;
        String failure=CallAudio.takeFailure(); if(failure!=null)notice(failure);
        call(object("action","call_state"),this::renderCall);
    }
    private void renderCall(JSONObject data) {
        callState=data;
        if(screen!=0 || data==null || callStatus==null)return;
        boolean joined=data.optBoolean("active");
        joinCall.setVisibility(joined ? View.GONE : View.VISIBLE);
        leaveCall.setVisibility(joined ? View.VISIBLE : View.GONE);
        micButton.setVisibility(joined ? View.VISIBLE : View.GONE);muteButton.setVisibility(joined ? View.VISIBLE : View.GONE);
        micButton.setText(data.optBoolean("microphone") ? "Silenciar microfone" : "Ativar microfone");micButton.setContentDescription(micButton.getText());
        muteButton.setText(data.optBoolean("output_muted") ? "Ativar saída" : "Silenciar saída");muteButton.setContentDescription(muteButton.getText());
        StringBuilder description=new StringBuilder(joined ? "Chamada conectada · "+data.optInt("connected")+" pares" : "Chamada de voz · microfone desligado ao entrar");
        JSONArray peers=data.optJSONArray("peers");
        for(int index=0;peers!=null && index<peers.length();index++)description.append("\n").append(peers.optJSONObject(index).optString("name")).append(peers.optJSONObject(index).optDouble("level")>0.01 ? " · voz recebida" : "");
        callStatus.setText(description);callStatus.setTextColor(joined ? LiraStyle.ONLINE : style.muted);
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
        call(object("action", "configure", "config", catalogConfig), ignored -> { notice("Configurações salvas."); refresh(); }, () -> call(object("action", "catalogs"), data -> { if (screen == 1) { catalogConfig = data.optJSONObject("config"); renderSources(); } }));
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
    private void notice(String message) { if (!isDestroyed()) Toast.makeText(this, message, Toast.LENGTH_LONG).show(); }
    private void call(JSONObject request, Consumer<JSONObject> success) { call(request, success, () -> {}); }
    private void call(JSONObject request, Consumer<JSONObject> success, Runnable failed) {
        if (isDestroyed()) return;
        final String encoded = request.toString();
        network.execute(() -> {
            try {
                JSONObject response = new JSONObject(NativeCore.request(encoded));
                main.post(() -> {
                    if (isDestroyed()) return;
                    if (response.optBoolean("ok")) success.accept(response.optJSONObject("data"));
                    else { notice(response.optString("error", "Não foi possível concluir.")); failed.run(); }
                });
            } catch (Exception error) { main.post(() -> { if (!isDestroyed()) { notice("Não foi possível acessar a rede."); failed.run(); } }); }
        });
    }
    private static JSONObject object(Object... items) { JSONObject value = new JSONObject(); for (int index = 0; index < items.length; index += 2) put(value, (String)items[index], items[index + 1]); return value; }
    private static void put(JSONObject value, String key, Object item) { try { if (item != null) value.put(key, item); } catch (JSONException error) { throw new IllegalArgumentException(error); } }
    private static JSONObject cloneJson(JSONObject value) { try { return new JSONObject(value.toString()); } catch (JSONException error) { throw new IllegalArgumentException(error); } }
}
