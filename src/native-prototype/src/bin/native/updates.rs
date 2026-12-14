use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

use eframe::egui;
use lira_clean::updates::{ENDPOINT, EXE_MAGIC, Offer, Platform, check, download_verified};

pub const VERSION: &str = match option_env!("LIRA_RELEASE_VERSION") {
    Some(value) => value,
    None => env!("CARGO_PKG_VERSION"),
};
#[derive(Clone)]
pub struct Config {
    pub profile: PathBuf,
    pub endpoint: Option<String>,
    pub test_mode: bool,
}

pub struct Updater {
    config: Config,
    checked: Option<Instant>,
    interval: Duration,
    checking: Option<Receiver<Result<Option<Offer>, String>>>,
    check_failed: bool,
    downloading: Option<Receiver<Result<PathBuf, String>>>,
    release: Option<Offer>,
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
            check_failed: false,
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
            let test_mode = self.config.test_mode;
            let endpoint = self
                .config
                .endpoint
                .clone()
                .unwrap_or_else(|| ENDPOINT.into());
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = done.send(check(&endpoint, VERSION, Platform::Windows, test_mode));
                ctx.request_repaint();
            });
        }
        if let Some(result) = self
            .checking
            .as_ref()
            .and_then(|pending| pending.try_recv().ok())
        {
            self.check_failed = result.is_err();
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
    pub fn settings(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.small(format!("Versão {VERSION}"));
            let enabled = self.checking.is_none()
                && self.downloading.is_none()
                && (!self.config.test_mode || self.config.endpoint.is_some());
            if ui
                .add_enabled(enabled, egui::Button::new("Verificar atualizações"))
                .clicked()
            {
                self.checked = None;
                ui.ctx().request_repaint();
            }
        });
        if self.config.test_mode && self.config.endpoint.is_none() {
            return;
        }
        if self.checking.is_some() || self.checked.is_none() {
            ui.small("Verificando atualizações…");
        } else if self.check_failed {
            ui.small("Não foi possível verificar as atualizações.");
        } else if self.release.is_some() {
            self.button(ui);
        } else {
            ui.small("O Lira Clean está atualizado.");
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
        let test_mode = self.config.test_mode;
        let progress = self.progress.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let name = format!("Lira-Clean-Nativo-{}.exe", release.version);
            let _ = done.send(download_verified(
                &release, &directory, &name, EXE_MAGIC, test_mode, &progress,
            ));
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
                ui.add(egui::ProgressBar::new(self.progress.load(Relaxed) as f32 / release.artifact.size as f32).show_percentage());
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
