//! Gerenciamento de estado e agendamento de atualizações do aplicativo Android.
use lira_clean::updates::{
    APK_MAGIC, ENDPOINT, Offer, Platform, check, cleanup_obsolete_apks, download_verified,
    file_matches, parse_installed_version, validate_endpoint,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::Notify};

const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const RETRY_INTERVAL: Duration = Duration::from_secs(60);
const TEST_RETRY_INTERVAL: Duration = Duration::from_secs(1);

struct UpdaterState {
    profile: PathBuf,
    directory: PathBuf,
    installed_version: String,
    endpoint: Option<String>,
    loopback: bool,
    test_mode: bool,
    configured: bool,
    generation: u64,
    checked_at: Option<Instant>,
    interval: Duration,
    checking: bool,
    downloading: bool,
    checked_once: bool,
    offer: Option<Offer>,
    ready_path: Option<PathBuf>,
    ready_file_name: Option<String>,
    progress: Arc<AtomicU64>,
    error: String,
    test_started: bool,
}

impl UpdaterState {
    fn new(profile: &Path, test_mode: bool) -> Self {
        Self {
            profile: profile.to_path_buf(),
            directory: profile.join("updates"),
            installed_version: String::new(),
            endpoint: None,
            loopback: test_mode,
            test_mode,
            configured: false,
            generation: 0,
            checked_at: None,
            interval: CHECK_INTERVAL,
            checking: false,
            downloading: false,
            checked_once: false,
            offer: None,
            ready_path: None,
            ready_file_name: None,
            progress: Arc::new(AtomicU64::new(0)),
            error: String::new(),
            test_started: false,
        }
    }

    fn effective_endpoint(&self) -> Option<String> {
        if !self.configured || (self.test_mode && self.endpoint.is_none()) {
            return None;
        }
        Some(self.endpoint.clone().unwrap_or_else(|| ENDPOINT.into()))
    }

    fn status_json(&self) -> Value {
        let available = self.offer.as_ref().map(|offer| {
            json!({
                "version": offer.version,
                "release_url": offer.release_url,
                "size": offer.artifact.size,
                "sha256": offer.artifact.sha256,
            })
        });
        let total_bytes = self.offer.as_ref().map_or(0, |offer| offer.artifact.size);
        let downloaded_bytes = if self.ready_path.is_some() {
            total_bytes
        } else {
            self.progress.load(Relaxed).min(total_bytes)
        };
        json!({
            "installed_version": self.installed_version,
            "available": available,
            "checking": self.checking,
            "downloading": self.downloading,
            "downloaded_bytes": downloaded_bytes,
            "total_bytes": total_bytes,
            "ready_path": self.ready_path.as_ref().map(|path| path.display().to_string()),
            "file_name": self.ready_file_name,
            "error": self.error,
            "test_mode": self.test_mode,
            "test_started": self.test_started,
            "up_to_date": self.checked_once && self.offer.is_none() && self.error.is_empty(),
        })
    }
}

pub struct AndroidUpdater {
    state: Arc<Mutex<UpdaterState>>,
    wake: Arc<Notify>,
    shutdown: Arc<AtomicBool>,
}

impl AndroidUpdater {
    pub fn start(profile: &Path, test_mode: bool, runtime: &Runtime) -> Self {
        let state = Arc::new(Mutex::new(UpdaterState::new(profile, test_mode)));
        let wake = Arc::new(Notify::new());
        let shutdown = Arc::new(AtomicBool::new(false));
        spawn_worker(
            state.clone(),
            wake.clone(),
            shutdown.clone(),
            runtime.handle().clone(),
        );
        Self {
            state,
            wake,
            shutdown,
        }
    }

