use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

use eframe::egui;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const ENDPOINT: &str = "https://p01--lira--tj9yvq5j5cgs.code.run/updates/lira-clean/latest";
pub const VERSION: &str = match option_env!("LIRA_RELEASE_VERSION") {
    Some(value) => value,
    None => env!("CARGO_PKG_VERSION"),
};
const MAX_INSTALLER: u64 = 256 * 1024 * 1024;

#[derive(Clone)]
pub struct Config {
    pub profile: PathBuf,
    pub endpoint: Option<String>,
    pub test_mode: bool,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub release_url: String,
    installer: Installer,
}
#[derive(Clone, Deserialize, PartialEq, Eq)]
struct Installer {
    url: String,
    size: u64,
    sha256: String,
}

fn validate(release: Release, endpoint: &str, current: &str) -> Option<Release> {
    let version = semver::Version::parse(&release.version).ok()?;
    let current = semver::Version::parse(current).ok()?;
    let feed = url::Url::parse(endpoint).ok()?;
    let asset = url::Url::parse(&release.installer.url).ok()?;
    if version <= current
        || !version.pre.is_empty()
        || !version.build.is_empty()
        || release.release_url
            != format!(
                "https://github.com/C1ean-dev/lira-clean/releases/tag/v{}",
                release.version
            )
        || asset.origin() != feed.origin()
        || asset.username() != ""
        || asset.password().is_some()
        || asset.query().is_some()
        || asset.fragment().is_some()
        || !asset
            .path()
            .strip_prefix("/updates/lira-clean/assets/")
            .and_then(|id| id.parse::<u64>().ok())
            .is_some_and(|id| id > 0)
        || release.installer.size == 0
        || release.installer.size > MAX_INSTALLER
        || release.installer.sha256.len() != 64
        || !release
            .installer
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(release)
}

fn agent(seconds: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(seconds)))
        .max_redirects(0)
        .build()
        .into()
}

fn check(endpoint: &str) -> Result<Option<Release>, String> {
    let mut response = agent(8)
        .get(endpoint)
        .header("User-Agent", "Lira-Clean-Native-Updater")
        .call()
        .map_err(|_| "Não foi possível consultar atualizações.")?;
    if response.status() == 204 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(32769)
        .read_to_end(&mut bytes)
        .map_err(|_| "Resposta de atualização interrompida.")?;
    if bytes.len() > 32768 {
        return Err("Resposta de atualização inválida.".into());
    }
    let release =
        serde_json::from_slice(&bytes).map_err(|_| "Resposta de atualização inválida.")?;
    Ok(validate(release, endpoint, VERSION))
}

fn download(
    release: &Release,
    directory: &std::path::Path,
    progress: &AtomicU64,
) -> Result<PathBuf, String> {
    fs::create_dir_all(directory).map_err(|_| "Não foi possível preparar a atualização.")?;
    let mut file = tempfile::NamedTempFile::new_in(directory)
        .map_err(|_| "Não foi possível salvar a atualização.")?;
    let mut response = agent(180)
        .get(&release.installer.url)
        .call()
        .map_err(|_| "Falha ao baixar a atualização. Tente novamente.")?;
    let mut reader = response
        .body_mut()
        .as_reader()
        .take(release.installer.size + 1);
    let mut hash = Sha256::new();
    let mut length = 0;
    let mut header: Vec<u8> = Vec::new();
    let mut buffer = [0; 65536];
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|_| "O download foi interrompido. Tente novamente.")?;
        if count == 0 {
            break;
        }
        length += count as u64;
        if length > release.installer.size {
            return Err("O instalador tem um tamanho diferente do publicado.".into());
        }
        if header.len() < 2 {
            header.extend(buffer[..count].iter().take(2 - header.len()));
        }
        hash.update(&buffer[..count]);
        file.write_all(&buffer[..count])
            .map_err(|_| "Não foi possível gravar o instalador.")?;
        progress.store(length, Relaxed);
    }
    if length != release.installer.size
        || crate::hex(&hash.finalize()) != release.installer.sha256.to_lowercase()
        || header != b"MZ"
    {
        return Err("A verificação da atualização falhou. O instalador não será executado.".into());
    }
    let path = directory.join(format!("Lira-Clean-Nativo-{}.exe", release.version));
    file.persist(&path)
        .map_err(|_| "Não foi possível concluir o download.")?;
    Ok(path)
}

pub struct Updater {
    config: Config,
    checked: Option<Instant>,
    interval: Duration,
    checking: Option<Receiver<Result<Option<Release>, String>>>,
    downloading: Option<Receiver<Result<PathBuf, String>>>,
    pub release: Option<Release>,
    ready: Option<PathBuf>,
    progress: Arc<AtomicU64>,
    error: String,
    open: bool,
    test_started: bool,
}

