use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const ENDPOINT: &str = "https://p01--lira--tj9yvq5j5cgs.code.run/report-issue/lira-clean";
const REPOSITORY: &str = "https://github.com/C1ean-dev/lira-clean/issues";
const MAX_LOG: u64 = 512 * 1024;
const MAX_ENTRIES: usize = 256;
const MAX_FILE: usize = 2 * 1024 * 1024;
const MAX_FILES_TOTAL: usize = 5 * 1024 * 1024;
const MAX_FILES: usize = 8;
// The existing report backend caps each Gist text file at 500,000 characters.
const PART_SIZE: usize = 400_000;

#[derive(Clone)]
struct Attachment {
    path: PathBuf,
    name: String,
    bytes: Arc<[u8]>,
}

#[derive(Deserialize, Serialize)]
struct ManifestEntry {
    name: String,
    size: usize,
    sha256: String,
    parts: Vec<String>,
}

fn attach_to_payload(payload: &mut Payload, attachments: &[Attachment]) {
    if attachments.is_empty() {
        return;
    }
    let mut manifest = Vec::new();
    payload
        .body
        .push_str("\n\n### Arquivos anexados pelo usuário\n\n");
    for (index, attachment) in attachments.iter().enumerate() {
        let encoded = STANDARD.encode(&attachment.bytes);
        let mut parts = Vec::new();
        for (part, content) in encoded.as_bytes().chunks(PART_SIZE).enumerate() {
            let name = format!("anexo-{:03}.parte-{:03}.b64", index + 1, part + 1);
            parts.push(name.clone());
            payload.raw_files.push(RawFile {
                name,
                content: String::from_utf8_lossy(content).into_owned(),
            });
        }
        payload.body.push_str(&format!(
            "- {} ({} bytes)\n",
            attachment.name.replace(['\r', '\n', '`'], "_"),
            attachment.bytes.len()
        ));
        manifest.push(ManifestEntry {
            name: attachment.name.clone(),
            size: attachment.bytes.len(),
            sha256: crate::hex(&Sha256::digest(&attachment.bytes)),
            parts,
        });
    }
    payload.body.push_str("\nOs arquivos originais estão codificados nas partes .b64 do pacote de logs. O manifesto registra tamanho e SHA-256. As instruções de recuperação estão em anexos-LEIA-ME.txt.\n");
    payload.raw_files.extend([
        RawFile { name: "anexos-manifesto.json".into(), content: serde_json::to_string_pretty(&manifest).unwrap_or_default() },
        RawFile { name: "anexos-LEIA-ME.txt".into(), content: "Anexos originais do Lira Nativo\n\nBaixe e extraia o ZIP completo deste Gist. Execute restaurar-anexos.ps1 no PowerShell para recuperar os arquivos em Anexos-recuperados, com verificação de tamanho e SHA-256. O script não sobrescreve arquivos existentes.\n\nTambém é possível concatenar as partes de cada item de anexos-manifesto.json, decodificar Base64 e verificar o SHA-256. Arquivos vazios não possuem partes. Os arquivos foram escolhidos explicitamente pelo usuário e são enviados na íntegra, sem anonimização.\n".into() },
        RawFile { name: "restaurar-anexos.ps1".into(), content: include_str!("restore-report-attachments.ps1").into() },
    ]);
}

fn has_attachments(payload: &Payload) -> bool {
    payload
        .raw_files
        .iter()
        .any(|file| file.name == "anexos-manifesto.json")
}

