//! Federated, bounded cache of short-lived, self-signed public relay advertisements.
use super::{now, routing};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use libp2p::{Multiaddr, identity};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{self, Read},
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};

pub const DEFAULT_URL: &str = "https://p01--lira--tj9yvq5j5cgs.code.run/p2p/catalog/v1";
/// Signaling host used before the move to code.run. Catalog sources saved in
/// profiles (or announced by older clients) with exactly this host are
/// rewritten to the current host, keeping path and enabled state; no other
/// host is rewritten.
const LEGACY_SIGNALING_HOST: &str = "lira-signaling.onrender.com";
const SIGNALING_HOST: &str = "p01--lira--tj9yvq5j5cgs.code.run";
pub const MAX_NODES: usize = 128;
pub const MAX_SOURCES: usize = 8;
const MAX_DOCUMENT: usize = 1024 * 1024;
const TTL: u64 = 600;

pub(crate) fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
                && !ip.is_multicast()
                && !ip.is_documentation()
                && ip.octets()[0] != 0
                && ip.octets()[0] < 224
                && !(ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]))
                && !(ip.octets()[0] == 198 && (18..=19).contains(&ip.octets()[1]))
        }
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(
            ip.segments()[0] & 0xe000 == 0x2000
                && !(ip.segments()[0] == 0x2001 && ip.segments()[1] == 0xdb8),
            |ip| public_ip(ip.into()),
        ),
    }
}
pub(crate) fn public_host(host: &str) -> bool {
    match url::Host::parse(host) {
        Ok(url::Host::Ipv4(ip)) => public_ip(ip.into()),
        Ok(url::Host::Ipv6(ip)) => public_ip(ip.into()),
        Ok(url::Host::Domain(host)) => {
            host.contains('.')
                && !["localhost", "local", "internal", "test", "invalid"]
                    .iter()
                    .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
                && !host.ends_with('.')
        }
        Err(_) => false,
    }
}