    pub fn configure(
        &self,
        version: String,
        endpoint: Option<String>,
        test_mode: bool,
    ) -> std::result::Result<Value, String> {
        let trimmed_version = version.trim().to_owned();
        let requested_endpoint = endpoint
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let sanitized_endpoint = match requested_endpoint {
            Some(url) => {
                if validate_endpoint(&url, true).is_none() {
                    return Err("Endpoint de atualização inválido.".into());
                }
                Some(url)
            }
            None => None,
        };
        let valid_version = parse_installed_version(&trimmed_version).is_some();

        let status = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| "Atualizador indisponível.".to_owned())?;
            let effective_test_mode = guard.loopback || test_mode || sanitized_endpoint.is_some();
            if sanitized_endpoint.is_some() && !effective_test_mode {
                return Err("Endpoint de atualização inválido.".into());
            }
            if guard.configured == valid_version
                && guard.installed_version == trimmed_version
                && guard.endpoint == sanitized_endpoint
                && guard.test_mode == effective_test_mode
            {
                return Ok(guard.status_json());
            }
            guard.generation = guard.generation.saturating_add(1);
            guard.installed_version = trimmed_version;
            guard.endpoint = sanitized_endpoint;
            guard.test_mode = effective_test_mode;
            guard.configured = valid_version;
            guard.checked_at = None;
            guard.interval = CHECK_INTERVAL;
            guard.checking = false;
            guard.downloading = false;
            guard.checked_once = false;
            guard.offer = None;
            guard.ready_path = None;
            guard.ready_file_name = None;
            guard.progress = Arc::new(AtomicU64::new(0));
            guard.error.clear();
            guard.test_started = false;
            guard.status_json()
        };
        self.wake.notify_one();
        Ok(status)
    }

    pub fn check_now(&self) -> std::result::Result<Value, String> {
        let should_wake = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| "Atualizador indisponível.".to_owned())?;
            if !guard.configured || guard.checking || guard.downloading {
                return Ok(guard.status_json());
            }
            guard.checked_at = None;
            guard.error.clear();
            true
        };
        if should_wake {
            self.wake.notify_one();
        }
        self.status()
    }

    pub fn start_download(&self, runtime: &Runtime) -> std::result::Result<Value, String> {
        let (offer, directory, test_mode, generation, progress, status) = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| "Atualizador indisponível.".to_owned())?;
            if guard.downloading || guard.ready_path.is_some() {
                return Ok(guard.status_json());
            }
            let Some(offer) = guard.offer.clone() else {
                return Err("Nenhuma atualização disponível para baixar.".into());
            };
            guard.error.clear();
            guard.test_started = false;
            guard.downloading = true;
            guard.progress.store(0, Relaxed);
            (
                offer,
                guard.directory.clone(),
                guard.test_mode,
                guard.generation,
                guard.progress.clone(),
                guard.status_json(),
            )
        };

        let state = self.state.clone();
        runtime.spawn(async move {
            let file_name = format!("Lira-Clean-{}.apk", offer.version);
            let target_name = file_name.clone();
            let result = tokio::task::spawn_blocking(move || {
                download_verified(
                    &offer,
                    &directory,
                    &target_name,
                    APK_MAGIC,
                    test_mode,
                    &progress,
                )
            })
            .await;
            if let Ok(mut guard) = state.lock()
                && guard.generation == generation
            {
                guard.downloading = false;
                match result {
                    Ok(Ok(path)) => {
                        guard.ready_path = Some(path);
                        guard.ready_file_name = Some(file_name);
                        guard.error.clear();
                    }
                    Ok(Err(message)) => {
                        guard.ready_path = None;
                        guard.ready_file_name = None;
                        guard.error = message;
                    }
                    Err(_) => {
                        guard.ready_path = None;
                        guard.ready_file_name = None;
                        guard.error = "Falha ao baixar a atualização. Tente novamente.".into();
                    }
                }
            }
        });
        Ok(status)
    }

    pub fn mark_test_installed(&self, uri: Option<String>) -> std::result::Result<Value, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "Atualizador indisponível.".to_owned())?;
        if !guard.test_mode {
            return Err("Disponível apenas no modo de teste.".into());
        }
        let Some(path) = guard.ready_path.clone() else {
            return Err("Baixe a atualização antes de instalar.".into());
        };
        let Some(offer) = guard.offer.clone() else {
            return Err("Nenhuma atualização disponível.".into());
        };
        let payload = json!({
            "path": path.display().to_string(),
            "file_name": guard.ready_file_name,
            "version": offer.version,
            "sha256": offer.artifact.sha256,
            "uri": uri,
        });
        fs::write(
            guard.profile.join("update-installer-test.json"),
            payload.to_string(),
        )
        .map_err(|_| "Falha no instalador de teste.".to_owned())?;
        guard.test_started = true;
        Ok(guard.status_json())
    }

    pub fn status(&self) -> std::result::Result<Value, String> {
        self.state
            .lock()
            .map(|guard| guard.status_json())
            .map_err(|_| "Atualizador indisponível.".to_owned())
    }
}

