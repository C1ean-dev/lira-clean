//! Verificação, download e validação criptográfica de atualizações de aplicativo.
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const ENDPOINT: &str = "https://p01--lira--tj9yvq5j5cgs.code.run/updates/lira-clean/latest";
pub const MAX_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 32 * 1024;
pub const APK_MAGIC: &[u8] = b"PK\x03\x04";
pub const EXE_MAGIC: &[u8] = b"MZ";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Android,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Artifact {
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub release_url: String,
    pub installer: Artifact,
    pub android: Option<Artifact>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub version: String,
    pub release_url: String,
    pub artifact: Artifact,
}

pub fn parse_strict_version(value: &str) -> Option<(u64, u64, u64)> {
    let mut parts = value.split('.');
    let major = parse_segment(parts.next()?)?;
    let minor = parse_segment(parts.next()?)?;
    let patch = parse_segment(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_segment(segment: &str) -> Option<u64> {
    if segment.is_empty()
        || !segment.bytes().all(|byte| byte.is_ascii_digit())
        || (segment.len() > 1 && segment.starts_with('0'))
    {
        return None;
    }
    segment.parse().ok()
}

pub fn parse_installed_version(value: &str) -> Option<(u64, u64, u64)> {
    let trimmed = value.trim();
    let stripped = trimmed.strip_suffix("-preview").unwrap_or(trimmed);
    parse_strict_version(stripped)
}

fn is_loopback_url(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

pub fn validate_endpoint(endpoint: &str, test_mode: bool) -> Option<url::Url> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return None;
    }
    if !test_mode {
        return (trimmed == ENDPOINT)
            .then(|| url::Url::parse(ENDPOINT).ok())
            .flatten();
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != "/updates/lira-clean/latest"
    {
        return None;
    }
    let allowed = match parsed.scheme() {
        "https" => parsed.host_str() == Some("p01--lira--tj9yvq5j5cgs.code.run"),
        "http" => is_loopback_url(&parsed),
        _ => false,
    };
    allowed.then_some(parsed)
}

fn valid_asset_url(asset_url: &str, expected_origin: Option<&url::Url>, test_mode: bool) -> bool {
    let Ok(asset) = url::Url::parse(asset_url) else {
        return false;
    };
    if !asset.username().is_empty()
        || asset.password().is_some()
        || asset.query().is_some()
        || asset.fragment().is_some()
    {
        return false;
    }
    let scheme_ok = match asset.scheme() {
        "https" => asset.host_str() == Some("p01--lira--tj9yvq5j5cgs.code.run"),
        "http" => test_mode && is_loopback_url(&asset),
        _ => false,
    };
    if !scheme_ok {
        return false;
    }
    if let Some(feed) = expected_origin
        && asset.origin() != feed.origin()
    {
        return false;
    }
    asset
        .path()
        .strip_prefix("/updates/lira-clean/assets/")
        .and_then(|id| id.parse::<u64>().ok())
        .is_some_and(|id| id > 0)
}

pub fn select_release(
    release: Release,
    endpoint: &str,
    installed_version: &str,
    platform: Platform,
    test_mode: bool,
) -> Option<Offer> {
    let remote = parse_strict_version(&release.version)?;
    let installed = parse_installed_version(installed_version)?;
    if remote <= installed {
        return None;
    }
    if release.release_url
        != format!(
            "https://github.com/C1ean-dev/lira-clean/releases/tag/v{}",
            release.version
        )
    {
        return None;
    }
    let feed = validate_endpoint(endpoint, test_mode)?;
    let candidate = match platform {
        Platform::Windows => release.installer,
        Platform::Android => release.android?,
    };
    if candidate.size == 0
        || candidate.size > MAX_ARTIFACT_BYTES
        || candidate.sha256.len() != 64
        || !candidate
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || !valid_asset_url(&candidate.url, Some(&feed), test_mode)
    {
        return None;
    }
    Some(Offer {
        version: release.version,
        release_url: release.release_url,
        artifact: Artifact {
            url: candidate.url,
            size: candidate.size,
            sha256: candidate.sha256.to_ascii_lowercase(),
        },
    })
}

fn agent(seconds: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(seconds)))
        .max_redirects(0)
        .proxy(None)
        .build()
        .into()
}

