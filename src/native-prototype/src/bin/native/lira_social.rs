//! Salas disponíveis, amigos e conta do Lira normal na UI nativa
//! (egui, sem mapa 2D). Controlador + telas; o núcleo fica em
//! `lira_clean::lira_compat::{hub, friends, friends_transport}` e
//! `lira_clean::account`. As amizades antigas (libp2p) seguem em
//! `app.rs` sem alteração — esta é a tela separada do Lira normal.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Color32, RichText};
use lira_clean::account::{
    AccountClient, AccountError, AccountState, ClientRepository, OtpKind, Session, reconcile,
};
use lira_clean::lira_compat::friends::{
    DmMessage, DmWire, FriendRequest, FriendsStore, Presence, Receipt, RequestStatus, is_user_id,
};
use lira_clean::lira_compat::friends_transport::{
    FriendsConfig, FriendsEvent, FriendsHandle, spawn_friends,
};
use lira_clean::lira_compat::hub::{
    HubEvent, HubHandle, RelayStatus, invite_for_room, relay_badges, spawn_hub_client,
};
use lira_clean::lira_compat::{
    IceServer, ParsedInvite, VerifiedRoomAnnouncement, b64url_encode, random_uuid_v4,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc as tokio_mpsc;

use crate::app::style::{self, Theme};
use crate::lira_room;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Rooms,
    Friends,
}

#[derive(Clone, Default)]
pub struct Overrides {
    pub hub_url: Option<String>,
    pub signaling_url: Option<String>,
    pub ice_servers: Option<Vec<IceServer>>,
    pub ice_relay_only: bool,
    pub account_url: Option<String>,
    /// Semeia amigo/pedido/DM fictícios para captura local documentada
    /// (só com `--fixture-lira-seed`, exige fixture+mute).
    pub seed_fixture: bool,
}

/// Sala compat atual, para presença e room-entry.
#[derive(Clone)]
pub struct RoomContext {
    pub code: String,
    pub name: Option<String>,
    pub host_peer_id: String,
    pub host_fingerprint: Option<String>,
}

pub enum Action {
    JoinParsed(ParsedInvite),
    JoinInvite(String),
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

fn now_secs() -> i64 {
    now_ms() / 1000
}

fn last_seen_pt(last_seen: i64, now: i64) -> String {
    if last_seen <= 0 {
        return "visto por último: nunca".to_string();
    }
    let minutes = (now - last_seen).max(0) / 60_000;
    if minutes < 1 {
        "visto por último: agora há pouco".to_string()
    } else if minutes < 60 {
        format!("visto por último: há {minutes} min")
    } else if minutes < 60 * 24 {
        format!("visto por último: há {} h", minutes / 60)
    } else {
        format!("visto por último: há {} d", minutes / (60 * 24))
    }
}

// ---------------------------------------------------------------- conta

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountMode {
    SignIn,
    SignUp,
    Confirm,
    Forgot,
    VerifyRecovery,
    NewPassword,
}

impl AccountMode {
    fn submit_label(self) -> &'static str {
        match self {
            Self::SignIn => "Entrar",
            Self::SignUp => "Criar conta",
            Self::Confirm => "Confirmar e-mail",
            Self::Forgot => "Enviar código de recuperação",
            Self::VerifyRecovery => "Verificar código",
            Self::NewPassword => "Salvar nova senha",
        }
    }

    fn needs_password(self) -> bool {
        matches!(self, Self::SignIn | Self::SignUp | Self::NewPassword)
    }

    fn needs_token(self) -> bool {
        matches!(self, Self::Confirm | Self::VerifyRecovery)
    }
}

enum AccountResult {
    /// Sessão nova (entrar/criar/verificar) + modo seguinte.
    SignedIn(Session, AccountMode),
    /// Só troca de modo com aviso (ex.: código enviado).
    Mode(AccountMode, String),
    PasswordUpdated,
    Synced(SyncApplied),
    Error(String),
}

struct SyncApplied {
    session: Session,
    pulled: Vec<(String, Option<serde_json::Value>)>,
    checkpoints: lira_clean::account::Checkpoints,
    complete: bool,
}

struct AccountUi {
    mode: AccountMode,
    email: String,
    password: String,
    token: String,
    show_password: bool,
    busy: bool,
    error: String,
    notice: String,
    status: String,
    state: AccountState,
    results_tx: Sender<AccountResult>,
    results_rx: Receiver<AccountResult>,
    sync_queued: bool,
    last_sync_attempt: Option<Instant>,
}

impl AccountUi {
    fn new(profile_dir: &std::path::Path) -> Self {
        let (results_tx, results_rx) = mpsc::channel();
        let state = AccountState::load(profile_dir);
        let status = if state.session.is_some() {
            "Aguardando sincronização.".to_string()
        } else {
            String::new()
        };
        Self {
            mode: AccountMode::SignIn,
            email: state
                .session
                .as_ref()
                .map(|session| session.email.clone())
                .unwrap_or_default(),
            password: String::new(),
            token: String::new(),
            show_password: false,
            busy: false,
            error: String::new(),
            notice: String::new(),
            status,
            state,
            results_tx,
            results_rx,
            sync_queued: false,
            last_sync_attempt: None,
        }
    }

    fn change_mode(&mut self, mode: AccountMode) {
        self.mode = mode;
        self.password.clear();
        self.token.clear();
        self.show_password = false;
        self.error.clear();
    }
}

/// Sincroniza (bloqueante, thread própria): refresh preventivo ou em
/// 401 uma vez, reconcile dos itens suportados.
fn sync_blocking(
    client: &AccountClient,
    session: Session,
    checkpoints: lira_clean::account::Checkpoints,
    local: BTreeMap<String, Option<serde_json::Value>>,
) -> Result<SyncApplied, AccountError> {
    let mut session = session;
    if session.needs_refresh(now_secs()) {
        session = client.refresh(&session, now_secs())?;
    }
    let attempt =
        |session: &Session| reconcile(&local, &ClientRepository { client, session }, &checkpoints);
    let outcome = match attempt(&session) {
        Ok(outcome) => outcome,
        Err(error) if error.is_unauthorized() => {
            session = client.refresh(&session, now_secs())?;
            attempt(&session)?
        }
        Err(error) => return Err(error),
    };
    Ok(SyncApplied {
        session,
        pulled: outcome.pulled,
        checkpoints: outcome.checkpoints,
        complete: outcome.complete,
    })
}

// ------------------------------------------------------------- controlador

pub struct Social {
    profile_dir: PathBuf,
    overrides: Overrides,
    store: FriendsStore,
    pub notice: String,
    // Hub de salas
    hub: Option<HubHandle>,
    hub_rx: Option<tokio_mpsc::Receiver<HubEvent>>,
    hub_status: RelayStatus,
    emqx_status: RelayStatus,
    hivemq_status: RelayStatus,
    hub_error: Option<String>,
    rooms: Vec<VerifiedRoomAnnouncement>,
    rooms_search: String,
    rooms_loaded: bool,
    // Amigos
    friends: Option<FriendsHandle>,
    friends_rx: Option<tokio_mpsc::Receiver<FriendsEvent>>,
    signaling: bool,
    online: BTreeSet<String>,
    authenticated: BTreeSet<String>,
    presence: BTreeMap<String, Presence>,
    selected_friend: Option<String>,
    dm_text: String,
    add_user_id: String,
    add_name: String,
    join_busy: Option<String>,
    /// Flush adiado: espera o handshake E2EE antes de mandar DM de
    /// bootstrap, para o outro lado não bloquear como downgrade.
    flush_at: Vec<(String, Instant)>,
    pending_actions: Vec<Action>,
    pending_profile_name: Option<String>,
    last_presence_signature: String,
    link_user_id: String,
    // Conta
    account: AccountUi,
}

