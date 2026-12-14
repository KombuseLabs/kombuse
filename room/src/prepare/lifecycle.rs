//! Detached ownership and generation-bound transports for prepared environments.
use crate::prepare::{Arg, Commands, Prepared, Session, session};
use anyhow::{Context, Result, ensure};
use microvm::backend::Backend;
use microvm::workspace::{Phase, Receipt, Request, Snapshot};
use std::{
    fs,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    time::Duration,
};

/// Read the frozen preparation; never re-resolve mutable environment definitions.
pub fn load(directory: &Path) -> Result<Prepared> {
    let p: Prepared = serde_json::from_slice(&fs::read(directory.join("prepared.json"))?)?;
    ensure!(
        room::definition::wire::is_format(&p.format, "prepared"),
        "unsupported preparation format"
    );
    p.creation.profile.validate()?;
    Ok(p)
}
/// The generic workspace registry belonging to one prepared environment.
pub fn workspace(directory: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(directory)?.join("workspace"))
}
/// Inspect the workspace without reconciliation or other mutations.
pub fn status(directory: &Path) -> Result<Snapshot> {
    microvm::workspace::inspect(&workspace(directory)?)
}
/// A new local request identifier. Explicit caller IDs remain available for replay.
pub fn request_id(action: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{action}-{}-{nanos}", std::process::id())
}
/// Import once on first start; subsequent starts use only the checked-in head.
pub async fn initialize(directory: &Path) -> Result<()> {
    if workspace(directory)?.join("workspace.json").exists() {
        return Ok(());
    }
    let prepared = load(directory)?;
    let backend = prepared
        .config
        .runtime
        .setup
        .backend(prepared.config.runtime.backend)
        .await?;
    initialize_on(&backend, directory, prepared).await
}
/// [`initialize`] on `backend`, the one the prepared runtime names.
pub(crate) async fn initialize_on<B: Backend + Sync>(
    backend: &B,
    directory: &Path,
    prepared: Prepared,
) -> Result<()> {
    let receipt = microvm::workspace::create(
        backend,
        &workspace(directory)?,
        prepared.creation,
        &Request {
            id: "create".into(),
            expected_revision: 0,
        },
        std::future::pending(),
    )
    .await?;
    succeeded(&receipt)
}
/// Refuse failed receipts while preserving their durable diagnostic record.
pub fn succeeded(receipt: &Receipt) -> Result<()> {
    ensure!(
        receipt.error.is_none(),
        "{} failed: {} (request {}, revision {})",
        receipt.action,
        receipt.error.as_deref().unwrap_or_default(),
        receipt.request.id,
        receipt.revision
    );
    Ok(())
}
/// Run the private owner in the foreground; the CLI installs signal
/// cancellation. The session [`start`] handed for this request, if any,
/// joins this generation only ([`session`]).
pub async fn own(
    directory: &Path,
    request: &Request,
    cancel: impl std::future::Future<Output = ()> + Send,
) -> Result<Receipt> {
    let directory = std::path::absolute(directory)?;
    // The runtime the copy's workspace froze, not today's configuration.
    let state = microvm::workspace::inspect(&workspace(&directory)?)?;
    let runtime = state.profile.runtime.context("workspace runtime missing")?;
    let backend = runtime.setup.backend(runtime.backend).await?;
    own_on(&backend, &directory, request, cancel).await
}
/// [`own`] on `backend`, the one the workspace's runtime names.
pub(crate) async fn own_on<B: Backend + Sync>(
    backend: &B,
    directory: &Path,
    request: &Request,
    cancel: impl std::future::Future<Output = ()> + Send,
) -> Result<Receipt> {
    let dir = workspace(directory)?;
    let inputs = session::take(directory, &request.id)?;
    let receipt = microvm::workspace::own_session(backend, &dir, request, &inputs, cancel).await;
    session::clear_for(directory, &request.id);
    receipt
}
fn replay(directory: &Path, request: &Request) -> Result<Option<Receipt>> {
    let s = status(directory)?;
    if let Some(r) = s.receipts.get(&request.id) {
        ensure!(
            r.action == "start" && r.request == *request,
            "request id reused with different input"
        );
        return Ok(Some(r.clone()));
    }
    Ok(None)
}
/// Exclusive per-directory lock serializing the check-then-spawn window in
/// [`start`]: only the caller holding it decides whether to spawn an owner,
/// while concurrent callers wait for the durable receipt.
struct StartLock(fs::File);
impl StartLock {
    /// Try to acquire the lock without blocking; returns `None` when another
    /// `start` already holds it.
    fn take(directory: &Path) -> Result<Option<StartLock>> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(directory.join(".start.lock"))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(error).context("start lock");
        }
        Ok(Some(StartLock(file)))
    }

    /// Whether the lock is currently free.
    fn free(directory: &Path) -> Result<bool> {
        Ok(Self::take(directory)?.is_some())
    }
}
impl Drop for StartLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}
/// Start one detached owner and wait for its durable readiness/failure
/// receipt; `session` is what this session adds ([`session`]).
pub async fn start(
    directory: &Path,
    request: &Request,
    commands: &impl Commands,
    session: &Session,
) -> Result<Receipt> {
    use std::os::unix::{fs::OpenOptionsExt, process::CommandExt};
    use std::process::{Command, Stdio};
    let directory = std::path::absolute(directory)?;
    if let Some(r) = replay(&directory, request)? {
        return Ok(r);
    }
    // Hold an exclusive lock across check-and-spawn so a concurrent caller
    // waits for this start's durable receipt instead of spawning a second owner.
    let lock = StartLock::take(&directory)?;
    let s = status(&directory)?;
    let pending = s.pending.get(&request.id);
    if let Some(p) = pending {
        ensure!(
            p.action == "start" && p.request == *request,
            "pending request reused"
        );
    } else {
        ensure!(
            s.revision == request.expected_revision && s.phase == Phase::Stopped,
            "workspace revision/phase changed"
        );
    }
    let mut child = if pending.is_none() && lock.is_some() {
        if session.is_empty() {
            session::clear_for(&directory, &request.id);
        } else {
            session::hand(&directory, &request.id, session)?;
        }
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(workspace(&directory)?.join("owner.log"))?;
        let mut command = Command::new(commands.program());
        command.current_dir(&directory);
        for arg in commands.prefix(&directory, "own") {
            match arg {
                Arg::Path(path) => command.arg(path),
                Arg::Word(word) => command.arg(word),
            };
        }
        command
            .arg(&directory)
            .arg("--request-id")
            .arg(&request.id)
            .arg("--revision")
            .arg(request.expected_revision.to_string())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        Some(command.spawn()?)
    } else {
        None
    };
    let deadline = tokio::time::Instant::now()
        + Duration::from_millis(s.profile.readiness.timeout_ms + 60_000);
    loop {
        if let Some(r) = replay(&directory, request)? {
            return Ok(r);
        }
        if let Some(child) = &mut child
            && let Some(exit) = child.try_wait()?
        {
            if let Some(r) = replay(&directory, request)? {
                return Ok(r);
            }
            anyhow::bail!("owner exited ({exit}); inspect workspace/owner.log and reconcile");
        }
        if lock.is_none() && StartLock::free(&directory)? && replay(&directory, request)?.is_none()
        {
            anyhow::bail!(
                "a concurrent start for this request ended without a receipt; inspect/reconcile"
            );
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "start outcome unknown; inspect/replay or reconcile"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// Stop and wait until edited state has been durably checked in.
pub async fn stop(directory: &Path, request: &Request) -> Result<Receipt> {
    microvm::workspace::stop(&workspace(directory)?, request).await
}
/// Recover an abandoned owner while retaining the last checked-in state.
pub fn reconcile(directory: &Path, request: &Request) -> Result<Receipt> {
    microvm::workspace::reconcile(&workspace(directory)?, request)
}
/// Export the stopped workspace using the shared saved-project exclusion policy.
pub async fn capture(directory: &Path, request: &Request) -> Result<Receipt> {
    let s = status(directory)?;
    let runtime = s.profile.runtime.context("missing runtime")?;
    let backend = runtime.setup.backend(runtime.backend).await?;
    capture_on(&backend, directory, request).await
}
/// [`capture`] on `backend`, the one the workspace's runtime names.
pub(crate) async fn capture_on<B: Backend + Sync>(
    backend: &B,
    directory: &Path,
    request: &Request,
) -> Result<Receipt> {
    microvm::workspace::capture(backend, &workspace(directory)?, request).await
}
/// Relay one generation's guest endpoint to stdin/stdout for SSH ProxyCommand.
/// No host TCP listener or host-network grant is created.
pub async fn connect(directory: &Path, generation: u64, port: Option<u16>) -> Result<()> {
    let s = status(directory)?;
    ensure!(
        s.phase == Phase::Ready && s.generation == generation,
        "workspace generation is not ready"
    );
    let endpoint = if let Some(port) = port {
        ensure!(
            s.profile.incoming_ports.contains(&port),
            "port is not declared by this environment"
        );
        microvm::workspace::service_endpoint(&workspace(directory)?, generation, port)
    } else {
        microvm::workspace::endpoint(&workspace(directory)?, generation)
    };
    // A workspace's directory is usually too deep for a socket address.
    let short = microvm::socket::Short::of(&endpoint)?;
    let socket = std::os::unix::net::UnixStream::connect(short.path())?;
    drop(short);
    socket.set_nonblocking(true)?;
    // A single bounded relay owns all three descriptors. Tokio's stdio readers
    // use uncancellable blocking reads: awaiting one after guest EOF can keep
    // this ProxyCommand alive and prevent SSH from seeing stdout close.
    tokio::task::spawn_blocking(move || relay(socket, libc::STDIN_FILENO, libc::STDOUT_FILENO))
        .await??;
    Ok(())
}

fn relay(
    mut socket: std::os::unix::net::UnixStream,
    input: std::os::fd::RawFd,
    output: std::os::fd::RawFd,
) -> std::io::Result<()> {
    use std::{
        collections::VecDeque,
        io::{Read, Write},
        os::fd::AsRawFd,
    };
    const LIMIT: usize = 64 * 1024;
    let mut upstream = VecDeque::<u8>::new();
    let mut downstream = VecDeque::<u8>::new();
    let mut input_eof = false;
    let mut remote_eof = false;
    let mut write_closed = false;
    let mut buffer = [0u8; 4096];
    loop {
        if remote_eof && downstream.is_empty() {
            return Ok(());
        }
        if input_eof && upstream.is_empty() && !write_closed {
            socket.shutdown(std::net::Shutdown::Write)?;
            write_closed = true;
        }
        let mut descriptors = [
            libc::pollfd {
                fd: socket.as_raw_fd(),
                events: (if !remote_eof && downstream.len() < LIMIT {
                    libc::POLLIN
                } else {
                    0
                }) | (if !remote_eof && !upstream.is_empty() {
                    libc::POLLOUT
                } else {
                    0
                }),
                revents: 0,
            },
            libc::pollfd {
                fd: if !remote_eof && !input_eof && upstream.len() < LIMIT {
                    input
                } else {
                    -1
                },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if downstream.is_empty() { -1 } else { output },
                events: libc::POLLOUT,
                revents: 0,
            },
        ];
        // poll reports HUP even with an empty event mask. Ignore a drained
        // remote while stdout is backpressured instead of spinning on HUP.
        if descriptors[0].events == 0 {
            descriptors[0].fd = -1;
        }
        if unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, -1) } < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if descriptors.iter().any(|p| p.revents & libc::POLLNVAL != 0) {
            return Err(std::io::Error::other("invalid relay descriptor"));
        }
        if descriptors[2].revents & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP) != 0 {
            let bytes = downstream.as_slices().0;
            let count =
                unsafe { libc::write(output, bytes.as_ptr().cast(), bytes.len().min(4096)) };
            if count < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if count == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
            }
            downstream.drain(..count as usize);
        }
        if !remote_eof
            && descriptors[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            && downstream.len() < LIMIT
        {
            let limit = buffer.len().min(LIMIT - downstream.len());
            match socket.read(&mut buffer[..limit]) {
                Ok(0) => remote_eof = true,
                Ok(n) => downstream.extend(&buffer[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        if !remote_eof && descriptors[0].revents & libc::POLLOUT != 0 && !upstream.is_empty() {
            match socket.write(upstream.as_slices().0) {
                Ok(0) => return Err(std::io::Error::from(std::io::ErrorKind::WriteZero)),
                Ok(n) => {
                    upstream.drain(..n);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        if !remote_eof
            && descriptors[1].fd >= 0
            && descriptors[1].revents & (libc::POLLIN | libc::POLLHUP) != 0
        {
            let limit = buffer.len().min(LIMIT - upstream.len());
            let count = unsafe { libc::read(input, buffer.as_mut_ptr().cast(), limit) };
            if count < 0 {
                let error = std::io::Error::last_os_error();
                if !matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) {
                    return Err(error);
                }
            } else if count == 0 {
                input_eof = true;
            } else {
                upstream.extend(&buffer[..count as usize]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::{fd::AsRawFd, unix::net::UnixStream},
    };
    #[test]
    fn guest_eof_ends_relay_even_when_standard_input_stays_open() {
        let (socket, mut guest) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let (input, _writer) = UnixStream::pair().unwrap();
        let (output, mut reader) = UnixStream::pair().unwrap();
        let (done, receive) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            done.send(relay(socket, input.as_raw_fd(), output.as_raw_fd()))
                .unwrap();
        });
        guest.write_all(b"last response").unwrap();
        guest.shutdown(std::net::Shutdown::Write).unwrap();
        receive
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"last response");
        thread.join().unwrap();
    }
    #[test]
    fn input_half_close_keeps_reading_a_response_larger_than_the_queue() {
        let (socket, mut guest) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let (input, mut writer) = UnixStream::pair().unwrap();
        let (output, mut reader) = UnixStream::pair().unwrap();
        let bytes = vec![42u8; 1024 * 1024];
        let expected = bytes.clone();
        let relay = std::thread::spawn(move || {
            relay(socket, input.as_raw_fd(), output.as_raw_fd()).unwrap()
        });
        let write = std::thread::spawn(move || {
            writer.write_all(&bytes).unwrap();
            writer.shutdown(std::net::Shutdown::Write).unwrap();
        });
        let echo = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            guest.read_to_end(&mut bytes).unwrap();
            guest.write_all(&bytes).unwrap();
        });
        reader
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        assert_eq!(received, expected);
        write.join().unwrap();
        echo.join().unwrap();
        relay.join().unwrap();
    }
}
