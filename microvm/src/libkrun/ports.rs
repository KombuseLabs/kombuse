//! The host's side of `microvm-ports/1` (`microvm_guest::mux`): the ports
//! of a confined worker, which may not open sockets. The supervisor makes a
//! socket pair, passes one end to the worker as the console port the
//! guest's init writes its connections to, and on the other end opens, for
//! every connection the guest opens, the target the spec names: a Unix
//! socket, a TCP address, or the egress.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use microvm_guest::mux::{HEADER, Header, Kind, MAX_PAYLOAD, frame};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

/// Where a guest port leads on the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// A Unix socket.
    Unix(PathBuf),
    /// A TCP address, `host:port`.
    Tcp(String),
}

/// The host's side, running: dropping it ends every connection.
pub(crate) struct Ports {
    tasks: JoinSet<()>,
    _sockets: Vec<microvm::socket::Socket>,
    receiver: JoinSet<()>,
    quiesce: watch::Sender<bool>,
}

impl Ports {
    /// Serves `link`, the host's end of the socket pair, with `targets` by
    /// guest port.
    #[cfg(test)]
    pub(crate) fn start(link: UnixStream, targets: HashMap<u16, Target>) -> Ports {
        Self::start_with_incoming(link, targets, &[]).expect("no incoming sockets to bind")
    }

    /// Bind the host entry points before the VM starts; cleanup belongs to
    /// this Ports value and never unlinks a pre-existing path.
    pub(crate) fn start_with_incoming(
        link: UnixStream,
        targets: HashMap<u16, Target>,
        incoming: &[microvm::spec::PortIn],
    ) -> std::io::Result<Ports> {
        let mut sockets = Vec::new();
        let mut listeners = Vec::new();
        for port in incoming {
            let (owned, listener) = microvm::socket::Socket::bind(&port.from)?;
            sockets.push(owned);
            listeners.push((port.guest, tokio::net::UnixListener::from_std(listener)?));
        }
        let mut tasks = JoinSet::new();
        let (reader, writer) = link.into_split();
        let (frames, outgoing) = mpsc::channel::<Vec<u8>>(64);
        let connections: Connections = Arc::default();
        let next = Arc::new(AtomicU32::new(microvm_guest::mux::HOST_STREAM));
        tasks.spawn(send_frames(writer, outgoing));
        let mut receiver = JoinSet::new();
        let (quiesce, quiescing) = watch::channel(false);
        receiver.spawn(receive_frames(
            reader,
            frames.clone(),
            targets,
            connections.clone(),
            quiescing,
        ));
        for (port, listener) in listeners {
            let (frames, connections, next) = (frames.clone(), connections.clone(), next.clone());
            tasks.spawn(async move {
                let mut clients = JoinSet::new();
                loop {
                    tokio::select! {
                        Some(_) = clients.join_next(), if !clients.is_empty() => {},
                        accepted = listener.accept() => {
                            let Ok((client, _)) = accepted else { break; };
                            let id = next.fetch_add(1, Ordering::Relaxed);
                            if id & microvm_guest::mux::HOST_STREAM == 0 { break; }
                            let (down, downward) = mpsc::channel(16);
                            {
                                let mut all = connections.lock().unwrap_or_else(|e| e.into_inner());
                                if all.len() >= 128 { continue; }
                                all.insert(id, down);
                            }
                            if frames.try_send(frame(id, Kind::Open, &port.to_le_bytes())).is_err() {
                                connections.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                                continue;
                            }
                            let frames = frames.clone();
                            let connections = connections.clone();
                            clients.spawn(async move {
                                let (reader, writer) = client.into_split();
                                relay_connection(id, Box::new(reader), Box::new(writer), downward, frames).await;
                                connections.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                            });
                        }
                    }
                }
            });
        }
        Ok(Ports {
            tasks,
            _sockets: sockets,
            receiver,
            quiesce,
        })
    }

    /// Stop relaying but drain the console. libkrun joins the console's TX
    /// thread during device shutdown; a full data socket can otherwise keep
    /// the VM alive after a stop request. No state is published here.
    pub(crate) fn quiesce(&mut self) {
        self.tasks.abort_all();
        self.quiesce.send_replace(true);
    }

    /// Ends every connection.
    pub(crate) fn close(mut self) {
        self.tasks.abort_all();
        self.receiver.abort_all();
    }
}

async fn send_frames(mut writer: impl AsyncWrite + Unpin, mut outgoing: mpsc::Receiver<Vec<u8>>) {
    while let Some(bytes) = outgoing.recv().await {
        if writer.write_all(&bytes).await.is_err() {
            return;
        }
    }
}

type Connections = Arc<Mutex<HashMap<u32, mpsc::Sender<Vec<u8>>>>>;