impl Social {
    pub fn new(
        profile_dir: PathBuf,
        overrides: Overrides,
        runtime: &Handle,
        my_name: &str,
    ) -> Self {
        let mut store = FriendsStore::load_or_create(&profile_dir)
            .unwrap_or_else(|_| FriendsStore::new("u-aaaaaaaaaaaaaaaaaaaa".to_string()));
        let mut presence = BTreeMap::new();
        if overrides.seed_fixture {
            seed_fixture(&mut store, &mut presence);
            let _ = store.save(&profile_dir);
        }
        let account = AccountUi::new(&profile_dir);
        let mut social = Self {
            profile_dir,
            overrides,
            store,
            notice: String::new(),
            hub: None,
            hub_rx: None,
            hub_status: RelayStatus::Disconnected,
            emqx_status: RelayStatus::Disconnected,
            hivemq_status: RelayStatus::Disconnected,
            hub_error: None,
            rooms: Vec::new(),
            rooms_search: String::new(),
            rooms_loaded: false,
            friends: None,
            friends_rx: None,
            signaling: false,
            online: BTreeSet::new(),
            authenticated: BTreeSet::new(),
            presence,
            selected_friend: None,
            dm_text: String::new(),
            add_user_id: String::new(),
            add_name: String::new(),
            join_busy: None,
            flush_at: Vec::new(),
            pending_actions: Vec::new(),
            pending_profile_name: None,
            last_presence_signature: String::new(),
            link_user_id: String::new(),
            account,
        };
        social.start_friends(runtime, my_name, None);
        if social.account.state.session.is_some() {
            social.account.sync_queued = true;
        }
        social
    }

    pub fn user_id(&self) -> &str {
        &self.store.user_id
    }

    /// Participante da sala que ainda pode receber pedido de amizade.
    pub fn can_add(&self, user_id: &str) -> bool {
        is_user_id(user_id) && user_id != self.store.user_id && !self.store.is_friend(user_id)
    }

    pub fn take_profile_name(&mut self) -> Option<String> {
        self.pending_profile_name.take()
    }

    fn save_store(&mut self) {
        if let Err(error) = self.store.save(&self.profile_dir) {
            self.notice = error;
        }
    }

    fn pinned(&self) -> BTreeMap<String, String> {
        self.store
            .friends
            .values()
            .filter_map(|record| {
                record
                    .identity_fingerprint
                    .clone()
                    .map(|fingerprint| (record.user_id.clone(), fingerprint))
            })
            .collect()
    }

    fn sync_contacts(&self) {
        if let Some(friends) = &self.friends {
            friends.set_contacts(
                self.store.friends.keys().cloned().collect(),
                self.store.contacts(),
                self.pinned(),
            );
        }
    }

    fn start_friends(&mut self, runtime: &Handle, my_name: &str, room: Option<&RoomContext>) {
        if self.friends.is_some() {
            return;
        }
        let identity = match lira_room::load_or_create_identity(&self.profile_dir) {
            Ok(identity) => identity,
            Err(error) => {
                self.notice = error;
                return;
            }
        };
        let (events_tx, events_rx) = tokio_mpsc::channel::<FriendsEvent>(256);
        let config = FriendsConfig {
            user_id: self.store.user_id.clone(),
            identity,
            signaling_url: self.overrides.signaling_url.clone(),
            ice_servers: self.overrides.ice_servers.clone(),
            ice_relay_only: self.overrides.ice_relay_only,
            friends: self.store.friends.keys().cloned().collect(),
            contacts: self.store.contacts(),
            pinned: self.pinned(),
            presence: Presence::local(
                &self.store.user_id,
                my_name,
                room.map(|room| {
                    (
                        room.code.as_str(),
                        room.name.as_deref().unwrap_or(room.code.as_str()),
                    )
                }),
                now_ms(),
            ),
        };
        self.link_user_id = self.store.user_id.clone();
        let _guard = runtime.enter();
        self.friends = Some(spawn_friends(config, events_tx));
        self.friends_rx = Some(events_rx);
    }

    fn restart_friends(&mut self, runtime: &Handle, my_name: &str) {
        if let Some(friends) = self.friends.take() {
            friends.stop();
        }
        self.friends_rx = None;
        self.online.clear();
        self.authenticated.clear();
        self.presence.clear();
        self.start_friends(runtime, my_name, None);
    }

    /// Abre/fecha o Hub conforme a tela (refresh só com ela aberta).
    pub fn set_screen(&mut self, screen: Option<Screen>, runtime: &Handle) {
        match screen {
            Some(Screen::Rooms) => {
                if self.hub.is_none() {
                    let (events_tx, events_rx) = tokio_mpsc::channel::<HubEvent>(64);
                    let _guard = runtime.enter();
                    self.hub = Some(spawn_hub_client(self.overrides.hub_url.clone(), events_tx));
                    self.hub_rx = Some(events_rx);
                    self.hub_status = RelayStatus::Connecting;
                } else if let Some(hub) = &self.hub {
                    hub.query_now();
                }
            }
            _ => {
                if let Some(hub) = self.hub.take() {
                    hub.stop();
                }
                self.hub_rx = None;
                self.hub_status = RelayStatus::Disconnected;
            }
        }
    }

    pub fn poll(
        &mut self,
        runtime: &Handle,
        my_name: &str,
        room: Option<RoomContext>,
    ) -> Vec<Action> {
        if self.link_user_id != self.store.user_id {
            self.restart_friends(runtime, my_name);
        }
        self.poll_hub();
        self.poll_friends(runtime, my_name, room.as_ref());
        self.poll_account(my_name);
        // Presença publicada acompanha nome/sala.
        let signature = format!(
            "{my_name}|{}",
            room.as_ref().map_or("", |room| room.code.as_str())
        );
        if signature != self.last_presence_signature {
            self.last_presence_signature = signature;
            if let Some(friends) = &self.friends {
                friends.set_presence(Presence::local(
                    &self.store.user_id,
                    my_name,
                    room.as_ref().map(|room| {
                        (
                            room.code.as_str(),
                            room.name.as_deref().unwrap_or(room.code.as_str()),
                        )
                    }),
                    now_ms(),
                ));
            }
            if self.account.state.session.is_some() {
                self.account.sync_queued = true;
            }
        }
        std::mem::take(&mut self.pending_actions)
    }

