//! Conta do Lira normal (Supabase Auth + PostgREST via proxy do
//! code.run) e sincronização de itens, 100% Rust com `ureq`.
//!
//! O Clean fala com `https://p01--lira--tj9yvq5j5cgs.code.run/account`
//! mandando a apikey placeholder pública `sb_publishable_lira_proxy`
//! (não é segredo: é o que o Lira manda; o servidor troca pela real).
//! Nenhum segredo hardcoded, senha só vai no corpo do pedido de auth e
//! token/senha nunca são logados.
//!
//! Itens sincronizados pelo Clean: `profile` (nome, foto, status e mural, preservando campos
//! desconhecidos) e `friend:<userId>`. Os demais (`preferences`,
//! `digimon`, `notes`, `space:<id>`) são ignorados sem deletar —
//! abrir o Clean nunca destrói dados que só o Lira normal entende.
//!
//! Reconcile (espelha `accountSync/reconcile.ts` do Lira, simplificado
//! para os itens suportados): checkpoint `{digest sha256, revision}`
//! por item; primeira sync a conta vence nos itens existentes; mudou
//! um lado, esse lado vence; mudaram os dois, a escrita desta
//! sincronização vence (CAS na revisão atual da conta). Divergência
//! consciente do Lira, que nesse caso puxa a conta: aqui vale a
//! regra pedida para o Clean, e itens não suportados continuam
//! intocados de qualquer forma.
//!
//! Sessão + checkpoints persistem em
//! `<perfil>/lira-account-session.json` (0600, escrita atômica).
//! Refresh quando faltam <90 s para expirar ou num 401 (uma vez).
//! Sem conta, tudo funciona local.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::lira_compat::friends::write_private_atomic;
use crate::lira_compat::sha256_hex;

pub const ACCOUNT_BASE_URL: &str = "https://p01--lira--tj9yvq5j5cgs.code.run/account";
/// Placeholder público do proxy (o servidor troca pela chave real).
pub const ACCOUNT_PROXY_KEY: &str = "sb_publishable_lira_proxy";
pub const SESSION_FILE: &str = "lira-account-session.json";
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const PAGE_SIZE: usize = 100;
/// Refresh preventivo quando faltam menos que isto para expirar.
pub const REFRESH_MARGIN_SECS: i64 = 90;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountError {
    pub status: u16,
    pub code: String,
    pub message_pt: String,
}

impl std::fmt::Display for AccountError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message_pt)
    }
}
impl std::error::Error for AccountError {}

impl AccountError {
    fn local(message_pt: &str) -> Self {
        Self {
            status: 0,
            code: "local".to_string(),
            message_pt: message_pt.to_string(),
        }
    }