fn timestamp() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn clipped(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Diagnostics never collect conversations, profile documents, attachments or keys.
/// Scrub incidental credentials and machine-specific locations in error strings too.
fn redact(text: &str) -> String {
    static RULES: OnceLock<Vec<Regex>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        [
            r"(?i)lira://[^\s\x22<>]+",
            r#"(?i)authorization["']?\s*[=:]\s*["']?(?:bearer|basic)\s+[^\s,;"']+"#,
            r#"(?i)(?:secret|token|password|authorization|private[_-]?key)["']?\s*[=:]\s*["']?[^\s,;"']+"#,
            r"(?i)[a-z]:[\\/][^\r\n\x22]+",
            r"/(?:ip4|ip6|dns4|dns6|dns)/[^\s\x22]+",
            r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}(?::[0-9]+)?\b",
            r"\b12D3KooW[a-zA-Z0-9]+\b",
            r"internet/[a-zA-Z0-9_-]+",
        ]
        .iter()
        .filter_map(|pattern| Regex::new(pattern).ok())
        .collect()
    });
    let mut result = text.to_owned();
    for key in ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP"] {
        if let Some(value) = std::env::var_os(key) {
            let path = value.to_string_lossy();
            if !path.is_empty() {
                result = result.replace(path.as_ref(), "[pasta local]");
            }
        }
    }
    for pattern in rules {
        result = pattern.replace_all(&result, "[oculto]").into_owned();
    }
    result
}

#[derive(Clone, Deserialize, Serialize)]
struct Entry {
    timestamp: String,
    level: String,
    event: String,
    detail: String,
}

struct Journal {
    entries: VecDeque<Entry>,
    disk: bool,
}

pub struct Reports {
    journal: Mutex<Journal>,
    directory: PathBuf,
    endpoint: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Payload {
    pub title: String,
    pub description: String,
    pub body: String,
    pub raw_files: Vec<RawFile>,
    pub system_info: BTreeMap<String, String>,
}

#[derive(Clone, Serialize)]
pub struct RawFile {
    name: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    ok: bool,
    issue_url: Option<String>,
    gist_url: Option<String>,
    #[serde(default)]
    attachments: Vec<ReportFile>,
}

#[derive(Deserialize)]
pub struct ReportFile {
    pub name: String,
    pub url: String,
    size: usize,
    sha256: String,
}

pub struct Receipt {
    pub issue_url: String,
    pub gist_url: Option<String>,
    pub attachments_confirmed: bool,
    pub attachments: Vec<ReportFile>,
}

impl Reports {
    pub fn open(profile: &Path, endpoint: Option<String>) -> Arc<Self> {
        let directory = profile.join("logs");
        let mut entries = VecDeque::new();
        for name in ["lira-native.previous.jsonl", "lira-native.jsonl"] {
            if let Ok(mut file) = fs::File::open(directory.join(name)) {
                let size = file.metadata().map_or(0, |meta| meta.len());
                let start = size.saturating_sub(MAX_LOG);
                if file.seek(SeekFrom::Start(start)).is_ok() {
                    let mut bytes = Vec::new();
                    let _ = file.take(MAX_LOG).read_to_end(&mut bytes);
                    let text = String::from_utf8_lossy(&bytes);
                    for line in text.lines().skip(usize::from(start > 0)) {
                        if let Ok(entry) = serde_json::from_str::<Entry>(line) {
                            entries.push_back(entry);
                            if entries.len() > MAX_ENTRIES {
                                entries.pop_front();
                            }
                        }
                    }
                }
            }
        }
        let disk = fs::create_dir_all(&directory).is_ok();
        Arc::new(Self {
            directory,
            journal: Mutex::new(Journal { entries, disk }),
            endpoint: endpoint.unwrap_or_else(|| ENDPOINT.into()),
        })
    }

    pub fn record(&self, level: &str, event: &str, detail: &str) {
        let entry = Entry {
            timestamp: timestamp(),
            level: clipped(level, 16),
            event: clipped(event, 64),
            detail: clipped(&redact(detail), 2000),
        };
        if let Ok(mut journal) = self.journal.lock() {
            journal.disk = self.append(&entry).is_ok();
            journal.entries.push_back(entry);
            if journal.entries.len() > MAX_ENTRIES {
                journal.entries.pop_front();
            }
        }
    }