    fn poll_hub(&mut self) {
        let Some(rx) = &mut self.hub_rx else { return };
        while let Ok(event) = rx.try_recv() {
            match event {
                HubEvent::RelayStatus(name, status) => {
                    match name {
                        "EMQX" => self.emqx_status = status,
                        "HiveMQ" => self.hivemq_status = status,
                        _ => {}
                    }
                    if status == RelayStatus::Connected {
                        self.rooms_loaded = true;
                    }
                }
                HubEvent::Status(status) => {
                    self.hub_status = status;
                    if status == RelayStatus::Connected {
                        self.hub_error = None;
                        self.rooms_loaded = true;
                    }
                }
                HubEvent::Rooms(rooms) => {
                    self.rooms = rooms;
                    self.rooms_loaded = true;
                }
                HubEvent::Error(error) => {
                    self.hub_error = Some(error);
                }
            }
        }
    }

    fn flush_pending(&mut self, runtime: &Handle, user_id: &str, my_name: &str) {
        let Some(friends) = self.friends.clone() else {
            return;
        };
        // Pedidos pendentes/respostas e DMs ainda só "sent" (7 dias),
        // como o flushPendingFor do Lira; o outro lado dedupe por id.
        let mut wires: Vec<DmWire> = Vec::new();
        for request in self.store.requests.clone() {
            let involves = request.from_user_id == user_id || request.to_user_id == user_id;
            if !involves {
                continue;
            }
            let mine_to_send = (request.from_user_id == self.store.user_id
                && request.status == RequestStatus::Pending)
                || (request.to_user_id == self.store.user_id
                    && request.status != RequestStatus::Pending);
            if mine_to_send {
                wires.push(self.store.request_dm(&request, my_name, now_ms()));
            }
        }
        let cutoff = now_ms() - 7 * 24 * 60 * 60 * 1000;
        for message in self.store.thread(user_id) {
            if message.mine
                && message.status == "sent"
                && message.timestamp >= cutoff
                && message.friend_request.is_none()
            {
                wires.push(DmWire {
                    id: message.id.clone(),
                    sender_id: self.store.user_id.clone(),
                    sender_name: my_name.to_string(),
                    recipient_id: user_id.to_string(),
                    content: message.content.clone(),
                    timestamp: message.timestamp,
                    friend_request: None,
                });
            }
        }
        if wires.is_empty() {
            return;
        }
        let user_id = user_id.to_string();
        runtime.spawn(async move {
            for wire in wires {
                let _ = friends.send_dm(&user_id, wire).await;
            }
        });
    }