impl Drop for AndroidUpdater {
    fn drop(&mut self) {
        self.shutdown.store(true, Relaxed);
        self.wake.notify_waiters();
    }
}

fn spawn_worker(
    state: Arc<Mutex<UpdaterState>>,
    wake: Arc<Notify>,
    shutdown: Arc<AtomicBool>,
    handle: tokio::runtime::Handle,
) {
    handle.clone().spawn(async move {
        loop {
            if shutdown.load(Relaxed) {
                break;
            }
            let job = {
                let mut guard = match state.lock() {
                    Ok(guard) => guard,
                    Err(_) => break,
                };
                if guard.checking {
                    None
                } else if let Some(endpoint) = guard.effective_endpoint() {
                    let due = guard
                        .checked_at
                        .is_none_or(|time| time.elapsed() >= guard.interval);
                    if due {
                        guard.checking = true;
                        Some((
                            guard.generation,
                            endpoint,
                            guard.installed_version.clone(),
                            guard.test_mode,
                            guard.directory.clone(),
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            if let Some((generation, endpoint, installed_version, test_mode, directory)) = job {
                let result = tokio::task::spawn_blocking(move || {
                    let offer = check(&endpoint, &installed_version, Platform::Android, test_mode)?;
                    let ready = if let Some(ref candidate) = offer {
                        let file_name = format!("Lira-Clean-{}.apk", candidate.version);
                        cleanup_obsolete_apks(&directory, Some(&file_name));
                        let path = directory.join(&file_name);
                        file_matches(
                            &path,
                            candidate.artifact.size,
                            &candidate.artifact.sha256,
                            APK_MAGIC,
                        )
                        .then_some((path, file_name))
                    } else {
                        cleanup_obsolete_apks(&directory, None);
                        None
                    };
                    Ok::<_, String>((offer, ready))
                })
                .await;

                if let Ok(mut guard) = state.lock()
                    && guard.generation == generation
                {
                    guard.checking = false;
                    guard.checked_at = Some(Instant::now());
                    match result {
                        Ok(Ok((offer, ready))) => {
                            if guard.offer != offer {
                                guard.ready_path = None;
                                guard.ready_file_name = None;
                                guard.downloading = false;
                                guard.progress = Arc::new(AtomicU64::new(0));
                                guard.error.clear();
                                guard.test_started = false;
                            }
                            if let Some((path, file_name)) = ready {
                                if let Some(ref current_offer) = offer {
                                    guard.progress.store(current_offer.artifact.size, Relaxed);
                                }
                                guard.ready_path = Some(path);
                                guard.ready_file_name = Some(file_name);
                            }
                            guard.offer = offer;
                            guard.checked_once = true;
                            guard.interval = CHECK_INTERVAL;
                        }
                        Ok(Err(_)) | Err(_) => {
                            guard.interval = if guard.test_mode {
                                TEST_RETRY_INTERVAL
                            } else {
                                RETRY_INTERVAL
                            };
                        }
                    }
                }
                continue;
            }

            let wait_for = state
                .lock()
                .ok()
                .map(|guard| {
                    if guard.effective_endpoint().is_none() {
                        CHECK_INTERVAL
                    } else if let Some(last) = guard.checked_at {
                        guard.interval.saturating_sub(last.elapsed())
                    } else {
                        Duration::from_millis(100)
                    }
                })
                .unwrap_or(CHECK_INTERVAL);
            tokio::select! {
                _ = tokio::time::sleep(wait_for) => {},
                _ = wake.notified() => {},
            }
        }
    });
}
