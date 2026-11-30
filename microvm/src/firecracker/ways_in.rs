//! Host Unix sockets connected to declared guest-loopback services.

use std::path::Path;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;

pub(crate) struct WaysIn {
    tasks: JoinSet<()>,
    _sockets: Vec<microvm::socket::Socket>,
}

impl WaysIn {
    pub(crate) fn open(dir: &Path, ports: &[microvm::spec::PortIn]) -> std::io::Result<Self> {
        let mut tasks = JoinSet::new();
        let mut sockets = Vec::new();
        for port in ports {
            let (owned, listener) = microvm::socket::Socket::bind(&port.from)?;
            sockets.push(owned);
            let listener = UnixListener::from_std(listener)?;
            let socket = dir.join(crate::firecracker::ways_out::VSOCK);
            let port = port.guest;
            tasks.spawn(async move {
                let mut clients = JoinSet::new();
                loop {
                    tokio::select! {
                        Some(_) = clients.join_next(), if !clients.is_empty() => {},
                        accepted = listener.accept(), if clients.len() < 128 => {
                            let Ok((mut host, _)) = accepted else { break; };
                            let socket = socket.clone();
                            clients.spawn(async move {
                                if let Ok(Ok(mut guest)) = tokio::time::timeout(std::time::Duration::from_secs(2), connect(&socket, u32::from(port))).await {
                                    let _ = tokio::io::copy_bidirectional(&mut host, &mut guest).await;
                                }
                            });
                        }
                    }
                }
            });
        }
        Ok(Self {
            tasks,
            _sockets: sockets,
        })
    }
}

impl Drop for WaysIn {
    fn drop(&mut self) {
        self.tasks.abort_all();
    }
}

/// Firecracker's bounded host-initiated vsock handshake. Read one byte at a
/// time so guest data immediately following the acknowledgement is retained.
pub(crate) async fn connect(socket: &Path, port: u32) -> std::io::Result<UnixStream> {
    let mut stream = crate::firecracker::ways_out::connect_unix(socket).await?;
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .await?;
    let mut response = Vec::new();
    for _ in 0..64 {
        let byte = stream.read_u8().await?;
        response.push(byte);
        if byte == b'\n' {
            break;
        }
    }
    if !response.starts_with(b"OK ") || !response.ends_with(b"\n") {
        return Err(std::io::Error::other("vsock connection refused"));
    }
    Ok(stream)
}