    fn append(&self, entry: &Entry) -> io::Result<()> {
        let path = self.directory.join("lira-native.jsonl");
        if fs::metadata(&path).is_ok_and(|meta| meta.len() >= MAX_LOG) {
            let previous = self.directory.join("lira-native.previous.jsonl");
            match fs::remove_file(&previous) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            fs::rename(&path, previous)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        serde_json::to_writer(&mut file, entry)?;
        file.write_all(b"\n")
    }

    pub fn persistent(&self) -> bool {
        self.journal.lock().is_ok_and(|journal| journal.disk)
    }

    pub fn prepare(&self, title: &str, description: &str, state: &str) -> Result<Payload, String> {
        let title = title.trim();
        let description = description.trim();
        if !(3..=200).contains(&title.chars().count()) {
            return Err("Informe um título entre 3 e 200 caracteres.".into());
        }
        if !(5..=8000).contains(&description.chars().count()) {
            return Err("Descreva o problema com 5 a 8.000 caracteres.".into());
        }
        let entries = self
            .journal
            .lock()
            .map_err(|_| "Diagnóstico indisponível.")?;
        let logs: Vec<_> = entries
            .entries
            .iter()
            .rev()
            .scan(0usize, |bytes, entry| {
                let line = serde_json::to_string(entry).unwrap_or_default();
                *bytes += line.len();
                (*bytes <= 128 * 1024).then_some(line)
            })
            .collect();
        let logs = redact(&logs.into_iter().rev().collect::<Vec<_>>().join("\n"));
        let connectivity = logs
            .lines()
            .filter(|line| {
                serde_json::from_str::<Entry>(line).is_ok_and(|entry| {
                    entry.event.starts_with("p2p-")
                        || entry.event == "connection-media-state"
                        || entry.event.starts_with("bootstrap-")
                })
            })
            .collect::<Vec<_>>()
            .join("\n");
        let connectivity = redact(&connectivity);
        let errors = entries
            .entries
            .iter()
            .filter(|entry| entry.level == "ERROR")
            .count();
        let summary = format!(
            "Lira Clean Nativo\n{} eventos recentes; {errors} erros registrados.\nLogs persistidos em disco: {}\nA ausência de erros registrados não comprova ausência de falha.",
            entries.entries.len(),
            entries.disk
        );
        let mut system_info = BTreeMap::from([
            ("appVersion".into(), crate::updates::VERSION.into()),
            ("application".into(), "Lira Clean Nativo".into()),
            ("os".into(), std::env::consts::OS.into()),
            ("architecture".into(), std::env::consts::ARCH.into()),
            ("timestamp".into(), timestamp()),
        ]);
        let state = redact(&clipped(state, 8000));
        system_info.insert("nativeState".into(), state.clone());
        let title = redact(title);
        let description = redact(description);
        // GitHub limits issue bodies. Full bounded logs go in rawFiles for the
        // existing backend's Gist upload; the issue always retains a recent tail.
        let tail: String = logs
            .chars()
            .rev()
            .take(4000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let body = format!(
            "### Lira Clean Nativo\n\n{description}\n\n### Sistema\n\nVersão: {}\nSO: {} / {}\nData UTC: {}\n\n### Diagnóstico\n\n{summary}\n\n```text\n{state}\n```\n\n### Eventos recentes\n\n```text\n{}\n```\n\nRelatório enviado pelo Lira Clean Nativo. Logs completos limitados aos eventos técnicos recentes; conversas, convites e arquivos não são coletados automaticamente. Anexos escolhidos pelo usuário são enviados na íntegra.",
            crate::updates::VERSION,
            std::env::consts::OS,
            std::env::consts::ARCH,
            timestamp(),
            tail.replace('`', "'")
        );
        Ok(Payload {
            title: format!("[Nativo] {title}"),
            description,
            body,
            system_info,
            raw_files: vec![
                RawFile {
                    name: "p2p-conectividade.jsonl".into(),
                    content: connectivity,
                },
                RawFile {
                    name: "lira-native.jsonl".into(),
                    content: if logs.is_empty() {
                        "Nenhum evento registrado.".into()
                    } else {
                        logs
                    },
                },
                RawFile {
                    name: "resumo.txt".into(),
                    content: summary,
                },
                RawFile {
                    name: "estado-nativo.txt".into(),
                    content: state,
                },
            ],
        })
    }

    pub fn submit(&self, payload: &Payload) -> Result<Receipt, String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(25)))
            .max_redirects(0)
            .build()
            .into();
        let mut request =
            serde_json::to_value(payload).map_err(|_| "Não foi possível preparar o relatório.")?;
        if let Some(object) = request.as_object_mut() {
            // Let the existing backend add the Gist URL to the published issue.
            // A custom body bypasses that step in its current implementation.
            object.remove("body");
            let prefix = format!("### Lira Clean Nativo\n\n{}\n\n", payload.description);
            let summary = payload.body.strip_prefix(&prefix).unwrap_or(&payload.body);
            object.insert(
                "logSummaries".into(),
                serde_json::json!({"Diagnóstico do Nativo": summary}),
            );
        }
        let bytes =
            serde_json::to_vec(&request).map_err(|_| "Não foi possível preparar o relatório.")?;
        let mut response = agent.post(&self.endpoint).header("Content-Type", "application/json")
            .send(&bytes).map_err(|error| match error {
                ureq::Error::StatusCode(429) => "Limite de relatórios atingido. Aguarde antes de tentar novamente.".to_owned(),
                ureq::Error::StatusCode(status) => format!("O serviço de relatórios respondeu HTTP {status}. Tente novamente ou salve o relatório."),
                _ => "Não foi possível enviar os logs. Verifique a conexão e tente novamente, ou salve o relatório.".to_owned(),
            })?;
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(32 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "A resposta do serviço foi interrompida.")?;
        if bytes.len() > 32 * 1024 {
            return Err("Resposta inválida do serviço de relatórios.".into());
        }
        let response: Response = serde_json::from_slice(&bytes)
            .map_err(|_| "Resposta inválida do serviço de relatórios.")?;
        if !response.ok {
            return Err(
                "O serviço não confirmou o envio. Tente novamente ou salve o relatório.".into(),
            );
        }
        let issue_url = response.issue_url.filter(|link| valid_issue(link))
            .ok_or("O serviço não retornou um comprovante válido. O relatório pode ter sido recebido; confira o GitHub antes de reenviar.")?;
        let gist_url = response.gist_url.filter(|link| valid_gist(link));
        let expected: Vec<ManifestEntry> = payload
            .raw_files
            .iter()
            .find(|file| file.name == "anexos-manifesto.json")
            .and_then(|file| serde_json::from_str(&file.content).ok())
            .unwrap_or_default();
        let gist_id = gist_url.as_ref().and_then(|url| url.rsplit('/').next());
        let attachments: Vec<_> = response
            .attachments
            .into_iter()
            .enumerate()
            .filter_map(|(index, file)| {
                let expected = expected.get(index)?;
                let wanted = format!("{}/attachments/{}/{index}", self.endpoint, gist_id?);
                (file.url == wanted
                    && file.name == expected.name
                    && file.size == expected.size
                    && file.sha256 == expected.sha256)
                    .then_some(file)
            })
            .collect();
        Ok(Receipt {
            issue_url,
            attachments_confirmed: !has_attachments(payload)
                || (!expected.is_empty() && attachments.len() == expected.len()),
            gist_url,
            attachments,
        })
    }
}