async fn receive_frames(
    mut reader: impl AsyncRead + Unpin,
    frames: mpsc::Sender<Vec<u8>>,
    targets: HashMap<u16, Target>,
    connections: Connections,
    mut quiescing: watch::Receiver<bool>,
) {
    tokio::select! {
        biased;
        _ = quiescing.changed() => {},
        () = pump_frames(&mut reader, frames, targets, connections) => return,
    }
    // Dropping pump_frames aborts its connections, releasing any blocked
    // per-stream sends. Keep consuming bytes until the VM terminates.
    let _ = tokio::io::copy(&mut reader, &mut tokio::io::sink()).await;
}

async fn pump_frames(
    mut reader: impl AsyncRead + Unpin,
    frames: mpsc::Sender<Vec<u8>>,
    targets: HashMap<u16, Target>,
    connections: Connections,
) {
    let mut tasks = JoinSet::new();
    let mut header = [0u8; HEADER];
    let mut payload = vec![0u8; MAX_PAYLOAD];
    while reader.read_exact(&mut header).await.is_ok() {
        let Some(header) = Header::decode(header) else {
            return;
        };
        let length = usize::from(header.length);
        if reader.read_exact(&mut payload[..length]).await.is_err() {
            return;
        }
        match header.kind {
            Kind::Open => {
                let port = (length == 2).then(|| u16::from_le_bytes([payload[0], payload[1]]));
                let (down, downward) = mpsc::channel::<Vec<u8>>(16);
                {
                    let mut all = connections.lock().unwrap_or_else(|e| e.into_inner());
                    if header.stream == 0
                        || header.stream & microvm_guest::mux::HOST_STREAM != 0
                        || all.contains_key(&header.stream)
                    {
                        return;
                    }
                    if all.len() >= 128 {
                        let _ = frames.try_send(frame(header.stream, Kind::End, &[]));
                        continue;
                    }
                    all.insert(header.stream, down);
                }
                let target = port.and_then(|port| targets.get(&port).cloned());
                let (frames, connections) = (frames.clone(), connections.clone());
                tasks.spawn(async move {
                    connection(header.stream, target, downward, frames).await;
                    connections
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&header.stream);
                });
                while tasks.try_join_next().is_some() {}
            }
            Kind::Data => {
                let down = connections
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&header.stream)
                    .cloned();
                if let Some(down) = down
                    && down.send(payload[..length].to_vec()).await.is_err()
                {
                    connections
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&header.stream);
                }
            }
            Kind::End => {
                connections
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&header.stream);
            }
        }
    }
}

/// One connection: its target opened, what the guest sends written to it,
/// what it answers framed back, its end sent when it closes or cannot be
/// reached.
async fn connection(
    stream: u32,
    target: Option<Target>,
    downward: mpsc::Receiver<Vec<u8>>,
    frames: mpsc::Sender<Vec<u8>>,
) {
    let opened: std::io::Result<(
        Box<dyn AsyncRead + Send + Unpin>,
        Box<dyn AsyncWrite + Send + Unpin>,
    )> = match &target {
        Some(Target::Unix(path)) => connect_unix(path).await.map(|s| {
            let (r, w) = s.into_split();
            (Box::new(r) as _, Box::new(w) as _)
        }),
        Some(Target::Tcp(address)) => tokio::net::TcpStream::connect(address).await.map(|s| {
            let (r, w) = s.into_split();
            (Box::new(r) as _, Box::new(w) as _)
        }),
        None => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
    };
    let Ok((from_target, to_target)) = opened else {
        let _ = frames.send(frame(stream, Kind::End, &[])).await;
        return;
    };
    relay_connection(stream, from_target, to_target, downward, frames).await;
}