    fn network() -> Self {
        Self {
            status: 0,
            code: "network".to_string(),
            message_pt:
                "Sem conexão com o serviço de contas. Confira sua internet e tente novamente."
                    .to_string(),
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status == 401
    }

    /// Mapeia a resposta de erro do Supabase/proxy para pt-BR pelos
    /// códigos (mesmos textos do `AccountSettingsTab` do Lira).
    pub fn from_response(status: u16, body: &Value) -> Self {
        let code = body
            .get("code")
            .or_else(|| body.get("error_code"))
            .or_else(|| body.get("error"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let message = body
            .get("msg")
            .or_else(|| body.get("message"))
            .or_else(|| body.get("error_description"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let message_pt = if status == 503 || message.contains("Account sync unavailable") {
            "A sincronização de contas ainda não está configurada no servidor. Tente novamente em breve."
        } else if status == 429
            || matches!(
                code.as_str(),
                "over_email_send_rate_limit" | "over_request_rate_limit"
            )
        {
            "Aguarde um pouco antes de tentar novamente."
        } else {
            match code.as_str() {
                "invalid_credentials" => "Confira o e-mail e a senha e tente novamente.",
                "email_not_confirmed" => {
                    "Confirme o e-mail com o código de cadastro antes de entrar."
                }
                "otp_expired" => "O código é inválido ou expirou. Solicite um novo código.",
                "weak_password" => "Escolha uma senha mais forte.",
                "same_password" => "Escolha uma senha diferente da atual.",
                "user_already_exists" | "email_exists" => {
                    "Já existe uma conta com este e-mail. Tente entrar."
                }
                "validation_failed" => "Confira os dados informados e tente novamente.",
                _ if status == 401 => "Sua sessão expirou. Entre novamente.",
                _ => "Não foi possível concluir esta ação. Tente novamente.",
            }
        };
        Self {
            status,
            code,
            message_pt: message_pt.to_string(),
        }
    }
}

pub type Result<T> = std::result::Result<T, AccountError>;

/// Sessão Supabase persistida. Nunca logar os tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub access_token: String,
    pub refresh_token: String,
    /// Expiração do access token (segundos Unix).
    pub expires_at: i64,
    pub user_id: String,
    pub email: String,
}

impl Session {
    pub fn needs_refresh(&self, now_secs: i64) -> bool {
        self.expires_at - now_secs < REFRESH_MARGIN_SECS
    }

    fn parse(body: &Value, now_secs: i64) -> Option<Self> {
        let access_token = body.get("access_token")?.as_str()?.to_string();
        let refresh_token = body.get("refresh_token")?.as_str()?.to_string();
        if access_token.is_empty() || refresh_token.is_empty() {
            return None;
        }
        let expires_at = body
            .get("expires_at")
            .and_then(Value::as_i64)
            .or_else(|| {
                body.get("expires_in")
                    .and_then(Value::as_i64)
                    .map(|expires_in| now_secs + expires_in)
            })
            .unwrap_or(now_secs + 3600);
        let user = body.get("user")?;
        let user_id = user.get("id")?.as_str()?.to_string();
        let email = user
            .get("email")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Some(Self {
            access_token,
            refresh_token,
            expires_at,
            user_id,
            email,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtpKind {
    Email,
    Recovery,
}

impl OtpKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Recovery => "recovery",
        }
    }
}

/// Cliente HTTP bloqueante da conta. Quem chama usa `spawn_blocking`
/// (ou thread própria) para não travar a UI.
pub struct AccountClient {
    base_url: String,
    agent: ureq::Agent,
}

impl Default for AccountClient {
    fn default() -> Self {
        Self::new()
    }
}

impl AccountClient {
    pub fn new() -> Self {
        Self::with_base_url(ACCOUNT_BASE_URL).unwrap_or_else(|_| Self {
            base_url: ACCOUNT_BASE_URL.to_string(),
            agent: Self::agent(),
        })
    }

    /// Base alternativa só para fixture local (`http://127.0.0.1:…`) ou
    /// o proxy oficial por HTTPS.
    pub fn with_base_url(base_url: &str) -> Result<Self> {
        let parsed = url::Url::parse(base_url.trim())
            .map_err(|_| AccountError::local("Endereço do serviço de contas inválido."))?;
        let host = parsed.host_str().unwrap_or_default();
        let loopback = matches!(host, "127.0.0.1" | "localhost" | "::1");
        let allowed = (parsed.scheme() == "https" && host == crate::lira_compat::SIGNALING_HOST)
            || (parsed.scheme() == "http" && loopback);
        if !allowed || parsed.username() != "" || parsed.password().is_some() {
            return Err(AccountError::local(
                "Endereço do serviço de contas não permitido.",
            ));
        }
        Ok(Self {
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            agent: Self::agent(),
        })
    }

    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into()
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&Value>,
    ) -> Result<(u16, Value)> {
        let url = format!("{}{path}", self.base_url);
        let authorization = format!("Bearer {}", bearer.unwrap_or(ACCOUNT_PROXY_KEY));
        let bytes = body.map(|value| value.to_string());
        let result = match method {
            "GET" => self
                .agent
                .get(&url)
                .header("apikey", ACCOUNT_PROXY_KEY)
                .header("Authorization", &authorization)
                .header("Accept", "application/json")
                .call(),
            "POST" => self
                .agent
                .post(&url)
                .header("apikey", ACCOUNT_PROXY_KEY)
                .header("Authorization", &authorization)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .send(bytes.as_deref().unwrap_or("{}")),
            "PUT" => self
                .agent
                .put(&url)
                .header("apikey", ACCOUNT_PROXY_KEY)
                .header("Authorization", &authorization)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .send(bytes.as_deref().unwrap_or("{}")),
            _ => return Err(AccountError::local("Método inválido.")),
        };
        let mut response = result.map_err(|_| AccountError::network())?;
        let status = response.status().as_u16();
        let mut raw = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_RESPONSE_BYTES as u64 + 1)
            .read_to_end(&mut raw)
            .map_err(|_| AccountError::network())?;
        if raw.len() > MAX_RESPONSE_BYTES {
            return Err(AccountError::local(
                "Resposta do serviço de contas grande demais.",
            ));
        }
        let value: Value = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw).unwrap_or(Value::Null)
        };
        if (200..300).contains(&status) {
            Ok((status, value))
        } else {
            Err(AccountError::from_response(status, &value))
        }
    }

    fn validate_email_password(email: &str, password: Option<&str>) -> Result<String> {
        let email = email.trim().to_string();
        if email.len() > 254 || !email.contains('@') || email.contains(char::is_whitespace) {
            return Err(AccountError::local("Informe um e-mail válido."));
        }
        if let Some(password) = password
            && password.chars().count() < 8
        {
            return Err(AccountError {
                status: 422,
                code: "weak_password".to_string(),
                message_pt: "Escolha uma senha mais forte (pelo menos 8 caracteres).".to_string(),
            });
        }
        Ok(email)
    }

    /// Cria conta. `Ok(None)` = precisa confirmar o e-mail com código.
    pub fn sign_up(&self, email: &str, password: &str, now_secs: i64) -> Result<Option<Session>> {
        let email = Self::validate_email_password(email, Some(password))?;
        let (_, body) = self.request(
            "POST",
            "/auth/v1/signup",
            None,
            Some(&serde_json::json!({ "email": email, "password": password })),
        )?;
        Ok(Session::parse(&body, now_secs))
    }

    pub fn sign_in(&self, email: &str, password: &str, now_secs: i64) -> Result<Session> {
        let email = Self::validate_email_password(email, None)?;
        if password.is_empty() {
            return Err(AccountError::local("Informe sua senha."));
        }
        let (_, body) = self.request(
            "POST",
            "/auth/v1/token?grant_type=password",
            None,
            Some(&serde_json::json!({ "email": email, "password": password })),
        )?;
        Session::parse(&body, now_secs)
            .ok_or_else(|| AccountError::local("Resposta de login inválida. Tente novamente."))
    }

    /// Confirma e-mail (`email`) ou verifica código de recuperação
    /// (`recovery`); devolve a sessão criada pela verificação.
    pub fn verify_otp(
        &self,
        email: &str,
        token: &str,
        kind: OtpKind,
        now_secs: i64,
    ) -> Result<Session> {
        let email = Self::validate_email_password(email, None)?;
        let token = token.trim();
        if token.len() < 4 || token.len() > 16 || !token.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(AccountError {
                status: 422,
                code: "otp_expired".to_string(),
                message_pt: "O código é inválido ou expirou. Solicite um novo código.".to_string(),
            });
        }
        let (_, body) = self.request(
            "POST",
            "/auth/v1/verify",
            None,
            Some(&serde_json::json!({
                "email": email, "token": token, "type": kind.as_str(),
            })),
        )?;
        Session::parse(&body, now_secs).ok_or_else(|| {
            AccountError::local("Resposta de verificação inválida. Tente novamente.")
        })
    }