pub fn check(
    endpoint: &str,
    installed_version: &str,
    platform: Platform,
    test_mode: bool,
) -> Result<Option<Offer>, String> {
    if validate_endpoint(endpoint, test_mode).is_none() {
        return Err("Endpoint de atualização inválido.".into());
    }
    let mut response = agent(8)
        .get(endpoint)
        .header("User-Agent", "Lira-Clean-Native-Updater")
        .call()
        .map_err(|_| "Não foi possível consultar atualizações.".to_owned())?;
    if response.status() == 204 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(MAX_METADATA_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Resposta de atualização interrompida.".to_owned())?;
    if bytes.len() > MAX_METADATA_BYTES {
        return Err("Resposta de atualização inválida.".into());
    }
    let release: Release = serde_json::from_slice(&bytes)
        .map_err(|_| "Resposta de atualização inválida.".to_owned())?;
    Ok(select_release(
        release,
        endpoint,
        installed_version,
        platform,
        test_mode,
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn file_matches(path: &Path, expected_size: u64, expected_sha256: &str, magic: &[u8]) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if metadata.len() != expected_size {
        return false;
    }
    let mut hash = Context::new(&SHA256);
    let mut header = Vec::with_capacity(magic.len());
    let mut buffer = [0_u8; 65536];
    let mut total = 0_u64;
    loop {
        let Ok(count) = file.read(&mut buffer) else {
            return false;
        };
        if count == 0 {
            break;
        }
        total = total.saturating_add(count as u64);
        if total > expected_size {
            return false;
        }
        if header.len() < magic.len() {
            let take = (magic.len() - header.len()).min(count);
            header.extend_from_slice(&buffer[..take]);
        }
        hash.update(&buffer[..count]);
    }
    total == expected_size
        && header.as_slice() == magic
        && sha256_hex(hash.finish().as_ref()) == expected_sha256.to_ascii_lowercase()
}

struct TempDownloadFile {
    path: PathBuf,
    file: Option<File>,
    defused: bool,
}

impl TempDownloadFile {
    fn create(directory: &Path) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis());
        let pid = std::process::id();
        for _ in 0..16 {
            let seq = TEMP_SEQ.fetch_add(1, Relaxed);
            let path = directory.join(format!(".lira-update-{pid}-{nanos}-{seq}.tmp"));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        defused: false,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err("Não foi possível salvar a atualização.".into()),
            }
        }
        Err("Não foi possível salvar a atualização.".into())
    }

    fn persist(mut self, target: &Path) -> Result<(), String> {
        if let Some(mut file) = self.file.take() {
            file.flush()
                .and_then(|()| file.sync_data())
                .map_err(|_| "Não foi possível gravar o instalador.".to_owned())?;
        }
        if target.exists() {
            let _ = fs::remove_file(target);
        }
        fs::rename(&self.path, target)
            .map_err(|_| "Não foi possível concluir o download.".to_owned())?;
        self.defused = true;
        Ok(())
    }
}

