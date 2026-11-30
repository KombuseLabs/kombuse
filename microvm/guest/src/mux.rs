//! Ports over one stream: `microvm-ports/1`, how a guest's connections to
//! its ports reach the host when there is no vsock to carry them, such as
//! on a confined libkrun worker, which may not open sockets. The guest's
//! side is [`serve`]; the host's side is the backend's.
//!
//! Every connection the guest accepts on `127.0.0.1:<port>` becomes a
//! stream with an id the guest gives it. Both sides send frames on the one
//! stream between them (a virtio console port):
//!
//! ```text
//! stream  u32 little-endian   the connection
//! kind    u8                  1 open (guest to host only), 2 data, 3 end
//! zero    u8
//! length  u16 little-endian   bytes that follow, at most MAX_PAYLOAD
//! payload                     open: the port, u16 little-endian
//!                             data: the bytes
//!                             end:  nothing; the sender sends no more
//! ```
//!
//! A connection is done when both sides have sent its end. The host that
//! cannot reach a port's target sends the end at once. One slow
//! connection holds up the others: there is no flow control per stream.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// The name of the console port the frames travel on.
pub const PORT_NAME: &str = "microvm-ports";

/// Stream IDs with this bit belong to the host, all others to the guest.
pub const HOST_STREAM: u32 = 1 << 31;

/// The most payload bytes in one frame.
pub const MAX_PAYLOAD: usize = 16 * 1024;

/// What a frame says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A new connection, to the port in the payload.
    Open,
    /// Bytes of the connection.
    Data,
    /// The sender sends no more on the connection.
    End,
}

/// A frame's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// The connection.
    pub stream: u32,
    /// What the frame says.
    pub kind: Kind,
    /// The bytes that follow.
    pub length: u16,
}

/// The size of a header.
pub const HEADER: usize = 8;

impl Header {
    /// The header as it is sent.
    pub fn encode(self) -> [u8; HEADER] {
        let mut bytes = [0u8; HEADER];
        bytes[..4].copy_from_slice(&self.stream.to_le_bytes());
        bytes[4] = match self.kind {
            Kind::Open => 1,
            Kind::Data => 2,
            Kind::End => 3,
        };
        bytes[6..].copy_from_slice(&self.length.to_le_bytes());
        bytes
    }

    /// A header as it was received; `None` for one this side does not
    /// read.
    pub fn decode(bytes: [u8; HEADER]) -> Option<Header> {
        let kind = match bytes[4] {
            1 => Kind::Open,
            2 => Kind::Data,
            3 => Kind::End,
            _ => return None,
        };
        let length = u16::from_le_bytes([bytes[6], bytes[7]]);
        if bytes[5] != 0 || usize::from(length) > MAX_PAYLOAD {
            return None;
        }
        Some(Header {
            stream: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            kind,
            length,
        })
    }
}

/// A frame whole: header and payload.
pub fn frame(stream: u32, kind: Kind, payload: &[u8]) -> Vec<u8> {
    let length = u16::try_from(payload.len()).expect("a payload of at most MAX_PAYLOAD");
    let mut bytes = Header {
        stream,
        kind,
        length,
    }
    .encode()
    .to_vec();
    bytes.extend_from_slice(payload);
    bytes
}

/// The guest's side: listens on `127.0.0.1:<port>` for each of `ports`,
/// sends every connection over `link` as a stream, and passes on what the
/// host sends back, in threads of its own, for as long as the VM runs.
/// `link` reads and writes the console port; `writer` is a second handle to
/// it for writing.
pub fn serve<L, W>(ports: &[u16], link: L, writer: W) -> io::Result<()>
where
    L: Read + Send + 'static,
    W: Write + Send + 'static,
{
    serve_with_incoming(ports, &[], link, writer)
}

/// Serve outgoing ports plus explicitly allowed host-to-guest ports.
pub fn serve_with_incoming<L, W>(
    ports: &[u16],
    incoming: &[u16],
    link: L,
    writer: W,
) -> io::Result<()>
where
    L: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let listeners = ports
        .iter()
        .map(|&port| TcpListener::bind(("127.0.0.1", port)).map(|l| (port, l)))
        .collect::<io::Result<Vec<_>>>()?;
    serve_both(listeners, incoming.to_vec(), link, writer);
    Ok(())
}

/// [`serve`] with listeners already bound, each with the port the host
/// knows it by.
pub fn serve_listeners<L, W>(listeners: Vec<(u16, TcpListener)>, link: L, writer: W)
where
    L: Read + Send + 'static,
    W: Write + Send + 'static,
{
    serve_both(listeners, Vec::new(), link, writer);
}