    pub fn recover(&self, email: &str) -> Result<()> {
        let email = Self::validate_email_password(email, None)?;
        self.request(
            "POST",
            "/auth/v1/recover",
            None,
            Some(&serde_json::json!({ "email": email })),
        )?;
        Ok(())
    }

    pub fn update_password(&self, session: &Session, password: &str) -> Result<()> {
        Self::validate_email_password(&session.email, Some(password))?;
        self.request(
            "PUT",
            "/auth/v1/user",
            Some(&session.access_token),
            Some(&serde_json::json!({ "password": password })),
        )?;
        Ok(())
    }

    pub fn refresh(&self, session: &Session, now_secs: i64) -> Result<Session> {
        let (_, body) = self.request(
            "POST",
            "/auth/v1/token?grant_type=refresh_token",
            None,
            Some(&serde_json::json!({ "refresh_token": session.refresh_token })),
        )?;
        let mut refreshed = Session::parse(&body, now_secs)
            .ok_or_else(|| AccountError::local("Resposta de renovação inválida."))?;
        if refreshed.email.is_empty() {
            refreshed.email = session.email.clone();
        }
        Ok(refreshed)
    }

    /// Logout local (escopo `local`, como o Lira): invalida só esta
    /// sessão; falha de rede não impede sair localmente.
    pub fn logout(&self, session: &Session) -> Result<()> {
        self.request(
            "POST",
            "/auth/v1/logout?scope=local",
            Some(&session.access_token),
            Some(&serde_json::json!({})),
        )?;
        Ok(())
    }