impl Drop for TempDownloadFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.defused {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn is_single_file_name(file_name: &str) -> bool {
    if file_name.is_empty() || file_name.contains('/') || file_name.contains('\\') {
        return false;
    }
    let mut components = Path::new(file_name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn cleanup_stale_files(directory: &Path, keep_name: &str) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name != keep_name && (name.ends_with(".tmp") || name.ends_with(".apk")) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn cleanup_obsolete_apks(directory: &Path, keep_name: Option<&str>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if Some(name) != keep_name && (name.ends_with(".tmp") || name.ends_with(".apk")) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn download_verified(
    offer: &Offer,
    directory: &Path,
    file_name: &str,
    magic: &[u8],
    test_mode: bool,
    progress: &AtomicU64,
) -> Result<PathBuf, String> {
    if !is_single_file_name(file_name)
        || offer.artifact.size == 0
        || offer.artifact.size > MAX_ARTIFACT_BYTES
        || offer.artifact.sha256.len() != 64
        || !offer
            .artifact
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || !valid_asset_url(&offer.artifact.url, None, test_mode)
    {
        return Err("Resposta de atualização inválida.".into());
    }
    fs::create_dir_all(directory)
        .map_err(|_| "Não foi possível preparar a atualização.".to_owned())?;
    cleanup_stale_files(directory, file_name);
    let final_path = directory.join(file_name);
    if file_matches(
        &final_path,
        offer.artifact.size,
        &offer.artifact.sha256,
        magic,
    ) {
        progress.store(offer.artifact.size, Relaxed);
        return Ok(final_path);
    }

    let mut temp = TempDownloadFile::create(directory)?;
    let mut response = agent(300)
        .get(&offer.artifact.url)
        .header("User-Agent", "Lira-Clean-Native-Updater")
        .call()
        .map_err(|_| "Falha ao baixar a atualização. Tente novamente.".to_owned())?;
    let mut reader = response
        .body_mut()
        .as_reader()
        .take(offer.artifact.size + 1);
    let mut hash = Context::new(&SHA256);
    let mut length = 0_u64;
    let mut header = Vec::with_capacity(magic.len());
    let mut buffer = [0_u8; 65536];
    let Some(file) = temp.file.as_mut() else {
        return Err("Não foi possível salvar a atualização.".into());
    };
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|_| "O download foi interrompido. Tente novamente.".to_owned())?;
        if count == 0 {
            break;
        }
        length = length.saturating_add(count as u64);
        if length > offer.artifact.size {
            return Err("O instalador tem um tamanho diferente do publicado.".into());
        }
        if header.len() < magic.len() {
            let take = (magic.len() - header.len()).min(count);
            header.extend_from_slice(&buffer[..take]);
        }
        hash.update(&buffer[..count]);
        file.write_all(&buffer[..count])
            .map_err(|_| "Não foi possível gravar o instalador.".to_owned())?;
        progress.store(length, Relaxed);
    }
    if length != offer.artifact.size
        || sha256_hex(hash.finish().as_ref()) != offer.artifact.sha256.to_ascii_lowercase()
        || header.as_slice() != magic
    {
        return Err("A verificação da atualização falhou. O instalador não será executado.".into());
    }
    temp.persist(&final_path)?;
    cleanup_obsolete_apks(directory, Some(file_name));
    Ok(final_path)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, http::StatusCode, response::Response, routing::get};

    fn sample_release(version: &str, apk_url: &str, sha256: &str, size: u64) -> Release {
        Release {
            version: version.into(),
            release_url: format!("https://github.com/C1ean-dev/lira-clean/releases/tag/v{version}"),
            installer: Artifact {
                url: apk_url.replace("/assets/43", "/assets/42"),
                size: 16,
                sha256: "b".repeat(64),
            },
            android: Some(Artifact {
                url: apk_url.into(),
                size,
                sha256: sha256.into(),
            }),
        }
    }

    #[test]
    fn android_update_selection_handles_preview_suffix_and_rejects_untrusted_sources() {
        let url = "https://p01--lira--tj9yvq5j5cgs.code.run/updates/lira-clean/assets/43";
        let sha = "a".repeat(64);
        assert!(
            select_release(
                sample_release("0.1.8", url, &sha, 64),
                ENDPOINT,
                "0.1.7-preview",
                Platform::Android,
                false,
            )
            .is_some()
        );
        for same_or_old in ["0.1.7", "0.1.6", "0.1.8-beta.1", "01.0.0"] {
            assert!(
                select_release(
                    sample_release(same_or_old, url, &sha, 64),
                    ENDPOINT,
                    "0.1.7-preview",
                    Platform::Android,
                    false,
                )
                .is_none()
            );
        }
        assert!(
            select_release(
                sample_release(
                    "0.1.8",
                    "https://evil.example/updates/lira-clean/assets/43",
                    &sha,
                    64
                ),
                ENDPOINT,
                "0.1.7-preview",
                Platform::Android,
                false,
            )
            .is_none()
        );
        assert!(validate_endpoint("http://evil.example/updates/lira-clean/latest", true).is_none());
        assert!(
            validate_endpoint(
                "http://127.0.0.1:8080/updates/lira-clean/latest?case=new",
                true
            )
            .is_some()
        );
        assert!(
            validate_endpoint("http://127.0.0.1:8080/updates/lira-clean/latest", false).is_none()
        );
    }

