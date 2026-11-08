//! Short-lived mappings owned by this process. No third-party or wildcard mappings.
use libp2p::{Multiaddr, multiaddr::Protocol};
use ring::rand::{SecureRandom, SystemRandom};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, SocketAddrV4},
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, watch},
    time::timeout,
};

const LIFETIME: u32 = 600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Port {
    number: u16,
    udp: bool,
    bind: Ipv4Addr,
}
impl Port {
    pub fn from_address(address: &Multiaddr) -> Option<Self> {
        let mut parts = address.iter();
        let Protocol::Ip4(ip) = parts.next()? else {
            return None;
        };
        if ip.is_loopback() {
            return None;
        }
        match (parts.next()?, parts.next()) {
            (Protocol::Tcp(number), None) if number != 0 => Some(Self {
                number,
                udp: false,
                bind: ip,
            }),
            (Protocol::Udp(number), Some(Protocol::QuicV1)) if number != 0 => Some(Self {
                number,
                udp: true,
                bind: ip,
            }),
            _ => None,
        }
    }
    fn address(self, ip: Ipv4Addr, port: u16) -> Multiaddr {
        let mut address = Multiaddr::empty().with(Protocol::Ip4(ip));
        if self.udp {
            address.push(Protocol::Udp(port));
            address.push(Protocol::QuicV1);
        } else {
            address.push(Protocol::Tcp(port));
        }
        address
    }
}