    pub fn list_items(&self, session: &Session) -> Result<BTreeMap<String, String>> {
        let mut revisions = BTreeMap::new();
        let mut offset = 0usize;
        loop {
            let path = format!(
                "/rest/v1/lira_account_items?select=item_key,revision&owner_id=eq.{}&order=item_key.asc&limit={PAGE_SIZE}&offset={offset}",
                session.user_id
            );
            let (_, body) = self.request("GET", &path, Some(&session.access_token), None)?;
            let rows = body
                .as_array()
                .ok_or_else(|| AccountError::local("Resposta de sincronização inválida."))?;
            for row in rows {
                if let (Some(key), Some(revision)) = (
                    row.get("item_key").and_then(Value::as_str),
                    row.get("revision").and_then(Value::as_str),
                ) && key.len() <= 512
                    && revision.len() <= 128
                {
                    revisions.insert(key.to_string(), revision.to_string());
                }
                if revisions.len() > 10_000 {
                    return Err(AccountError::local(
                        "Conta com itens demais para sincronizar aqui.",
                    ));
                }
            }
            if rows.len() < PAGE_SIZE {
                return Ok(revisions);
            }
            offset += PAGE_SIZE;
        }
    }

    /// Lê um item na revisão esperada. `Ok(None)` = linha sumiu/mudou;
    /// `Ok(Some(payload))` com `payload: None` = tombstone.
    pub fn read_item(
        &self,
        session: &Session,
        key: &str,
        revision: &str,
    ) -> Result<Option<Option<Value>>> {
        let encoded_key = url::form_urlencoded::byte_serialize(key.as_bytes()).collect::<String>();
        let path = format!(
            "/rest/v1/lira_account_items?select=payload&owner_id=eq.{}&item_key=eq.{encoded_key}&revision=eq.{revision}",
            session.user_id
        );
        let (_, body) = self.request("GET", &path, Some(&session.access_token), None)?;
        let rows = body
            .as_array()
            .ok_or_else(|| AccountError::local("Resposta de sincronização inválida."))?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        match row.get("payload") {
            None | Some(Value::Null) => Ok(Some(None)),
            Some(payload) => Ok(Some(Some(payload.clone()))),
        }
    }

    /// Escreve com CAS por revisão. `Ok(None)` = conflito (outra
    /// escrita venceu); payload `None` grava tombstone.
    pub fn write_item(
        &self,
        session: &Session,
        key: &str,
        revision: Option<&str>,
        payload: Option<&Value>,
    ) -> Result<Option<String>> {
        let (_, body) = self.request(
            "POST",
            "/rest/v1/rpc/lira_write_account_item",
            Some(&session.access_token),
            Some(&serde_json::json!({
                "p_owner": session.user_id,
                "p_key": key,
                "p_revision": revision,
                "p_payload": payload,
            })),
        )?;
        Ok(body.as_str().map(str::to_string))
    }
}

// ----------------------------------------------------------------- sync

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub digest: String,
    pub revision: String,
}

pub type Checkpoints = BTreeMap<String, Checkpoint>;

/// Digest do item local (`deleted` para tombstone, como o Lira).
pub fn item_digest(payload: Option<&Value>) -> String {
    match payload {
        None => "deleted".to_string(),
        Some(payload) => sha256_hex(payload.to_string().as_bytes()),
    }
}

/// Itens que o Clean sincroniza; o resto nunca é tocado.
pub fn supports_key(key: &str) -> bool {
    key == "profile"
        || key
            .strip_prefix("friend:")
            .is_some_and(crate::lira_compat::friends::is_user_id)
}

pub trait AccountRepository {
    fn list(&self) -> Result<BTreeMap<String, String>>;
    fn read(&self, key: &str, revision: &str) -> Result<Option<Option<Value>>>;
    fn write(
        &self,
        key: &str,
        revision: Option<&str>,
        payload: Option<&Value>,
    ) -> Result<Option<String>>;
}

pub struct ClientRepository<'a> {
    pub client: &'a AccountClient,
    pub session: &'a Session,
}