    #[test]
    fn check_and_download_verify_hash_magic_and_reuse_cached_apk() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let valid_apk = b"PK\x03\x04-valid-android-apk".to_vec();
        let valid_sha = {
            let mut ctx = Context::new(&SHA256);
            ctx.update(&valid_apk);
            sha256_hex(ctx.finish().as_ref())
        };
        let invalid_magic = b"MZ-not-an-apk-payload".to_vec();
        let invalid_magic_sha = {
            let mut ctx = Context::new(&SHA256);
            ctx.update(&invalid_magic);
            sha256_hex(ctx.finish().as_ref())
        };

        let (origin, handle) = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let origin = format!("http://127.0.0.1:{port}");
            let apk_bytes = valid_apk.clone();
            let apk_sha = valid_sha.clone();
            let origin_for_feed = origin.clone();
            let app = Router::new()
                .route(
                    "/updates/lira-clean/latest",
                    get(move || {
                        let feed_origin = origin_for_feed.clone();
                        let sha = apk_sha.clone();
                        let len = apk_bytes.len() as u64;
                        async move {
                            axum::Json(serde_json::json!({
                                "version": "999.0.0",
                                "release_url": "https://github.com/C1ean-dev/lira-clean/releases/tag/v999.0.0",
                                "installer": {
                                    "url": format!("{feed_origin}/updates/lira-clean/assets/42"),
                                    "size": 10,
                                    "sha256": "c".repeat(64)
                                },
                                "android": {
                                    "url": format!("{feed_origin}/updates/lira-clean/assets/43"),
                                    "size": len,
                                    "sha256": sha
                                }
                            }))
                        }
                    }),
                )
                .route(
                    "/updates/lira-clean/assets/43",
                    get({
                        let apk_bytes = valid_apk.clone();
                        move || {
                            let body = apk_bytes.clone();
                            async move { Response::new(Body::from(body)) }
                        }
                    }),
                )
                .route(
                    "/updates/lira-clean/assets/44",
                    get(move || {
                        let body = invalid_magic.clone();
                        async move { (StatusCode::OK, Body::from(body)) }
                    }),
                );
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            (origin, task)
        });

        let endpoint = format!("{origin}/updates/lira-clean/latest");
        let offer = check(&endpoint, "0.1.7-preview", Platform::Android, true)
            .unwrap()
            .unwrap();
        assert_eq!(offer.version, "999.0.0");

        let dir = tempfile::tempdir().unwrap();
        let progress = AtomicU64::new(0);

        let bad_hash_offer = Offer {
            version: "999.0.0".into(),
            release_url: offer.release_url.clone(),
            artifact: Artifact {
                sha256: "0".repeat(64),
                ..offer.artifact.clone()
            },
        };
        assert!(
            download_verified(
                &bad_hash_offer,
                dir.path(),
                "Lira-Clean-999.0.0.apk",
                APK_MAGIC,
                true,
                &progress,
            )
            .is_err()
        );
        assert!(!dir.path().join("Lira-Clean-999.0.0.apk").exists());

        let bad_magic_offer = Offer {
            version: "999.0.0".into(),
            release_url: offer.release_url.clone(),
            artifact: Artifact {
                url: format!("{origin}/updates/lira-clean/assets/44"),
                size: 21,
                sha256: invalid_magic_sha,
            },
        };
        assert!(
            download_verified(
                &bad_magic_offer,
                dir.path(),
                "Lira-Clean-999.0.0.apk",
                APK_MAGIC,
                true,
                &progress,
            )
            .is_err()
        );

        let downloaded = download_verified(
            &offer,
            dir.path(),
            "Lira-Clean-999.0.0.apk",
            APK_MAGIC,
            true,
            &progress,
        )
        .unwrap();
        assert_eq!(downloaded, dir.path().join("Lira-Clean-999.0.0.apk"));
        assert_eq!(progress.load(Relaxed), valid_apk.len() as u64);

        // Shut down server and confirm verified cached APK is reused without network.
        handle.abort();
        let cached = download_verified(
            &offer,
            dir.path(),
            "Lira-Clean-999.0.0.apk",
            APK_MAGIC,
            true,
            &progress,
        )
        .unwrap();
        assert_eq!(cached, downloaded);
    }
}