fn valid_issue(link: &str) -> bool {
    let Some(number) = link.strip_prefix(&format!("{REPOSITORY}/")) else {
        return false;
    };
    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
}

fn valid_gist(link: &str) -> bool {
    url::Url::parse(link).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("gist.github.com")
            && url.username().is_empty()
            && url.password().is_none()
    })
}

pub fn web_url(payload: &Payload) -> String {
    let Ok(mut url) = url::Url::parse(&format!("{REPOSITORY}/new")) else {
        return REPOSITORY.into();
    };
    // Keep this under browser/Windows URL limits; the saved JSON carries all logs.
    let mut body = clipped(&payload.body, 2000);
    loop {
        url.query_pairs_mut()
            .clear()
            .append_pair("title", &payload.title)
            .append_pair("labels", "bug,needs-triage")
            .append_pair(
                "body",
                &format!("{body}\n\nRelatório completo disponível no arquivo salvo pelo usuário."),
            );
        if url.as_str().len() <= 4000 || body.is_empty() {
            return url.to_string();
        }
        body = clipped(&body, body.chars().count().saturating_sub(100));
    }
}

#[derive(Default)]
pub struct Panel {
    pub open: bool,
    title: String,
    description: String,
    payload: Option<Arc<Payload>>,
    pending: Option<std::sync::mpsc::Receiver<Result<Receipt, String>>>,
    receipt: Option<Receipt>,
    error: String,
    saved: bool,
    attachments: Vec<Attachment>,
    attachment_error: String,
}

