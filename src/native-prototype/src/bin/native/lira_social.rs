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
    hub_notice: Option<String>,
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
    /// Participantes na sala Lira atual (`user_id -> peer_id`), para presença
    /// online e entrega direta E2EE (`E2EE_DIRECT_ENVELOPE`) na mesma sala.
    room_peers: BTreeMap<String, String>,
    room_flushed: BTreeSet<String>,
    outbound_room_dms: Vec<(String, serde_json::Value)>,
    outbound_room_receipts: Vec<(String, serde_json::Value)>,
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
    pub requested_profile: Option<String>,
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
        let loaded = FriendsStore::load_or_create(&profile_dir);
        let load_error = loaded.as_ref().err().cloned();
        let mut store =
            loaded.unwrap_or_else(|_| FriendsStore::new("u-aaaaaaaaaaaaaaaaaaaa".to_string()));
        let mut presence = BTreeMap::new();
        if overrides.seed_fixture {
            seed_fixture(&mut store, &mut presence);
            let _ = store.save(&profile_dir);
        }
        // Perfis anteriores já guardavam o payload da conta, mas só aplicavam o nome.
        let migrate = store.created_at_ms <= 0 && store.profile_payload.is_some();
        if store.created_at_ms <= 0 && load_error.is_none() {
            store.created_at_ms = FriendsStore::path(&profile_dir)
                .metadata()
                .and_then(|m| m.created())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or_else(now_ms, |age| age.as_millis() as i64);
            let _ = store.save(&profile_dir);
        }
        let account = AccountUi::new(&profile_dir);
        let mut social = Self {
            profile_dir,
            overrides,
            store,
            notice: load_error.unwrap_or_default(),
            hub: None,
            hub_rx: None,
            hub_status: RelayStatus::Disconnected,
            emqx_status: RelayStatus::Disconnected,
            hivemq_status: RelayStatus::Disconnected,
            hub_error: None,
            hub_notice: None,
            rooms: Vec::new(),
            rooms_search: String::new(),
            rooms_loaded: false,
            friends: None,
            friends_rx: None,
            signaling: false,
            online: BTreeSet::new(),
            authenticated: BTreeSet::new(),
            presence,
            room_peers: BTreeMap::new(),
            room_flushed: BTreeSet::new(),
            outbound_room_dms: Vec::new(),
            outbound_room_receipts: Vec::new(),
            selected_friend: None,
            dm_text: String::new(),
            add_user_id: String::new(),
            add_name: String::new(),
            join_busy: None,
            flush_at: Vec::new(),
            pending_actions: Vec::new(),
            pending_profile_name: migrate.then(|| my_name.to_string()),
            requested_profile: None,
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

    pub fn is_friend(&self, user_id: &str) -> bool {
        self.store.is_friend(user_id)
    }

    pub fn take_profile_name(&mut self) -> Option<String> {
        self.pending_profile_name.take()
    }

    pub fn profile_payload(&self) -> &serde_json::Value {
        self.store
            .profile_payload
            .as_ref()
            .unwrap_or(&serde_json::Value::Null)
    }

    pub fn member_since(&self) -> i64 {
        self.store.created_at_ms
    }

    pub fn note(&self, target: &str) -> String {
        self.store
            .private_notes
            .get(&format!("{}:{target}", self.user_id()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn save_profile(
        &mut self,
        target: &str,
        note: &str,
        payload: Option<serde_json::Value>,
    ) -> Result<(), String> {
        let mut next = self.store.clone();
        let key = format!("{}:{target}", self.user_id());
        if note.trim().is_empty() {
            next.private_notes.remove(&key);
        } else {
            next.private_notes.insert(key, note.trim().to_string());
        }
        let changed = payload.is_some() && next.profile_payload != payload;
        if let Some(payload) = payload {
            next.profile_payload = Some(payload);
        }
        next.save(&self.profile_dir)?;
        self.store = next;
        if changed {
            self.last_presence_signature.clear();
        }
        Ok(())
    }

    pub fn friend_profile(&self, id: &str) -> Option<Presence> {
        let friend = self.store.friends.get(id)?;
        let mut presence = Presence::local(id, &friend.name, None, 0);
        if let Some(payload) = &friend.account_payload {
            presence.apply_profile(payload);
        }
        if let Some(live) = self.presence.get(id) {
            let mut current = live.clone();
            current.profile = current.profile.or(presence.profile);
            current.picture = current.picture.or(presence.picture);
            Some(current)
        } else {
            presence.status_text = Some(
                if self.is_online(id) {
                    "Online"
                } else {
                    "Offline"
                }
                .into(),
            );
            Some(presence)
        }
    }

    fn local_presence(&self, name: &str, room: Option<&RoomContext>) -> Presence {
        let mut presence = Presence::local(
            self.user_id(),
            name,
            room.map(|r| (r.code.as_str(), r.name.as_deref().unwrap_or(&r.code))),
            now_ms(),
        );
        presence.apply_profile(self.profile_payload());
        presence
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
            presence: self.local_presence(my_name, room),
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
                friends.set_presence(self.local_presence(my_name, room.as_ref()));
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

    pub fn is_online(&self, user_id: &str) -> bool {
        if let Some(presence) = self.presence.get(user_id) {
            return presence.status.as_deref() != Some("invisible");
        }
        self.online.contains(user_id) || self.room_peers.contains_key(user_id)
    }

    /// Atualiza os participantes na sala compat atual (`user_id -> peer_id`) e
    /// envia pedidos/DMs pendentes para quem estiver na mesma sala.
    pub fn sync_room_peers(&mut self, room_peers: BTreeMap<String, String>, my_name: &str) {
        self.room_flushed
            .retain(|user_id| room_peers.contains_key(user_id));
        let newly_present: Vec<String> = room_peers
            .keys()
            .filter(|user_id| !self.room_flushed.contains(*user_id))
            .cloned()
            .collect();
        self.room_peers = room_peers;
        for user_id in newly_present {
            self.room_flushed.insert(user_id.clone());
            self.queue_room_pending_for(&user_id, my_name);
        }
    }

    pub fn take_room_outbound(
        &mut self,
    ) -> (
        Vec<(String, serde_json::Value)>,
        Vec<(String, serde_json::Value)>,
    ) {
        (
            std::mem::take(&mut self.outbound_room_dms),
            std::mem::take(&mut self.outbound_room_receipts),
        )
    }

    fn queue_room_dm(&mut self, user_id: &str, wire: &DmWire) {
        if let Some(peer_id) = self.room_peers.get(user_id).cloned() {
            self.outbound_room_dms.push((peer_id, wire.to_value()));
        }
    }

    fn queue_room_pending_for(&mut self, user_id: &str, my_name: &str) {
        if !self.room_peers.contains_key(user_id) {
            return;
        }
        let wires = self.pending_wires_for(user_id, my_name);
        for wire in wires {
            self.queue_room_dm(user_id, &wire);
        }
    }

    /// Ingere uma DM (ou pedido/resposta de amizade) recebida pela sala via
    /// `E2EE_DIRECT_ENVELOPE` (`kind: "dm"`).
    pub fn ingest_room_dm(
        &mut self,
        runtime: &Handle,
        peer_id: &str,
        game_id: Option<&str>,
        local_room_peer_id: Option<&str>,
        mut raw: serde_json::Value,
    ) {
        let Some(user_id) = game_id
            .filter(|id| is_user_id(id))
            .map(str::to_string)
            .or_else(|| {
                raw.get("senderId")
                    .and_then(serde_json::Value::as_str)
                    .filter(|id| is_user_id(id) && *id != self.store.user_id)
                    .map(str::to_string)
            })
            .or_else(|| {
                raw.pointer("/friendRequest/fromUserId")
                    .and_then(serde_json::Value::as_str)
                    .filter(|id| is_user_id(id) && *id != self.store.user_id)
                    .map(str::to_string)
            })
            .or_else(|| {
                raw.pointer("/friendRequest/toUserId")
                    .and_then(serde_json::Value::as_str)
                    .filter(|id| is_user_id(id) && *id != self.store.user_id)
                    .map(str::to_string)
            })
        else {
            return;
        };
        if user_id == self.store.user_id {
            return;
        }
        // O Lira normal às vezes usa o peerId da sala em senderId/fromUserId/toUserId;
        // como o envelope já foi autenticado pelo ratchet pairwise da sala, normalizamos
        // para o userId (gameId) do participante.
        if let Some(obj) = raw.as_object_mut() {
            if obj.get("senderId").and_then(serde_json::Value::as_str) == Some(peer_id) {
                obj.insert(
                    "senderId".to_string(),
                    serde_json::Value::String(user_id.clone()),
                );
            }
            if let Some(local_peer) = local_room_peer_id {
                if obj.get("senderId").and_then(serde_json::Value::as_str) == Some(local_peer) {
                    obj.insert(
                        "senderId".to_string(),
                        serde_json::Value::String(self.store.user_id.clone()),
                    );
                }
            }
            if let Some(req) = obj
                .get_mut("friendRequest")
                .and_then(serde_json::Value::as_object_mut)
            {
                if req.get("fromUserId").and_then(serde_json::Value::as_str) == Some(peer_id) {
                    req.insert(
                        "fromUserId".to_string(),
                        serde_json::Value::String(user_id.clone()),
                    );
                }
                if req.get("toUserId").and_then(serde_json::Value::as_str) == Some(peer_id) {
                    req.insert(
                        "toUserId".to_string(),
                        serde_json::Value::String(user_id.clone()),
                    );
                }
                if let Some(local_peer) = local_room_peer_id {
                    if req.get("fromUserId").and_then(serde_json::Value::as_str) == Some(local_peer)
                    {
                        req.insert(
                            "fromUserId".to_string(),
                            serde_json::Value::String(self.store.user_id.clone()),
                        );
                    }
                    if req.get("toUserId").and_then(serde_json::Value::as_str) == Some(local_peer) {
                        req.insert(
                            "toUserId".to_string(),
                            serde_json::Value::String(self.store.user_id.clone()),
                        );
                    }
                }
            }
        }
        if let Some(message) = DmWire::parse(&raw, &user_id, &self.store.user_id, now_ms()) {
            self.on_dm(runtime, &user_id, message);
        }
    }

    /// Ingere um recibo de entrega/leitura recebido pela sala (`kind: "dm-receipt"`).
    pub fn ingest_room_receipt(&mut self, game_id: Option<&str>, raw: &serde_json::Value) {
        let Some(user_id) = game_id
            .filter(|id| is_user_id(id))
            .map(str::to_string)
            .or_else(|| {
                raw.get("senderId")
                    .and_then(serde_json::Value::as_str)
                    .filter(|id| is_user_id(id) && *id != self.store.user_id)
                    .map(str::to_string)
            })
        else {
            return;
        };
        if let Some(lira_clean::lira_compat::friends::FriendPacket::Receipt(receipt)) =
            lira_clean::lira_compat::friends::FriendPacket::parse(
                &serde_json::json!({ "t": "receipt", "receipt": raw }),
                &user_id,
                &self.store.user_id,
                now_ms(),
            )
        {
            self.store.apply_receipt(&user_id, &receipt);
            self.save_store();
        }
    }

    fn pending_wires_for(&self, user_id: &str, my_name: &str) -> Vec<DmWire> {
        let mut wires: Vec<DmWire> = Vec::new();
        for request in &self.store.requests {
            let involves = request.from_user_id == user_id || request.to_user_id == user_id;
            if !involves {
                continue;
            }
            let mine_to_send = (request.from_user_id == self.store.user_id
                && request.status == RequestStatus::Pending)
                || (request.to_user_id == self.store.user_id
                    && request.status != RequestStatus::Pending);
            if mine_to_send {
                wires.push(self.store.request_dm(request, my_name, now_ms()));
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
        wires
    }

    fn flush_pending(&mut self, runtime: &Handle, user_id: &str, my_name: &str) {
        let wires = self.pending_wires_for(user_id, my_name);
        if wires.is_empty() {
            return;
        }
        for wire in &wires {
            self.queue_room_dm(user_id, wire);
        }
        let Some(friends) = self.friends.clone() else {
            return;
        };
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
            // Recibo de entrega (cifrado se houver sessão, via link de amigos e via sala).
            let receipt = Receipt {
                message_id: Some(message.id.clone()),
                message_ids: Vec::new(),
                status: "delivered".to_string(),
                timestamp: now_ms(),
                up_to_timestamp: Some(message.timestamp),
            };
            if let Some(peer_id) = self.room_peers.get(user_id).cloned() {
                let mut val = receipt.to_value();
                if let Some(obj) = val.as_object_mut() {
                    obj.insert(
                        "senderId".to_string(),
                        serde_json::Value::String(self.store.user_id.clone()),
                    );
                    obj.insert(
                        "recipientId".to_string(),
                        serde_json::Value::String(user_id.to_string()),
                    );
                }
                self.outbound_room_receipts.push((peer_id, val));
            }
            if let Some(friends) = self.friends.clone() {
                let user_id = user_id.to_string();
                runtime.spawn(async move {
                    let _ = friends.send_receipt(&user_id, receipt).await;
                });
            }
            if self.selected_friend.is_none() {
                self.selected_friend = Some(user_id.to_string());
            } else if self.selected_friend.as_deref() != Some(user_id) {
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
        } else if self.profile_payload()["status"] == "invisible"
            || room.is_none_or(|room| room.code != room_code)
        {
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
        let request_wire = self.store.request_dm(&request, my_name, now_ms());
        self.queue_room_dm(user_id, &request_wire);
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
        let wire = DmWire {
            id: message.id,
            sender_id: self.store.user_id.clone(),
            sender_name: my_name.to_string(),
            recipient_id: user_id.to_string(),
            content,
            timestamp: message.timestamp,
            friend_request: None,
        };
        self.queue_room_dm(user_id, &wire);
        if let Some(friends) = self.friends.clone() {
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
        // Sala no Hub com anfitrião ativo: entra direto pelo anúncio.
        if let Some(room) = self
            .rooms
            .iter()
            .find(|room| room.room_code.eq_ignore_ascii_case(&room_code) && room.has_active_host())
        {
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
                    self.pending_profile_name = Some(if name.is_empty() {
                        my_name.into()
                    } else {
                        name
                    });
                    self.last_presence_signature.clear();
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
            let (globe_rect, _) =
                ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
            style::Icon::Globe.paint(ui, globe_rect, theme.accent);
            ui.label(
                RichText::new("Hub de Salas Públicas")
                    .font(style::pixel(24.0))
                    .color(theme.accent),
            );
            egui::Frame::new()
                .fill(style::ONLINE.gamma_multiply(0.12))
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    style::ONLINE.gamma_multiply(0.35),
                ))
                .corner_radius(255)
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        style::status_dot(ui, 3.0, style::ONLINE);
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
                    });
                });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Atualizar").clicked() {
                    self.hub_notice = None;
                    if let Some(hub) = &self.hub {
                        hub.query_now();
                    }
                }
            });
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for badge in relay_badges([self.emqx_status, self.hivemq_status, self.hub_status]) {
                let color = match badge.status {
                    RelayStatus::Connected => style::ONLINE,
                    RelayStatus::Connecting => theme.accent,
                    RelayStatus::Disconnected => theme.muted,
                };
                let pill = egui::Frame::new()
                    .fill(style::CONTROL)
                    .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.35)))
                    .corner_radius(255)
                    .inner_margin(egui::Margin::symmetric(9, 3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            style::status_dot(ui, 3.0, color);
                            ui.label(
                                RichText::new(format!(
                                    "{} {}",
                                    badge.name,
                                    badge.status.label_pt()
                                ))
                                .color(color)
                                .small(),
                            );
                        });
                    });
                pill.response.on_hover_text(badge.host);
            }
        });
        ui.add_space(4.0);
        if let Some(error) = &self.hub_error {
            ui.colored_label(style::ERROR, error);
        }
        if let Some(notice) = &self.hub_notice {
            egui::Frame::new()
                .fill(theme.accent.gamma_multiply(0.12))
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    theme.accent.gamma_multiply(0.35),
                ))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.label(RichText::new(notice).color(theme.accent).small());
                });
            ui.add_space(4.0);
        }
        if self.hub_status == RelayStatus::Disconnected {
            ui.label(
                RichText::new("Sem conexão com o servidor de salas. Tentando reconectar…")
                    .color(theme.muted),
            );
        }
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 90.0).max(80.0);
            crate::context::edit(ui, "Buscar salas", &mut self.rooms_search, false, |edit| {
                edit.hint_text("Buscar por nome, host, código ou descrição…")
                    .desired_width(width)
            });
            if !self.rooms_search.is_empty() && ui.button("Limpar").clicked() {
                self.rooms_search.clear();
            }
        });
        ui.add_space(8.0);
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
            b.player_count
                .cmp(&a.player_count)
                .then_with(|| b.is_server_published.cmp(&a.is_server_published))
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| a.room_code.cmp(&b.room_code))
        });
        egui::ScrollArea::vertical()
            .id_salt("lira-rooms")
            .auto_shrink([false, false])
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
                    style::empty(ui, title, description, style::Icon::Globe, theme);
                    return;
                }
                for room in &rooms {
                    egui::Frame::new()
                        .fill(style::CONTROL)
                        .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.55)))
                        .corner_radius(10)
                        .inner_margin(egui::Margin::symmetric(14, 12))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let color = parse_color(&room.color).unwrap_or(theme.accent);
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(6.0, 44.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(rect, 3.0, color);
                                ui.add_space(4.0);
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 3.0;
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(&room.name)
                                                .font(style::pixel(20.0))
                                                .color(theme.ink),
                                        );
                                        if room.is_server_published {
                                            egui::Frame::new()
                                                .fill(theme.accent.gamma_multiply(0.16))
                                                .stroke(egui::Stroke::new(
                                                    1.0_f32,
                                                    theme.accent.gamma_multiply(0.45),
                                                ))
                                                .corner_radius(6)
                                                .inner_margin(egui::Margin::symmetric(6, 2))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        RichText::new("Servidor Lira")
                                                            .color(theme.accent)
                                                            .small(),
                                                    );
                                                });
                                        }
                                        let online_color = if room.player_count > 0 {
                                            style::ONLINE
                                        } else {
                                            theme.muted
                                        };
                                        egui::Frame::new()
                                            .fill(online_color.gamma_multiply(0.12))
                                            .stroke(egui::Stroke::new(
                                                1.0_f32,
                                                online_color.gamma_multiply(0.32),
                                            ))
                                            .corner_radius(255)
                                            .inner_margin(egui::Margin::symmetric(7, 2))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 4.0;
                                                    style::status_dot(ui, 2.8, online_color);
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "{} online",
                                                            room.player_count
                                                        ))
                                                        .color(online_color)
                                                        .small(),
                                                    );
                                                });
                                            });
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
                                        let enter_button = if room.has_active_host() {
                                            egui::Button::new(
                                                RichText::new("Entrar").color(theme.ink).strong(),
                                            )
                                            .fill(theme.accent.gamma_multiply(0.22))
                                            .stroke(egui::Stroke::new(1.0_f32, theme.accent))
                                        } else {
                                            egui::Button::new("Entrar")
                                        };
                                        if ui.add(enter_button).clicked() {
                                            if room.has_active_host() {
                                                self.hub_notice = None;
                                                action =
                                                    Some(Action::JoinParsed(invite_for_room(room)));
                                            } else {
                                                if let Some(hub) = &self.hub {
                                                    hub.query_now();
                                                }
                                                self.hub_notice = Some(
                                                    "Esta sala do Servidor Lira está sem anfitrião ativo (0 online). Abra a sala no Lira normal para iniciá-la ou aguarde alguém entrar."
                                                        .to_string(),
                                                );
                                            }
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
        let now = now_ms();

        // Barra superior da tela de Amigos do Lira
        egui::Panel::top("lira_friends_header")
            .exact_size(56.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(style::panel(style::CHAT, 18, 0))
            .show_inside(ui, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Copiar").clicked() {
                        ui.ctx().copy_text(self.store.user_id.clone());
                        self.notice = "Código de amigo copiado.".to_string();
                    }
                    egui::Frame::new()
                        .fill(style::CONTROL)
                        .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.5)))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(&self.store.user_id)
                                    .monospace()
                                    .small()
                                    .color(theme.ink),
                            );
                        });
                    ui.label(RichText::new("Seu código:").color(theme.muted).small());

                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("Amigos do Lira")
                                .font(style::pixel(23.0))
                                .color(theme.accent),
                        );
                        let sig_color = if self.signaling {
                            style::ONLINE
                        } else {
                            theme.muted
                        };
                        egui::Frame::new()
                            .fill(sig_color.gamma_multiply(0.12))
                            .stroke(egui::Stroke::new(1.0_f32, sig_color.gamma_multiply(0.35)))
                            .corner_radius(255)
                            .inner_margin(egui::Margin::symmetric(8, 3))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    style::status_dot(ui, 3.0, sig_color);
                                    ui.label(
                                        RichText::new(if self.signaling {
                                            "conectado"
                                        } else {
                                            "conectando…"
                                        })
                                        .color(sig_color)
                                        .small(),
                                    );
                                });
                            });
                    });
                });
            });
        theme.rule(ui);

        let conversation_open = self.selected_friend.is_some();
        let list = if conversation_open {
            egui::Panel::left("lira_friends_list")
                .default_size((ui.available_width() * 0.34).clamp(240.0, 296.0))
                .size_range(220.0..=380.0)
                .resizable(true)
        } else {
            egui::Panel::left("lira_friends_full")
                .exact_size(ui.available_width())
                .resizable(false)
                .show_separator_line(false)
        };
        list
            .frame(style::panel(style::SIDEBAR, 12, 12))
            .show_inside(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("lira-friends-sidebar")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Cartão compacto "Adicionar amigo"
                        egui::Frame::new()
                            .fill(style::CONTROL)
                            .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.45)))
                            .corner_radius(10)
                            .inner_margin(egui::Margin::symmetric(10, 10))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 6.0;
                                ui.label(RichText::new("Adicionar amigo").strong().small());
                                crate::context::edit(
                                    ui,
                                    "Código u-… do amigo",
                                    &mut self.add_user_id,
                                    false,
                                    |edit| {
                                        edit.hint_text("Código u-… do amigo")
                                            .desired_width(f32::INFINITY)
                                    },
                                );
                                ui.horizontal(|ui| {
                                    let name_width = (ui.available_width() - 108.0).max(60.0);
                                    crate::context::edit(
                                        ui,
                                        "Nome (opcional)",
                                        &mut self.add_name,
                                        false,
                                        |edit| {
                                            edit.hint_text("Nome (opcional)")
                                                .desired_width(name_width)
                                        },
                                    );
                                    let send_btn = egui::Button::new(
                                        RichText::new("Enviar pedido").color(theme.ink).small(),
                                    )
                                    .fill(theme.accent.gamma_multiply(0.22))
                                    .stroke(egui::Stroke::new(
                                        1.0_f32,
                                        theme.accent.gamma_multiply(0.75),
                                    ));
                                    if ui.add(send_btn).clicked() {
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
                                    ui.add_space(2.0);
                                    theme.rule(ui);
                                    ui.label(
                                        RichText::new("NA SALA ATUAL").color(theme.muted).small(),
                                    );
                                    for (name, game_id) in addable {
                                        ui.horizontal(|ui| {
                                            style::avatar(ui, &name, 22.0, theme);
                                            ui.add(egui::Label::new(&name).truncate());
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui.small_button("Adicionar").clicked()
                                                        && let Err(error) = self.add_friend(
                                                            runtime, &game_id, &name, my_name,
                                                        )
                                                    {
                                                        self.notice = error;
                                                    }
                                                },
                                            );
                                        });
                                    }
                                }
                            });

                        if !self.notice.is_empty() {
                            ui.add_space(6.0);
                            egui::Frame::new()
                                .fill(theme.accent.gamma_multiply(0.12))
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    theme.accent.gamma_multiply(0.35),
                                ))
                                .corner_radius(8)
                                .inner_margin(egui::Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(&self.notice).color(theme.accent).small(),
                                    );
                                });
                        }

                        // Pedidos recebidos
                        let incoming = self.store.pending_incoming();
                        if !incoming.is_empty() {
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new(format!("PEDIDOS RECEBIDOS ({})", incoming.len()))
                                    .color(theme.muted)
                                    .small(),
                            );
                            ui.add_space(4.0);
                            for request in incoming {
                                egui::Frame::new()
                                    .fill(style::CONTROL)
                                    .stroke(egui::Stroke::new(
                                        1.0_f32,
                                        theme.accent.gamma_multiply(0.45),
                                    ))
                                    .corner_radius(8)
                                    .inner_margin(egui::Margin::symmetric(10, 8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            style::avatar(ui, &request.from_user_name, 28.0, theme);
                                            ui.vertical(|ui| {
                                                ui.spacing_mut().item_spacing.y = 1.0;
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&request.from_user_name)
                                                            .strong(),
                                                    )
                                                    .truncate(),
                                                );
                                                ui.label(
                                                    RichText::new("quer ser seu amigo")
                                                        .color(theme.muted)
                                                        .small(),
                                                );
                                            });
                                        });
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            let accept_btn = egui::Button::new(
                                                RichText::new("Aceitar")
                                                    .color(style::ONLINE)
                                                    .small(),
                                            )
                                            .fill(style::ONLINE.gamma_multiply(0.14))
                                            .stroke(egui::Stroke::new(
                                                1.0_f32,
                                                style::ONLINE.gamma_multiply(0.45),
                                            ));
                                            if ui.add(accept_btn).clicked() {
                                                self.respond_request(
                                                    runtime, &request, true, my_name,
                                                );
                                            }
                                            if ui.small_button("Recusar").clicked() {
                                                self.respond_request(
                                                    runtime, &request, false, my_name,
                                                );
                                            }
                                        });
                                    });
                                ui.add_space(4.0);
                            }
                        }

                        // Pedidos enviados
                        let outgoing = self.store.pending_outgoing();
                        if !outgoing.is_empty() {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(format!("PEDIDOS ENVIADOS ({})", outgoing.len()))
                                    .color(theme.muted)
                                    .small(),
                            );
                            ui.add_space(4.0);
                            for request in outgoing {
                                let target = if request.to_user_name.is_empty() {
                                    request.to_user_id.as_str()
                                } else {
                                    request.to_user_name.as_str()
                                };
                                egui::Frame::new()
                                    .fill(style::CONTROL.gamma_multiply(0.65))
                                    .stroke(egui::Stroke::new(
                                        1.0_f32,
                                        theme.rule.gamma_multiply(0.35),
                                    ))
                                    .corner_radius(8)
                                    .inner_margin(egui::Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            style::status_dot(ui, 3.0, theme.accent);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(format!(
                                                        "Aguardando {target} aceitar…"
                                                    ))
                                                    .color(theme.muted)
                                                    .small(),
                                                )
                                                .truncate(),
                                            );
                                        });
                                    });
                                ui.add_space(3.0);
                            }
                        }

                        // Lista de amigos agrupados em ONLINE / OFFLINE
                        struct ContactItem {
                            user_id: String,
                            name: String,
                            online: bool,
                            detail: String,
                            preview: Option<String>,
                            last_msg_ts: i64,
                            authenticated: bool,
                        }

                        let mut online_friends = Vec::new();
                        let mut offline_friends = Vec::new();
                        for record in self.store.friends.values() {
                            let user_id = &record.user_id;
                            let presence = self.presence.get(user_id);
                            let in_same_room = self.room_peers.contains_key(user_id);
                            let online = self.is_online(user_id);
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
                                    .unwrap_or_else(|| "Disponível".to_string()),
                                None if in_same_room => "Online · Na mesma sala".to_string(),
                                None if online => "Online".to_string(),
                                None => last_seen_pt(record.last_seen, now),
                            };
                            let last_msg = self
                                .store
                                .messages
                                .iter()
                                .rev()
                                .find(|m| m.peer_user_id == *user_id);
                            let item = ContactItem {
                                user_id: user_id.clone(),
                                name: record.name.clone(),
                                online,
                                detail,
                                preview: last_msg.map(|m| preview_for_message(m, true)),
                                last_msg_ts: last_msg.map_or(0, |m| m.timestamp),
                                authenticated: self.authenticated.contains(user_id),
                            };
                            if online {
                                online_friends.push(item);
                            } else {
                                offline_friends.push(item);
                            }
                        }
                        let sort_contacts = |list: &mut Vec<ContactItem>| {
                            list.sort_by(|a, b| {
                                b.last_msg_ts
                                    .cmp(&a.last_msg_ts)
                                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                            });
                        };
                        sort_contacts(&mut online_friends);
                        sort_contacts(&mut offline_friends);

                        // Conversas com não-amigos (ex.: pedido pendente ou DM na sala)
                        let mut extra_threads: Vec<ContactItem> = Vec::new();
                        for msg in self.store.messages.iter().rev() {
                            if self.store.is_friend(&msg.peer_user_id)
                                || extra_threads
                                    .iter()
                                    .any(|item| item.user_id == msg.peer_user_id)
                            {
                                continue;
                            }
                            let label = participants
                                .iter()
                                .find_map(|(p_name, gid)| {
                                    (gid.as_deref() == Some(msg.peer_user_id.as_str()))
                                        .then(|| p_name.clone())
                                })
                                .or_else(|| {
                                    (!msg.mine && !msg.sender_name.is_empty())
                                        .then(|| msg.sender_name.clone())
                                })
                                .or_else(|| {
                                    self.store.requests.iter().find_map(|req| {
                                        if req.to_user_id == msg.peer_user_id
                                            && !req.to_user_name.is_empty()
                                        {
                                            Some(req.to_user_name.clone())
                                        } else if req.from_user_id == msg.peer_user_id
                                            && !req.from_user_name.is_empty()
                                        {
                                            Some(req.from_user_name.clone())
                                        } else {
                                            None
                                        }
                                    })
                                })
                                .unwrap_or_else(|| msg.peer_user_id.clone());
                            let online = self.is_online(&msg.peer_user_id);
                            let detail = if self.room_peers.contains_key(&msg.peer_user_id) {
                                "Online · Na mesma sala".to_string()
                            } else if online {
                                "Online".to_string()
                            } else {
                                "Offline".to_string()
                            };
                            extra_threads.push(ContactItem {
                                user_id: msg.peer_user_id.clone(),
                                name: label,
                                online,
                                detail,
                                preview: Some(preview_for_message(msg, false)),
                                last_msg_ts: msg.timestamp,
                                authenticated: self.authenticated.contains(&msg.peer_user_id),
                            });
                        }

                        if online_friends.is_empty()
                            && offline_friends.is_empty()
                            && extra_threads.is_empty()
                        {
                            ui.add_space(14.0);
                            ui.label(
                                RichText::new(
                                    "Nenhum amigo ainda. Adicione pelo código u-… ou a partir de uma sala.",
                                )
                                .color(theme.muted)
                                .small(),
                            );
                        }

                        let mut clicked_user: Option<String> = None;
                        if !online_friends.is_empty() {
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                style::status_dot(ui, 3.0, style::ONLINE);
                                ui.label(
                                    RichText::new(format!("ONLINE ({})", online_friends.len()))
                                        .color(theme.muted)
                                        .small(),
                                );
                            });
                            ui.add_space(4.0);
                            for item in &online_friends {
                                let selected =
                                    self.selected_friend.as_deref() == Some(item.user_id.as_str());
                                let time_str = (item.last_msg_ts > 0)
                                    .then(|| format_short_time_pt(item.last_msg_ts, now));
                                if render_contact_row(
                                    ui,
                                    &item.name,
                                    &item.detail,
                                    item.preview.as_deref(),
                                    time_str.as_deref(),
                                    item.online,
                                    item.authenticated,
                                    selected,
                                    theme,
                                )
                                .clicked()
                                {
                                    clicked_user = Some(item.user_id.clone());
                                }
                                ui.add_space(4.0);
                            }
                        }

                        if !offline_friends.is_empty() {
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                style::status_dot(ui, 3.0, theme.muted.gamma_multiply(0.55));
                                ui.label(
                                    RichText::new(format!("OFFLINE ({})", offline_friends.len()))
                                        .color(theme.muted)
                                        .small(),
                                );
                            });
                            ui.add_space(4.0);
                            for item in &offline_friends {
                                let selected =
                                    self.selected_friend.as_deref() == Some(item.user_id.as_str());
                                let time_str = (item.last_msg_ts > 0)
                                    .then(|| format_short_time_pt(item.last_msg_ts, now));
                                if render_contact_row(
                                    ui,
                                    &item.name,
                                    &item.detail,
                                    item.preview.as_deref(),
                                    time_str.as_deref(),
                                    item.online,
                                    item.authenticated,
                                    selected,
                                    theme,
                                )
                                .clicked()
                                {
                                    clicked_user = Some(item.user_id.clone());
                                }
                                ui.add_space(4.0);
                            }
                        }

                        if !extra_threads.is_empty() {
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new(format!("CONVERSAS ({})", extra_threads.len()))
                                    .color(theme.muted)
                                    .small(),
                            );
                            ui.add_space(4.0);
                            for item in &extra_threads {
                                let selected =
                                    self.selected_friend.as_deref() == Some(item.user_id.as_str());
                                let time_str = (item.last_msg_ts > 0)
                                    .then(|| format_short_time_pt(item.last_msg_ts, now));
                                if render_contact_row(
                                    ui,
                                    &item.name,
                                    &item.detail,
                                    item.preview.as_deref(),
                                    time_str.as_deref(),
                                    item.online,
                                    item.authenticated,
                                    selected,
                                    theme,
                                )
                                .clicked()
                                {
                                    clicked_user = Some(item.user_id.clone());
                                }
                                ui.add_space(4.0);
                            }
                        }

                        if let Some(user_id) = clicked_user {
                            self.selected_friend = Some(user_id.clone());
                            self.mark_thread_read(runtime, &user_id);
                        }
                    });
            });

        if !conversation_open {
            if self.selected_friend.is_some() {
                ui.ctx().request_repaint();
            }
            return;
        }
        let Some(selected) = self.selected_friend.clone() else {
            return;
        };
        egui::CentralPanel::default()
            .frame(style::panel(style::CHAT, 0, 0))
            .show_inside(ui, |ui| {
                let is_friend = self.store.is_friend(&selected);
                let has_pending_outgoing = self.store.requests.iter().any(|r| {
                    r.from_user_id == self.store.user_id
                        && r.to_user_id == selected
                        && r.status == RequestStatus::Pending
                });
                let name = self
                    .store
                    .friends
                    .get(&selected)
                    .map(|record| record.name.clone())
                    .or_else(|| {
                        participants.iter().find_map(|(p_name, gid)| {
                            (gid.as_deref() == Some(selected.as_str())).then(|| p_name.clone())
                        })
                    })
                    .or_else(|| {
                        self.store.requests.iter().find_map(|request| {
                            if request.to_user_id == selected && !request.to_user_name.is_empty() {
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
                let in_same_room = self.room_peers.contains_key(&selected);
                let selected_online = self.is_online(&selected);
                let is_authenticated = self.authenticated.contains(&selected);
                let in_room = presence.as_ref().is_some_and(|p| p.in_room);

                // Cabeçalho fixo da conversa
                egui::Panel::top("lira_dm_header")
                    .exact_size(62.0)
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(style::panel(style::CHAT, 18, 0))
                    .show_inside(ui, |ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Fechar conversa").clicked() {
                                self.selected_friend = None;
                            }
                            if is_friend {
                                if ui.button("Remover amigo").clicked() {
                                    self.remove_friend(&selected);
                                }
                                let join_label = if self.join_busy.as_deref()
                                    == Some(selected.as_str())
                                {
                                    "Entrando…"
                                } else {
                                    "Entrar na sala do amigo"
                                };
                                let join_btn = if in_room && self.join_busy.is_none() {
                                    egui::Button::new(
                                        RichText::new(join_label).color(theme.ink).strong(),
                                    )
                                    .fill(theme.accent.gamma_multiply(0.22))
                                    .stroke(egui::Stroke::new(1.0_f32, theme.accent))
                                } else {
                                    egui::Button::new(join_label)
                                };
                                if ui
                                    .add_enabled(in_room && self.join_busy.is_none(), join_btn)
                                    .clicked()
                                {
                                    self.join_friend_room(runtime, &selected);
                                }
                            } else if has_pending_outgoing {
                                egui::Frame::new()
                                    .fill(style::CONTROL)
                                    .stroke(egui::Stroke::new(
                                        1.0_f32,
                                        theme.rule.gamma_multiply(0.45),
                                    ))
                                    .corner_radius(6)
                                    .inner_margin(egui::Margin::symmetric(8, 4))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new("Pedido pendente")
                                                .color(theme.muted)
                                                .small(),
                                        );
                                    });
                            } else if ui.button("Adicionar amigo").clicked()
                                && let Err(error) =
                                    self.add_friend(runtime, &selected, &name, my_name)
                            {
                                self.notice = error;
                            }

                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    style::avatar_with_status(
                                        ui,
                                        &name,
                                        36.0,
                                        selected_online,
                                        style::CHAT,
                                        theme,
                                    );
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 2.0;
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            if self.store.is_friend(&selected) {
                                                if ui.button(RichText::new(&name).strong().size(14.5))
                                                    .on_hover_text("Ver perfil").clicked() {
                                                    self.requested_profile = Some(selected.clone());
                                                }
                                            } else {
                                                ui.label(RichText::new(&name).strong().size(14.5));
                                            }
                                            if is_authenticated {
                                                style::lock_icon(ui, 13.0, style::ONLINE)
                                                    .on_hover_text(
                                                        "Conversa cifrada de ponta a ponta (E2EE)",
                                                    );
                                            }
                                        });
                                        let (detail, hover_code) = match &presence {
                                            Some(p) if p.in_room => {
                                                let rname = p
                                                    .room_name
                                                    .clone()
                                                    .filter(|s| !s.is_empty())
                                                    .or_else(|| p.room_code.clone())
                                                    .unwrap_or_default();
                                                (
                                                    format!("Na sala {rname}"),
                                                    p.room_code.clone(),
                                                )
                                            }
                                            Some(p) => (
                                                p.status_text
                                                    .clone()
                                                    .unwrap_or_else(|| "Disponível".to_string()),
                                                None,
                                            ),
                                            None if in_same_room => {
                                                ("Online · Na mesma sala".to_string(), None)
                                            }
                                            None if selected_online => ("Online".to_string(), None),
                                            None => ("Offline".to_string(), None),
                                        };
                                        let status_color = if selected_online {
                                            style::ONLINE
                                        } else {
                                            theme.muted
                                        };
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0;
                                            style::status_dot(ui, 3.0, status_color);
                                            let lbl = ui.label(
                                                RichText::new(detail).color(status_color).small(),
                                            );
                                            if let Some(code) = hover_code {
                                                lbl.on_hover_text(format!("Código da sala: {code}"));
                                            }
                                        });
                                    });
                                },
                            );
                        });
                    });
                theme.rule(ui);

                // Compositor fixo na parte inferior
                egui::Panel::bottom("lira_dm_composer")
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(style::panel(style::CHAT, 18, 12))
                    .show_inside(ui, |ui| {
                        if !selected_online {
                            ui.label(
                                RichText::new(
                                    "Amigo offline: a mensagem fica guardada e é enviada quando ele voltar.",
                                )
                                .color(theme.muted)
                                .small(),
                            );
                            ui.add_space(4.0);
                        }
                        egui::Frame::new()
                            .fill(style::CONTROL)
                            .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.65)))
                            .corner_radius(10)
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let width = (ui.available_width() - 82.0).max(80.0);
                                    let entry = crate::context::edit(
                                        ui,
                                        &format!("Mensagem para {name}"),
                                        &mut self.dm_text,
                                        false,
                                        |edit| {
                                            edit.hint_text(format!("Mensagem para {name}"))
                                                .frame(egui::Frame::NONE)
                                                .desired_width(width)
                                        },
                                    );
                                    let send_btn = egui::Button::new(
                                        RichText::new("Enviar").color(theme.ink).strong(),
                                    )
                                    .fill(theme.accent.gamma_multiply(0.22))
                                    .stroke(egui::Stroke::new(
                                        1.0_f32,
                                        theme.accent.gamma_multiply(0.7),
                                    ));
                                    let send = ui.add(send_btn).clicked()
                                        || (entry.lost_focus()
                                            && ui.input(|input| {
                                                input.key_pressed(egui::Key::Enter)
                                            }));
                                    if send {
                                        self.send_dm(runtime, &selected, my_name);
                                    }
                                });
                            });
                    });

                // Área rolável de mensagens ocupando todo o espaço restante
                egui::CentralPanel::default()
                    .frame(style::panel(style::CHAT, 18, 12))
                    .show_inside(ui, |ui| {
                        let thread = self.store.thread(&selected);
                        let mut pending_response: Option<(FriendRequest, bool)> = None;
                        egui::ScrollArea::vertical()
                            .id_salt(("lira-dm", &selected))
                            .auto_shrink([false, false])
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                if thread.is_empty() {
                                    ui.add_space(16.0);
                                    egui::Frame::new()
                                        .fill(style::SIDEBAR)
                                        .stroke(egui::Stroke::new(
                                            1.0_f32,
                                            theme.rule.gamma_multiply(0.45),
                                        ))
                                        .corner_radius(10)
                                        .inner_margin(egui::Margin::symmetric(20, 18))
                                        .show(ui, |ui| {
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "Conversa direta com {name}"
                                                    ))
                                                    .strong(),
                                                );
                                                ui.add_space(3.0);
                                                ui.label(
                                                    RichText::new(
                                                        "Envie uma mensagem abaixo para começar o papo.",
                                                    )
                                                    .color(theme.muted)
                                                    .small(),
                                                );
                                            });
                                        });
                                    return;
                                }

                                for message in &thread {
                                    let sender_label = if message.mine {
                                        "Você"
                                    } else if message.sender_name.is_empty() {
                                        &name
                                    } else {
                                        &message.sender_name
                                    };
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        style::avatar(ui, sender_label, 20.0, theme);
                                        ui.label(
                                            RichText::new(sender_label)
                                                .color(if message.mine {
                                                    theme.accent
                                                } else {
                                                    theme.ink
                                                })
                                                .strong()
                                                .small(),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                if message.mine {
                                                    let (double, status_color, status_text) =
                                                        match message.status.as_str() {
                                                            "read" => {
                                                                (true, style::ONLINE, "lida")
                                                            }
                                                            "delivered" => {
                                                                (true, theme.muted, "entregue")
                                                            }
                                                            _ => (false, theme.muted, "enviada"),
                                                        };
                                                    style::check_icon(
                                                        ui,
                                                        13.0,
                                                        double,
                                                        status_color,
                                                    )
                                                    .on_hover_text(status_text);
                                                }
                                                ui.label(
                                                    RichText::new(format_timestamp_pt(
                                                        message.timestamp,
                                                    ))
                                                    .color(theme.muted)
                                                    .small(),
                                                );
                                                if is_authenticated
                                                    && message.friend_request.is_none()
                                                {
                                                    style::lock_icon(ui, 11.0, theme.muted)
                                                        .on_hover_text("Mensagem cifrada (E2EE)");
                                                }
                                            },
                                        );
                                    });
                                    ui.add_space(4.0);

                                    if let Some(req) = &message.friend_request {
                                        if let Some(decision) = render_friend_request_card(
                                            ui,
                                            req,
                                            &self.store.user_id,
                                            is_friend,
                                            theme,
                                        ) {
                                            pending_response = Some((req.clone(), decision));
                                        }
                                    } else {
                                        let card_fill = if message.mine {
                                            style::CONTROL
                                        } else {
                                            style::SIDEBAR
                                        };
                                        let card_stroke = if message.mine {
                                            theme.accent.gamma_multiply(0.28)
                                        } else {
                                            theme.rule.gamma_multiply(0.45)
                                        };
                                        egui::Frame::new()
                                            .fill(card_fill)
                                            .stroke(egui::Stroke::new(1.0_f32, card_stroke))
                                            .corner_radius(8)
                                            .inner_margin(egui::Margin::symmetric(12, 8))
                                            .show(ui, |ui| {
                                                ui.set_min_width(ui.available_width());
                                                ui.add(
                                                    egui::Label::new(clean_display_text(
                                                        &message.content,
                                                    ))
                                                    .wrap(),
                                                );
                                            });
                                    }
                                    ui.add_space(10.0);
                                }
                            });
                        if let Some((request, accept)) = pending_response {
                            self.respond_request(runtime, &request, accept, my_name);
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
        let field_width = (ui.available_width() - 12.0).clamp(200.0, 380.0);
        ui.label(
            RichText::new("Conta e sincronização")
                .font(style::pixel(20.0))
                .color(theme.accent),
        );
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Entre para salvar e recuperar seu perfil e suas amizades do Lira. Sem conta, tudo funciona neste aparelho.",
                )
                .color(theme.muted)
                .small(),
            )
            .wrap(),
        );
        let account = &mut self.account;
        if let Some(session) = &account.state.session
            && account.mode != AccountMode::NewPassword
        {
            ui.label(RichText::new(&session.email).strong());
            if !account.status.is_empty() {
                ui.add(
                    egui::Label::new(RichText::new(&account.status).color(theme.muted).small())
                        .wrap(),
                );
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
                ui.add(
                    egui::Label::new(
                        RichText::new("Ao entrar, este perfil local será vinculado à sua conta.")
                            .color(theme.muted)
                            .small(),
                    )
                    .wrap(),
                );
            } else if mode.needs_token() {
                ui.add(
                    egui::Label::new(
                        RichText::new("Digite o código enviado por e-mail.")
                            .color(theme.muted)
                            .small(),
                    )
                    .wrap(),
                );
            }
            if mode != AccountMode::NewPassword {
                ui.label("E-mail");
                ui.add(egui::TextEdit::singleline(&mut account.email).desired_width(field_width));
            }
            if mode.needs_password() {
                ui.label(if mode == AccountMode::NewPassword {
                    "Nova senha"
                } else {
                    "Senha"
                });
                ui.horizontal(|ui| {
                    let password_width = (field_width - 84.0).max(120.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut account.password)
                            .password(!account.show_password)
                            .desired_width(password_width),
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
                ui.add(egui::TextEdit::singleline(&mut account.token).desired_width(field_width));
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

fn clean_display_text(text: &str) -> &str {
    text.trim_start_matches('🤝').trim_start()
}

fn preview_for_message(message: &DmMessage, is_friend: bool) -> String {
    if let Some(req) = &message.friend_request {
        let effective = if req.status == RequestStatus::Accepted
            || (req.status == RequestStatus::Pending && is_friend)
        {
            RequestStatus::Accepted
        } else {
            req.status
        };
        return match effective {
            RequestStatus::Accepted => "Amizade confirmada".to_string(),
            RequestStatus::Pending if message.mine => "Pedido de amizade enviado".to_string(),
            RequestStatus::Pending => "Solicitação de amizade".to_string(),
            RequestStatus::Declined => "Solicitação recusada".to_string(),
        };
    }
    let clean = clean_display_text(&message.content).replace('\n', " ");
    if message.mine {
        format!("Você: {clean}")
    } else {
        clean
    }
}

fn format_short_time_pt(timestamp_ms: i64, now_ms: i64) -> String {
    let minutes = (now_ms - timestamp_ms).max(0) / 60_000;
    if minutes < 1 {
        "agora".to_string()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 60 * 24 {
        format!("{}h", minutes / 60)
    } else {
        format!("{}d", minutes / (60 * 24))
    }
}

#[allow(clippy::too_many_arguments)]
fn render_contact_row(
    ui: &mut egui::Ui,
    name: &str,
    detail: &str,
    preview: Option<&str>,
    time_label: Option<&str>,
    online: bool,
    authenticated: bool,
    selected: bool,
    theme: &Theme,
) -> egui::Response {
    let height = if preview.is_some() { 64.0 } else { 52.0 };
    let width = ui.available_width().max(180.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, selected, name));
    let hovered = response.hovered();
    let bg = if selected {
        style::CONTROL
    } else if hovered {
        style::CONTROL.gamma_multiply(0.65)
    } else {
        Color32::TRANSPARENT
    };
    let border = if selected {
        theme.accent.gamma_multiply(0.75)
    } else if hovered {
        theme.rule.gamma_multiply(0.55)
    } else {
        theme.rule.gamma_multiply(0.22)
    };
    ui.painter().rect(
        rect,
        8.0,
        bg,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    if selected {
        let bar = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 1.0, rect.top() + 8.0),
            egui::pos2(rect.left() + 4.0, rect.bottom() - 8.0),
        );
        ui.painter().rect_filled(bar, 2.0, theme.accent);
    }

    let ring_bg = if selected || hovered {
        style::CONTROL
    } else {
        style::SIDEBAR
    };
    let inner = rect.shrink2(egui::vec2(10.0, 6.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.x = 10.0;
    style::avatar_with_status(&mut child, name, 36.0, online, ring_bg, theme);
    child.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 1.5;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(time) = time_label {
                    ui.label(RichText::new(time).color(theme.muted).small());
                }
                if authenticated {
                    style::lock_icon(ui, 11.0, style::ONLINE.gamma_multiply(0.8));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(RichText::new(name).strong()).truncate());
                });
            });
        });
        let detail_color = if online { style::ONLINE } else { theme.muted };
        ui.add(egui::Label::new(RichText::new(detail).color(detail_color).small()).truncate());
        if let Some(preview_text) = preview {
            ui.add(
                egui::Label::new(RichText::new(preview_text).color(theme.muted).small()).truncate(),
            );
        }
    });
    response
}