impl AccountRepository for ClientRepository<'_> {
    fn list(&self) -> Result<BTreeMap<String, String>> {
        self.client.list_items(self.session)
    }

    fn read(&self, key: &str, revision: &str) -> Result<Option<Option<Value>>> {
        self.client.read_item(self.session, key, revision)
    }

    fn write(
        &self,
        key: &str,
        revision: Option<&str>,
        payload: Option<&Value>,
    ) -> Result<Option<String>> {
        self.client.write_item(self.session, key, revision, payload)
    }
}

#[derive(Debug, Default)]
pub struct SyncOutcome {
    pub complete: bool,
    /// Itens vindos da conta para aplicar localmente.
    pub pulled: Vec<(String, Option<Value>)>,
    pub pushed: Vec<String>,
    pub checkpoints: Checkpoints,
}

/// Reconcilia itens locais suportados com a conta. `local` traz
/// `None` para tombstone pendente (amigo removido). Itens não
/// suportados são ignorados por completo (nunca deletados).
pub fn reconcile(
    local: &BTreeMap<String, Option<Value>>,
    remote: &dyn AccountRepository,
    checkpoints: &Checkpoints,
) -> Result<SyncOutcome> {
    let revisions = remote.list()?;
    let mut outcome = SyncOutcome {
        complete: true,
        checkpoints: checkpoints.clone(),
        ..SyncOutcome::default()
    };
    let mut keys: Vec<String> = local.keys().cloned().collect();
    for key in revisions.keys().chain(checkpoints.keys()) {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys.sort();
    for key in keys {
        if !supports_key(&key) {
            continue;
        }
        let checkpoint = checkpoints.get(&key);
        let revision = revisions.get(&key);
        let item = local.get(&key).cloned().unwrap_or(None);
        let digest = item_digest(item.as_ref());
        // Primeira sync (sem checkpoint) a conta vence nos existentes;
        // local igual ao checkpoint e conta mudou: conta vence. Os
        // dois lados mudados caem no push (última escrita vence).
        let pull = revision.is_some()
            && checkpoint.is_none_or(|checkpoint| checkpoint.digest == digest)
            && checkpoint.is_none_or(|checkpoint| Some(&checkpoint.revision) != revision);
        if pull {
            let revision = revision.cloned().unwrap_or_default();
            match remote.read(&key, &revision)? {
                Some(payload) => {
                    outcome.checkpoints.insert(
                        key.clone(),
                        Checkpoint {
                            digest: item_digest(payload.as_ref()),
                            revision,
                        },
                    );
                    outcome.pulled.push((key, payload));
                }
                None => outcome.complete = false,
            }
        } else if item.is_some()
            || (revision.is_some()
                && checkpoint.is_some_and(|checkpoint| checkpoint.digest != "deleted"))
        {
            // Só local mudou (ou item novo): sobe com CAS na revisão
            // atual. Conflito = outra escrita venceu; próxima sync puxa.
            if checkpoint.is_some_and(|checkpoint| {
                checkpoint.digest == digest && Some(&checkpoint.revision) == revision
            }) {
                continue;
            }
            match remote.write(&key, revision.map(String::as_str), item.as_ref())? {
                Some(saved_revision) => {
                    outcome.checkpoints.insert(
                        key.clone(),
                        Checkpoint {
                            digest,
                            revision: saved_revision,
                        },
                    );
                    outcome.pushed.push(key);
                }
                None => outcome.complete = false,
            }
        }
    }
    Ok(outcome)
}

// ------------------------------------------------------------- persistência

/// Arquivo de sessão + metadados de sync do perfil.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Session>,
    /// Conta à qual este perfil local está vinculado (mesmo após sair,
    /// como o `metadata.owner` do Lira).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default)]
    pub checkpoints: Checkpoints,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<i64>,
}

impl AccountState {
    pub fn path(profile_dir: &Path) -> PathBuf {
        profile_dir.join(SESSION_FILE)
    }

    pub fn load(profile_dir: &Path) -> Self {
        std::fs::read(Self::path(profile_dir))
            .ok()
            .filter(|bytes| bytes.len() <= 1024 * 1024)
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, profile_dir: &Path) -> std::result::Result<(), String> {
        let bytes = serde_json::to_vec(self)
            .map_err(|_| "Não foi possível guardar a sessão da conta.".to_string())?;
        write_private_atomic(&Self::path(profile_dir), &bytes)
            .map_err(|error| format!("Não foi possível guardar a sessão da conta: {error}"))
    }