pub(crate) enum Event {
    NetworkChanged,
    Mapped(Multiaddr, &'static str),
    Expired(Multiaddr),
    Status(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Route {
    gateway: Ipv4Addr,
    local: Ipv4Addr,
}

#[cfg(any(windows, test))]
fn windows_gateway(table: &str) -> Option<Ipv4Addr> {
    table
        .lines()
        .filter_map(|line| {
            let parts: Vec<_> = line.split_whitespace().collect();
            if parts.len() != 5 || parts[0] != "0.0.0.0" || parts[1] != "0.0.0.0" {
                return None;
            }
            let gateway = parts[2].parse::<Ipv4Addr>().ok()?;
            Some((parts[4].parse::<u32>().ok()?, gateway))
        })
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, gateway)| gateway)
}

fn default_gateway() -> Option<Ipv4Addr> {
    #[cfg(windows)]
    {
        use std::io::Read as _;
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        // Fixed arguments; parse numeric rows independently of the OS language.
        // route.exe avoids launching a PowerShell runtime at each network poll.
        let mut child = Command::new("route.exe")
            .args(["PRINT", "-4"])
            .creation_flags(0x08000000)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout
                .take(1024 * 1024)
                .read_to_end(&mut bytes)
                .map(|_| bytes)
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if child.try_wait().ok()?.is_some() {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !child.wait().ok()?.success() {
            return None;
        }
        windows_gateway(&String::from_utf8_lossy(&reader.join().ok()?.ok()?))
    }
    #[cfg(target_os = "linux")]
    {
        let table = std::fs::read_to_string("/proc/net/route").ok()?;
        table
            .lines()
            .skip(1)
            .filter_map(|line| {
                let parts: Vec<_> = line.split_whitespace().collect();
                if parts.len() < 8 || parts[1] != "00000000" {
                    return None;
                }
                let flags = u32::from_str_radix(parts[3], 16).ok()?;
                if flags & 3 != 3 {
                    return None;
                }
                Some((
                    parts[6].parse::<u32>().ok()?,
                    Ipv4Addr::from(u32::from_str_radix(parts[2], 16).ok()?.to_le_bytes()),
                ))
            })
            .min_by_key(|(metric, _)| *metric)
            .map(|(_, ip)| ip)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

fn current_route() -> Option<Route> {
    let gateway = default_gateway()?;
    if gateway.is_unspecified() || gateway.is_loopback() || gateway.is_multicast() {
        return None;
    }
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((gateway, 5351)).ok()?;
    let std::net::IpAddr::V4(local) = socket.local_addr().ok()?.ip() else {
        return None;
    };
    Some(Route { gateway, local })
}

async fn exchange(
    socket: &UdpSocket,
    request: &[u8],
    accept: impl Fn(&[u8]) -> bool,
) -> io::Result<Vec<u8>> {
    for millis in [250, 500, 1000] {
        socket.send(request).await?;
        let result = timeout(Duration::from_millis(millis), async {
            let mut response = [0; 1100];
            loop {
                let count = socket.recv(&mut response).await?;
                if accept(&response[..count]) {
                    return Ok(response[..count].to_vec());
                }
            }
        })
        .await;
        if let Ok(value) = result {
            return value;
        }
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "gateway-timeout"))
}

fn pcp_request(
    route: Route,
    port: Port,
    nonce: &[u8; 12],
    lifetime: u32,
    external: Option<(Ipv4Addr, u16)>,
) -> [u8; 60] {
    let mut packet = [0; 60];
    packet[0] = 2;
    packet[1] = 1;
    packet[4..8].copy_from_slice(&lifetime.to_be_bytes());
    packet[8..24].copy_from_slice(&route.local.to_ipv6_mapped().octets());
    packet[24..36].copy_from_slice(nonce);
    packet[36] = if port.udp { 17 } else { 6 };
    packet[40..42].copy_from_slice(&port.number.to_be_bytes());
    if let Some((ip, number)) = external {
        packet[42..44].copy_from_slice(&number.to_be_bytes());
        packet[44..60].copy_from_slice(&ip.to_ipv6_mapped().octets());
    }
    packet
}

fn read_pcp(packet: &[u8], request: &[u8; 60]) -> Option<(Ipv4Addr, u16, u32)> {
    if packet.len() < 60
        || packet[0..4] != [2, 129, 0, 0]
        || packet[24..37] != request[24..37]
        || packet[40..42] != request[40..42]
    {
        return None;
    }
    let ip =
        std::net::Ipv6Addr::from(<[u8; 16]>::try_from(&packet[44..60]).ok()?).to_ipv4_mapped()?;
    let port = u16::from_be_bytes(packet[42..44].try_into().ok()?);
    let lifetime = u32::from_be_bytes(packet[4..8].try_into().ok()?);
    (port != 0 && lifetime > 0).then_some((ip, port, lifetime))
}

fn pmp_request(port: Port, lifetime: u32, external: u16) -> [u8; 12] {
    let mut packet = [0; 12];
    packet[1] = if port.udp { 1 } else { 2 };
    packet[4..6].copy_from_slice(&port.number.to_be_bytes());
    packet[6..8].copy_from_slice(&external.to_be_bytes());
    packet[8..12].copy_from_slice(&lifetime.to_be_bytes());
    packet
}
fn read_pmp(packet: &[u8], request: &[u8; 12]) -> Option<(u16, u32)> {
    if packet.len() != 16
        || packet[..4] != [0, request[1] + 128, 0, 0]
        || packet[8..10] != request[4..6]
    {
        return None;
    }
    let port = u16::from_be_bytes(packet[10..12].try_into().ok()?);
    let lifetime = u32::from_be_bytes(packet[12..16].try_into().ok()?);
    (port != 0 && lifetime > 0).then_some((port, lifetime))
}

struct Lease {
    nonce: [u8; 12],
    pcp: bool,
    ip: Ipv4Addr,
    external: u16,
    expires: Instant,
    renew: Instant,
}
async fn map(route: Route, port: Port, old: Option<&Lease>) -> io::Result<Lease> {
    map_at(route, port, old, SocketAddrV4::new(route.gateway, 5351)).await
}

async fn map_at(
    route: Route,
    port: Port,
    old: Option<&Lease>,
    gateway: SocketAddrV4,
) -> io::Result<Lease> {
    let socket = UdpSocket::bind((route.local, 0)).await?;
    socket.connect(gateway).await?;
    let mut nonce = old.map_or([0; 12], |lease| lease.nonce);
    if old.is_none() {
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| io::Error::other("random-unavailable"))?;
    }
    let request = pcp_request(
        route,
        port,
        &nonce,
        LIFETIME,
        old.map(|lease| (lease.ip, lease.external)),
    );
    let pcp = if old.is_none_or(|lease| lease.pcp) {
        exchange(&socket, &request, |p| {
            p.len() >= 24
                && p[0] == 2
                && p[1] == 129
                && (p[3] != 0 || read_pcp(p, &request).is_some())
        })
        .await
        .ok()
        .and_then(|p| read_pcp(&p, &request))
    } else {
        None
    };
    let (ip, external, lifetime, pcp) = if let Some((ip, number, lifetime)) = pcp {
        (ip, number, lifetime, true)
    } else {
        let public = exchange(&socket, &[0, 0], |p| {
            p.len() == 12 && p[..4] == [0, 128, 0, 0]
        })
        .await?;
        let ip = Ipv4Addr::new(public[8], public[9], public[10], public[11]);
        let request = pmp_request(port, LIFETIME, old.map_or(0, |lease| lease.external));
        let response = exchange(&socket, &request, |p| read_pmp(p, &request).is_some()).await?;
        let (external, lifetime) = read_pmp(&response, &request)
            .ok_or_else(|| io::Error::other("invalid-pmp-response"))?;
        (ip, external, lifetime, false)
    };
    let lifetime = lifetime.min(LIFETIME);
    let now = Instant::now();
    Ok(Lease {
        nonce,
        pcp,
        ip,
        external,
        expires: now + Duration::from_secs(lifetime.into()),
        renew: now + Duration::from_secs((lifetime / 2).max(1).into()),
    })
}

async fn delete(route: Route, port: Port, lease: &Lease) {
    if let Ok(socket) = UdpSocket::bind((route.local, 0)).await
        && socket
            .connect(SocketAddrV4::new(route.gateway, 5351))
            .await
            .is_ok()
    {
        if lease.pcp {
            let _ = socket
                .send(&pcp_request(
                    route,
                    port,
                    &lease.nonce,
                    0,
                    Some((lease.ip, lease.external)),
                ))
                .await;
        } else {
            let _ = socket.send(&pmp_request(port, 0, lease.external)).await;
        }
    }
}

/// Monitors the active IPv4 route even when port mappings are disabled.
pub(crate) async fn run(
    mut ports: watch::Receiver<Vec<Port>>,
    events: mpsc::Sender<Event>,
    mapping: bool,
) {
    let mut route = None;
    let mut initialized = false;
    let mut leases: BTreeMap<Port, Lease> = BTreeMap::new();
    let mut retries: BTreeMap<Port, Instant> = BTreeMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = events.closed() => break,
            changed = ports.changed() => if changed.is_err() { break; },
            _ = tick.tick() => {},
        }
        let current = tokio::task::spawn_blocking(current_route)
            .await
            .ok()
            .flatten();
        if current != route {
            for (port, lease) in &leases {
                let _ = events
                    .send(Event::Expired(port.address(lease.ip, lease.external)))
                    .await;
                if let Some(old) = route {
                    delete(old, *port, lease).await;
                }
            }
            leases.clear();
            retries.clear();
            route = current;
            if initialized {
                let _ = events.send(Event::NetworkChanged).await;
            }
        }
        initialized = true;
        let wanted = ports.borrow().clone();
        let expired: Vec<_> = leases
            .iter()
            .filter_map(|(port, lease)| {
                (!wanted.contains(port) || lease.expires <= Instant::now()).then_some(*port)
            })
            .collect();
        for port in expired {
            if let Some(lease) = leases.remove(&port) {
                let _ = events
                    .send(Event::Expired(port.address(lease.ip, lease.external)))
                    .await;
                if let Some(route) = route {
                    delete(route, port, &lease).await;
                }
            }
        }
        let Some(route) = route else { continue };
        if !mapping {
            continue;
        }
        for port in wanted
            .into_iter()
            .filter(|port| port.bind.is_unspecified() || port.bind == route.local)
            .take(2)
        {
            if retries.get(&port).is_some_and(|at| *at > Instant::now())
                || leases
                    .get(&port)
                    .is_some_and(|lease| lease.renew > Instant::now())
            {
                continue;
            }
            match map(route, port, leases.get(&port)).await {
                Ok(lease) => {
                    let address = port.address(lease.ip, lease.external);
                    if let Some(old) = leases.insert(port, lease) {
                        let old = port.address(old.ip, old.external);
                        if old != address {
                            let _ = events.send(Event::Expired(old)).await;
                        }
                    }
                    let _ = events
                        .send(Event::Mapped(
                            address,
                            if leases[&port].pcp { "pcp" } else { "nat-pmp" },
                        ))
                        .await;
                    retries.remove(&port);
                }
                Err(_) => {
                    let _ = events
                        .send(Event::Status("pcp-nat-pmp-unavailable-or-denied"))
                        .await;
                    retries.insert(port, Instant::now() + Duration::from_secs(60));
                }
            }
        }
    }
    if let Some(route) = route {
        for (port, lease) in leases {
            delete(route, port, &lease).await;
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn chooses_the_lowest_metric_active_default_route_without_parsing_translated_headers() {
        let table = "Cabeçalhos localizados\n0.0.0.0 0.0.0.0 192.168.2.1 192.168.2.10 400\n0.0.0.0 0.0.0.0 192.168.1.1 192.168.1.10 25\n0.0.0.0 0.0.0.0 192.168.3.1 Padrão\n";
        assert_eq!(windows_gateway(table), Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(
            windows_gateway("0.0.0.0 0.0.0.0 No-vinculo 10.0.0.2 25"),
            None
        );
    }
    #[tokio::test]
    async fn gateway_simulator_maps_and_renews_pcp_with_the_same_nonce() {
        let gateway = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let std::net::SocketAddr::V4(address) = gateway.local_addr().unwrap() else {
            unreachable!()
        };
        let server = tokio::spawn(async move {
            let mut previous_nonce = None;
            for _ in 0..2 {
                let mut packet = [0; 100];
                let (size, client) = gateway.recv_from(&mut packet).await.unwrap();
                assert_eq!(size, 60);
                assert_eq!(&packet[..2], &[2, 1]);
                assert_eq!(packet[36], 17);
                assert_eq!(&packet[40..42], &4321u16.to_be_bytes());
                let nonce = packet[24..36].to_vec();
                if let Some(previous) = previous_nonce {
                    assert_eq!(nonce, previous);
                }
                previous_nonce = Some(nonce);
                packet[1] = 129;
                packet[4..8].copy_from_slice(&60u32.to_be_bytes());
                packet[42..44].copy_from_slice(&5432u16.to_be_bytes());
                packet[44..60]
                    .copy_from_slice(&Ipv4Addr::new(8, 8, 8, 8).to_ipv6_mapped().octets());
                gateway.send_to(&packet[..60], client).await.unwrap();
            }
        });
        let route = Route {
            gateway: Ipv4Addr::LOCALHOST,
            local: Ipv4Addr::LOCALHOST,
        };
        let port = Port {
            number: 4321,
            udp: true,
            bind: Ipv4Addr::UNSPECIFIED,
        };
        let first = timeout(Duration::from_secs(5), map_at(route, port, None, address))
            .await
            .unwrap()
            .unwrap();
        assert!(first.pcp);
        assert_eq!(first.external, 5432);
        assert!(first.renew < first.expires);
        let renewed = timeout(
            Duration::from_secs(5),
            map_at(route, port, Some(&first), address),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(renewed.nonce, first.nonce);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn gateway_simulator_falls_back_to_nat_pmp_and_checks_returned_ports() {
        let gateway = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let std::net::SocketAddr::V4(address) = gateway.local_addr().unwrap() else {
            unreachable!()
        };
        let server = tokio::spawn(async move {
            let mut packet = [0; 100];
            let (_, client) = gateway.recv_from(&mut packet).await.unwrap();
            let mut denied = [0; 24];
            denied[0] = 2;
            denied[1] = 129;
            denied[3] = 4;
            gateway.send_to(&denied, client).await.unwrap();
            let (size, client) = gateway.recv_from(&mut packet).await.unwrap();
            assert_eq!(&packet[..size], &[0, 0]);
            gateway
                .send_to(&[0, 128, 0, 0, 0, 0, 0, 1, 8, 8, 8, 8], client)
                .await
                .unwrap();
            let (size, client) = gateway.recv_from(&mut packet).await.unwrap();
            assert_eq!(size, 12);
            assert_eq!(packet[1], 2);
            let mut response = [0; 16];
            response[1] = 130;
            response[8..10].copy_from_slice(&packet[4..6]);
            response[10..12].copy_from_slice(&5432u16.to_be_bytes());
            response[12..16].copy_from_slice(&60u32.to_be_bytes());
            gateway.send_to(&response, client).await.unwrap();
        });
        let lease = timeout(
            Duration::from_secs(5),
            map_at(
                Route {
                    gateway: Ipv4Addr::LOCALHOST,
                    local: Ipv4Addr::LOCALHOST,
                },
                Port {
                    number: 4321,
                    udp: false,
                    bind: Ipv4Addr::UNSPECIFIED,
                },
                None,
                address,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!lease.pcp);
        assert_eq!(lease.external, 5432);
        assert_eq!(lease.ip, Ipv4Addr::new(8, 8, 8, 8));
        server.await.unwrap();
    }
    #[test]
    fn protocols_validate_nonce_port_and_lifetime_and_delete_only_owned_mapping() {
        let route = Route {
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            local: Ipv4Addr::new(192, 168, 1, 2),
        };
        let port = Port {
            number: 4321,
            udp: true,
            bind: Ipv4Addr::UNSPECIFIED,
        };
        let nonce = [7; 12];
        let request = pcp_request(route, port, &nonce, 600, None);
        let mut response = request;
        response[1] = 129;
        response[42..44].copy_from_slice(&5432u16.to_be_bytes());
        response[44..60].copy_from_slice(&Ipv4Addr::new(8, 8, 8, 8).to_ipv6_mapped().octets());
        assert_eq!(
            read_pcp(&response, &request),
            Some((Ipv4Addr::new(8, 8, 8, 8), 5432, 600))
        );
        response[24] ^= 1;
        assert!(read_pcp(&response, &request).is_none());
        response[24] ^= 1;
        response[40] ^= 1;
        assert!(read_pcp(&response, &request).is_none());
        let deletion = pcp_request(route, port, &nonce, 0, None);
        assert_eq!(&deletion[4..8], &[0; 4]);
        assert_eq!(&deletion[24..42], &request[24..42]);
        let request = pmp_request(port, 600, 0);
        let mut response = [0; 16];
        response[1] = 129;
        response[8..10].copy_from_slice(&4321u16.to_be_bytes());
        response[10..12].copy_from_slice(&5432u16.to_be_bytes());
        response[12..16].copy_from_slice(&600u32.to_be_bytes());
        assert_eq!(read_pmp(&response, &request), Some((5432, 600)));
        response[1] = 130;
        assert!(read_pmp(&response, &request).is_none());
        assert!(Port::from_address(&"/ip4/127.0.0.1/tcp/1234".parse().unwrap()).is_none());
        assert!(Port::from_address(&"/ip4/192.168.1.2/tcp/1234".parse().unwrap()).is_some());
    }
}