    fn poll_friends(&mut self, runtime: &Handle, my_name: &str, room: Option<&RoomContext>) {
        let mut events = Vec::new();
        if let Some(rx) = &mut self.friends_rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            match event {
                FriendsEvent::Signaling(connected) => {
                    self.signaling = connected;
                }
                FriendsEvent::LinkOpen { user_id } => {
                    self.online.insert(user_id.clone());
                    if !self.authenticated.contains(&user_id) {
                        self.flush_at
                            .push((user_id, Instant::now() + Duration::from_secs(4)));
                    }
                }
                FriendsEvent::LinkClose { user_id } => {
                    self.online.remove(&user_id);
                    self.authenticated.remove(&user_id);
                    self.presence.remove(&user_id);
                    self.store.touch_last_seen(&user_id, now_ms());
                    self.save_store();
                }
                FriendsEvent::Authenticated {
                    user_id,
                    identity_key,
                    fingerprint,
                } => {
                    self.authenticated.insert(user_id.clone());
                    self.flush_at.retain(|(pending, _)| pending != &user_id);
                    self.store
                        .pin_identity(&user_id, &identity_key, &fingerprint);
                    self.save_store();
                    self.sync_contacts();
                    self.flush_pending(runtime, &user_id, my_name);
                }
                FriendsEvent::Presence { user_id, presence } => match presence {
                    Some(presence) => {
                        if let Some(record) = self.store.friends.get_mut(&user_id)
                            && !presence.name.is_empty()
                        {
                            record.name = presence.name.clone();
                        }
                        self.presence.insert(user_id, presence);
                    }
                    None => {
                        self.presence.remove(&user_id);
                    }
                },
                FriendsEvent::Dm {
                    user_id,
                    message,
                    encrypted: _,
                } => {
                    self.on_dm(runtime, &user_id, message);
                }
                FriendsEvent::Receipt { user_id, receipt } => {
                    self.store.apply_receipt(&user_id, &receipt);
                    self.save_store();
                }
                FriendsEvent::RoomEntryRequest {
                    user_id,
                    request_id,
                    room_code,
                } => {
                    self.on_room_entry_request(&user_id, &request_id, &room_code, room);
                }
                FriendsEvent::Error(error) => {
                    self.notice = error;
                }
            }
        }
        let now = Instant::now();
        let due: Vec<String> = self
            .flush_at
            .iter()
            .filter(|(_, at)| *at <= now)
            .map(|(user_id, _)| user_id.clone())
            .collect();
        self.flush_at.retain(|(_, at)| *at > now);
        for user_id in due {
            if self.online.contains(&user_id) {
                self.flush_pending(runtime, &user_id, my_name);
            }
        }
    }

    fn on_dm(&mut self, runtime: &Handle, user_id: &str, message: DmWire) {
        if let Some(request) = &message.friend_request {
            let changed = self.store.ingest_request(request.clone(), now_ms());
            if changed.is_some() {
                self.save_store();
                self.sync_contacts();
                self.account.sync_queued = true;
                if request.status == RequestStatus::Pending
                    && request.to_user_id == self.store.user_id
                {
                    self.notice = format!(
                        "{} enviou uma solicitação de amizade. Abra Amigos do Lira para responder.",
                        request.from_user_name
                    );
                }
            }
            return;
        }
        let added = self.store.push_message(DmMessage {
            id: message.id.clone(),
            peer_user_id: user_id.to_string(),
            mine: false,
            sender_name: message.sender_name.clone(),
            content: message.content.clone(),
            timestamp: message.timestamp,
            status: "delivered".to_string(),
            friend_request: None,
        });
        if added {
            self.save_store();
            // Recibo de entrega (cifrado se houver sessão).
            if let Some(friends) = self.friends.clone() {
                let receipt = Receipt {
                    message_id: Some(message.id.clone()),
                    message_ids: Vec::new(),
                    status: "delivered".to_string(),
                    timestamp: now_ms(),
                    up_to_timestamp: Some(message.timestamp),
                };
                let user_id = user_id.to_string();
                runtime.spawn(async move {
                    let _ = friends.send_receipt(&user_id, receipt).await;
                });
            }
            if self.selected_friend.as_deref() != Some(user_id) {
                self.notice = format!("Mensagem de {} em Amigos do Lira.", message.sender_name);
            }
        }
    }

    fn on_room_entry_request(
        &mut self,
        user_id: &str,
        request_id: &str,
        room_code: &str,
        room: Option<&RoomContext>,
    ) {
        use lira_clean::lira_compat::friends::RoomEntry;
        let Some(friends) = &self.friends else { return };
        let packet = if !self.store.is_friend(user_id) {
            RoomEntry::ResponseError {
                request_id: request_id.to_string(),
                error: "not-friends".to_string(),
            }
        } else if room.is_none_or(|room| room.code != room_code) {
            RoomEntry::ResponseError {
                request_id: request_id.to_string(),
                error: "room-changed".to_string(),
            }
        } else if let Some(room) = room
            && let Some(host_fp) = &room.host_fingerprint
        {
            // Convite online sem direct: host + fingerprint provado.
            let payload = serde_json::json!({
                "version": 1,
                "room": room.code,
                "signaling": "render",
                "hostPeerId": room.host_peer_id,
                "hostKeyFp": host_fp,
            });
            RoomEntry::ResponseInvite {
                request_id: request_id.to_string(),
                invite: format!("LIRA-ALL:{}", b64url_encode(payload.to_string().as_bytes())),
            }
        } else {
            RoomEntry::ResponseError {
                request_id: request_id.to_string(),
                error: "route-unavailable".to_string(),
            }
        };
        friends.respond_room_entry(user_id, packet);
    }

    /// Adiciona amigo por userId (disca direto; o pedido vai como DM).
    pub fn add_friend(
        &mut self,
        runtime: &Handle,
        user_id: &str,
        name: &str,
        my_name: &str,
    ) -> Result<(), String> {
        let user_id = user_id.trim();
        if !is_user_id(user_id) {
            return Err(
                "Código de amigo inválido. Ele tem o formato u- seguido de 20 letras/números."
                    .to_string(),
            );
        }
        if user_id == self.store.user_id {
            return Err("Esse é o seu próprio código de amigo.".to_string());
        }
        if self.store.is_friend(user_id) {
            self.selected_friend = Some(user_id.to_string());
            return Err("Vocês já são amigos.".to_string());
        }
        let request = self
            .store
            .outgoing_request(user_id, name, my_name, now_ms())
            .ok_or_else(|| "Não foi possível criar o pedido de amizade.".to_string())?;
        self.save_store();
        self.sync_contacts();
        if let Some(friends) = &self.friends {
            friends.dial(user_id);
        }
        if self.authenticated.contains(user_id) {
            self.flush_pending(runtime, user_id, my_name);
        } else {
            // Espera o handshake; o flush adiado cobre peer sem E2EE.
            self.flush_at
                .push((user_id.to_string(), Instant::now() + Duration::from_secs(4)));
        }
        self.selected_friend = Some(user_id.to_string());
        self.notice = format!(
            "Pedido de amizade enviado para {}.",
            if request.to_user_name.is_empty() {
                user_id
            } else {
                &request.to_user_name
            }
        );
        Ok(())
    }

    fn respond_request(
        &mut self,
        runtime: &Handle,
        request: &FriendRequest,
        accept: bool,
        my_name: &str,
    ) {
        if self
            .store
            .respond_request(&request.request_id, accept, now_ms())
            .is_some()
        {
            self.save_store();
            self.sync_contacts();
            self.account.sync_queued = true;
            self.flush_pending(runtime, &request.from_user_id, my_name);
            if accept {
                self.selected_friend = Some(request.from_user_id.clone());
                self.notice = format!("Você e {} agora são amigos.", request.from_user_name);
            }
        }
    }

    fn remove_friend(&mut self, user_id: &str) {
        if self.store.remove_friend(user_id) {
            self.save_store();
            self.sync_contacts();
            self.presence.remove(user_id);
            self.online.remove(user_id);
            if let Some(friends) = &self.friends {
                friends.disconnect(user_id);
            }
            if self.selected_friend.as_deref() == Some(user_id) {
                self.selected_friend = None;
            }
            self.account.sync_queued = true;
            self.notice = "Amigo removido só deste aparelho.".to_string();
        }
    }

    fn send_dm(&mut self, runtime: &Handle, user_id: &str, my_name: &str) {
        let content = self.dm_text.trim().to_string();
        if content.is_empty() || content.chars().count() > 4000 {
            return;
        }
        let Ok(uuid) = random_uuid_v4() else { return };
        let message = DmMessage {
            id: format!("dm-{uuid}"),
            peer_user_id: user_id.to_string(),
            mine: true,
            sender_name: my_name.to_string(),
            content: content.clone(),
            timestamp: now_ms(),
            status: "sent".to_string(),
            friend_request: None,
        };
        self.store.push_message(message.clone());
        self.save_store();
        self.dm_text.clear();
        if let Some(friends) = self.friends.clone() {
            let wire = DmWire {
                id: message.id,
                sender_id: self.store.user_id.clone(),
                sender_name: my_name.to_string(),
                recipient_id: user_id.to_string(),
                content,
                timestamp: message.timestamp,
                friend_request: None,
            };
            let user_id = user_id.to_string();
            runtime.spawn(async move {
                let _ = friends.send_dm(&user_id, wire).await;
            });
        }
    }

    fn join_friend_room(&mut self, runtime: &Handle, user_id: &str) {
        let Some(presence) = self.presence.get(user_id).cloned() else {
            self.notice = "Seu amigo está offline.".to_string();
            return;
        };
        let Some(room_code) = presence.room_code.clone().filter(|_| presence.in_room) else {
            self.notice = "Seu amigo não está numa sala agora.".to_string();
            return;
        };
        // Sala no Hub: entra direto pelo anúncio assinado.
        if let Some(room) = self.rooms.iter().find(|room| room.room_code == room_code) {
            self.pending_actions
                .push(Action::JoinParsed(invite_for_room(room)));
            return;
        }
        let Some(friends) = self.friends.clone() else {
            return;
        };
        self.join_busy = Some(user_id.to_string());
        let (tx, rx) = mpsc::channel::<Result<String, String>>();
        let user = user_id.to_string();
        runtime.spawn(async move {
            let result = friends.request_room_entry(&user, &room_code).await;
            let _ = tx.send(result);
        });
        // Espera curta sem travar a UI: resultado via thread ponte.
        let results_tx = self.account.results_tx.clone();
        std::thread::spawn(move || {
            if let Ok(result) = rx.recv() {
                let _ = results_tx.send(match result {
                    Ok(invite) => {
                        AccountResult::Mode(AccountMode::SignIn, format!("__join_invite__{invite}"))
                    }
                    Err(error) => AccountResult::Error(error),
                });
            }
        });
    }

    // ------------------------------------------------------------ conta

    fn account_client(&self) -> Result<AccountClient, String> {
        match &self.overrides.account_url {
            Some(url) => AccountClient::with_base_url(url).map_err(|error| error.message_pt),
            None => Ok(AccountClient::new()),
        }
    }

    fn local_items(&self, my_name: &str) -> BTreeMap<String, Option<serde_json::Value>> {
        let mut items = BTreeMap::new();
        items.insert(
            "profile".to_string(),
            Some(self.store.profile_account_payload(my_name)),
        );
        for user_id in self.store.friends.keys() {
            items.insert(
                format!("friend:{user_id}"),
                self.store.friend_account_payload(user_id),
            );
        }
        for user_id in &self.store.removed_friend_ids {
            items.insert(format!("friend:{user_id}"), None);
        }
        items
    }

    fn start_sync(&mut self, my_name: &str) {
        if self.account.busy {
            self.account.sync_queued = true;
            return;
        }
        let Some(session) = self.account.state.session.clone() else {
            return;
        };
        if self.account.state.bound_to_other(&session.user_id) {
            self.account.status =
                "Este perfil local já está vinculado a outra conta. Entre com essa conta ou use um perfil separado do aplicativo."
                    .to_string();
            return;
        }
        let client = match self.account_client() {
            Ok(client) => client,
            Err(error) => {
                self.account.error = error;
                return;
            }
        };
        self.account.busy = true;
        self.account.sync_queued = false;
        self.account.last_sync_attempt = Some(Instant::now());
        self.account.status = "Sincronizando seu perfil…".to_string();
        let checkpoints = self.account.state.checkpoints.clone();
        let local = self.local_items(my_name);
        let tx = self.account.results_tx.clone();
        std::thread::spawn(move || {
            let result = sync_blocking(&client, session, checkpoints, local);
            let _ = tx.send(match result {
                Ok(applied) => AccountResult::Synced(applied),
                Err(error) => AccountResult::Error(error.message_pt),
            });
        });
    }

    fn poll_account(&mut self, my_name: &str) {
        let mut results = Vec::new();
        while let Ok(result) = self.account.results_rx.try_recv() {
            results.push(result);
        }
        for result in results {
            match result {
                AccountResult::SignedIn(session, mode) => {
                    self.account.busy = false;
                    self.account.error.clear();
                    self.account.email = session.email.clone();
                    if self.account.state.owner.is_none() {
                        self.account.state.owner = Some(session.user_id.clone());
                    }
                    self.account.state.session = Some(session);
                    let _ = self.account.state.save(&self.profile_dir);
                    self.account.change_mode(mode);
                    self.account.status = "Aguardando sincronização.".to_string();
                    self.account.sync_queued = true;
                }
                AccountResult::Mode(mode, notice) => {
                    self.account.busy = false;
                    if let Some(invite) = notice.strip_prefix("__join_invite__") {
                        self.join_busy = None;
                        self.pending_actions
                            .push(Action::JoinInvite(invite.to_string()));
                    } else {
                        self.account.change_mode(mode);
                        self.account.notice = notice;
                    }
                }
                AccountResult::PasswordUpdated => {
                    self.account.busy = false;
                    self.account.change_mode(AccountMode::SignIn);
                    self.account.notice = "Senha atualizada.".to_string();
                    self.account.sync_queued = true;
                }
                AccountResult::Synced(applied) => {
                    self.account.busy = false;
                    self.account.error.clear();
                    self.account.state.session = Some(applied.session);
                    self.account.state.checkpoints = applied.checkpoints;
                    self.account.state.last_sync = Some(now_ms());
                    self.apply_pulled(applied.pulled, my_name);
                    // Checkpoint passa a refletir o payload local
                    // reconstruído (mesma revisão da conta).
                    let local = self.local_items(my_name);
                    for (key, payload) in &local {
                        if let Some(checkpoint) = self.account.state.checkpoints.get_mut(key) {
                            checkpoint.digest = lira_clean::account::item_digest(payload.as_ref());
                        }
                    }
                    let _ = self.account.state.save(&self.profile_dir);
                    self.account.status = if applied.complete {
                        "Seus dados estão sincronizados.".to_string()
                    } else {
                        "Aguardando sincronização.".to_string()
                    };
                    if !applied.complete {
                        self.account.sync_queued = true;
                    }
                }
                AccountResult::Error(error) => {
                    self.account.busy = false;
                    self.join_busy = None;
                    if error.contains("sessão expirou") {
                        self.account.state.session = None;
                        let _ = self.account.state.save(&self.profile_dir);
                        self.account.status = String::new();
                    } else if self.account.state.session.is_some() {
                        self.account.status =
                            "Falha na sincronização. Seus dados locais continuam disponíveis."
                                .to_string();
                    }
                    self.account.error = error;
                }
            }
        }
        if self.account.sync_queued
            && !self.account.busy
            && self.account.state.session.is_some()
            && self
                .account
                .last_sync_attempt
                .is_none_or(|at| at.elapsed() > Duration::from_secs(2))
        {
            self.start_sync(my_name);
        }
    }

    fn apply_pulled(&mut self, pulled: Vec<(String, Option<serde_json::Value>)>, my_name: &str) {
        let mut store_changed = false;
        for (key, payload) in pulled {
            if key == "profile" {
                if let Some(payload) = &payload
                    && let Some((name, account_user_id)) = self.store.apply_account_profile(payload)
                {
                    store_changed = true;
                    if !name.is_empty() && name != my_name {
                        self.pending_profile_name = Some(name);
                    }
                    // Identidade da conta vence: adota o userId do
                    // perfil (como o restoreAccountProfile do Lira) e
                    // religa o link de amigos com ele.
                    if let Some(account_user_id) = account_user_id
                        && account_user_id != self.store.user_id
                    {
                        self.store.user_id = account_user_id;
                        self.notice = "Seu código de amigo foi restaurado da conta.".to_string();
                        // O poll religa o link com o novo userId.
                        self.last_presence_signature.clear();
                    }
                }
            } else if let Some(user_id) = key.strip_prefix("friend:") {
                if self
                    .store
                    .apply_account_friend(user_id, payload.as_ref(), now_ms())
                {
                    store_changed = true;
                }
            }
        }
        if store_changed {
            self.save_store();
            self.sync_contacts();
        }
    }

    fn account_submit(&mut self) {
        if self.account.busy {
            return;
        }
        let client = match self.account_client() {
            Ok(client) => client,
            Err(error) => {
                self.account.error = error;
                return;
            }
        };
        let mode = self.account.mode;
        let email = self.account.email.clone();
        let password = std::mem::take(&mut self.account.password);
        let token = std::mem::take(&mut self.account.token);
        let session = self.account.state.session.clone();
        self.account.busy = true;
        self.account.error.clear();
        self.account.notice.clear();
        let tx = self.account.results_tx.clone();
        std::thread::spawn(move || {
            let result = match mode {
                AccountMode::SignUp => {
                    client
                        .sign_up(&email, &password, now_secs())
                        .map(|session| match session {
                            Some(session) => AccountResult::SignedIn(session, AccountMode::SignIn),
                            None => AccountResult::Mode(
                                AccountMode::Confirm,
                                "Digite o código enviado por e-mail para confirmar sua conta."
                                    .to_string(),
                            ),
                        })
                }
                AccountMode::SignIn => client
                    .sign_in(&email, &password, now_secs())
                    .map(|session| AccountResult::SignedIn(session, AccountMode::SignIn)),
                AccountMode::Confirm => client
                    .verify_otp(&email, &token, OtpKind::Email, now_secs())
                    .map(|session| AccountResult::SignedIn(session, AccountMode::SignIn)),
                AccountMode::Forgot => client.recover(&email).map(|()| {
                    AccountResult::Mode(
                        AccountMode::VerifyRecovery,
                        "Digite o código enviado por e-mail.".to_string(),
                    )
                }),
                AccountMode::VerifyRecovery => client
                    .verify_otp(&email, &token, OtpKind::Recovery, now_secs())
                    .map(|session| AccountResult::SignedIn(session, AccountMode::NewPassword)),
                AccountMode::NewPassword => match session {
                    Some(session) => client
                        .update_password(&session, &password)
                        .map(|()| AccountResult::PasswordUpdated),
                    None => Err(AccountError {
                        status: 401,
                        code: "no_session".to_string(),
                        message_pt: "Sua sessão expirou. Entre novamente.".to_string(),
                    }),
                },
            };
            let _ = tx.send(match result {
                Ok(result) => result,
                Err(error) => AccountResult::Error(error.message_pt),
            });
        });
    }

    fn account_logout(&mut self) {
        let session = self.account.state.session.take();
        let _ = self.account.state.save(&self.profile_dir);
        self.account.status = String::new();
        self.account.change_mode(AccountMode::SignIn);
        self.account.notice = "Você saiu da conta neste aparelho.".to_string();
        if let Some(session) = session
            && let Ok(client) = self.account_client()
        {
            std::thread::spawn(move || {
                let _ = client.logout(&session);
            });
        }
    }

    // --------------------------------------------------------------- telas

    pub fn render_rooms(&mut self, ui: &mut egui::Ui, theme: &Theme) -> Option<Action> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Hub de Salas Públicas")
                    .font(style::pixel(24.0))
                    .color(theme.accent),
            );
            ui.label(
                RichText::new(format!(
                    "{} {}",
                    self.rooms.len(),
                    if self.rooms.len() == 1 {
                        "sala ativa"
                    } else {
                        "salas ativas"
                    }
                ))
                .color(style::ONLINE)
                .small(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Atualizar").clicked()
                    && let Some(hub) = &self.hub
                {
                    hub.query_now();
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            for badge in relay_badges([self.emqx_status, self.hivemq_status, self.hub_status]) {
                let color = match badge.status {
                    RelayStatus::Connected => style::ONLINE,
                    RelayStatus::Connecting => theme.accent,
                    RelayStatus::Disconnected => theme.muted,
                };
                ui.label(
                    RichText::new(format!("● {} {}", badge.name, badge.status.label_pt()))
                        .color(color)
                        .small(),
                )
                .on_hover_text(badge.host);
            }
        });
        if let Some(error) = &self.hub_error {
            ui.colored_label(style::ERROR, error);
        }
        if self.hub_status == RelayStatus::Disconnected {
            ui.label(
                RichText::new("Sem conexão com o servidor de salas. Tentando reconectar…")
                    .color(theme.muted),
            );
        }
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 90.0).max(80.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.rooms_search)
                    .hint_text("Buscar por nome, host, código ou descrição…")
                    .desired_width(width),
            );
            if !self.rooms_search.is_empty() && ui.button("Limpar").clicked() {
                self.rooms_search.clear();
            }
        });
        let query = self.rooms_search.trim().to_lowercase();
        let mut rooms: Vec<VerifiedRoomAnnouncement> = self
            .rooms
            .iter()
            .filter(|room| {
                query.is_empty()
                    || room.name.to_lowercase().contains(&query)
                    || room.host_name.to_lowercase().contains(&query)
                    || room.room_code.to_lowercase().contains(&query)
                    || room.description.to_lowercase().contains(&query)
            })
            .cloned()
            .collect();
        rooms.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.room_code.cmp(&b.room_code))
        });
        egui::ScrollArea::vertical()
            .id_salt("lira-rooms")
            .show(ui, |ui| {
                if rooms.is_empty() {
                    let (title, description) = if !query.is_empty() {
                        (
                            "Nenhuma sala encontrada com esses termos.",
                            "Confira a busca ou atualize a lista.",
                        )
                    } else if !self.rooms_loaded || self.hub_status == RelayStatus::Connecting {
                        (
                            "Procurando salas públicas…",
                            "Conectando ao Hub de salas do Lira.",
                        )
                    } else {
                        (
                            "Nenhuma sala pública aberta no momento.",
                            "Salas públicas aparecem aqui quando alguém abre uma no Lira. Salas privadas e casas entram por convite: use “Entrar com convite” e cole o link.",
                        )
                    };
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(title).font(style::pixel(22.0)));
                        ui.label(RichText::new(description).color(theme.muted));
                    });
                    return;
                }
                for room in &rooms {
                    egui::Frame::new()
                        .fill(style::CONTROL)
                        .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.65)))
                        .corner_radius(10)
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let color = parse_color(&room.color).unwrap_or(theme.accent);
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(10.0, 34.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(rect, 4.0, color);
                                ui.vertical(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(&room.name)
                                                .font(style::pixel(20.0))
                                                .color(theme.ink),
                                        );
                                        ui.label(
                                            RichText::new(format!("{} online", room.player_count))
                                                .color(style::ONLINE)
                                                .small(),
                                        );
                                    });
                                    if !room.description.is_empty() {
                                        ui.label(
                                            RichText::new(&room.description).color(theme.muted),
                                        );
                                    }
                                    ui.label(
                                        RichText::new(format!(
                                            "Criado por {} · Código {}",
                                            room.host_name, room.room_code
                                        ))
                                        .color(theme.muted)
                                        .small(),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("Entrar").clicked() {
                                            action =
                                                Some(Action::JoinParsed(invite_for_room(room)));
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(6.0);
                }
            });
        action
    }

    pub fn render_friends(
        &mut self,
        ui: &mut egui::Ui,
        theme: &Theme,
        runtime: &Handle,
        my_name: &str,
        participants: &[(String, Option<String>)],
    ) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Amigos do Lira")
                    .font(style::pixel(24.0))
                    .color(theme.accent),
            );
            ui.label(
                RichText::new(if self.signaling {
                    "● conectado"
                } else {
                    "● conectando…"
                })
                .color(if self.signaling {
                    style::ONLINE
                } else {
                    theme.muted
                })
                .small(),
            );
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("Seu código:").color(theme.muted).small());
            ui.label(RichText::new(&self.store.user_id).monospace().small());
            if ui.small_button("Copiar").clicked() {
                ui.ctx().copy_text(self.store.user_id.clone());
            }
        });
        if !self.notice.is_empty() {
            ui.label(RichText::new(&self.notice).color(theme.accent).small());
        }

        // Adicionar por código
        egui::Frame::new()
            .fill(style::CONTROL)
            .corner_radius(10)
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.label(RichText::new("Adicionar amigo").strong());
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.add_user_id)
                            .hint_text("Código u-… do amigo")
                            .desired_width(230.0),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.add_name)
                            .hint_text("Nome (opcional)")
                            .desired_width(140.0),
                    );
                    if ui.button("Enviar pedido").clicked() {
                        let user_id = self.add_user_id.clone();
                        let name = self.add_name.clone();
                        match self.add_friend(runtime, &user_id, &name, my_name) {
                            Ok(()) => {
                                self.add_user_id.clear();
                                self.add_name.clear();
                            }
                            Err(error) => self.notice = error,
                        }
                    }
                });
                // Participantes da sala compat atual
                let addable: Vec<(String, String)> = participants
                    .iter()
                    .filter_map(|(name, game_id)| {
                        let game_id = game_id.clone()?;
                        (is_user_id(&game_id)
                            && game_id != self.store.user_id
                            && !self.store.is_friend(&game_id))
                        .then(|| (name.clone(), game_id))
                    })
                    .collect();
                if !addable.is_empty() {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Na sala atual").color(theme.muted).small());
                    for (name, game_id) in addable {
                        ui.horizontal(|ui| {
                            style::avatar(ui, &name, 22.0, theme);
                            ui.label(&name);
                            if ui.small_button("Adicionar").clicked()
                                && let Err(error) =
                                    self.add_friend(runtime, &game_id, &name, my_name)
                            {
                                self.notice = error;
                            }
                        });
                    }
                }
            });
        ui.add_space(6.0);

        // Pedidos recebidos
        let incoming = self.store.pending_incoming();
        if !incoming.is_empty() {
            ui.label(RichText::new("Pedidos recebidos").strong());
            for request in incoming {
                ui.horizontal(|ui| {
                    style::avatar(ui, &request.from_user_name, 24.0, theme);
                    ui.label(format!("{} quer ser seu amigo", request.from_user_name));
                    if ui.button("Aceitar").clicked() {
                        self.respond_request(runtime, &request, true, my_name);
                    }
                    if ui.button("Recusar").clicked() {
                        self.respond_request(runtime, &request, false, my_name);
                    }
                });
            }
            ui.add_space(4.0);
        }
        let outgoing = self.store.pending_outgoing();
        if !outgoing.is_empty() {
            ui.label(RichText::new("Pedidos enviados").strong());
            for request in outgoing {
                ui.label(
                    RichText::new(format!(
                        "Aguardando {} aceitar…",
                        if request.to_user_name.is_empty() {
                            &request.to_user_id
                        } else {
                            &request.to_user_name
                        }
                    ))
                    .color(theme.muted),
                );
            }
            ui.add_space(4.0);
        }

        // Lista + conversa
        let friends: Vec<(String, String, i64)> = self
            .store
            .friends
            .values()
            .map(|record| {
                (
                    record.user_id.clone(),
                    record.name.clone(),
                    record.last_seen,
                )
            })
            .collect();
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(250.0);
                if friends.is_empty() {
                    ui.label(
                        RichText::new(
                            "Nenhum amigo ainda. Adicione pelo código ou a partir de uma sala.",
                        )
                        .color(theme.muted),
                    );
                }
                let now = now_ms();
                for (user_id, name, last_seen) in &friends {
                    let presence = self.presence.get(user_id);
                    let online = presence.is_some() || self.online.contains(user_id);
                    let selected = self.selected_friend.as_deref() == Some(user_id.as_str());
                    let response = ui.add_sized(
                        [250.0, 52.0],
                        egui::Button::new("").selected(selected),
                    );
                    // Conteúdo desenhado por cima do botão.
                    let rect = response.rect;
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect.shrink(6.0))
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    child.label(
                        RichText::new("●")
                            .color(if online {
                                style::ONLINE
                            } else {
                                theme.muted
                            })
                            .small(),
                    );
                    child.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(RichText::new(name).strong());
                        let detail = match presence {
                            Some(presence) if presence.in_room => format!(
                                "Na sala {}",
                                presence
                                    .room_name
                                    .clone()
                                    .or_else(|| presence.room_code.clone())
                                    .unwrap_or_default()
                            ),
                            Some(presence) => presence
                                .status_text
                                .clone()
                                .unwrap_or_else(|| "Online".to_string()),
                            None if online => "Online".to_string(),
                            None => last_seen_pt(*last_seen, now),
                        };
                        ui.label(RichText::new(detail).color(theme.muted).small());
                    });
                    if response.clicked() {
                        self.selected_friend = Some(user_id.clone());
                        self.mark_thread_read(runtime, user_id);
                    }
                }
            });
            ui.separator();
            ui.vertical(|ui| {
                let Some(selected) = self.selected_friend.clone() else {
                    ui.label(
                        RichText::new("Escolha um amigo para conversar.")
                            .color(theme.muted),
                    );
                    return;
                };
                let name = self
                    .store
                    .friends
                    .get(&selected)
                    .map(|record| record.name.clone())
                    .or_else(|| {
                        self.store.requests.iter().find_map(|request| {
                            if request.to_user_id == selected
                                && !request.to_user_name.is_empty()
                            {
                                Some(request.to_user_name.clone())
                            } else if request.from_user_id == selected {
                                Some(request.from_user_name.clone())
                            } else {
                                None
                            }
                        })
                    })
                    .unwrap_or_else(|| "Amigo".to_string());
                let presence = self.presence.get(&selected).cloned();
                ui.horizontal(|ui| {
                    style::avatar(ui, &name, 28.0, theme);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(RichText::new(&name).strong());
                        let detail = match &presence {
                            Some(presence) if presence.in_room => format!(
                                "Na sala {} ({})",
                                presence.room_name.clone().unwrap_or_default(),
                                presence.room_code.clone().unwrap_or_default()
                            ),
                            Some(_) => "Online".to_string(),
                            None => "Offline".to_string(),
                        };
                        ui.label(RichText::new(detail).color(theme.muted).small());
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    let in_room = presence.as_ref().is_some_and(|p| p.in_room);
                    if ui
                        .add_enabled(
                            in_room && self.join_busy.is_none(),
                            egui::Button::new(if self.join_busy.as_deref()
                                == Some(selected.as_str())
                            {
                                "Entrando…"
                            } else {
                                "Entrar na sala do amigo"
                            }),
                        )
                        .clicked()
                    {
                        self.join_friend_room(runtime, &selected);
                    }
                    if ui.button("Remover amigo").clicked() {
                        self.remove_friend(&selected);
                    }
                });
                let thread = self.store.thread(&selected);
                egui::ScrollArea::vertical()
                    .id_salt(("lira-dm", &selected))
                    .max_height(280.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if thread.is_empty() {
                            ui.label(
                                RichText::new("Dê um oi para começar a conversa.")
                                    .color(theme.muted),
                            );
                        }
                        for message in &thread {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(if message.mine {
                                        "Você"
                                    } else {
                                        &message.sender_name
                                    })
                                    .color(theme.accent)
                                    .strong()
                                    .small(),
                                );
                                ui.label(&message.content);
                                if message.mine {
                                    ui.label(
                                        RichText::new(match message.status.as_str() {
                                            "read" => "lida",
                                            "delivered" => "entregue",
                                            _ => "enviada",
                                        })
                                        .color(theme.muted)
                                        .small(),
                                    );
                                }
                            });
                        }
                    });
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 90.0).max(80.0);
                    let entry = ui.add(
                        egui::TextEdit::singleline(&mut self.dm_text)
                            .hint_text(format!("Mensagem para {name}"))
                            .desired_width(width),
                    );
                    let send = ui.button("Enviar").clicked()
                        || (entry.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)));
                    if send {
                        self.send_dm(runtime, &selected, my_name);
                    }
                });
                if !self.online.contains(&selected) {
                    ui.label(
                        RichText::new(
                            "Amigo offline: a mensagem fica guardada e é enviada quando ele voltar.",
                        )
                        .color(theme.muted)
                        .small(),
                    );
                }
            });
        });
    }

    fn mark_thread_read(&mut self, runtime: &Handle, user_id: &str) {
        let latest = self
            .store
            .thread(user_id)
            .iter()
            .filter(|message| !message.mine)
            .map(|message| message.timestamp)
            .max();
        if let (Some(up_to), Some(friends)) = (latest, self.friends.clone()) {
            let receipt = Receipt {
                message_id: None,
                message_ids: Vec::new(),
                status: "read".to_string(),
                timestamp: now_ms(),
                up_to_timestamp: Some(up_to),
            };
            let user_id = user_id.to_string();
            runtime.spawn(async move {
                let _ = friends.send_receipt(&user_id, receipt).await;
            });
        }
    }

    pub fn render_account(&mut self, ui: &mut egui::Ui, theme: &Theme, my_name: &str) {
        ui.label(
            RichText::new("Conta e sincronização")
                .font(style::pixel(20.0))
                .color(theme.accent),
        );
        ui.label(
            RichText::new(
                "Entre para salvar e recuperar seu perfil e suas amizades do Lira. Sem conta, tudo funciona neste aparelho.",
            )
            .color(theme.muted)
            .small(),
        );
        let account = &mut self.account;
        if let Some(session) = &account.state.session
            && account.mode != AccountMode::NewPassword
        {
            ui.label(RichText::new(&session.email).strong());
            if !account.status.is_empty() {
                ui.label(RichText::new(&account.status).color(theme.muted).small());
            }
            if let Some(last_sync) = account.state.last_sync {
                ui.label(
                    RichText::new(format!(
                        "Última sincronização: {}",
                        format_timestamp_pt(last_sync)
                    ))
                    .color(theme.muted)
                    .small(),
                );
            }
            let mut logout = false;
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!account.busy, egui::Button::new("Sincronizar agora"))
                    .clicked()
                {
                    account.sync_queued = true;
                    account.last_sync_attempt = None;
                }
                logout = ui
                    .add_enabled(!account.busy, egui::Button::new("Sair da conta"))
                    .clicked();
            });
            if logout {
                self.account_logout();
            }
        } else {
            let mode = account.mode;
            if matches!(mode, AccountMode::SignIn | AccountMode::SignUp) {
                ui.label(
                    RichText::new("Ao entrar, este perfil local será vinculado à sua conta.")
                        .color(theme.muted)
                        .small(),
                );
            } else if mode.needs_token() {
                ui.label(
                    RichText::new("Digite o código enviado por e-mail.")
                        .color(theme.muted)
                        .small(),
                );
            }
            if mode != AccountMode::NewPassword {
                ui.label("E-mail");
                ui.add(
                    egui::TextEdit::singleline(&mut account.email)
                        .desired_width(ui.available_width()),
                );
            }
            if mode.needs_password() {
                ui.label(if mode == AccountMode::NewPassword {
                    "Nova senha"
                } else {
                    "Senha"
                });
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 90.0).max(80.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut account.password)
                            .password(!account.show_password)
                            .desired_width(width),
                    );
                    if ui
                        .small_button(if account.show_password {
                            "Ocultar"
                        } else {
                            "Mostrar"
                        })
                        .clicked()
                    {
                        account.show_password = !account.show_password;
                    }
                });
            }
            if mode.needs_token() {
                ui.label("Código");
                ui.add(
                    egui::TextEdit::singleline(&mut account.token)
                        .desired_width(ui.available_width()),
                );
            }
            let busy = account.busy;
            if ui
                .add_enabled(
                    !busy,
                    egui::Button::new(if busy {
                        "Aguarde…"
                    } else {
                        mode.submit_label()
                    }),
                )
                .clicked()
            {
                self.account_submit();
            }
            ui.horizontal_wrapped(|ui| match mode {
                AccountMode::SignIn => {
                    if ui.link("Criar conta").clicked() {
                        self.account.change_mode(AccountMode::SignUp);
                    }
                    if ui.link("Confirmar e-mail").clicked() {
                        self.account.change_mode(AccountMode::Confirm);
                    }
                    if ui.link("Esqueci a senha").clicked() {
                        self.account.change_mode(AccountMode::Forgot);
                    }
                }
                AccountMode::NewPassword => {
                    if ui.link("Cancelar recuperação").clicked() {
                        self.account_logout();
                    }
                }
                _ => {
                    if ui.link("Voltar para entrar").clicked() {
                        self.account.change_mode(AccountMode::SignIn);
                    }
                }
            });
        }
        if !self.account.notice.is_empty() {
            ui.label(RichText::new(&self.account.notice).color(style::ONLINE));
        }
        if !self.account.error.is_empty() {
            ui.colored_label(style::ERROR, &self.account.error);
        }
        ui.add_space(6.0);
        egui::Frame::new()
            .fill(style::CONTROL)
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.label(RichText::new("Dados incluídos na sincronização").strong().small());
                ui.label(
                    RichText::new(format!(
                        "Perfil: {my_name} · Amigos do Lira: {}",
                        self.store.friends.len()
                    ))
                    .small(),
                );
                ui.label(
                    RichText::new(
                        "Mapas salvos, Digimons, notas e preferências da conta são preservados sem alteração pelo Clean.",
                    )
                    .color(theme.muted)
                    .small(),
                );
            });
    }
}

