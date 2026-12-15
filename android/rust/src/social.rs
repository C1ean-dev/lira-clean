//! Salas disponíveis, amigos e conta do Lira normal no Android.
//!
//! Espelha o controlador desktop
//! (`src/native-prototype/src/bin/native/lira_social.rs`) sem UI: o
//! núcleo fica em `lira_clean::lira_compat::{hub, friends,
//! friends_transport}` e `lira_clean::account`. A UI Java conversa por
//! ações JSON `social_*`/`account_*` em `MobileCore::request` e lê o
//! snapshot descrito em [`SocialSession::snapshot`].
//!
//! Como no desktop: o link de amigos sobe na primeira utilização e
//! fica vivo; o Hub só conecta com a tela de salas aberta; DMs/pedidos
//! pendentes são reconstruídos do store a cada flush (sem fila
//! separada); a conta sincroniza só `profile`/`friend:*`.
//!
//! Quem chama precisa estar dentro do runtime Tokio (o
//! `MobileCore::request` roda em `block_on`): `spawn_hub_client` e
//! `spawn_friends` usam `tokio::spawn`. A conta é bloqueante e roda
//! sempre em thread própria.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        Mutex, MutexGuard,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use lira_clean::{
    account::{
        AccountClient, AccountError, AccountState, ClientRepository, OtpKind, Session, reconcile,
    },
    lira_compat::{
        ParsedInvite, VerifiedRoomAnnouncement, b64url_encode,
        friends::{
            DmMessage, DmWire, FriendRequest, FriendsStore, Presence, Receipt, RequestStatus,
            is_user_id,
        },
        friends_transport::{FriendsConfig, FriendsEvent, FriendsHandle, spawn_friends},
        hub::{HubEvent, HubHandle, RelayStatus, invite_for_room, relay_badges, spawn_hub_client},
        random_uuid_v4,
    },
};
use serde_json::{Value, json};
use tokio::{runtime::Handle, sync::mpsc as tokio_mpsc};

use crate::compat::load_or_create_identity;

type Result<T> = std::result::Result<T, String>;
/// (DMs, recibos) para enviar direto pela sala compat: `(peer_id, JSON)`.
pub type RoomOutbound = (Vec<(String, Value)>, Vec<(String, Value)>);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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

/// Sala compat atual, para presença e room-entry (mesmo papel do
/// `RoomContext` do desktop).
#[derive(Clone)]
pub struct RoomContext {
    pub code: String,
    pub host_peer_id: String,
    pub host_fingerprint: Option<String>,
}

/// DM/recibo direto recebido pela sala compat, para ingestão.
pub struct IncomingDirect {
    pub peer_id: String,
    pub game_id: Option<String>,
    pub message: Value,
}

pub struct IncomingReceipt {
    pub game_id: Option<String>,
    pub receipt: Value,
}

// ---------------------------------------------------------------- conta

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountMode {
    SignIn,
    SignUp,
    Confirm,
    Forgot,
    VerifyRecovery,
    NewPassword,
}

impl AccountMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "sign_in" => Some(Self::SignIn),
            "sign_up" => Some(Self::SignUp),
            "confirm" => Some(Self::Confirm),
            "forgot" => Some(Self::Forgot),
            "verify_recovery" => Some(Self::VerifyRecovery),
            "new_password" => Some(Self::NewPassword),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::SignIn => "sign_in",
            Self::SignUp => "sign_up",
            Self::Confirm => "confirm",
            Self::Forgot => "forgot",
            Self::VerifyRecovery => "verify_recovery",
            Self::NewPassword => "new_password",
        }
    }
}

enum AccountResult {
    SignedIn(Session, AccountMode),
    Mode(AccountMode, String),
    PasswordUpdated,
    Synced(SyncApplied),
    Error(String),
}

struct SyncApplied {
    session: Session,
    pulled: Vec<(String, Option<Value>)>,
    checkpoints: lira_clean::account::Checkpoints,
    complete: bool,
}

struct AccountUi {
    busy: bool,
    error: String,
    notice: String,
    status: String,
    /// Modo que a UI deve mostrar a seguir (ex.: confirmar e-mail
    /// depois do cadastro, nova senha depois da recuperação).
    next_mode: Option<AccountMode>,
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
            busy: false,
            error: String::new(),
            notice: String::new(),
            status,
            next_mode: None,
            sync_queued: state.session.is_some(),
            state,
            results_tx,
            results_rx,
            last_sync_attempt: None,
        }
    }
}