impl Panel {
    fn add_files(&mut self, paths: Vec<PathBuf>) {
        let mut errors = Vec::new();
        for path in paths {
            let path = path.canonicalize().unwrap_or(path);
            if self.attachments.iter().any(|file| file.path == path) {
                continue;
            }
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "arquivo".into());
            let result = (|| -> Result<Vec<u8>, &str> {
                if self.attachments.len() >= MAX_FILES {
                    return Err("máximo de 8 anexos por relatório");
                }
                let file = fs::File::open(&path).map_err(|_| "não foi possível abrir o arquivo")?;
                if !file
                    .metadata()
                    .is_ok_and(|info| info.is_file() && info.len() <= MAX_FILE as u64)
                {
                    return Err("escolha um arquivo de até 2 MiB");
                }
                let mut bytes = Vec::new();
                file.take(MAX_FILE as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| "não foi possível ler o arquivo")?;
                if bytes.len() > MAX_FILE {
                    return Err("o arquivo ultrapassa 2 MiB");
                }
                let used: usize = self.attachments.iter().map(|file| file.bytes.len()).sum();
                if used + bytes.len() > MAX_FILES_TOTAL {
                    return Err("os anexos ultrapassam 5 MiB no total");
                }
                Ok(bytes)
            })();
            match result {
                Ok(bytes) => {
                    self.attachments.push(Attachment {
                        path,
                        name,
                        bytes: bytes.into(),
                    });
                    self.payload = None;
                    self.saved = false;
                }
                Err(error) => errors.push(format!("{name}: {error}.")),
            }
        }
        self.attachment_error = errors.join("\n");
    }

    fn collect_drop(&mut self, ctx: &eframe::egui::Context) {
        if !self.open {
            return;
        }
        let paths: Vec<_> = ctx.input_mut(|input| {
            std::mem::take(&mut input.raw.dropped_files)
                .into_iter()
                .filter_map(|file| file.path)
                .collect()
        });
        if paths.is_empty() {
            return;
        }
        if self.pending.is_some() || self.receipt.is_some() {
            self.attachment_error =
                "Para adicionar arquivos, aguarde o envio e abra um novo relatório.".into();
        } else {
            self.add_files(paths);
        }
    }

    pub fn show(
        &mut self,
        ctx: &eframe::egui::Context,
        frame: &eframe::Frame,
        reports: &Arc<Reports>,
        state: &str,
    ) {
        use eframe::egui;
        if let Some(pending) = &self.pending {
            let result = match pending.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err("O envio foi interrompido. Tente novamente.".into()))
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.pending = None;
                match result {
                    Ok(receipt) => {
                        reports.record("INFO", "report-sent", "O serviço confirmou o relatório.");
                        self.receipt = Some(receipt);
                        self.error.clear();
                    }
                    Err(error) => {
                        reports.record("ERROR", "report-failed", &error);
                        self.error = error;
                    }
                }
            }
        }
        if !self.open {
            return;
        }
        self.collect_drop(ctx);
        let sending = self.pending.is_some();
        egui::Modal::new(egui::Id::new("report-logs-modal")).show(ctx, |ui| {
            ui.set_width(480.0_f32.min((ctx.content_rect().width() - 48.0).max(280.0)));
            ui.heading("Enviar logs do Nativo");
            egui::ScrollArea::vertical().id_salt("report-content").max_height((ctx.content_rect().height() - 160.0).max(200.0)).show(ui, |ui| {
            if !self.attachment_error.is_empty() { ui.colored_label(egui::Color32::LIGHT_RED, &self.attachment_error); }
            if let Some(receipt) = &self.receipt {
                ui.label(if receipt.attachments_confirmed { "Relatório enviado com sucesso." } else { "Relato enviado; anexos não confirmados." });
                if !receipt.attachments_confirmed { ui.colored_label(egui::Color32::YELLOW, "O serviço criou a issue, mas não confirmou os arquivos. Salve uma cópia do relatório para preservá-los."); }
                ui.hyperlink_to("Ver relatório no GitHub", &receipt.issue_url);
                if let Some(gist) = &receipt.gist_url { ui.hyperlink_to("Ver logs anexados", gist); }
                for file in &receipt.attachments { ui.hyperlink_to(format!("Baixar {}", file.name), &file.url); }
                if let Some(payload) = &self.payload
                    && ui.button("Salvar relatório").clicked()
                    && let Some(path) = rfd::FileDialog::new().set_parent(frame).set_title("Salvar relatório do Lira Nativo")
                        .set_file_name("Lira-Nativo-relatorio.json").add_filter("Relatório JSON", &["json"]).save_file() {
                    match serde_json::to_vec_pretty(payload.as_ref()).map_err(io::Error::other).and_then(|bytes| fs::write(path, bytes)) {
                        Ok(()) => { self.saved = true; self.error.clear(); }
                        Err(_) => self.error = "Não foi possível salvar o relatório. Escolha outro destino.".into(),
                    }
                }
                if self.saved { ui.label("Relatório salvo."); }
                if !self.error.is_empty() { ui.colored_label(egui::Color32::LIGHT_RED, &self.error); }
                if ui.button("Novo relatório").clicked() {
                    self.receipt = None;
                    self.payload = None;
                    self.title.clear();
                    self.description.clear();
                    self.error.clear();
                    self.saved = false;
                    self.attachments.clear();
                    self.attachment_error.clear();
                }
            } else {
                ui.label("Reportar um problema com diagnóstico e logs do aplicativo.");
                ui.small("Inclui eventos técnicos recentes, erros, versão e estado de conexão e mídia. Conversas e dados do perfil não são coletados automaticamente. Arquivos escolhidos são enviados na íntegra.");
                ui.small("Ao enviar, o relato e os anexos serão publicados em C1ean-dev/lira-clean. Não inclua informações pessoais.");
                if !reports.persistent() { ui.colored_label(egui::Color32::YELLOW, "Não foi possível gravar os logs em disco. O relatório incluirá apenas os eventos disponíveis na memória."); }
                ui.add_enabled_ui(!sending, |ui| {
                ui.label("Título do problema");
                crate::context::edit(ui, "Título do problema", &mut self.title, false, |edit| edit.char_limit(200).desired_width(f32::INFINITY));
                ui.label("Descrição do problema");
                crate::context::edit(ui, "Descrição do problema", &mut self.description, true, |edit| edit.char_limit(8000).desired_rows(4).desired_width(f32::INFINITY));
                ui.label("Arraste arquivos para esta janela ou use Anexar arquivos.");
                ui.small("Até 8 arquivos; 2 MiB por arquivo e 5 MiB no total.");
                if ui.button("Anexar arquivos").clicked()
                    && let Some(paths) = rfd::FileDialog::new().set_parent(frame).set_title("Anexar arquivos ao relatório").pick_files() { self.add_files(paths); }
                let mut remove = None;
                for (index, file) in self.attachments.iter().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!("{} ({} bytes)", file.name, file.bytes.len()));
                        if ui.button(format!("Remover anexo {}", file.name)).clicked() { remove = Some(index); }
                    });
                }
                if let Some(index) = remove { self.attachments.remove(index); self.saved = false; self.attachment_error.clear(); }
                if ui.button("Enviar logs").clicked() {
                    match reports.prepare(&self.title, &self.description, state) {
                        Ok(mut payload) => {
                            attach_to_payload(&mut payload, &self.attachments);
                            let payload = Arc::new(payload);
                            self.payload = Some(payload.clone());
                            self.error.clear();
                            self.saved = false;
                            let (done, result) = std::sync::mpsc::channel();
                            let reports = reports.clone();
                            let ctx = ctx.clone();
                            self.pending = Some(result);
                            std::thread::spawn(move || {
                                let _ = done.send(reports.submit(&payload));
                                ctx.request_repaint();
                            });
                        }
                        Err(error) => self.error = error,
                    }
                }
                });
                if let Some(payload) = &self.payload {
                    ui.add_enabled_ui(self.pending.is_none(), |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Salvar relatório").clicked()
                                && let Some(path) = rfd::FileDialog::new().set_parent(frame).set_title("Salvar relatório do Lira Nativo")
                                    .set_file_name("Lira-Nativo-relatorio.json").add_filter("Relatório JSON", &["json"]).save_file() {
                                match serde_json::to_vec_pretty(payload.as_ref()).map_err(io::Error::other).and_then(|bytes| fs::write(path, bytes)) {
                                    Ok(()) => { self.saved = true; self.error.clear(); }
                                    Err(_) => self.error = "Não foi possível salvar o relatório. Escolha outro destino.".into(),
                                }
                            }
                            if !self.error.is_empty() && ui.button("Concluir pelo GitHub").clicked() { ctx.open_url(egui::OpenUrl::new_tab(web_url(payload))); }
                        });
                    });
                }
                if self.pending.is_some() { ui.label("Enviando logs…"); ui.spinner(); }
                if self.saved { ui.label("Relatório salvo."); }
                if !self.error.is_empty() { ui.colored_label(egui::Color32::LIGHT_RED, &self.error); }
            }
            });
            ui.separator();
            if ui.input(|input| !input.raw.hovered_files.is_empty()) {
                ui.colored_label(egui::Color32::LIGHT_GREEN, if sending || self.receipt.is_some() { "Aguarde o envio ou abra um novo relatório." } else { "Solte os arquivos para anexar ao relatório" });
            }
            if ui.add_enabled(!sending && self.pending.is_none(), egui::Button::new("Fechar envio de logs")).clicked() { self.open = false; }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_files_join_the_report_instead_of_chat_and_round_trip_without_truncation() {
        use eframe::egui::{Context, DroppedFile, RawInput};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("imagem.bin");
        let bytes: Vec<u8> = (0..700000).map(|index| index as u8).collect();
        fs::write(&path, &bytes).unwrap();
        let reports = Reports::open(directory.path(), None);
        let ctx = Context::default();
        let mut panel = Panel {
            open: true,
            ..Default::default()
        };
        let _ = ctx.run_ui(
            RawInput {
                dropped_files: vec![DroppedFile {
                    path: Some(path.clone()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            |ui| panel.collect_drop(ui.ctx()),
        );
        assert_eq!(panel.attachments.len(), 1);
        assert!(ctx.input(|input| input.raw.dropped_files.is_empty()));
        panel.add_files(vec![path]);
        assert_eq!(panel.attachments.len(), 1);
        let mut payload = reports
            .prepare("Imagem com falha", "A imagem demonstra a falha.", "direct")
            .unwrap();
        attach_to_payload(&mut payload, &panel.attachments);
        let manifest: serde_json::Value = serde_json::from_str(
            &payload
                .raw_files
                .iter()
                .find(|file| file.name == "anexos-manifesto.json")
                .unwrap()
                .content,
        )
        .unwrap();
        let parts = manifest[0]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        let encoded: String = parts
            .iter()
            .map(|part| {
                let file = payload
                    .raw_files
                    .iter()
                    .find(|file| file.name == part.as_str().unwrap())
                    .unwrap();
                assert!(file.content.len() <= 500000);
                file.content.as_str()
            })
            .collect();
        assert_eq!(STANDARD.decode(encoded).unwrap(), bytes);
        assert!(
            !serde_json::to_string(&payload)
                .unwrap()
                .contains(directory.path().to_str().unwrap())
        );
        let oversized = directory.path().join("muito-grande.bin");
        let file = fs::File::create(&oversized).unwrap();
        file.set_len(MAX_FILE as u64 + 1).unwrap();
        panel.add_files(vec![oversized]);
        assert_eq!(panel.attachments.len(), 1);
        assert!(panel.attachment_error.contains("2 MiB"));
    }

    #[test]
    fn reports_are_bounded_persistent_and_redact_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let reports = Reports::open(directory.path(), None);
        reports.record("ERROR", "capture", "Falha 0x8007000E lira://join/v1/segredo token=secreto C:\\Users\\Ana\\arquivo pessoal.txt");
        let payload = reports
            .prepare(
                "Captura falhou",
                "Não consigo compartilhar a tela.",
                "direct; members=2",
            )
            .unwrap();
        let json = serde_json::to_string(&payload).unwrap();
        assert!(!json.contains("segredo"));
        assert!(!json.contains("secreto"));
        assert!(!json.contains("Ana"));
        assert!(json.contains("0x8007000E"));
        assert!(reports.persistent());
        drop(reports);
        let reports = Reports::open(directory.path(), None);
        assert!(
            reports
                .prepare("Captura falhou", "Não consigo compartilhar a tela.", "")
                .unwrap()
                .body
                .contains("0x8007000E")
        );
        assert!(reports.prepare("", "", "").is_err());
        let mut payload = payload;
        payload.body = "á😀".repeat(50000);
        assert!(web_url(&payload).len() <= 4000);
        assert!(!valid_issue(
            "https://github.com.evil/C1ean-dev/Lira/issues/1"
        ));
        assert!(!valid_issue("https://github.com/C1ean-dev/Lira/issues/new"));
        assert!(!valid_issue("https://github.com/C1ean-dev/Lira/issues/123"));
        assert!(valid_issue(
            "https://github.com/C1ean-dev/lira-clean/issues/123"
        ));
        assert!(
            web_url(&payload).starts_with("https://github.com/C1ean-dev/lira-clean/issues/new?")
        );
        assert!(ENDPOINT.ends_with("/report-issue/lira-clean"));
        let filtered =
            redact(r#"Authorization: Bearer exemplo123 {"token":"outro456"} private_key=chave789"#);
        for secret in ["exemplo123", "outro456", "chave789"] {
            assert!(!filtered.contains(secret));
        }
    }

    #[test]
    fn journal_rotates_and_exports_only_a_bounded_recent_tail() {
        let directory = tempfile::tempdir().unwrap();
        let reports = Reports::open(directory.path(), None);
        for index in 0..320 {
            reports.record(
                "INFO",
                "media-event",
                &format!("event-{index} {}", "x".repeat(2000)),
            );
        }
        let payload = reports
            .prepare(
                "Diagnóstico de mídia",
                "Teste de diagnóstico com muitos eventos.",
                "relay",
            )
            .unwrap();
        let log = &payload
            .raw_files
            .iter()
            .find(|file| file.name == "lira-native.jsonl")
            .unwrap()
            .content;
        assert!(log.len() <= 128 * 1024);
        assert!(log.contains("event-319"));
        assert!(!log.contains("event-0 "));
        let logs = directory.path().join("logs");
        assert!(fs::metadata(logs.join("lira-native.jsonl")).unwrap().len() < MAX_LOG + 4096);
        assert!(
            fs::metadata(logs.join("lira-native.previous.jsonl"))
                .unwrap()
                .len()
                < MAX_LOG + 4096
        );
        assert!(payload.body.chars().count() < 24000);
    }

    #[test]
    fn service_must_confirm_a_valid_issue_and_rate_limit_errors_are_actionable() {
        use std::{io::BufRead, net::TcpListener};
        for (status, body, expected) in [
            (429, r#"{"ok":false}"#, "Limite de relatórios"),
            (
                200,
                r#"{"ok":true,"issueUrl":"https://example.com/issue"}"#,
                "comprovante válido",
            ),
            (200, "not-json", "Resposta inválida"),
            (
                200,
                r#"{"ok":true,"issueUrl":"https://github.com/C1ean-dev/Lira/issues/1"}"#,
                "comprovante válido",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!("http://{}/report-issue", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut input = io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    input.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                input.read_exact(&mut vec![0; length]).unwrap();
                write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let directory = tempfile::tempdir().unwrap();
            let reports = Reports::open(directory.path(), Some(endpoint));
            let payload = reports
                .prepare("Falha no Nativo", "Descrição do problema.", "relay")
                .unwrap();
            let error = reports.submit(&payload).err().unwrap();
            assert!(error.contains(expected), "{error}");
            server.join().unwrap();
        }
    }
}