fn parse_color(value: &str) -> Option<Color32> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let red = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let green = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let blue = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(Color32::from_rgb(red, green, blue))
}

fn format_timestamp_pt(timestamp_ms: i64) -> String {
    // Sem crate de data na UI: mostra há quanto tempo, em pt-BR.
    let minutes = (now_ms() - timestamp_ms).max(0) / 60_000;
    if minutes < 1 {
        "agora há pouco".to_string()
    } else if minutes < 60 {
        format!("há {minutes} min")
    } else if minutes < 60 * 24 {
        format!("há {} h", minutes / 60)
    } else {
        format!("há {} d", minutes / (60 * 24))
    }
}

/// Seed documentado para captura local (fixture): amiga online numa
/// sala, pedido recebido e uma DM. Nunca roda em produção.
fn seed_fixture(store: &mut FriendsStore, presence: &mut BTreeMap<String, Presence>) {
    let bia = "u-bbbbbbbbbbbbbbbbbbbb";
    let caio = "u-cccccccccccccccccccc";
    let now = now_ms();
    store.add_friend(bia, "Bia", now - 86_400_000);
    presence.insert(
        bia.to_string(),
        Presence {
            user_id: bia.to_string(),
            game_id: Some(bia.to_string()),
            name: "Bia".to_string(),
            status: Some("available".to_string()),
            status_text: Some("Disponível".to_string()),
            status_emoji: None,
            room_code: Some("SALA1".to_string()),
            room_name: Some("Sala da Bia".to_string()),
            in_room: true,
            last_heartbeat: now,
        },
    );
    store.push_message(DmMessage {
        id: "dm-fixture-1".to_string(),
        peer_user_id: bia.to_string(),
        mine: false,
        sender_name: "Bia".to_string(),
        content: "Oi! Entra na minha sala?".to_string(),
        timestamp: now - 60_000,
        status: "delivered".to_string(),
        friend_request: None,
    });
    let request = FriendRequest {
        request_id: "freq-fixture-caio".to_string(),
        from_user_id: caio.to_string(),
        from_user_name: "Caio".to_string(),
        to_user_id: store.user_id.clone(),
        to_user_name: "Você".to_string(),
        status: RequestStatus::Pending,
    };
    if !store
        .requests
        .iter()
        .any(|existing| existing.request_id == request.request_id)
    {
        store.requests.push(request);
    }
}
