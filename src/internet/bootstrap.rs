use std::{
    io::{self, Read as _},
    path::Path,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use libp2p::{Multiaddr, PeerId};
use ring::signature;
use serde::{Deserialize, Serialize};

use super::{now, routing::Settings};

pub const CATALOG_URL: &str = "https://p01--lira--tj9yvq5j5cgs.code.run/p2p/bootstrap/v1";
const MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub payload: String,
    pub signature: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub version: u32,
    pub revision: u64,
    pub expires: u64,
    pub nodes: Vec<PublicNode>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicNode {
    pub peer_id: String,
    pub addresses: Vec<Multiaddr>,
    pub roles: Vec<String>,
}

impl Manifest {
    pub fn verify(&self, public_key: &str) -> io::Result<Catalog> {
        let key = URL_SAFE_NO_PAD.decode(public_key).map_err(|_| invalid())?;
        if key.len() != 32 || self.payload.len() > MAX_BYTES || self.signature.len() > 100 {
            return Err(invalid());
        }
        let data = URL_SAFE_NO_PAD
            .decode(&self.payload)
            .map_err(|_| invalid())?;
        let signature = URL_SAFE_NO_PAD
            .decode(&self.signature)
            .map_err(|_| invalid())?;
        signature::UnparsedPublicKey::new(&signature::ED25519, key)
            .verify(&data, &signature)
            .map_err(|_| invalid())?;
        let catalog: Catalog = serde_json::from_slice(&data).map_err(|_| invalid())?;
        catalog.validate()?;
        Ok(catalog)
    }
}

impl Catalog {
    pub fn validate(&self) -> io::Result<()> {
        if self.version != 1
            || self.revision == 0
            || self.expires <= now()
            || self.expires > now() + 30 * 24 * 60 * 60
            || self.nodes.len() > 32
        {
            return Err(invalid());
        }
        for node in &self.nodes {
            let peer: PeerId = node.peer_id.parse().map_err(|_| invalid())?;
            if node.addresses.is_empty()
                || node.addresses.len() > 8
                || node.roles.len() > 3
                || !node.roles.iter().any(|role| role == "bootstrap")
                || !node.roles.iter().any(|role| role == "relay")
                || node
                    .roles
                    .iter()
                    .any(|role| !["bootstrap", "relay", "media"].contains(&role.as_str()))
                || node.addresses.iter().any(|addr| {
                    addr.len() > 1024
                        || addr.iter().last() != Some(libp2p::multiaddr::Protocol::P2p(peer))
                })
            {
                return Err(invalid());
            }
            Settings::new(node.addresses.clone())?;
        }
        Ok(())
    }

    pub fn addresses(&self) -> Vec<Multiaddr> {
        self.nodes
            .iter()
            .flat_map(|node| node.addresses.clone())
            .collect()
    }
}

pub struct Bootstrap {
    pub public_key: String,
    pub manifest: Option<Manifest>,
    pub revision: u64,
    pub addresses: Vec<Multiaddr>,
    pub media_nodes: Vec<PeerId>,
}

impl Bootstrap {
    pub fn load(profile: &Path, config: Option<&Path>) -> io::Result<Self> {
        let mut bootstrap = Self {
            public_key: option_env!("LIRA_P2P_CATALOG_KEY")
                .unwrap_or_default()
                .to_owned(),
            manifest: None,
            revision: 0,
            addresses: Vec::new(),
            media_nodes: Vec::new(),
        };
        if let Some(path) = config {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Config {
                public_key: String,
                manifest: Manifest,
            }
            let config: Config =
                serde_json::from_slice(&read_limited(path)?).map_err(|_| invalid())?;
            bootstrap.public_key = config.public_key;
            bootstrap.accept(config.manifest)?;
        } else if let Some(embedded) = option_env!("LIRA_P2P_BOOTSTRAP_MANIFEST") {
            let manifest: Manifest = serde_json::from_str(embedded).map_err(|_| invalid())?;
            // An installer may outlive its catalog. Keep the pinned key so a
            // fresh signed directory can be fetched without preventing startup.
            let _ = bootstrap.accept(manifest);
        }
        if let Ok(bytes) = read_limited(&profile.join("p2p-bootstrap.json"))
            && let Ok(manifest) = serde_json::from_slice(&bytes)
        {
            let _ = bootstrap.accept(manifest);
        }
        Ok(bootstrap)
    }

    pub fn accept(&mut self, manifest: Manifest) -> io::Result<()> {
        let catalog = manifest.verify(&self.public_key)?;
        if catalog.revision < self.revision {
            return Err(invalid());
        }
        self.revision = catalog.revision;
        self.addresses = catalog.addresses();
        self.media_nodes = catalog
            .nodes
            .iter()
            .filter(|node| node.roles.iter().any(|role| role == "media"))
            .filter_map(|node| node.peer_id.parse().ok())
            .collect();
        self.manifest = Some(manifest);
        Ok(())
    }

    pub fn fetch(&self) -> io::Result<Manifest> {
        if self.public_key.is_empty() {
            return Err(invalid());
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .build()
            .into();
        let mut response = agent.get(CATALOG_URL).call().map_err(|_| invalid())?;
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(invalid());
        }
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        let catalog = manifest.verify(&self.public_key)?;
        if catalog.revision < self.revision {
            return Err(invalid());
        }
        Ok(manifest)
    }

    pub fn save(&self, profile: &Path) -> io::Result<()> {
        if let Some(manifest) = &self.manifest {
            let temporary = profile.join("p2p-bootstrap.tmp");
            std::fs::write(
                &temporary,
                serde_json::to_vec(manifest).map_err(|_| invalid())?,
            )?;
            std::fs::rename(temporary, profile.join("p2p-bootstrap.json"))?;
        }
        Ok(())
    }
}

fn read_limited(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(invalid());
    }
    Ok(bytes)
}

fn invalid() -> io::Error {
    io::Error::other("Lista assinada de nós públicos inválida ou expirada.")
}