impl Updater {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            checked: None,
            interval: Duration::from_secs(6 * 3600),
            checking: None,
            downloading: None,
            release: None,
            ready: None,
            progress: Arc::new(AtomicU64::new(0)),
            error: String::new(),
            open: false,
            test_started: false,
        }
    }
    pub fn poll(&mut self, ctx: &egui::Context) {
        if !(self.config.test_mode && self.config.endpoint.is_none())
            && self.checking.is_none()
            && self
                .checked
                .is_none_or(|time| time.elapsed() > self.interval)
        {
            self.checked = Some(Instant::now());
            let (done, result) = mpsc::channel();
            self.checking = Some(result);
            let endpoint = self
                .config
                .endpoint
                .clone()
                .unwrap_or_else(|| ENDPOINT.into());
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = done.send(check(&endpoint));
                ctx.request_repaint();
            });
        }
        if let Some(result) = self
            .checking
            .as_ref()
            .and_then(|pending| pending.try_recv().ok())
        {
            if let Ok(release) = result {
                if self.release != release {
                    self.open = false;
                    self.ready = None;
                    self.downloading = None;
                    self.progress = Arc::new(AtomicU64::new(0));
                    self.error.clear();
                    self.test_started = false;
                }
                self.release = release;
                self.interval = Duration::from_secs(6 * 3600);
            } else {
                // The signaling service may be starting, or the network may briefly be offline.
                self.interval = Duration::from_secs(if self.config.test_mode { 1 } else { 60 });
            }
            self.checked = Some(Instant::now());
            self.checking = None;
        }
        if let Some(result) = self
            .downloading
            .as_ref()
            .and_then(|pending| pending.try_recv().ok())
        {
            match result {
                Ok(path) => self.ready = Some(path),
                Err(error) => self.error = error,
            }
            self.downloading = None;
        }
    }
    pub fn button(&mut self, ui: &mut egui::Ui) {
        if let Some(release) = &self.release
            && ui
                .button(format!("Atualizar para {}", release.version))
                .clicked()
        {
            self.open = true;
            if self.ready.is_none() && self.downloading.is_none() {
                self.start_download(ui.ctx());
            }
        }
    }
    fn start_download(&mut self, ctx: &egui::Context) {
        let Some(release) = self.release.clone() else {
            return;
        };
        self.error.clear();
        self.progress.store(0, Relaxed);
        let (done, result) = mpsc::channel();
        self.downloading = Some(result);
        let directory = self.config.profile.join("updates");
        let progress = self.progress.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = done.send(download(&release, &directory, &progress));
            ctx.request_repaint();
        });
    }
    pub fn show(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        let Some(release) = self.release.clone() else {
            return;
        };
        egui::Modal::new(egui::Id::new("lira-update")).show(ctx, |ui| {
            ui.set_width(380.0); ui.heading("Atualizar o Lira");
            ui.label(format!("Versão {VERSION} → {}", release.version));
            if self.downloading.is_some() {
                ui.label("Baixando atualização…");
                ui.add(egui::ProgressBar::new(self.progress.load(Relaxed) as f32 / release.installer.size as f32).show_percentage());
            }
            if let Some(path) = &self.ready {
                ui.label("Atualização baixada e verificada.");
                ui.small("A instalação fechará esta janela. Seus grupos e configurações serão preservados.");
                if ui.button("Instalar atualização").clicked() {
                    if self.config.test_mode {
                        match fs::write(self.config.profile.join("update-installer-test.json"), serde_json::json!({"path":path,"version":release.version,"wait_pid":std::process::id()}).to_string()) {
                            Ok(()) => self.test_started = true, Err(_) => self.error = "Falha no instalador de teste.".into(),
                        }
                    } else {
                        match std::process::Command::new(path).arg(format!("/WAITPID={}", std::process::id())).spawn() {
                            Ok(_) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                            Err(_) => self.error = "Não foi possível abrir o instalador. Tente novamente.".into(),
                        }
                    }
                }
            }
            if self.test_started { ui.label("Instalador de teste iniciado."); }
            if !self.error.is_empty() {
                ui.colored_label(egui::Color32::LIGHT_RED, &self.error);
                if self.downloading.is_none() && self.ready.is_none() && ui.button("Tentar baixar novamente").clicked() { self.start_download(ctx); }
            }
            if ui.button("Fechar atualização").clicked() { self.open = false; }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn release(version: &str) -> Release {
        Release {
            version: version.into(),
            release_url: format!("https://github.com/C1ean-dev/lira-clean/releases/tag/v{version}"),
            installer: Installer {
                url: "https://p01--lira--tj9yvq5j5cgs.code.run/updates/lira-clean/assets/42".into(),
                size: 10,
                sha256: "a".repeat(64),
            },
        }
    }
    #[test]
    fn only_new_stable_releases_from_the_expected_repository_and_service_are_offered() {
        assert!(validate(release("0.1.1"), ENDPOINT, "0.1.0").is_some());
        for version in ["0.1.0", "0.0.9", "0.1.1-beta.1", "invalid"] {
            assert!(validate(release(version), ENDPOINT, "0.1.0").is_none());
        }
        let mut wrong = release("0.1.1");
        wrong.installer.url = "https://example.com/evil.exe".into();
        assert!(validate(wrong, ENDPOINT, "0.1.0").is_none());
    }
}