/// Sincroniza (bloqueante, thread própria): refresh preventivo ou em
/// 401 uma vez, reconcile dos itens suportados. Igual ao desktop.
fn sync_blocking(
    client: &AccountClient,
    session: Session,
    checkpoints: lira_clean::account::Checkpoints,
    local: BTreeMap<String, Option<Value>>,
) -> std::result::Result<SyncApplied, AccountError> {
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

struct Inner {
    store: FriendsStore,
    notice: String,
    // Hub de salas
    hub: Option<HubHandle>,
    hub_rx: Option<tokio_mpsc::Receiver<HubEvent>>,
    hub_status: RelayStatus,
    emqx_status: RelayStatus,
    hivemq_status: RelayStatus,
    hub_error: Option<String>,
    rooms: Vec<VerifiedRoomAnnouncement>,
    rooms_loaded: bool,
    // Amigos
    friends: Option<FriendsHandle>,
    friends_rx: Option<tokio_mpsc::Receiver<FriendsEvent>>,
    signaling: bool,
    online: BTreeSet<String>,
    authenticated: BTreeSet<String>,
    presence: BTreeMap<String, Presence>,
    room_peers: BTreeMap<String, String>,
    room_flushed: BTreeSet<String>,
    outbound_room_dms: Vec<(String, Value)>,
    outbound_room_receipts: Vec<(String, Value)>,
    flush_at: Vec<(String, Instant)>,
    link_user_id: String,
    last_presence_signature: String,
    pending_profile_name: Option<String>,
    // Entrada na sala do amigo (assíncrona)
    join_busy: Option<String>,
    join_invite: Option<String>,
    join_tx: Sender<std::result::Result<String, String>>,
    join_rx: Receiver<std::result::Result<String, String>>,
    // Conta
    account: AccountUi,
}

pub struct SocialSession {
    profile_dir: PathBuf,
    inner: Mutex<Inner>,
}

impl SocialSession {
    pub fn new(profile_dir: PathBuf) -> Self {
        // Sem o fallback de ID fixo do desktop: se o store não abrir,
        // gera um código novo em memória (o save seguinte persiste).
        let store = FriendsStore::load_or_create(&profile_dir).unwrap_or_else(|_| {
            FriendsStore::new(
                lira_clean::lira_compat::friends::generate_user_id()
                    .unwrap_or_else(|_| "u-00000000000000000000".to_string()),
            )
        });
        let account = AccountUi::new(&profile_dir);
        let (join_tx, join_rx) = mpsc::channel();
        Self {
            profile_dir,
            inner: Mutex::new(Inner {
                link_user_id: store.user_id.clone(),
                store,
                notice: String::new(),
                hub: None,
                hub_rx: None,
                hub_status: RelayStatus::Disconnected,
                emqx_status: RelayStatus::Disconnected,
                hivemq_status: RelayStatus::Disconnected,
                hub_error: None,
                rooms: Vec::new(),
                rooms_loaded: false,
                friends: None,
                friends_rx: None,
                signaling: false,
                online: BTreeSet::new(),
                authenticated: BTreeSet::new(),
                presence: BTreeMap::new(),
                room_peers: BTreeMap::new(),
                room_flushed: BTreeSet::new(),
                outbound_room_dms: Vec::new(),
                outbound_room_receipts: Vec::new(),
                flush_at: Vec::new(),
                last_presence_signature: String::new(),
                pending_profile_name: None,
                join_busy: None,
                join_invite: None,
                join_tx,
                join_rx,
                account,
            }),
        }
    }

    pub fn user_id(&self) -> String {
        lock(&self.inner).store.user_id.clone()
    }

    pub fn take_profile_name(&self) -> Option<String> {
        lock(&self.inner).pending_profile_name.take()
    }

    pub fn shutdown(&self) {
        let mut inner = lock(&self.inner);
        if let Some(hub) = inner.hub.take() {
            hub.stop();
        }
        inner.hub_rx = None;
        if let Some(friends) = inner.friends.take() {
            friends.stop();
        }
        inner.friends_rx = None;
    }

    /// Drena DMs/recibos que a sala compat deve enviar direto.
    pub fn take_room_outbound(&self) -> RoomOutbound {
        let mut inner = lock(&self.inner);
        (
            std::mem::take(&mut inner.outbound_room_dms),
            std::mem::take(&mut inner.outbound_room_receipts),
        )
    }

    /// Poll completo: sobe o link de amigos, drena Hub/amigos/conta,
    /// ingere DMs da sala e publica presença. Chamado antes de cada
    /// ação `social_*`/`account_*` e no poll da sala compat.
    #[allow(clippy::too_many_arguments)]
    pub fn poll(
        &self,
        runtime: &Handle,
        my_name: &str,
        room: Option<RoomContext>,
        room_peers: BTreeMap<String, String>,
        direct: Vec<IncomingDirect>,
        receipts: Vec<IncomingReceipt>,
        start_link: bool,
    ) {
        let mut inner = lock(&self.inner);
        if inner.link_user_id != inner.store.user_id {
            inner.restart_friends(&self.profile_dir, runtime, my_name);
        }
        // Link de amigos sobe ao abrir Salas/Amigos/Conta ou ao entrar
        // numa sala do Lira (presença/DM), não no boot: bateria/dados.
        if start_link || inner.friends.is_some() {
            inner.start_friends(&self.profile_dir, my_name, room.as_ref());
        }
        inner.sync_room_peers(room_peers, my_name);
        let had_direct = !direct.is_empty() || !receipts.is_empty();
        for incoming in direct {
            inner.ingest_room_dm(
                runtime,
                &incoming.peer_id,
                incoming.game_id.as_deref(),
                incoming.message,
            );
        }
        for incoming in receipts {
            inner.ingest_room_receipt(incoming.game_id.as_deref(), &incoming.receipt);
        }
        inner.poll_hub();
        let had_friend_events = inner.poll_friends(runtime, my_name, room.as_ref());
        if had_direct || had_friend_events {
            inner.save_store(&self.profile_dir);
        }
        inner.poll_join();
        inner.poll_account(&self.profile_dir, my_name);
        let signature = format!(
            "{my_name}|{}",
            room.as_ref().map_or("", |room| room.code.as_str())
        );
        if signature != inner.last_presence_signature {
            inner.last_presence_signature = signature;
            if let Some(friends) = &inner.friends {
                friends.set_presence(Presence::local(
                    &inner.store.user_id,
                    my_name,
                    room.as_ref()
                        .map(|room| (room.code.as_str(), room.code.as_str())),
                    now_ms(),
                ));
            }
            if inner.account.state.session.is_some() {
                inner.account.sync_queued = true;
            }
        }
    }

    /// Abre/fecha o Hub conforme a tela de salas (refresh só com ela
    /// aberta, como no desktop). O cache de salas fica para o atalho
    /// de entrar na sala do amigo.
    pub fn set_hub_open(&self, open: bool) {
        let mut inner = lock(&self.inner);
        if open {
            if inner.hub.is_none() {
                let (events_tx, events_rx) = tokio_mpsc::channel::<HubEvent>(64);
                inner.hub = Some(spawn_hub_client(None, events_tx));
                inner.hub_rx = Some(events_rx);
                inner.hub_status = RelayStatus::Connecting;
            } else if let Some(hub) = &inner.hub {
                hub.query_now();
            }
        } else if let Some(hub) = inner.hub.take() {
            hub.stop();
            inner.hub_rx = None;
            inner.hub_status = RelayStatus::Disconnected;
        }
    }

    /// Snapshot do contrato com a UI Java. `thread` pede as mensagens
    /// da conversa com aquele amigo (teto de 200 mais recentes).
    pub fn snapshot(&self, thread: Option<&str>) -> Value {
        let mut inner = lock(&self.inner);
        let badges: Vec<Value> =
            relay_badges([inner.emqx_status, inner.hivemq_status, inner.hub_status])
                .iter()
                .map(|badge| {
                    json!({
                        "name": badge.name,
                        "host": badge.host,
                        "status": match badge.status {
                            RelayStatus::Connecting => "connecting",
                            RelayStatus::Connected => "connected",
                            RelayStatus::Disconnected => "disconnected",
                        },
                        "label": badge.status.label_pt(),
                    })
                })
                .collect();
        let rooms: Vec<Value> = inner
            .rooms
            .iter()
            .take(512)
            .map(|room| {
                json!({
                    "code": room.room_code,
                    "name": room.name,
                    "description": room.description,
                    "host_name": room.host_name,
                    "player_count": room.player_count,
                    "max_players": room.max_players,
                    "zones_count": room.zones_count,
                    "official": room.is_official,
                    "server_published": room.is_server_published,
                    "has_active_host": room.has_active_host(),
                })
            })
            .collect();
        let friends: Vec<Value> = inner
            .store
            .friends
            .values()
            .map(|record| {
                let presence = inner.presence.get(&record.user_id);
                let unread = inner
                    .store
                    .messages
                    .iter()
                    .filter(|message| {
                        message.peer_user_id == record.user_id
                            && !message.mine
                            && message.status != "read"
                            && message.friend_request.is_none()
                    })
                    .count();
                json!({
                    "user_id": record.user_id,
                    "name": presence.map_or(record.name.clone(), |presence| {
                        if presence.name.is_empty() { record.name.clone() } else { presence.name.clone() }
                    }),
                    "online": inner.is_online(&record.user_id),
                    "in_room": presence.is_some_and(|presence| presence.in_room),
                    "room_code": presence.and_then(|presence| presence.room_code.clone()),
                    "room_name": presence.and_then(|presence| presence.room_name.clone()),
                    "status_text": presence.and_then(|presence| presence.status_text.clone()),
                    "last_seen": record.last_seen,
                    "unread": unread,
                })
            })
            .collect();
        let requests_in: Vec<Value> = inner
            .store
            .pending_incoming()
            .iter()
            .map(|request| {
                json!({
                    "request_id": request.request_id,
                    "from_user_id": request.from_user_id,
                    "from_user_name": request.from_user_name,
                })
            })
            .collect();
        let requests_out: Vec<Value> = inner
            .store
            .pending_outgoing()
            .iter()
            .map(|request| {
                json!({
                    "request_id": request.request_id,
                    "to_user_id": request.to_user_id,
                    "to_user_name": request.to_user_name,
                })
            })
            .collect();
        let thread = thread.filter(|user_id| is_user_id(user_id)).map(|user_id| {
            let messages = inner.store.thread(user_id);
            let start = messages.len().saturating_sub(200);
            json!({
                "user_id": user_id,
                "messages": messages[start..].iter()
                    .filter(|message| message.friend_request.is_none())
                    .map(|message| json!({
                        "id": message.id,
                        "mine": message.mine,
                        "sender_name": message.sender_name,
                        "content": message.content,
                        "timestamp": message.timestamp,
                        "status": message.status,
                    }))
                    .collect::<Vec<_>>(),
            })
        });
        let account = &inner.account;
        json!({
            "user_id": inner.store.user_id,
            "notice": inner.notice,
            "signaling": inner.signaling,
            "hub": {
                "loaded": inner.rooms_loaded,
                "error": inner.hub_error,
                "badges": badges,
                "rooms": rooms,
            },
            "friends": friends,
            "requests_in": requests_in,
            "requests_out": requests_out,
            "thread": thread,
            "account": {
                "signed_in": account.state.session.is_some(),
                "email": account.state.session.as_ref().map(|session| session.email.clone()),
                "busy": account.busy,
                "error": account.error,
                "notice": account.notice,
                "status": account.status,
                "next_mode": account.next_mode.map(AccountMode::as_str),
                "last_sync": account.state.last_sync,
            },
            "join_busy": inner.join_busy,
            "join_invite": inner.join_invite.take(),
        })
    }

    /// Convite para entrar numa sala do Hub pela lista.
    pub fn room_invite(&self, code: &str) -> Result<ParsedInvite> {
        let inner = lock(&self.inner);
        let room = inner
            .rooms
            .iter()
            .find(|room| room.room_code.eq_ignore_ascii_case(code.trim()))
            .ok_or("Essa sala não está mais na lista. Atualize e tente de novo.")?;
        if !room.has_active_host() {
            return Err(
                "Esta sala do Servidor Lira está sem anfitrião ativo (0 online). Abra a sala no Lira normal para iniciá-la ou aguarde alguém entrar."
                    .to_string(),
            );
        }
        Ok(invite_for_room(room))
    }

    pub fn add_friend(
        &self,
        runtime: &Handle,
        user_id: &str,
        name: &str,
        my_name: &str,
    ) -> Result<()> {
        lock(&self.inner).add_friend(&self.profile_dir, runtime, user_id, name, my_name)
    }

    pub fn respond_request(
        &self,
        runtime: &Handle,
        request_id: &str,
        accept: bool,
        my_name: &str,
    ) -> Result<()> {
        let mut inner = lock(&self.inner);
        let request = inner
            .store
            .requests
            .iter()
            .find(|request| request.request_id == request_id)
            .cloned()
            .ok_or("Esse pedido não existe mais.")?;
        inner.respond_request(&self.profile_dir, runtime, &request, accept, my_name);
        Ok(())
    }

    pub fn remove_friend(&self, user_id: &str) {
        lock(&self.inner).remove_friend(&self.profile_dir, user_id);
    }

    pub fn send_dm(
        &self,
        runtime: &Handle,
        user_id: &str,
        text: &str,
        my_name: &str,
    ) -> Result<()> {
        lock(&self.inner).send_dm(&self.profile_dir, runtime, user_id, text, my_name)
    }

    pub fn mark_read(&self, runtime: &Handle, user_id: &str) {
        lock(&self.inner).mark_thread_read(&self.profile_dir, runtime, user_id);
    }

    /// Entrar na sala do amigo: atalho pelo cache do Hub devolve o
    /// convite já parseado; senão pede pelo link de amigos e o
    /// convite aparece em `join_invite` num snapshot seguinte.
    pub fn join_friend_room(
        &self,
        runtime: &Handle,
        user_id: &str,
    ) -> Result<Option<ParsedInvite>> {
        lock(&self.inner).join_friend_room(runtime, user_id)
    }

    pub fn account_submit(
        &self,
        mode: AccountMode,
        email: &str,
        password: &str,
        token: &str,
    ) -> Result<()> {
        lock(&self.inner).account_submit(mode, email, password, token)
    }

    pub fn account_logout(&self) {
        lock(&self.inner).account_logout(&self.profile_dir);
    }

    pub fn account_sync_now(&self) {
        let mut inner = lock(&self.inner);
        inner.account.sync_queued = true;
        inner.account.last_sync_attempt = None;
    }
}

impl Inner {
    fn save_store(&mut self, profile_dir: &std::path::Path) {
        if let Err(error) = self.store.save(profile_dir) {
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

    fn start_friends(
        &mut self,
        profile_dir: &std::path::Path,
        my_name: &str,
        room: Option<&RoomContext>,
    ) {
        if self.friends.is_some() {
            return;
        }
        let identity = match load_or_create_identity(profile_dir) {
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
            signaling_url: None,
            ice_servers: None,
            ice_relay_only: false,
            friends: self.store.friends.keys().cloned().collect(),
            contacts: self.store.contacts(),
            pinned: self.pinned(),
            presence: Presence::local(
                &self.store.user_id,
                my_name,
                room.map(|room| (room.code.as_str(), room.code.as_str())),
                now_ms(),
            ),
        };
        self.link_user_id = self.store.user_id.clone();
        self.friends = Some(spawn_friends(config, events_tx));
        self.friends_rx = Some(events_rx);
    }

    fn restart_friends(&mut self, profile_dir: &std::path::Path, runtime: &Handle, my_name: &str) {
        let _ = runtime;
        if let Some(friends) = self.friends.take() {
            friends.stop();
        }
        self.friends_rx = None;
        self.online.clear();
        self.authenticated.clear();
        self.presence.clear();
        self.last_presence_signature.clear();
        self.start_friends(profile_dir, my_name, None);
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

    fn is_online(&self, user_id: &str) -> bool {
        self.presence.contains_key(user_id)
            || self.online.contains(user_id)
            || self.room_peers.contains_key(user_id)
    }

    fn sync_room_peers(&mut self, room_peers: BTreeMap<String, String>, my_name: &str) {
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
            let wires = self.pending_wires_for(&user_id, my_name);
            for wire in wires {
                self.queue_room_dm(&user_id, &wire);
            }
        }
    }

    fn queue_room_dm(&mut self, user_id: &str, wire: &DmWire) {
        if let Some(peer_id) = self.room_peers.get(user_id).cloned() {
            self.outbound_room_dms.push((peer_id, wire.to_value()));
        }
    }

    fn ingest_room_dm(
        &mut self,
        runtime: &Handle,
        peer_id: &str,
        game_id: Option<&str>,
        mut raw: Value,
    ) {
        // Mesma resolução/normalização do desktop: o envelope já foi
        // autenticado pelo ratchet pairwise da sala.
        let Some(user_id) = game_id
            .filter(|id| is_user_id(id))
            .map(str::to_string)
            .or_else(|| {
                raw.get("senderId")
                    .and_then(Value::as_str)
                    .filter(|id| is_user_id(id) && *id != self.store.user_id)
                    .map(str::to_string)
            })
            .or_else(|| {
                raw.pointer("/friendRequest/fromUserId")
                    .and_then(Value::as_str)
                    .filter(|id| is_user_id(id) && *id != self.store.user_id)
                    .map(str::to_string)
            })
            .or_else(|| {
                raw.pointer("/friendRequest/toUserId")
                    .and_then(Value::as_str)
                    .filter(|id| is_user_id(id) && *id != self.store.user_id)
                    .map(str::to_string)
            })
        else {
            return;
        };
        if user_id == self.store.user_id {
            return;
        }
        if let Some(obj) = raw.as_object_mut() {
            if obj.get("senderId").and_then(Value::as_str) == Some(peer_id) {
                obj.insert("senderId".to_string(), Value::String(user_id.clone()));
            }
            if let Some(request) = obj.get_mut("friendRequest").and_then(Value::as_object_mut) {
                if request.get("fromUserId").and_then(Value::as_str) == Some(peer_id) {
                    request.insert("fromUserId".to_string(), Value::String(user_id.clone()));
                }
                if request.get("toUserId").and_then(Value::as_str) == Some(peer_id) {
                    request.insert("toUserId".to_string(), Value::String(user_id.clone()));
                }
            }
        }
        if let Some(message) = DmWire::parse(&raw, &user_id, &self.store.user_id, now_ms()) {
            self.on_dm(runtime, &user_id, message);
        }
    }

    fn ingest_room_receipt(&mut self, game_id: Option<&str>, raw: &Value) {
        let Some(user_id) = game_id
            .filter(|id| is_user_id(id))
            .map(str::to_string)
            .or_else(|| {
                raw.get("senderId")
                    .and_then(Value::as_str)
                    .filter(|id| is_user_id(id) && *id != self.store.user_id)
                    .map(str::to_string)
            })
        else {
            return;
        };
        if let Some(lira_clean::lira_compat::friends::FriendPacket::Receipt(receipt)) =
            lira_clean::lira_compat::friends::FriendPacket::parse(
                &json!({ "t": "receipt", "receipt": raw }),
                &user_id,
                &self.store.user_id,
                now_ms(),
            )
        {
            self.store.apply_receipt(&user_id, &receipt);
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

    fn poll_friends(
        &mut self,
        runtime: &Handle,
        my_name: &str,
        room: Option<&RoomContext>,
    ) -> bool {
        let mut events = Vec::new();
        if let Some(rx) = &mut self.friends_rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        let had_events = !events.is_empty();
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
                    user_id, message, ..
                } => {
                    self.on_dm(runtime, &user_id, message);
                }
                FriendsEvent::Receipt { user_id, receipt } => {
                    self.store.apply_receipt(&user_id, &receipt);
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
        had_events
    }

    fn on_dm(&mut self, runtime: &Handle, user_id: &str, message: DmWire) {
        if let Some(request) = &message.friend_request {
            let changed = self.store.ingest_request(request.clone(), now_ms());
            if changed.is_some() {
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
            let receipt = Receipt {
                message_id: Some(message.id.clone()),
                message_ids: Vec::new(),
                status: "delivered".to_string(),
                timestamp: now_ms(),
                up_to_timestamp: Some(message.timestamp),
            };
            if let Some(peer_id) = self.room_peers.get(user_id).cloned() {
                let mut value = receipt.to_value();
                if let Some(obj) = value.as_object_mut() {
                    obj.insert(
                        "senderId".to_string(),
                        Value::String(self.store.user_id.clone()),
                    );
                    obj.insert(
                        "recipientId".to_string(),
                        Value::String(user_id.to_string()),
                    );
                }
                self.outbound_room_receipts.push((peer_id, value));
            }
            if let Some(friends) = self.friends.clone() {
                let user_id = user_id.to_string();
                runtime.spawn(async move {
                    let _ = friends.send_receipt(&user_id, receipt).await;
                });
            }
            self.notice = format!("Mensagem de {} em Amigos do Lira.", message.sender_name);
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
            let payload = json!({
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

    fn add_friend(
        &mut self,
        profile_dir: &std::path::Path,
        runtime: &Handle,
        user_id: &str,
        name: &str,
        my_name: &str,
    ) -> Result<()> {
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
            return Err("Vocês já são amigos.".to_string());
        }
        let request = self
            .store
            .outgoing_request(user_id, name.trim(), my_name, now_ms())
            .ok_or_else(|| "Não foi possível criar o pedido de amizade.".to_string())?;
        self.save_store(profile_dir);
        self.sync_contacts();
        let request_wire = self.store.request_dm(&request, my_name, now_ms());
        self.queue_room_dm(user_id, &request_wire);
        if let Some(friends) = &self.friends {
            friends.dial(user_id);
        }
        if self.authenticated.contains(user_id) {
            self.flush_pending(runtime, user_id, my_name);
        } else {
            self.flush_at
                .push((user_id.to_string(), Instant::now() + Duration::from_secs(4)));
        }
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
        profile_dir: &std::path::Path,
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
            self.save_store(profile_dir);
            self.sync_contacts();
            self.account.sync_queued = true;
            self.flush_pending(runtime, &request.from_user_id, my_name);
            if accept {
                self.notice = format!("Você e {} agora são amigos.", request.from_user_name);
            }
        }
    }

    fn remove_friend(&mut self, profile_dir: &std::path::Path, user_id: &str) {
        if self.store.remove_friend(user_id) {
            self.save_store(profile_dir);
            self.sync_contacts();
            self.presence.remove(user_id);
            self.online.remove(user_id);
            if let Some(friends) = &self.friends {
                friends.disconnect(user_id);
            }
            self.account.sync_queued = true;
            self.notice = "Amigo removido só deste aparelho.".to_string();
        }
    }

    fn send_dm(
        &mut self,
        profile_dir: &std::path::Path,
        runtime: &Handle,
        user_id: &str,
        text: &str,
        my_name: &str,
    ) -> Result<()> {
        if !is_user_id(user_id) {
            return Err("Código de amigo inválido.".to_string());
        }
        let content = text.trim().to_string();
        if content.is_empty() || content.chars().count() > 4000 {
            return Err("Mensagem vazia ou longa demais (máximo de 4000 caracteres).".to_string());
        }
        let uuid =
            random_uuid_v4().map_err(|_| "Não foi possível criar a mensagem.".to_string())?;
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
        self.save_store(profile_dir);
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
        Ok(())
    }

    fn mark_thread_read(&mut self, profile_dir: &std::path::Path, runtime: &Handle, user_id: &str) {
        let mut changed = false;
        let mut latest = None;
        for message in &mut self.store.messages {
            if message.peer_user_id == user_id && !message.mine {
                latest =
                    Some(latest.map_or(message.timestamp, |at: i64| at.max(message.timestamp)));
                if message.status != "read" {
                    message.status = "read".to_string();
                    changed = true;
                }
            }
        }
        if changed {
            self.save_store(profile_dir);
        }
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

    fn join_friend_room(
        &mut self,
        runtime: &Handle,
        user_id: &str,
    ) -> Result<Option<ParsedInvite>> {
        let Some(presence) = self.presence.get(user_id).cloned() else {
            return Err("Seu amigo está offline.".to_string());
        };
        let Some(room_code) = presence.room_code.clone().filter(|_| presence.in_room) else {
            return Err("Seu amigo não está numa sala agora.".to_string());
        };
        if let Some(room) = self
            .rooms
            .iter()
            .find(|room| room.room_code.eq_ignore_ascii_case(&room_code) && room.has_active_host())
        {
            return Ok(Some(invite_for_room(room)));
        }
        let Some(friends) = self.friends.clone() else {
            return Err("O link de amigos ainda está subindo. Tente de novo.".to_string());
        };
        self.join_busy = Some(user_id.to_string());
        let tx = self.join_tx.clone();
        let user = user_id.to_string();
        runtime.spawn(async move {
            let result = friends.request_room_entry(&user, &room_code).await;
            let _ = tx.send(result);
        });
        Ok(None)
    }

    fn poll_join(&mut self) {
        while let Ok(result) = self.join_rx.try_recv() {
            self.join_busy = None;
            match result {
                Ok(invite) => self.join_invite = Some(invite),
                Err(error) => {
                    self.notice =
                        lira_clean::lira_compat::friends::RoomEntry::error_pt(&error).to_string();
                }
            }
        }
    }

    // ------------------------------------------------------------ conta

    fn local_items(&self, my_name: &str) -> BTreeMap<String, Option<Value>> {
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
        self.account.busy = true;
        self.account.sync_queued = false;
        self.account.last_sync_attempt = Some(Instant::now());
        self.account.status = "Sincronizando seu perfil…".to_string();
        let checkpoints = self.account.state.checkpoints.clone();
        let local = self.local_items(my_name);
        let tx = self.account.results_tx.clone();
        std::thread::spawn(move || {
            let client = AccountClient::new();
            let result = sync_blocking(&client, session, checkpoints, local);
            let _ = tx.send(match result {
                Ok(applied) => AccountResult::Synced(applied),
                Err(error) => AccountResult::Error(error.message_pt),
            });
        });
    }

    fn poll_account(&mut self, profile_dir: &std::path::Path, my_name: &str) {
        let mut results = Vec::new();
        while let Ok(result) = self.account.results_rx.try_recv() {
            results.push(result);
        }
        for result in results {
            match result {
                AccountResult::SignedIn(session, mode) => {
                    self.account.busy = false;
                    self.account.error.clear();
                    if self.account.state.owner.is_none() {
                        self.account.state.owner = Some(session.user_id.clone());
                    }
                    self.account.state.session = Some(session);
                    let _ = self.account.state.save(profile_dir);
                    self.account.next_mode = Some(mode);
                    self.account.status = "Aguardando sincronização.".to_string();
                    self.account.sync_queued = true;
                }
                AccountResult::Mode(mode, notice) => {
                    self.account.busy = false;
                    self.account.next_mode = Some(mode);
                    self.account.notice = notice;
                }
                AccountResult::PasswordUpdated => {
                    self.account.busy = false;
                    self.account.next_mode = Some(AccountMode::SignIn);
                    self.account.notice = "Senha atualizada.".to_string();
                    self.account.sync_queued = true;
                }
                AccountResult::Synced(applied) => {
                    self.account.busy = false;
                    self.account.error.clear();
                    self.account.state.session = Some(applied.session);
                    self.account.state.checkpoints = applied.checkpoints;
                    self.account.state.last_sync = Some(now_ms());
                    self.apply_pulled(profile_dir, applied.pulled, my_name);
                    let local = self.local_items(my_name);
                    for (key, payload) in &local {
                        if let Some(checkpoint) = self.account.state.checkpoints.get_mut(key) {
                            checkpoint.digest = lira_clean::account::item_digest(payload.as_ref());
                        }
                    }
                    let _ = self.account.state.save(profile_dir);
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
                    if error.contains("sessão expirou") {
                        self.account.state.session = None;
                        let _ = self.account.state.save(profile_dir);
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

    fn apply_pulled(
        &mut self,
        profile_dir: &std::path::Path,
        pulled: Vec<(String, Option<Value>)>,
        my_name: &str,
    ) {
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
                    if let Some(account_user_id) = account_user_id
                        && account_user_id != self.store.user_id
                    {
                        self.store.user_id = account_user_id;
                        self.notice = "Seu código de amigo foi restaurado da conta.".to_string();
                        self.last_presence_signature.clear();
                    }
                }
            } else if let Some(user_id) = key.strip_prefix("friend:")
                && self
                    .store
                    .apply_account_friend(user_id, payload.as_ref(), now_ms())
            {
                store_changed = true;
            }
        }
        if store_changed {
            self.save_store(profile_dir);
            self.sync_contacts();
        }
    }

    fn account_submit(
        &mut self,
        mode: AccountMode,
        email: &str,
        password: &str,
        token: &str,
    ) -> Result<()> {
        if self.account.busy {
            return Err("Aguarde a operação da conta terminar.".to_string());
        }
        let email = email.trim().to_string();
        if email.is_empty() || !email.contains('@') {
            return Err("Confira o e-mail informado.".to_string());
        }
        let password = password.to_string();
        let token = token.trim().to_string();
        let session = self.account.state.session.clone();
        self.account.busy = true;
        self.account.error.clear();
        self.account.notice.clear();
        self.account.next_mode = None;
        let tx = self.account.results_tx.clone();
        std::thread::spawn(move || {
            let client = AccountClient::new();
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
        Ok(())
    }

    fn account_logout(&mut self, profile_dir: &std::path::Path) {
        let session = self.account.state.session.take();
        let _ = self.account.state.save(profile_dir);
        self.account.status = String::new();
        self.account.next_mode = Some(AccountMode::SignIn);
        self.account.notice = "Você saiu da conta neste aparelho.".to_string();
        if let Some(session) = session {
            std::thread::spawn(move || {
                let _ = AccountClient::new().logout(&session);
            });
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn session() -> (tempfile::TempDir, SocialSession) {
        let profile = tempfile::tempdir().unwrap();
        let social = SocialSession::new(profile.path().to_path_buf());
        (profile, social)
    }

    #[test]
    fn snapshot_shape_and_friend_request_flow_without_network() {
        let (_profile, social) = session();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let snapshot = social.snapshot(None);
        assert!(is_user_id(snapshot["user_id"].as_str().unwrap()));
        assert_eq!(snapshot["hub"]["badges"].as_array().unwrap().len(), 3);
        assert_eq!(snapshot["hub"]["rooms"], json!([]));
        assert_eq!(snapshot["friends"], json!([]));
        assert_eq!(snapshot["account"]["signed_in"], false);
        assert_eq!(snapshot["join_invite"], Value::Null);

        // Validações sem rede.
        runtime.block_on(async {
            let handle = Handle::current();
            assert!(social.add_friend(&handle, "invalido", "", "Mika").is_err());
            assert!(
                social
                    .add_friend(&handle, &social.user_id(), "", "Mika")
                    .is_err()
            );
            social
                .add_friend(&handle, "u-abcdefghijklmnopqrst", "Nara", "Mika")
                .unwrap();
            assert!(
                social
                    .send_dm(&handle, "u-abcdefghijklmnopqrst", "  ", "Mika")
                    .is_err()
            );
            social
                .send_dm(&handle, "u-abcdefghijklmnopqrst", "oi", "Mika")
                .unwrap();
        });
        let snapshot = social.snapshot(Some("u-abcdefghijklmnopqrst"));
        assert_eq!(snapshot["requests_out"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["thread"]["messages"][0]["content"], "oi");
        // join_invite é consumido uma vez.
        assert_eq!(social.snapshot(None)["join_invite"], Value::Null);
    }

    #[test]
    fn incoming_request_and_dm_via_room_ingest() {
        let (_profile, social) = session();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let my_id = social.user_id();
        let request = json!({
            "id": "dm-1",
            "senderId": "u-abcdefghijklmnopqrst",
            "senderName": "Nara",
            "recipientId": my_id,
            "content": "",
            "timestamp": now_ms(),
            "friendRequest": {
                "requestId": "req-1",
                "fromUserId": "u-abcdefghijklmnopqrst",
                "fromUserName": "Nara",
                "toUserId": my_id,
                "toUserName": "Mika",
                "status": "pending"
            }
        });
        runtime.block_on(async {
            let handle = Handle::current();
            social.poll(
                &handle,
                "Mika",
                None,
                BTreeMap::new(),
                vec![IncomingDirect {
                    peer_id: "peer-nara".to_string(),
                    game_id: Some("u-abcdefghijklmnopqrst".to_string()),
                    message: request,
                }],
                Vec::new(),
                true,
            );
        });
        let snapshot = social.snapshot(None);
        assert_eq!(snapshot["requests_in"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["requests_in"][0]["from_user_name"], "Nara");

        runtime.block_on(async {
            let handle = Handle::current();
            social
                .respond_request(&handle, "req-1", true, "Mika")
                .unwrap();
        });
        let snapshot = social.snapshot(None);
        assert_eq!(snapshot["requests_in"], json!([]));
        assert_eq!(snapshot["friends"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["friends"][0]["name"], "Nara");
        social.shutdown();
    }

    #[test]
    fn account_mode_parse_roundtrip() {
        for mode in [
            AccountMode::SignIn,
            AccountMode::SignUp,
            AccountMode::Confirm,
            AccountMode::Forgot,
            AccountMode::VerifyRecovery,
            AccountMode::NewPassword,
        ] {
            assert_eq!(AccountMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(AccountMode::parse("outro"), None);
    }
}