fn serve_both<L, W>(listeners: Vec<(u16, TcpListener)>, incoming: Vec<u16>, link: L, writer: W)
where
    L: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let writer = Arc::new(Mutex::new(writer));
    let streams: Arc<Mutex<HashMap<u32, TcpStream>>> = Arc::default();
    let next = Arc::new(AtomicU32::new(1));
    for (port, listener) in listeners {
        let (writer, streams, next) =
            (Arc::clone(&writer), Arc::clone(&streams), Arc::clone(&next));
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let id = next.fetch_add(1, Ordering::Relaxed);
                if id == 0 || id >= HOST_STREAM {
                    return;
                }
                let Ok(mine) = client.try_clone() else {
                    continue;
                };
                {
                    let mut all = streams.lock().unwrap_or_else(|e| e.into_inner());
                    if all.len() >= 128 {
                        continue;
                    }
                    all.insert(id, mine);
                }
                if send(&writer, id, Kind::Open, &port.to_le_bytes()).is_err() {
                    return;
                }
                let writer = Arc::clone(&writer);
                std::thread::spawn(move || upward(client, id, &writer));
            }
        });
    }
    std::thread::spawn(move || downward(link, &streams, &writer, &incoming));
}

fn send<W: Write>(writer: &Mutex<W>, stream: u32, kind: Kind, payload: &[u8]) -> io::Result<()> {
    let bytes = frame(stream, kind, payload);
    let mut writer = writer.lock().unwrap_or_else(|e| e.into_inner());
    writer.write_all(&bytes)?;
    writer.flush()
}

/// What the guest's client writes, to the host, then its end.
fn upward<W: Write>(mut client: TcpStream, id: u32, writer: &Mutex<W>) {
    let mut buffer = vec![0u8; MAX_PAYLOAD];
    loop {
        match client.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if send(writer, id, Kind::Data, &buffer[..n]).is_err() {
                    return;
                }
            }
        }
    }
    let _ = send(writer, id, Kind::End, &[]);
}

/// What the host sends, to the guest's clients.
fn downward<L: Read, W: Write + Send + 'static>(
    mut link: L,
    streams: &Mutex<HashMap<u32, TcpStream>>,
    writer: &Arc<Mutex<W>>,
    incoming: &[u16],
) {
    let mut header = [0u8; HEADER];
    let mut payload = vec![0u8; MAX_PAYLOAD];
    while link.read_exact(&mut header).is_ok() {
        let Some(header) = Header::decode(header) else {
            return;
        };
        let length = usize::from(header.length);
        if link.read_exact(&mut payload[..length]).is_err() {
            return;
        }
        let mut streams = streams.lock().unwrap_or_else(|e| e.into_inner());
        match header.kind {
            Kind::Data => {
                if let Some(client) = streams.get_mut(&header.stream)
                    && client.write_all(&payload[..length]).is_err()
                {
                    streams.remove(&header.stream);
                }
            }
            Kind::End => {
                if let Some(client) = streams.remove(&header.stream) {
                    let _ = client.shutdown(Shutdown::Write);
                }
            }
            Kind::Open => {
                let port = (length == 2).then(|| u16::from_le_bytes([payload[0], payload[1]]));
                if header.stream & HOST_STREAM == 0 || streams.contains_key(&header.stream) {
                    return;
                }
                if streams.len() >= 128 {
                    let _ = send(writer, header.stream, Kind::End, &[]);
                    continue;
                }
                let client = port
                    .filter(|port| incoming.contains(port))
                    .and_then(|port| {
                        TcpStream::connect_timeout(
                            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                            std::time::Duration::from_secs(1),
                        )
                        .ok()
                    });
                if let Some(client) =
                    client.and_then(|client| client.try_clone().ok().map(|mine| (client, mine)))
                {
                    streams.insert(header.stream, client.1);
                    let writer = Arc::clone(writer);
                    std::thread::spawn(move || upward(client.0, header.stream, &writer));
                } else {
                    let _ = send(writer, header.stream, Kind::End, &[]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_reads_back_and_a_bad_one_is_not_read() {
        let header = Header {
            stream: 7,
            kind: Kind::Data,
            length: 300,
        };
        assert_eq!(Header::decode(header.encode()), Some(header));
        let mut bad = header.encode();
        bad[4] = 9;
        assert_eq!(Header::decode(bad), None);
        let mut long = header.encode();
        long[6..].copy_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(Header::decode(long), None);
    }

    /// The guest's side against a host played here: a connection to the
    /// guest's port is opened, its bytes arrive, the answer comes back and
    /// the end closes the client's reading side.
    #[test]
    fn a_connection_is_opened_carried_and_ended() {
        use std::os::unix::net::UnixStream;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (guest, mut host) = UnixStream::pair().unwrap();
        serve_listeners(vec![(port, listener)], guest.try_clone().unwrap(), guest);

        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client.write_all(b"ping").unwrap();
        let mut header = [0u8; HEADER];
        host.read_exact(&mut header).unwrap();
        let open = Header::decode(header).unwrap();
        assert_eq!(open.kind, Kind::Open);
        let mut payload = [0u8; 2];
        host.read_exact(&mut payload).unwrap();
        assert_eq!(u16::from_le_bytes(payload), port);
        host.read_exact(&mut header).unwrap();
        let data = Header::decode(header).unwrap();
        assert_eq!(
            (data.stream, data.kind, data.length),
            (open.stream, Kind::Data, 4)
        );
        let mut ping = [0u8; 4];
        host.read_exact(&mut ping).unwrap();
        assert_eq!(&ping, b"ping");

        host.write_all(&frame(open.stream, Kind::Data, b"pong"))
            .unwrap();
        host.write_all(&frame(open.stream, Kind::End, &[])).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert_eq!(answer, "pong");
    }
}