    /// Este perfil já está vinculado a outra conta?
    pub fn bound_to_other(&self, user_id: &str) -> bool {
        self.owner.as_deref().is_some_and(|owner| owner != user_id)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::cell::RefCell;

    fn session() -> Session {
        Session {
            access_token: "access".to_string(),
            refresh_token: "refresh".to_string(),
            expires_at: 2_000_000_000,
            user_id: "00000000-0000-4000-8000-000000000001".to_string(),
            email: "mika@example.com".to_string(),
        }
    }

    #[test]
    fn error_codes_map_to_pt_br() {
        let cases = [
            ("invalid_credentials", "Confira o e-mail e a senha"),
            ("email_not_confirmed", "Confirme o e-mail"),
            ("otp_expired", "código é inválido"),
            ("weak_password", "senha mais forte"),
            ("same_password", "senha diferente"),
            ("over_email_send_rate_limit", "Aguarde um pouco"),
            ("over_request_rate_limit", "Aguarde um pouco"),
        ];
        for (code, expected) in cases {
            let error = AccountError::from_response(
                400,
                &serde_json::json!({ "code": code, "msg": "raw" }),
            );
            assert!(
                error.message_pt.contains(expected),
                "{code}: {}",
                error.message_pt
            );
        }
        let unavailable = AccountError::from_response(
            503,
            &serde_json::json!({ "message": "Account sync unavailable" }),
        );
        assert!(
            unavailable
                .message_pt
                .contains("ainda não está configurada")
        );
    }

    #[test]
    fn session_parse_and_refresh_margin() {
        let body = serde_json::json!({
            "access_token": "a", "refresh_token": "r", "expires_in": 3600,
            "user": { "id": "uuid-1", "email": "mika@example.com" },
        });
        let parsed = Session::parse(&body, 1_000).unwrap();
        assert_eq!(parsed.expires_at, 4_600);
        assert!(!parsed.needs_refresh(1_000));
        assert!(parsed.needs_refresh(4_600 - 89));
        // Signup sem sessão (confirmação pendente) não vira sessão.
        assert!(Session::parse(&serde_json::json!({ "id": "uuid-1" }), 0).is_none());
    }

    #[test]
    fn base_url_only_official_or_loopback() {
        assert!(AccountClient::with_base_url(ACCOUNT_BASE_URL).is_ok());
        assert!(AccountClient::with_base_url("http://127.0.0.1:9999/account").is_ok());
        assert!(AccountClient::with_base_url("https://evil.example/account").is_err());
        assert!(
            AccountClient::with_base_url("http://p01--lira--tj9yvq5j5cgs.code.run/account")
                .is_err()
        );
    }

    struct FakeRepo {
        items: RefCell<BTreeMap<String, (String, Option<Value>)>>,
        next_revision: RefCell<u64>,
        writes: RefCell<Vec<String>>,
    }

    impl FakeRepo {
        fn new(items: Vec<(&str, &str, Option<Value>)>) -> Self {
            Self {
                items: RefCell::new(
                    items
                        .into_iter()
                        .map(|(key, revision, payload)| {
                            (key.to_string(), (revision.to_string(), payload))
                        })
                        .collect(),
                ),
                next_revision: RefCell::new(100),
                writes: RefCell::new(Vec::new()),
            }
        }
    }

    impl AccountRepository for FakeRepo {
        fn list(&self) -> Result<BTreeMap<String, String>> {
            Ok(self
                .items
                .borrow()
                .iter()
                .map(|(key, (revision, _))| (key.clone(), revision.clone()))
                .collect())
        }

        fn read(&self, key: &str, revision: &str) -> Result<Option<Option<Value>>> {
            Ok(self
                .items
                .borrow()
                .get(key)
                .filter(|(current, _)| current == revision)
                .map(|(_, payload)| payload.clone()))
        }

        fn write(
            &self,
            key: &str,
            revision: Option<&str>,
            payload: Option<&Value>,
        ) -> Result<Option<String>> {
            self.writes.borrow_mut().push(key.to_string());
            let mut items = self.items.borrow_mut();
            let current = items.get(key).map(|(revision, _)| revision.clone());
            if current.as_deref() != revision {
                return Ok(None);
            }
            let mut next = self.next_revision.borrow_mut();
            *next += 1;
            let saved = format!("rev-{next}");
            items.insert(key.to_string(), (saved.clone(), payload.cloned()));
            Ok(Some(saved))
        }
    }

    fn local(items: Vec<(&str, Option<Value>)>) -> BTreeMap<String, Option<Value>> {
        items
            .into_iter()
            .map(|(key, payload)| (key.to_string(), payload))
            .collect()
    }

    #[test]
    fn reconcile_first_sync_account_wins_and_unsupported_untouched() {
        let repo = FakeRepo::new(vec![
            (
                "profile",
                "r1",
                Some(serde_json::json!({ "name": "Conta" })),
            ),
            (
                "space:abc",
                "r1",
                Some(serde_json::json!({ "name": "Mapa" })),
            ),
            ("digimon", "r1", Some(serde_json::json!({ "tamer": {} }))),
        ]);
        let outcome = reconcile(
            &local(vec![(
                "profile",
                Some(serde_json::json!({ "name": "Local" })),
            )]),
            &repo,
            &Checkpoints::new(),
        )
        .unwrap();
        assert!(outcome.complete);
        assert_eq!(outcome.pulled.len(), 1);
        assert_eq!(outcome.pulled[0].1.as_ref().unwrap()["name"], "Conta");
        assert!(repo.writes.borrow().is_empty(), "nada é escrito/deletado");
        assert!(repo.items.borrow().contains_key("space:abc"));
    }

    #[test]
    fn reconcile_local_change_pushes_remote_change_pulls() {
        let profile = serde_json::json!({ "name": "Mika" });
        let checkpoints: Checkpoints = [(
            "profile".to_string(),
            Checkpoint {
                digest: item_digest(Some(&profile)),
                revision: "r1".to_string(),
            },
        )]
        .into_iter()
        .collect();
        // Só local mudou -> push com CAS.
        let repo = FakeRepo::new(vec![("profile", "r1", Some(profile.clone()))]);
        let outcome = reconcile(
            &local(vec![(
                "profile",
                Some(serde_json::json!({ "name": "Mika Nova" })),
            )]),
            &repo,
            &checkpoints,
        )
        .unwrap();
        assert_eq!(outcome.pushed, vec!["profile".to_string()]);
        assert!(outcome.pulled.is_empty());
        // Só conta mudou -> pull.
        let repo = FakeRepo::new(vec![(
            "profile",
            "r2",
            Some(serde_json::json!({ "name": "Da Conta" })),
        )]);
        let outcome = reconcile(
            &local(vec![("profile", Some(profile.clone()))]),
            &repo,
            &checkpoints,
        )
        .unwrap();
        assert_eq!(outcome.pulled.len(), 1);
        // Nada mudou -> nada acontece.
        let repo = FakeRepo::new(vec![("profile", "r1", Some(profile.clone()))]);
        let outcome = reconcile(
            &local(vec![("profile", Some(profile))]),
            &repo,
            &checkpoints,
        )
        .unwrap();
        assert!(outcome.pulled.is_empty() && outcome.pushed.is_empty());
        assert!(repo.writes.borrow().is_empty());
    }

    #[test]
    fn reconcile_tombstone_and_conflict() {
        let friend_key = "friend:u-bbbbbbbbbbbbbbbbbbbb";
        let payload = serde_json::json!({ "id": "u-bbbbbbbbbbbbbbbbbbbb", "name": "Bia" });
        let checkpoints: Checkpoints = [(
            friend_key.to_string(),
            Checkpoint {
                digest: item_digest(Some(&payload)),
                revision: "r1".to_string(),
            },
        )]
        .into_iter()
        .collect();
        // Removido localmente, conta igual -> tombstone sobe.
        let repo = FakeRepo::new(vec![(friend_key, "r1", Some(payload.clone()))]);
        let outcome = reconcile(&local(vec![(friend_key, None)]), &repo, &checkpoints).unwrap();
        assert_eq!(outcome.pushed, vec![friend_key.to_string()]);
        assert_eq!(repo.items.borrow()[friend_key].1, None);
        // Conflito de CAS -> incompleto, sem checkpoint novo.
        struct ConflictRepo;
        impl AccountRepository for ConflictRepo {
            fn list(&self) -> Result<BTreeMap<String, String>> {
                Ok([("profile".to_string(), "r9".to_string())]
                    .into_iter()
                    .collect())
            }
            fn read(&self, _key: &str, _revision: &str) -> Result<Option<Option<Value>>> {
                Ok(None)
            }
            fn write(
                &self,
                _key: &str,
                _revision: Option<&str>,
                _payload: Option<&Value>,
            ) -> Result<Option<String>> {
                Ok(None)
            }
        }
        let checkpoints: Checkpoints = [(
            "profile".to_string(),
            Checkpoint {
                digest: item_digest(Some(&serde_json::json!({ "name": "Antes" }))),
                revision: "r1".to_string(),
            },
        )]
        .into_iter()
        .collect();
        let outcome = reconcile(
            &local(vec![(
                "profile",
                Some(serde_json::json!({ "name": "Depois" })),
            )]),
            &ConflictRepo,
            &checkpoints,
        )
        .unwrap();
        assert!(!outcome.complete);
    }

    #[test]
    fn state_persists_private_and_binds_owner() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = AccountState {
            session: Some(session()),
            owner: Some(session().user_id),
            ..AccountState::default()
        };
        state.checkpoints.insert(
            "profile".to_string(),
            Checkpoint {
                digest: "abc".to_string(),
                revision: "r1".to_string(),
            },
        );
        state.save(dir.path()).unwrap();
        let loaded = AccountState::load(dir.path());
        assert_eq!(loaded.session.as_ref().unwrap().email, "mika@example.com");
        assert!(loaded.bound_to_other("outra-conta"));
        assert!(!loaded.bound_to_other(&session().user_id));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(AccountState::path(dir.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// Fixture local simulando o proxy `/account` (sem conta real):
    /// login, listagem, leitura e escrita CAS de itens.
    #[test]
    fn client_talks_to_local_account_fixture() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let (mut head_end, mut content_length) = (None, 0usize);
                loop {
                    let read = stream.read(&mut chunk).unwrap();
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..read]);
                    if head_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        head_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&raw[..pos]).to_lowercase();
                        content_length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse().ok())
                            .unwrap_or(0);
                    }
                    if let Some(end) = head_end
                        && raw.len() >= end + content_length
                    {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&raw).to_string();
                seen.push(request.clone());
                let body = if request.contains("/auth/v1/token?grant_type=password") {
                    serde_json::json!({
                        "access_token": "fixture-access",
                        "refresh_token": "fixture-refresh",
                        "expires_in": 3600,
                        "user": {
                            "id": "00000000-0000-4000-8000-000000000001",
                            "email": "mika@example.com"
                        }
                    })
                    .to_string()
                } else if request.contains("select=item_key,revision") {
                    serde_json::json!([
                        { "item_key": "profile", "revision": "1" },
                        { "item_key": "space:abc", "revision": "7" }
                    ])
                    .to_string()
                } else if request.contains("select=payload") {
                    serde_json::json!([{ "payload": { "name": "Mika da conta" } }]).to_string()
                } else if request.contains("/rest/v1/rpc/lira_write_account_item") {
                    "\"2\"".to_string()
                } else {
                    "null".to_string()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
            seen
        });
        let client =
            AccountClient::with_base_url(&format!("http://127.0.0.1:{port}/account")).unwrap();
        let session = client
            .sign_in("mika@example.com", "senha-fixture", 1_000)
            .unwrap();
        assert_eq!(session.email, "mika@example.com");
        let items = client.list_items(&session).unwrap();
        assert_eq!(items.get("profile").map(String::as_str), Some("1"));
        let payload = client.read_item(&session, "profile", "1").unwrap();
        assert_eq!(
            payload
                .flatten()
                .and_then(|value| value.get("name").cloned()),
            Some(serde_json::json!("Mika da conta"))
        );
        let revision = client
            .write_item(
                &session,
                "profile",
                Some("1"),
                Some(&serde_json::json!({ "name": "Mika" })),
            )
            .unwrap();
        assert_eq!(revision.as_deref(), Some("2"));
        let seen = server.join().unwrap();
        assert!(seen.iter().all(|request| {
            request
                .to_lowercase()
                .contains("apikey: sb_publishable_lira_proxy")
        }));
        assert!(
            seen[1].contains("authorization: Bearer fixture-access")
                || seen[1]
                    .to_lowercase()
                    .contains("authorization: bearer fixture-access")
        );
    }
}
