pub use lira_clean::media::link::{FRAME_SAMPLES, Incoming, Kind, Outgoing};
use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::sync_channel,
    },
    thread,
    time::Duration,
};
struct Packet(Kind, Vec<u8>);
pub struct Link {
    pub outgoing: Outgoing,
    pub incoming: Arc<Mutex<Incoming>>,
    pub joined: Arc<AtomicBool>,
    socket: TcpStream,
}

impl Link {
    pub fn open(socket: TcpStream, quiet: bool) -> io::Result<Self> {
        socket.set_nodelay(true)?;
        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
        let mut reader = socket.try_clone()?;
        let mut writer = socket.try_clone()?;
        let incoming = Arc::new(Mutex::new(Incoming::connected()));
        let joined = Arc::new(AtomicBool::new(false));
        let (send, receive) = sync_channel::<Packet>(24);
        thread::spawn(move || {
            for Packet(kind, bytes) in receive {
                let len = (bytes.len() as u32).to_be_bytes();
                let header = [kind as u8, len[0], len[1], len[2], len[3]];
                if writer
                    .write_all(&header)
                    .and_then(|_| writer.write_all(&bytes))
                    .is_err()
                {
                    break;
                }
            }
            let _ = writer.shutdown(Shutdown::Both);
        });

        let received = Arc::clone(&incoming);
        let local_joined = Arc::clone(&joined);
        thread::spawn(move || {
            let mut header = [0; 5];
            while reader.read_exact(&mut header).is_ok() {
                let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
                let Ok(kind) = Kind::read(header[0], len) else {
                    break;
                };
                let mut bytes = vec![0; len];
                if reader.read_exact(&mut bytes).is_err() {
                    break;
                }
                if let Ok(mut remote) = received.lock() {
                    remote.receive(kind, bytes, local_joined.load(Relaxed), quiet);
                }
            }
            if let Ok(mut remote) = received.lock() {
                *remote = Incoming::default();
            }
            let _ = reader.shutdown(Shutdown::Both);
        });
        Ok(Self {
            outgoing: Outgoing::new(move |kind, bytes, control| {
                if control {
                    send.send(Packet(kind, bytes)).map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "A outra conta foi desconectada")
                    })
                } else {
                    let _ = send.try_send(Packet(kind, bytes));
                    Ok(())
                }
            }),
            incoming,
            joined,
            socket,
        })
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}
