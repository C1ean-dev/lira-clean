//! Unordered, non-retransmitting WebRTC transport for signed live packets.
use std::{
    collections::BTreeMap,
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use super::live::MAX_FRAME;
use bytes::Bytes;
use tokio::sync::{mpsc, oneshot, watch};
use webrtc::{
    api::{APIBuilder, setting_engine::SettingEngine},
    data_channel::{RTCDataChannel, data_channel_init::RTCDataChannelInit},
    peer_connection::{
        RTCPeerConnection, configuration::RTCConfiguration,
        peer_connection_state::RTCPeerConnectionState,
        sdp::session_description::RTCSessionDescription,
    },
};

const FRAGMENT: usize = 16 * 1024;
const HEADER: usize = 18;
const WINDOW: u64 = 16;
const REORDER: Duration = Duration::from_millis(60);
pub(super) const OPEN_TIMEOUT: Duration = Duration::from_secs(6);

fn invalid() -> io::Error {
    io::Error::other("O DataChannel da transmissão está indisponível.")
}

pub(super) struct Connection {
    peer: Arc<RTCPeerConnection>,
    channel: Arc<RTCDataChannel>,
    opened: Option<oneshot::Receiver<()>>,
    incoming: mpsc::Receiver<Bytes>,
    closed: watch::Receiver<bool>,
    assembly: Reassembly,
}

impl Connection {
    pub(super) async fn new() -> io::Result<Self> {
        // The room transport and DTLS enable different Rustls providers.
        // Preserve an existing process choice, or select the room's provider.
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(true);
        settings.set_ice_multicast_dns_mode(webrtc::ice::mdns::MulticastDnsMode::Disabled);
        settings.set_prflx_acceptance_min_wait(Some(Duration::ZERO));
        settings.set_ice_timeouts(
            Some(Duration::from_secs(3)),
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(1)),
        );
        let api = APIBuilder::new().with_setting_engine(settings).build();
        let peer = Arc::new(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .map_err(io::Error::other)?,
        );
        let channel = match peer
            .create_data_channel(
                "lira-live",
                Some(RTCDataChannelInit {
                    ordered: Some(false),
                    max_retransmits: Some(0),
                    negotiated: Some(0),
                    protocol: Some("lira-live/1".into()),
                    ..Default::default()
                }),
            )
            .await
        {
            Ok(channel) => channel,
            Err(error) => {
                let _ = peer.close().await;
                return Err(io::Error::other(error));
            }
        };
        let (open, opened) = oneshot::channel();
        channel.on_open(Box::new(move || {
            Box::pin(async move {
                let _ = open.send(());
            })
        }));
        let (messages, incoming) = mpsc::channel(128);
        channel.on_message(Box::new(move |message| {
            if !message.is_string && message.data.len() <= HEADER + FRAGMENT {
                let _ = messages.try_send(message.data);
            }
            Box::pin(async {})
        }));
        let (close, closed) = watch::channel(false);
        let channel_closed = close.clone();
        channel.on_close(Box::new(move || {
            channel_closed.send_replace(true);
            Box::pin(async {})
        }));
        peer.on_peer_connection_state_change(Box::new(move |state| {
            if matches!(
                state,
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
            ) {
                close.send_replace(true);
            }
            Box::pin(async {})
        }));
        Ok(Self {
            peer,
            channel,
            opened: Some(opened),
            incoming,
            closed,
            assembly: Reassembly::default(),
        })
    }

    async fn gather(
        &self,
        description: RTCSessionDescription,
    ) -> io::Result<RTCSessionDescription> {
        let mut complete = self.peer.gathering_complete_promise().await;
        self.peer
            .set_local_description(description)
            .await
            .map_err(io::Error::other)?;
        tokio::time::timeout(OPEN_TIMEOUT, complete.recv())
            .await
            .map_err(|_| invalid())?;
        self.peer.local_description().await.ok_or_else(invalid)
    }

    pub(super) async fn offer(&self) -> io::Result<RTCSessionDescription> {
        let description = self
            .peer
            .create_offer(None)
            .await
            .map_err(io::Error::other)?;
        self.gather(description).await
    }

    pub(super) async fn answer(
        &self,
        offer: RTCSessionDescription,
    ) -> io::Result<RTCSessionDescription> {
        self.peer
            .set_remote_description(offer)
            .await
            .map_err(io::Error::other)?;
        let description = self
            .peer
            .create_answer(None)
            .await
            .map_err(io::Error::other)?;
        self.gather(description).await
    }

    pub(super) async fn accept(&self, answer: RTCSessionDescription) -> io::Result<()> {
        self.peer
            .set_remote_description(answer)
            .await
            .map_err(io::Error::other)
    }

    pub(super) async fn wait_open(&mut self) -> io::Result<()> {
        let mut opened = self.opened.take().ok_or_else(invalid)?;
        let deadline = tokio::time::sleep(OPEN_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            if *self.closed.borrow_and_update() {
                return Err(invalid());
            }
            tokio::select! {
                result = &mut opened => return result.map_err(|_| invalid()),
                _ = self.closed.changed() => {}
                _ = &mut deadline => return Err(invalid()),
            }
        }
    }

    pub(super) fn closed(&self) -> watch::Receiver<bool> {
        self.closed.clone()
    }

    pub(super) async fn send(&self, sequence: u64, packet: &[u8]) -> io::Result<()> {
        if packet.is_empty()
            || packet.len() > MAX_FRAME
            || self.channel.buffered_amount().await > MAX_FRAME / 2
        {
            return Err(invalid());
        }
        for (index, fragment) in packet.chunks(FRAGMENT).enumerate() {
            let mut message = Vec::with_capacity(HEADER + fragment.len());
            message.extend_from_slice(b"LDG1");
            message.extend_from_slice(&sequence.to_be_bytes());
            message.extend_from_slice(&(packet.len() as u32).to_be_bytes());
            message.extend_from_slice(&(index as u16).to_be_bytes());
            message.extend_from_slice(fragment);
            self.channel
                .send(&Bytes::from(message))
                .await
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    pub(super) async fn recv(&mut self) -> io::Result<Vec<u8>> {
        loop {
            if let Some(packet) = self.assembly.take(Instant::now()) {
                return Ok(packet);
            }
            if *self.closed.borrow() {
                return Err(invalid());
            }
            tokio::select! {
                message = self.incoming.recv() => {
                    let message = message.ok_or_else(invalid)?;
                    self.assembly.push(&message, Instant::now());
                }
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                _ = self.closed.changed() => {}
            }
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let peer = self.peer.clone();
        tokio::spawn(async move {
            let _ = peer.close().await;
        });
    }
}

struct Fragments {
    arrived: Instant,
    size: usize,
    parts: Vec<Option<Vec<u8>>>,
    missing: usize,
}

#[derive(Default)]
struct Reassembly {
    frames: BTreeMap<u64, Fragments>,
    next: u64,
}

impl Reassembly {
    fn push(&mut self, message: &[u8], now: Instant) {
        let Some((header, bytes)) = message.split_first_chunk::<HEADER>() else {
            return;
        };
        if &header[..4] != b"LDG1" {
            return;
        }
        let sequence = u64::from_be_bytes(header[4..12].try_into().unwrap_or_default());
        let size = u32::from_be_bytes(header[12..16].try_into().unwrap_or_default()) as usize;
        let part = u16::from_be_bytes([header[16], header[17]]) as usize;
        if !(1..=MAX_FRAME).contains(&size) || sequence < self.next {
            return;
        }
        let count = size.div_ceil(FRAGMENT);
        if part >= count || bytes.len() != (size - part * FRAGMENT).min(FRAGMENT) {
            return;
        }
        if sequence >= self.next.saturating_add(WINDOW) {
            self.next = sequence.saturating_sub(WINDOW - 1);
            self.frames.retain(|id, _| *id >= self.next);
        }
        let frame = self.frames.entry(sequence).or_insert_with(|| Fragments {
            arrived: now,
            size,
            parts: vec![None; count],
            missing: count,
        });
        if frame.size != size || frame.parts[part].is_some() {
            return;
        }
        frame.parts[part] = Some(bytes.to_vec());
        frame.missing -= 1;
    }

    fn take(&mut self, now: Instant) -> Option<Vec<u8>> {
        loop {
            let (&sequence, frame) = self.frames.first_key_value()?;
            if sequence != self.next {
                if now.saturating_duration_since(frame.arrived) < REORDER {
                    return None;
                }
                self.next = sequence;
            }
            if frame.missing == 0 {
                let frame = self.frames.remove(&sequence)?;
                self.next = sequence.saturating_add(1);
                return Some(frame.parts.into_iter().flatten().flatten().collect());
            }
            if now.saturating_duration_since(frame.arrived) < REORDER {
                return None;
            }
            self.frames.remove(&sequence);
            self.next = sequence.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn fragments(sequence: u64, bytes: &[u8]) -> Vec<Vec<u8>> {
        bytes
            .chunks(FRAGMENT)
            .enumerate()
            .map(|(index, part)| {
                let mut packet = b"LDG1".to_vec();
                packet.extend(sequence.to_be_bytes());
                packet.extend((bytes.len() as u32).to_be_bytes());
                packet.extend((index as u16).to_be_bytes());
                packet.extend(part);
                packet
            })
            .collect()
    }

    #[test]
    fn reorders_fragments_and_skips_lost_frames_with_bounded_memory() {
        let now = Instant::now();
        let payload = vec![7; MAX_FRAME];
        let mut reassembly = Reassembly::default();
        for fragment in fragments(1, &payload).into_iter().rev() {
            reassembly.push(&fragment, now);
        }
        assert!(reassembly.take(now).is_none());
        let first = fragments(0, b"first").remove(0);
        reassembly.push(&first, now);
        assert_eq!(reassembly.take(now).as_deref(), Some(b"first".as_slice()));
        assert_eq!(reassembly.take(now), Some(payload.clone()));

        for fragment in fragments(2, &payload).into_iter().skip(1) {
            reassembly.push(&fragment, now);
        }
        for fragment in fragments(3, b"after loss") {
            reassembly.push(&fragment, now);
        }
        assert_eq!(
            reassembly.take(now + REORDER).as_deref(),
            Some(b"after loss".as_slice())
        );
        assert!(reassembly.frames.is_empty());
        for sequence in 40..80 {
            for fragment in fragments(sequence, &payload) {
                reassembly.push(&fragment, now);
            }
        }
        assert!(reassembly.frames.len() <= WINDOW as usize);
        assert_eq!(reassembly.take(now + REORDER), Some(payload));
    }

    #[tokio::test]
    async fn real_unordered_data_channel_delivers_fragmented_compressed_bytes() {
        let mut receiver = Connection::new().await.unwrap();
        let offer = receiver.offer().await.unwrap();
        let mut sender = Connection::new().await.unwrap();
        let answer = sender.answer(offer).await.unwrap();
        receiver.accept(answer).await.unwrap();
        let (a, b) = tokio::join!(receiver.wait_open(), sender.wait_open());
        a.unwrap();
        b.unwrap();
        assert!(!sender.channel.ordered());
        assert_eq!(sender.channel.max_retransmits(), Some(0));
        let payload = vec![91; FRAGMENT * 3 + 100];
        sender.send(0, &payload).await.unwrap();
        let received = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, payload);
    }
}
