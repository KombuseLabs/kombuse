//! The ways out of a guest that has no network device. A guest's
//! connection to the host's vsock port N reaches the socket `v.sock_N` in
//! the run directory. Behind each port the spec names, a relay passes the
//! connection on to a socket or address of the host. All are open before
//! the VM starts and closed after it.

use std::path::{Path, PathBuf};

use microvm::spec::{Port, PortTarget};

/// Firecracker's vsock socket in the run directory.
pub(crate) const VSOCK: &str = "v.sock";

/// The socket Firecracker connects to for guest port `port`.
fn socket_name(port: u16) -> String {
    format!("{VSOCK}_{port}")
}

/// The relays of a run's ports, open.
pub(crate) struct WaysOut {
    relays: tokio::task::JoinSet<()>,
}

/// Opens a relay for each of `ports`. `Err` says what could not be opened;
/// the relays opened before it end with it.
pub(crate) fn open(dir: &Path, ports: &[Port]) -> Result<WaysOut, String> {
    let mut relays = tokio::task::JoinSet::new();
    for port in ports {
        let listener = listen_in(dir, &socket_name(port.guest))
            .map_err(|err| format!("port {}: cannot listen: {err}", port.guest))?;
        relays.spawn(relay(listener, port.to.clone()));
    }
    Ok(WaysOut { relays })
}

impl WaysOut {
    /// After the VM: the relays stop.
    pub(crate) fn close(mut self) {
        self.relays.abort_all();
    }
}

/// A listener on the socket `name` in `dir`, also when the path is too
/// long for a socket address.
fn listen_in(dir: &Path, name: &str) -> std::io::Result<tokio::net::UnixListener> {
    let listener = bind_unix(&dir.join(name))?;
    listener.set_nonblocking(true)?;
    tokio::net::UnixListener::from_std(listener)
}

/// Passes each connection of the guest's on to `to`, both ways, until the
/// relay is aborted after the VM.
async fn relay(listener: tokio::net::UnixListener, to: PortTarget) {
    while let Ok((mut guest, _)) = listener.accept().await {
        let to = to.clone();
        tokio::spawn(async move {
            let copied = match &to {
                PortTarget::Unix(path) => match connect_unix(path).await {
                    Ok(mut host) => tokio::io::copy_bidirectional(&mut guest, &mut host).await,
                    Err(err) => Err(err),
                },
                PortTarget::Tcp(address) => match tokio::net::TcpStream::connect(address).await {
                    Ok(mut host) => tokio::io::copy_bidirectional(&mut guest, &mut host).await,
                    Err(err) => Err(err),
                },
            };
            // A connection that ends with an error ends; the guest sees it
            // closed.
            drop(copied);
        });
    }
}

/// A stream to the Unix socket at `path`, also when the path is too long
/// for a socket address ([`microvm::socket::Short`]).
pub(crate) async fn connect_unix(path: &Path) -> std::io::Result<tokio::net::UnixStream> {
    let short = microvm::socket::Short::of(path)?;
    tokio::net::UnixStream::connect(short.path()).await
}

/// Removes the run's sockets when dropped, also when a run is interrupted.
pub(crate) struct Sockets(pub(crate) PathBuf);

impl Drop for Sockets {
    fn drop(&mut self) {
        remove_sockets(&self.0);
    }
}

/// The run's sockets, Firecracker's (vsock and API) and the relays', once
/// the VM is gone: a run directory keeps no socket.
pub(crate) fn remove_sockets(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name == VSOCK
            || name.starts_with(&format!("{VSOCK}_"))
            || name == microvm::control::SOCKET)
            && entry.file_type().is_ok_and(|kind| {
                use std::os::unix::fs::FileTypeExt as _;
                kind.is_socket()
            })
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A listener on the Unix socket at `path`, also when the path is too
/// long for a socket address ([`microvm::socket::Short`]).
fn bind_unix(path: &Path) -> std::io::Result<std::os::unix::net::UnixListener> {
    let short = microvm::socket::Short::of(path)?;
    std::os::unix::net::UnixListener::bind(short.path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_api_and_vsock_sockets_go_and_a_file_of_that_name_stays() {
        let dir = tempfile::tempdir().unwrap();
        let api = dir.path().join(microvm::control::SOCKET);
        let vsock = dir.path().join(format!("{VSOCK}_1024"));
        let _a = std::os::unix::net::UnixListener::bind(&api).unwrap();
        let _v = std::os::unix::net::UnixListener::bind(&vsock).unwrap();
        std::fs::write(dir.path().join("other.sock"), "").unwrap();
        remove_sockets(dir.path());
        assert!(!api.exists() && !vsock.exists());
        assert!(dir.path().join("other.sock").exists());
    }
}