fn render_friend_request_card(
    ui: &mut egui::Ui,
    request: &FriendRequest,
    local_user_id: &str,
    is_friend: bool,
    theme: &Theme,
) -> Option<bool> {
    let mut decision = None;
    let effective = if request.status == RequestStatus::Accepted
        || (request.status == RequestStatus::Pending && is_friend)
    {
        RequestStatus::Accepted
    } else {
        request.status
    };
    let incoming_pending =
        effective == RequestStatus::Pending && request.to_user_id == local_user_id;

    let (accent, title, subtitle, body) = match effective {
        RequestStatus::Accepted => {
            let other = if request.from_user_id == local_user_id {
                if request.to_user_name.is_empty() {
                    request.to_user_id.as_str()
                } else {
                    request.to_user_name.as_str()
                }
            } else {
                request.from_user_name.as_str()
            };
            (
                style::ONLINE,
                "Amizade confirmada",
                format!("Com: {other}"),
                format!("Vocês agora são amigos no Lira!"),
            )
        }
        RequestStatus::Pending if incoming_pending => (
            theme.accent,
            "Solicitação de amizade",
            format!("De: {}", request.from_user_name),
            format!(
                "{} enviou uma solicitação de amizade para você.",
                request.from_user_name
            ),
        ),
        RequestStatus::Pending => {
            let target = if request.to_user_name.is_empty() {
                request.to_user_id.as_str()
            } else {
                request.to_user_name.as_str()
            };
            (
                theme.accent,
                "Solicitação de amizade",
                format!("Para: {target}"),
                format!("Solicitação de amizade enviada para {target}."),
            )
        }
        RequestStatus::Declined => (
            style::ERROR,
            "Solicitação recusada",
            format!("De: {}", request.from_user_name),
            "Esta solicitação de amizade foi recusada.".to_string(),
        ),
    };

    let card_width = ui.available_width().min(390.0);
    egui::Frame::new()
        .fill(style::CONTROL)
        .stroke(egui::Stroke::new(1.0_f32, accent.gamma_multiply(0.5)))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_max_width(card_width);
            ui.horizontal(|ui| {
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
                ui.painter().rect(
                    icon_rect,
                    8.0,
                    accent.gamma_multiply(0.14),
                    egui::Stroke::new(1.0_f32, accent.gamma_multiply(0.35)),
                    egui::StrokeKind::Inside,
                );
                style::Icon::People.paint(ui, icon_rect.shrink(6.0), accent);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(
                        RichText::new(title)
                            .font(style::pixel(16.0))
                            .color(theme.ink),
                    );
                    ui.label(RichText::new(subtitle).color(theme.muted).small());
                });
            });
            ui.add_space(8.0);
            egui::Frame::new()
                .fill(style::SIDEBAR)
                .stroke(egui::Stroke::new(1.0_f32, theme.rule.gamma_multiply(0.35)))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add(
                        egui::Label::new(RichText::new(body).color(
                            if effective == RequestStatus::Accepted {
                                style::ONLINE
                            } else {
                                theme.ink
                            },
                        ))
                        .wrap(),
                    );
                });
            ui.add_space(8.0);
            if incoming_pending {
                ui.horizontal(|ui| {
                    let accept_btn =
                        egui::Button::new(RichText::new("Aceitar").color(style::ONLINE).strong())
                            .fill(style::ONLINE.gamma_multiply(0.14))
                            .stroke(egui::Stroke::new(
                                1.0_f32,
                                style::ONLINE.gamma_multiply(0.5),
                            ));
                    if ui.add(accept_btn).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Recusar").clicked() {
                        decision = Some(false);
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    style::status_dot(ui, 3.2, accent);
                    let footer = match effective {
                        RequestStatus::Accepted => "Amizade ativa",
                        RequestStatus::Pending => "Aguardando resposta…",
                        RequestStatus::Declined => "Recusada",
                    };
                    ui.label(RichText::new(footer).color(accent).small());
                });
            }
        });
    decision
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
            profile: None,
            picture: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use lira_clean::lira_compat::HubEventKind;

    fn sample_room(
        code: &str,
        name: &str,
        host_peer_id: &str,
        player_count: u64,
        is_server_published: bool,
    ) -> VerifiedRoomAnnouncement {
        VerifiedRoomAnnouncement {
            kind: HubEventKind::Announce,
            room_code: code.to_string(),
            host_peer_id: host_peer_id.to_string(),
            host_name: "Player".to_string(),
            host_key_fp: None,
            player_count,
            max_players: 20,
            name: name.to_string(),
            description: "Espaço virtual Lira".to_string(),
            host_color: "#3b82f6".to_string(),
            color: "#3b82f6".to_string(),
            created_at: 1_765_000_000_000,
            last_heartbeat: 1_765_000_000_000,
            zones_count: 1,
            is_official: false,
            is_server_published,
            announcement_id: None,
            timestamp: 1_765_000_000_000,
        }
    }

    #[test]
    fn render_rooms_shows_server_published_badge_and_blocks_empty_join() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let overrides = Overrides {
            hub_url: Some("ws://127.0.0.1:9/rooms".to_string()),
            signaling_url: Some("ws://127.0.0.1:9/peerjs".to_string()),
            ..Default::default()
        };
        let mut social = Social::new(
            dir.path().to_path_buf(),
            overrides,
            runtime.handle(),
            "Mika",
        );
        social.rooms_loaded = true;
        social.rooms = vec![
            sample_room("ROOM-EMPTY", "Espaço #1", "", 0, true),
            sample_room("ROOM-LIVE", "Vila.Friends", "lira-ROOM-LIVE-host", 1, false),
        ];

        let ctx = egui::Context::default();
        style::configure(&ctx);
        ctx.enable_accesskit();
        let run = |social: &mut Social, events: Vec<egui::Event>| {
            let mut emitted = None;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(960.0, 640.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        emitted = social.render_rooms(ui, &style::THEMES[0]);
                    });
                },
            );
            (output, emitted)
        };

        let _ = run(&mut social, vec![]);
        let (output, _) = run(&mut social, vec![]);
        let update = output.platform_output.accesskit_update.as_ref().unwrap();
        let has_text = |needle: &str| {
            update
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some(needle) || node.value() == Some(needle))
        };
        assert!(has_text("Espaço #1"));
        assert!(has_text("Servidor Lira"));
        assert!(has_text("0 online"));
        assert!(has_text("Vila.Friends"));
        assert!(has_text("1 online"));

        // Filtra pela sala vazia publicada e tenta clicar em Entrar:
        // não emite JoinParsed e exibe o aviso explicativo.
        social.rooms_search = "Espaço #1".to_string();
        let (output, _) = run(&mut social, vec![]);
        let enter_id = output
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(id, node)| {
                (node.role() == egui::accesskit::Role::Button && node.label() == Some("Entrar"))
                    .then_some(*id)
            })
            .expect("botão Entrar visível");
        let click = egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Click,
            target_tree: egui::accesskit::TreeId::ROOT,
            target_node: enter_id,
            data: None,
        });
        let (_, emitted) = run(&mut social, vec![click]);
        assert!(emitted.is_none());
        assert!(
            social
                .hub_notice
                .as_deref()
                .is_some_and(|text| text.contains("0 online"))
        );
        // Nenhum glifo tofu (● ou 🤝) nos rótulos visíveis do Hub.
        for (_, node) in &update.nodes {
            if let Some(label) = node.label() {
                assert!(!label.contains('●'), "glifo ● indevido no Hub: {label}");
                assert!(!label.contains('🤝'), "glifo 🤝 indevido no Hub: {label}");
            }
        }
    }

    #[test]
    fn render_friends_shows_grouped_list_request_card_and_no_tofu_glyphs() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let overrides = Overrides {
            hub_url: Some("ws://127.0.0.1:9/rooms".to_string()),
            signaling_url: Some("ws://127.0.0.1:9/peerjs".to_string()),
            ..Default::default()
        };
        let mut social = Social::new(
            dir.path().to_path_buf(),
            overrides,
            runtime.handle(),
            "Mika",
        );
        let friend_id = "u-bbbbbbbbbbbbbbbbbbbb";
        let now = now_ms();
        social.signaling = true;
        social.store.add_friend(friend_id, "Player", now - 60_000);
        social.presence.insert(
            friend_id.to_string(),
            Presence {
                user_id: friend_id.to_string(),
                game_id: Some(friend_id.to_string()),
                name: "Player".to_string(),
                profile: None,
                picture: None,
                status: Some("available".to_string()),
                status_text: Some("Disponível".to_string()),
                status_emoji: None,
                room_code: Some("ROOM-123".to_string()),
                room_name: Some("Espaço #1".to_string()),
                in_room: true,
                last_heartbeat: now,
            },
        );
        social.store.push_message(DmMessage {
            id: "dm-freq-1".to_string(),
            peer_user_id: friend_id.to_string(),
            mine: true,
            sender_name: "Mika".to_string(),
            content: "🤝 Enviou uma solicitação de amizade para Player!".to_string(),
            timestamp: now - 30_000,
            status: "read".to_string(),
            friend_request: Some(FriendRequest {
                request_id: "freq-1".to_string(),
                from_user_id: social.store.user_id.clone(),
                from_user_name: "Mika".to_string(),
                to_user_id: friend_id.to_string(),
                to_user_name: "Player".to_string(),
                status: RequestStatus::Accepted,
            }),
        });
        social.store.push_message(DmMessage {
            id: "dm-msg-2".to_string(),
            peer_user_id: friend_id.to_string(),
            mine: false,
            sender_name: "Player".to_string(),
            content: "🤝 Oi do Player!".to_string(),
            timestamp: now - 10_000,
            status: "delivered".to_string(),
            friend_request: None,
        });
        social.selected_friend = Some(friend_id.to_string());

        let ctx = egui::Context::default();
        style::configure(&ctx);
        ctx.enable_accesskit();
        let mut run = || {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1024.0, 680.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show_inside(ui, |ui| {
                        social.render_friends(ui, &style::THEMES[0], runtime.handle(), "Mika", &[]);
                    });
                },
            )
        };
        let _ = run();
        let output = run();
        let update = output.platform_output.accesskit_update.as_ref().unwrap();
        let has_text = |needle: &str| {
            update
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some(needle) || node.value() == Some(needle))
        };
        assert!(has_text("Amigos do Lira"));
        assert!(has_text("ONLINE (1)"));
        assert!(has_text("Amizade confirmada"));
        assert!(has_text("Amizade ativa"));
        assert!(has_text("Oi do Player!"));
        assert!(has_text("Enviar pedido"));
        assert!(has_text("Copiar"));
        assert!(has_text("Entrar na sala do amigo"));
        for (_, node) in &update.nodes {
            if let Some(label) = node.label() {
                assert!(!label.contains('●'), "glifo ● indevido em Amigos: {label}");
                assert!(
                    !label.contains('🤝'),
                    "glifo 🤝 indevido em Amigos: {label}"
                );
            }
        }
    }
}