pub fn source_url(value: &str, local: bool) -> io::Result<String> {
    let mut url = url::Url::parse(value.trim()).map_err(|_| invalid())?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if value.len() > 512
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !((url.scheme() == "https" && url.host_str().is_some_and(public_host))
            || (local && url.scheme() == "http" && loopback))
    {
        return Err(invalid());
    }
    if url.scheme() == "https" && url.host_str() == Some(LEGACY_SIGNALING_HOST) {
        url.set_host(Some(SIGNALING_HOST)).map_err(|_| invalid())?;
        url.set_port(None).map_err(|_| invalid())?;
    }
    Ok(url.to_string())
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub url: String,
    pub enabled: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub sources: Vec<Source>,
    pub offer_relay: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            sources: vec![Source {
                url: DEFAULT_URL.into(),
                enabled: true,
            }],
            offer_relay: true,
        }
    }
}
impl Config {
    pub fn validate(&mut self) -> io::Result<()> {
        if self.sources.len() > MAX_SOURCES {
            return Err(invalid());
        }
        for source in &mut self.sources {
            source.url = source_url(&source.url, true)?;
        }
        let mut seen = std::collections::BTreeSet::new();
        self.sources
            .retain(|source| seen.insert(source.url.clone()));
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Advertisement {
    pub payload: String,
    pub signature: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeInfo {
    pub version: u8,
    pub public_key: Vec<u8>,
    pub peer_id: String,
    pub issued: u64,
    pub expires: u64,
    pub addresses: Vec<Multiaddr>,
    pub relay: bool,
}

impl Advertisement {
    pub fn sign(
        key: &identity::Keypair,
        addresses: Vec<Multiaddr>,
        relay: bool,
        local: bool,
    ) -> io::Result<Self> {
        let issued = now() / 60 * 60;
        let info = NodeInfo {
            version: 1,
            public_key: key.public().encode_protobuf(),
            peer_id: key.public().to_peer_id().to_string(),
            issued,
            expires: issued + TTL,
            addresses,
            relay,
        };
        let bytes = serde_json::to_vec(&info)?;
        let record = Self {
            payload: URL_SAFE_NO_PAD.encode(&bytes),
            signature: URL_SAFE_NO_PAD.encode(key.sign(&bytes).map_err(io::Error::other)?),
        };
        record.verify(local).ok_or_else(invalid)?;
        Ok(record)
    }
    pub fn verify(&self, local: bool) -> Option<NodeInfo> {
        self.verify_cached(local)
            .filter(|info| info.expires > now())
    }
    pub(crate) fn verify_cached(&self, local: bool) -> Option<NodeInfo> {
        if self.payload.len() > 5500 || self.signature.len() > 100 {
            return None;
        }
        let data = URL_SAFE_NO_PAD.decode(&self.payload).ok()?;
        if data.len() > 4096 {
            return None;
        }
        let info: NodeInfo = serde_json::from_slice(&data).ok()?;
        if info.version != 1
            || info.issued > now() + 60
            || info.issued.saturating_add(7 * 24 * 60 * 60) < now()
            || info.expires > info.issued.saturating_add(TTL)
            || info.public_key.len() != 36
            || info.addresses.is_empty()
            || info.addresses.len() > 8
        {
            return None;
        }
        let key = identity::PublicKey::try_decode_protobuf(&info.public_key).ok()?;
        let peer = key.to_peer_id();
        if peer.to_string() != info.peer_id
            || !key.verify(&data, &URL_SAFE_NO_PAD.decode(&self.signature).ok()?)
        {
            return None;
        }
        for address in &info.addresses {
            if address.len() > 1024
                || !(routing::public_endpoint(address) == Some(peer)
                    || (local && routing::Settings::new(vec![address.clone()]).is_ok()))
            {
                return None;
            }
        }
        Some(info)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub version: u8,
    pub nodes: Vec<Advertisement>,
    pub sources: Vec<String>,
}
impl Default for Document {
    fn default() -> Self {
        Self {
            version: 1,
            nodes: Vec::new(),
            sources: Vec::new(),
        }
    }
}
impl Document {
    pub fn bounded(&self) -> bool {
        self.version == 1 && self.nodes.len() <= MAX_NODES && self.sources.len() <= MAX_SOURCES
    }
}

#[derive(Clone, Serialize)]
pub struct SourceStatus {
    pub url: String,
    pub result: String,
    pub nodes: usize,
}
#[derive(Clone, Serialize)]
pub struct View {
    pub config: Config,
    pub nodes: Vec<NodeInfo>,
    pub status: Vec<SourceStatus>,
    pub offering: bool,
}

pub(crate) struct Directory {
    config: Config,
    records: BTreeMap<String, Advertisement>,
    directory: Option<PathBuf>,
    status: Vec<SourceStatus>,
    pub local: bool,
    offering: bool,
    own_peer: Option<String>,
}
impl Directory {
    pub fn load(directory: Option<&Path>, local: bool) -> Self {
        let mut config: Config = directory
            .and_then(|path| read_file(&path.join("p2p-catalogs.json")).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if config.validate().is_err() {
            config = Config::default();
        }
        let mut result = Self {
            config,
            records: BTreeMap::new(),
            directory: directory.map(Path::to_owned),
            status: Vec::new(),
            local,
            offering: false,
            own_peer: None,
        };
        if let Some(document) = directory
            .and_then(|path| read_file(&path.join("p2p-catalog-cache.json")).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        {
            let document: Document = document;
            if document.bounded() {
                for record in document.nodes {
                    if let Some(info) = record.verify_cached(local) {
                        result.records.insert(info.peer_id, record);
                    }
                }
            }
        }
        result
    }
    pub fn config(&self) -> &Config {
        &self.config
    }
    pub fn configure(&mut self, mut config: Config) -> io::Result<()> {
        config.validate()?;
        if let Some(path) = &self.directory {
            write_file(&path.join("p2p-catalogs.json"), &config)?;
        }
        self.config = config;
        Ok(())
    }
    pub fn merge(&mut self, document: Document) -> bool {
        if !document.bounded() {
            return false;
        }
        let mut changed = self.prune();
        for record in document.nodes {
            let Some(info) = record.verify_cached(self.local) else {
                continue;
            };
            let newer = self
                .records
                .get(&info.peer_id)
                .and_then(|old| old.verify_cached(self.local))
                .is_none_or(|old| info.issued >= old.issued);
            if !self.records.contains_key(&info.peer_id) && self.records.len() >= MAX_NODES {
                let stale = self.records.iter().find_map(|(peer, record)| {
                    record.verify(self.local).is_none().then_some(peer.clone())
                });
                if let Some(peer) = stale {
                    self.records.remove(&peer);
                }
            }
            if newer
                && self.records.get(&info.peer_id) != Some(&record)
                && (self.records.contains_key(&info.peer_id) || self.records.len() < MAX_NODES)
            {
                self.records.insert(info.peer_id, record);
                changed = true;
            }
        }
        for value in document.sources {
            if self.config.sources.len() >= MAX_SOURCES {
                break;
            }
            if let Ok(url) = source_url(&value, false)
                && !self.config.sources.iter().any(|source| source.url == url)
            {
                self.config.sources.push(Source { url, enabled: true });
                changed = true;
            }
        }
        if changed {
            let _ = self.save();
        }
        changed
    }
    pub fn own(&mut self, record: Option<Advertisement>) -> bool {
        self.offering = record
            .as_ref()
            .and_then(|record| record.verify(self.local))
            .is_some_and(|info| info.relay);
        if let Some(record) = record {
            self.own_peer = record.verify(self.local).map(|info| info.peer_id);
            return self.merge(Document {
                nodes: vec![record],
                ..Default::default()
            });
        }
        false
    }
    fn prune(&mut self) -> bool {
        let previous = self.records.len();
        self.records
            .retain(|_, record| record.verify_cached(self.local).is_some());
        self.records.len() != previous
    }
    pub fn addresses(&self) -> Vec<Multiaddr> {
        let mut nodes: Vec<_> = self
            .records
            .values()
            .filter_map(|record| record.verify_cached(self.local))
            .filter(|node| node.relay)
            .collect();
        nodes.sort_by_key(|node| (node.expires <= now(), std::cmp::Reverse(node.issued)));
        nodes
            .into_iter()
            .take(32)
            .flat_map(|node| node.addresses)
            .collect()
    }
    pub fn document(&mut self, limit: usize) -> Document {
        self.prune();
        let mut nodes: Vec<_> = self
            .records
            .values()
            .filter(|record| record.verify(self.local).is_some())
            .cloned()
            .collect();
        nodes.sort_by_key(|record| {
            let info = record.verify(self.local);
            (
                info.as_ref()
                    .is_none_or(|info| Some(&info.peer_id) != self.own_peer.as_ref()),
                std::cmp::Reverse(info.map_or(0, |info| info.issued)),
            )
        });
        nodes.truncate(limit.min(MAX_NODES));
        Document {
            version: 1,
            nodes,
            sources: self
                .config
                .sources
                .iter()
                .filter(|source| source.enabled)
                .filter_map(|source| source_url(&source.url, false).ok())
                .collect(),
        }
    }
    pub fn view(&mut self) -> View {
        self.prune();
        View {
            config: self.config.clone(),
            nodes: self
                .records
                .values()
                .filter_map(|record| record.verify_cached(self.local))
                .collect(),
            status: self.status.clone(),
            offering: self.offering,
        }
    }
    pub fn result(&mut self, url: String, result: String, count: usize) {
        self.status.retain(|status| status.url != url);
        self.status.push(SourceStatus {
            url,
            result,
            nodes: count,
        });
        if self.status.len() > MAX_SOURCES {
            self.status.remove(0);
        }
    }
    fn save(&self) -> io::Result<()> {
        if let Some(path) = &self.directory {
            write_file(
                &path.join("p2p-catalog-cache.json"),
                &Document {
                    version: 1,
                    nodes: self.records.values().cloned().collect(),
                    sources: Vec::new(),
                },
            )?;
            write_file(&path.join("p2p-catalogs.json"), &self.config)?;
        }
        Ok(())
    }
}

fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_DOCUMENT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_DOCUMENT {
        return Err(invalid());
    }
    Ok(bytes)
}
fn write_file(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_DOCUMENT {
        return Err(invalid());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(temporary, path)
}
fn invalid() -> io::Error {
    io::Error::other("Catálogo ou endereço de catálogo inválido.")
}

#[derive(Debug)]
struct PublicResolver {
    local: bool,
}
impl ureq::unversioned::resolver::Resolver for PublicResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        use ureq::unversioned::resolver::DefaultResolver;
        let resolved = DefaultResolver::default().resolve(uri, config, timeout)?;
        let mut allowed = self.empty();
        for address in resolved.iter().copied() {
            if public_ip(address.ip()) || (self.local && address.ip().is_loopback()) {
                allowed.push(address);
            }
        }
        if allowed.is_empty() {
            Err(ureq::Error::HostNotFound)
        } else {
            Ok(allowed)
        }
    }
}

/// Publish only after the endpoint has answered with the catalog protocol.
pub fn exchange(source: &str, outgoing: &Document) -> (Document, String) {
    let mut incoming = Document::default();
    let Ok(source) = source_url(source, true) else {
        return (incoming, "Endereço inválido".into());
    };
    let local = source.starts_with("http://");
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .max_redirects(0)
        .proxy(None)
        .build();
    let agent = ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        PublicResolver { local },
    );
    let read = |mut response: ureq::http::Response<ureq::Body>| -> Result<Document, ureq::Error> {
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(MAX_DOCUMENT as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_DOCUMENT {
            return Err(ureq::Error::Other(Box::new(invalid())));
        }
        let document: Document =
            serde_json::from_slice(&bytes).map_err(|_| ureq::Error::Other(Box::new(invalid())))?;
        if !document.bounded() {
            return Err(ureq::Error::Other(Box::new(invalid())));
        }
        Ok(document)
    };
    match agent.get(&source).call().and_then(read) {
        Ok(doc) => {
            incoming = doc;
        }
        Err(cause) => {
            let message = match cause {
                ureq::Error::StatusCode(code) => {
                    format!("Serviço respondeu HTTP {code}; cache local mantido")
                }
                ureq::Error::Other(_) => {
                    "Resposta de catálogo inválida; cache local mantido".into()
                }
                _ => "Serviço indisponível; cache local mantido".into(),
            };
            return (incoming, message);
        }
    }
    // Send only additions or replacements. A fetched record must not bounce
    // indefinitely between catalogs when its arrival wakes another sync.
    let outgoing = publication_delta(outgoing, &incoming, local);
    if outgoing.nodes.is_empty() && outgoing.sources.is_empty() {
        return (
            incoming,
            "Catálogo atualizado; sem novos anúncios para enviar".into(),
        );
    }
    let bytes = serde_json::to_vec(&outgoing).unwrap_or_default();
    let posted = match agent
        .post(&source)
        .header("Content-Type", "application/json")
        .send(&bytes)
        .and_then(read)
    {
        Ok(doc) => {
            for node in doc.nodes {
                if incoming.nodes.len() < MAX_NODES && !incoming.nodes.contains(&node) {
                    incoming.nodes.push(node);
                }
            }
            for source in doc.sources {
                if incoming.sources.len() < MAX_SOURCES && !incoming.sources.contains(&source) {
                    incoming.sources.push(source);
                }
            }
            true
        }
        Err(_) => false,
    };
    let status = if posted {
        "Catálogo recebido e anunciado".into()
    } else {
        "Catálogo recebido; anúncio indisponível".into()
    };
    (incoming, status)
}

fn publication_delta(outgoing: &Document, incoming: &Document, local: bool) -> Document {
    let known: BTreeMap<_, _> = incoming
        .nodes
        .iter()
        .filter_map(|record| {
            record
                .verify(local)
                .map(|info| (info.peer_id, (info.issued, record)))
        })
        .collect();
    Document {
        version: 1,
        nodes: outgoing
            .nodes
            .iter()
            .filter(|record| {
                record.verify(local).is_some_and(|info| {
                    known
                        .get(&info.peer_id)
                        .is_none_or(|(issued, old)| info.issued >= *issued && *old != *record)
                })
            })
            .take(16)
            .cloned()
            .collect(),
        sources: outgoing
            .sources
            .iter()
            .filter(|source| !incoming.sources.contains(source))
            .take(MAX_SOURCES)
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn catalog_updates_are_idempotent_and_only_missing_or_changed_records_are_published() {
        let key = identity::Keypair::generate_ed25519();
        let address = format!("/ip4/8.8.8.8/tcp/4001/p2p/{}", key.public().to_peer_id())
            .parse()
            .unwrap();
        let record = Advertisement::sign(&key, vec![address], true, false).unwrap();
        let original = Document {
            nodes: vec![record.clone()],
            sources: vec![DEFAULT_URL.into()],
            ..Default::default()
        };
        let mut directory = Directory::load(None, false);
        assert!(directory.merge(original.clone()));
        assert!(!directory.merge(original.clone()));
        assert!(!directory.own(Some(record.clone())));
        assert_eq!(
            publication_delta(&original, &Document::default(), false).nodes,
            original.nodes
        );
        let unchanged = publication_delta(&original, &original, false);
        assert!(unchanged.nodes.is_empty() && unchanged.sources.is_empty());

        let mut info = record.verify(false).unwrap();
        info.relay = false;
        let payload = serde_json::to_vec(&info).unwrap();
        let replacement = Advertisement {
            payload: URL_SAFE_NO_PAD.encode(&payload),
            signature: URL_SAFE_NO_PAD.encode(key.sign(&payload).unwrap()),
        };
        let updated = Document {
            nodes: vec![replacement.clone()],
            sources: vec![
                DEFAULT_URL.into(),
                "https://other.example.com/catalog".into(),
            ],
            ..Default::default()
        };
        let delta = publication_delta(&updated, &original, false);
        assert_eq!(delta.nodes, vec![replacement.clone()]);
        assert_eq!(delta.sources, vec!["https://other.example.com/catalog"]);
        assert!(directory.own(Some(replacement.clone())));
        assert!(!directory.own(Some(replacement)));

        info.issued += 1;
        info.expires += 1;
        let payload = serde_json::to_vec(&info).unwrap();
        let newer = Document {
            nodes: vec![Advertisement {
                payload: URL_SAFE_NO_PAD.encode(&payload),
                signature: URL_SAFE_NO_PAD.encode(key.sign(&payload).unwrap()),
            }],
            ..Default::default()
        };
        assert!(publication_delta(&original, &newer, false).nodes.is_empty());
        let invalid = Document {
            nodes: vec![Advertisement {
                payload: record.payload,
                signature: "invalid".into(),
            }],
            ..Default::default()
        };
        assert_eq!(
            publication_delta(&original, &invalid, false).nodes,
            original.nodes
        );
    }
    #[test]
    fn an_arbitrary_http_endpoint_never_receives_catalog_publication_without_protocol_readiness() {
        use std::{io::Write as _, net::TcpListener, time::Instant};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = [0; 2048];
            let count = stream.read(&mut request).unwrap();
            assert!(request[..count].starts_with(b"GET "));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
            drop(stream);
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok(_) => panic!("An unrelated endpoint received a POST"),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        });
        let (document, status) = exchange(
            &format!("http://127.0.0.1:{port}/other-api"),
            &Document::default(),
        );
        assert!(document.nodes.is_empty());
        assert!(status.contains("inválida"));
        server.join().unwrap();
    }
    #[test]
    fn advertisements_authenticate_identity_routes_and_expiration_without_republishing_old_cache() {
        let key = identity::Keypair::generate_ed25519();
        let peer = key.public().to_peer_id();
        let address = format!("/ip4/8.8.8.8/tcp/4001/p2p/{peer}").parse().unwrap();
        let record = Advertisement::sign(&key, vec![address], true, false).unwrap();
        assert_eq!(record.verify(false).unwrap().peer_id, peer.to_string());
        let mut forged = record.clone();
        forged.signature.replace_range(..1, "!");
        assert!(forged.verify(false).is_none());
        let mut info = record.verify(false).unwrap();
        info.issued = now() - 1200;
        info.expires = now() - 600;
        let payload = serde_json::to_vec(&info).unwrap();
        let expired = Advertisement {
            payload: URL_SAFE_NO_PAD.encode(&payload),
            signature: URL_SAFE_NO_PAD.encode(key.sign(&payload).unwrap()),
        };
        assert!(expired.verify(false).is_none());
        let data = tempfile::tempdir().unwrap();
        write_file(
            &data.path().join("p2p-catalog-cache.json"),
            &Document {
                nodes: vec![expired.clone()],
                ..Default::default()
            },
        )
        .unwrap();
        let mut directory = Directory::load(Some(data.path()), false);
        assert_eq!(directory.addresses().len(), 1);
        assert!(directory.document(16).nodes.is_empty());
        assert_eq!(directory.view().nodes.len(), 1);
        let invite = crate::internet::Invite::create("Cache compartilhado")
            .unwrap()
            .with_directory(Document {
                nodes: vec![expired],
                ..Default::default()
            });
        let received = crate::internet::Invite::parse(&invite.link()).unwrap();
        let mut recipient = Directory::load(None, false);
        recipient.merge(received.directory());
        assert_eq!(recipient.addresses().len(), 1);
        assert!(recipient.document(16).nodes.is_empty());
    }
    #[test]
    fn sources_reject_credentials_private_networks_and_hidden_request_parameters() {
        for value in [
            "http://example.com/catalog",
            "https://localhost/catalog",
            "https://192.168.1.1/catalog",
            "https://100.64.0.1/catalog",
            "https://user:secret@example.com/catalog",
            "https://example.com/catalog?token=secret",
            "https://example.com/catalog#secret",
        ] {
            assert!(source_url(value, false).is_err(), "{value}");
        }
        assert!(source_url("http://127.0.0.1:10000/catalog", false).is_err());
        assert!(source_url("http://127.0.0.1:10000/catalog", true).is_ok());
        assert_eq!(source_url(DEFAULT_URL, false).unwrap(), DEFAULT_URL);
    }
    #[test]
    fn legacy_signaling_sources_are_rewritten_to_code_run_keeping_path_and_state() {
        assert_eq!(
            source_url(
                &format!("https://{LEGACY_SIGNALING_HOST}/p2p/catalog/v1"),
                false
            )
            .unwrap(),
            DEFAULT_URL
        );
        assert_eq!(
            source_url(
                &format!("https://{LEGACY_SIGNALING_HOST}/custom/catalog"),
                false
            )
            .unwrap(),
            format!("https://{SIGNALING_HOST}/custom/catalog")
        );
        // Only the exact legacy host is rewritten, never lookalikes, and the
        // usual validation still applies to legacy URLs.
        let lookalike = format!("https://{LEGACY_SIGNALING_HOST}.evil.example.com/catalog");
        assert_eq!(source_url(&lookalike, false).unwrap(), lookalike);
        assert!(
            source_url(
                &format!("https://user:secret@{LEGACY_SIGNALING_HOST}/p2p/catalog/v1"),
                false
            )
            .is_err()
        );
        // A profile saved before the migration keeps its enabled state and
        // deduplicates against the current default.
        let mut config = Config {
            sources: vec![
                Source {
                    url: format!("https://{LEGACY_SIGNALING_HOST}/p2p/catalog/v1"),
                    enabled: false,
                },
                Source {
                    url: DEFAULT_URL.into(),
                    enabled: true,
                },
            ],
            offer_relay: true,
        };
        config.validate().unwrap();
        assert_eq!(config.sources.len(), 1);
        assert_eq!(config.sources[0].url, DEFAULT_URL);
        assert!(!config.sources[0].enabled);
    }
    #[test]
    fn invite_metadata_is_cached_and_disabled_sources_stay_disabled() {
        let data = tempfile::tempdir().unwrap();
        let mut directory = Directory::load(Some(data.path()), false);
        let mut config = directory.config().clone();
        config.sources[0].enabled = false;
        directory.configure(config).unwrap();
        directory.merge(Document {
            sources: vec![
                DEFAULT_URL.into(),
                "https://other.example.com/catalog".into(),
            ],
            ..Default::default()
        });
        let saved = Directory::load(Some(data.path()), false);
        assert!(!saved.config().sources[0].enabled);
        assert_eq!(saved.config().sources.len(), 2);
        let invite = crate::internet::Invite::create("Sala de teste")
            .unwrap()
            .with_directory(directory.document(4));
        let link = invite.link();
        assert!(link.starts_with("lira://join/v3/"));
        let restored = crate::internet::Invite::parse(&link).unwrap();
        assert_eq!(
            restored.directory().sources,
            vec!["https://other.example.com/catalog"]
        );
        assert!(
            crate::internet::Invite::parse(
                &crate::internet::Invite::create("Compatível")
                    .unwrap()
                    .link()
            )
            .is_ok()
        );
    }
}
