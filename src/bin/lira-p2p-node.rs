use std::{error::Error, path::PathBuf};

use clap::Parser;
use libp2p::Multiaddr;
use lira_clean::internet::routing::{Settings, relay_config, run_public_node_catalogued};

#[derive(Parser)]
struct Options {
    #[arg(long)]
    data: PathBuf,
    #[arg(long, required = true)]
    listen: Vec<Multiaddr>,
    #[arg(long)]
    advertise: Vec<Multiaddr>,
    #[arg(long)]
    bootstrap: Vec<Multiaddr>,
    #[arg(long)]
    catalog_url: Vec<String>,
    #[arg(long)]
    media_forwarding: bool,
    #[arg(long, default_value_t = 512, value_parser = clap::value_parser!(u32).range(1..))]
    max_circuits: u32,
    #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u32).range(1..))]
    max_circuits_per_peer: u32,
    #[arg(long, default_value_t = 1073741824, value_parser = clap::value_parser!(u64).range(104857600..))]
    max_circuit_bytes: u64,
    #[arg(long, default_value_t = 900, value_parser = clap::value_parser!(u32).range(60..))]
    max_circuit_seconds: u32,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let options = Options::parse();
    let mut relay = relay_config();
    relay.max_circuits = options.max_circuits as usize;
    relay.max_circuits_per_peer = options.max_circuits_per_peer as usize;
    relay.max_circuit_bytes = options.max_circuit_bytes;
    relay.max_circuit_duration = std::time::Duration::from_secs(options.max_circuit_seconds.into());
    run_public_node_catalogued(
        &options.data,
        options.listen,
        options.advertise,
        Settings::new(options.bootstrap)?,
        options.media_forwarding,
        relay,
        options.catalog_url,
    )
    .await
}