async fn relay_connection(
    stream: u32,
    mut from_target: Box<dyn AsyncRead + Send + Unpin>,
    to_target: Box<dyn AsyncWrite + Send + Unpin>,
    downward: mpsc::Receiver<Vec<u8>>,
    frames: mpsc::Sender<Vec<u8>>,
) {
    // Both halves belong to this future; aborting it cannot leave a detached
    // writer blocked on a socket after the VM has ended.
    let read = async {
        let mut buffer = vec![0u8; MAX_PAYLOAD];
        loop {
            match from_target.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if frames
                        .send(frame(stream, Kind::Data, &buffer[..n]))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        let _ = frames.send(frame(stream, Kind::End, &[])).await;
    };
    tokio::join!(read, write_down(to_target, downward));
}

/// A stream to the Unix socket at `path`, also when the path is too long
/// for a socket address ([`microvm::socket::Short`]).
async fn connect_unix(path: &std::path::Path) -> std::io::Result<UnixStream> {
    let short = microvm::socket::Short::of(path)?;
    UnixStream::connect(short.path()).await
}

async fn write_down(
    mut to_target: Box<dyn AsyncWrite + Send + Unpin>,
    mut downward: mpsc::Receiver<Vec<u8>>,
) {
    while let Some(bytes) = downward.recv().await {
        if to_target.write_all(&bytes).await.is_err() {
            return;
        }
    }
    let _ = to_target.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guest's side (`microvm_guest::mux::serve`) against this one, in
    /// one process: a client connects to the guest's port, its bytes reach
    /// a host server through the socket pair, and the answer comes back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_crosses_the_pair_both_ways() {
        use std::io::{Read as _, Write as _};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = server.accept().await {
                tokio::spawn(async move {
                    let mut line = [0u8; 4];
                    if socket.read_exact(&mut line).await.is_ok() {
                        let _ = socket.write_all(b"pong:").await;
                        let _ = socket.write_all(&line).await;
                    }
                });
            }
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let guest_port = listener.local_addr().unwrap().port();
        let (guest_end, host_end) = std::os::unix::net::UnixStream::pair().unwrap();
        microvm_guest::mux::serve_listeners(
            vec![(guest_port, listener)],
            guest_end.try_clone().unwrap(),
            guest_end,
        );
        host_end.set_nonblocking(true).unwrap();
        let ports = Ports::start(
            UnixStream::from_std(host_end).unwrap(),
            HashMap::from([(guest_port, Target::Tcp(address))]),
        );
        let answer = tokio::task::spawn_blocking(move || {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", guest_port)).unwrap();
            client.write_all(b"ping").unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).unwrap();
            answer
        })
        .await
        .unwrap();
        assert_eq!(answer, "pong:ping");
        ports.close();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_unix_socket_behind_a_long_path_is_reached() {
        let temp = tempfile::tempdir().unwrap();
        let deep = temp.path().join("a".repeat(60)).join("b".repeat(60));
        std::fs::create_dir_all(&deep).unwrap();
        let socket = deep.join("socket");
        assert!(socket.as_os_str().len() > 108);
        let listener = {
            let short = microvm::socket::Short::of(&socket).unwrap();
            std::os::unix::net::UnixListener::bind(short.path()).unwrap()
        };
        std::thread::spawn(move || {
            use std::io::Write as _;
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.write_all(b"deep");
            }
        });
        let mut stream = connect_unix(&socket).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert_eq!(answer, "deep");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_port_without_a_target_is_ended_at_once() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let guest_port = listener.local_addr().unwrap().port();
        let (guest_end, host_end) = std::os::unix::net::UnixStream::pair().unwrap();
        microvm_guest::mux::serve_listeners(
            vec![(guest_port, listener)],
            guest_end.try_clone().unwrap(),
            guest_end,
        );
        host_end.set_nonblocking(true).unwrap();
        let ports = Ports::start(UnixStream::from_std(host_end).unwrap(), HashMap::new());
        let answer = tokio::task::spawn_blocking(move || {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", guest_port)).unwrap();
            let _ = client.write_all(b"ping");
            let mut answer = Vec::new();
            let _ = client.read_to_end(&mut answer);
            answer
        })
        .await
        .unwrap();
        assert!(answer.is_empty());
        ports.close();
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn the_host_opens_only_declared_guest_ports_over_the_same_mux() {
        let guest_server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = guest_server.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut client, _) = guest_server.accept().await.unwrap();
            let mut ping = [0u8; 4];
            client.read_exact(&mut ping).await.unwrap();
            assert_eq!(&ping, b"ping");
            client.write_all(b"pong").await.unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("incoming.sock");
        let denied = temp.path().join("denied.sock");
        let (guest, host) = std::os::unix::net::UnixStream::pair().unwrap();
        microvm_guest::mux::serve_with_incoming(&[], &[port], guest.try_clone().unwrap(), guest)
            .unwrap();
        host.set_nonblocking(true).unwrap();
        let ports = Ports::start_with_incoming(
            UnixStream::from_std(host).unwrap(),
            HashMap::new(),
            &[
                microvm::spec::PortIn {
                    guest: port,
                    from: socket.clone(),
                },
                microvm::spec::PortIn {
                    guest: 0,
                    from: denied.clone(),
                },
            ],
        )
        .unwrap();
        let mut client = UnixStream::connect(&socket).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut pong = [0u8; 4];
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.read_exact(&mut pong),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(&pong, b"pong");
        let mut refused = UnixStream::connect(&denied).await.unwrap();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), refused.read(&mut pong))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        server.await.unwrap();
        ports.close();
        assert!(!socket.exists());
        assert!(!denied.exists());
    }
}
