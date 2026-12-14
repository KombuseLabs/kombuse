//! The stage inside the box (`fence __enter`), between bubblewrap and the
//! command.
//!
//! bubblewrap has built the file system and the namespaces; this stage adds
//! what runs best from inside, then executes the command in its own place:
//!
//! 1. reads its [`Spec`] from the control socket fence left open for it;
//! 2. opens the proxy's listening socket on `127.0.0.1` of the box's
//!    network namespace, and one per `net.loopback` port;
//! 3. restricts itself with Landlock ([`crate::landlock`]) and the syscall
//!    filter ([`crate::seccomp`]), which the command inherits;
//! 4. hands the sockets and a [`Ready`] report to fence, waits for fence's
//!    go (fence first writes its start record, so nothing of the command
//!    comes before it), closes the control socket and executes the command
//!    with the proxy's variables set.
//!
//! In learn mode it touches the path [`crate::learn::MARK`] right before
//! that, so the trace shows where the command's own accesses begin.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// What fence tells the stage.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Spec {
    /// Writable for Landlock.
    pub writable: Vec<PathBuf>,
    pub syscalls_allow: Vec<String>,
    pub loopback: Vec<u16>,
    /// The command, as fence found it outside the box.
    pub program: PathBuf,
    pub learn: bool,
}

/// What the stage tells fence.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Ready {
    pub port: u16,
    pub landlock: String,
    pub landlock_abi: u32,
    pub seccomp: bool,
    pub error: Option<String>,
}

fn read_line(s: &mut UnixStream) -> std::io::Result<String> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    loop {
        if s.read(&mut b)? == 0 || b[0] == b'\n' {
            break;
        }
        out.push(b[0]);
    }
    String::from_utf8(out).map_err(std::io::Error::other)
}

fn fail(ctl: &mut UnixStream, why: String) -> i32 {
    let report = Ready {
        error: Some(why.clone()),
        ..Ready::default()
    };
    let mut line = serde_json::to_string(&report).unwrap_or_default();
    line.push('\n');
    let _ = ctl.write_all(line.as_bytes());
    eprintln!("fence: {why}");
    126
}

/// Runs the stage; returns only when the command could not be started.
pub fn enter(ctl_fd: RawFd, cmd: &[OsString]) -> i32 {
    // SAFETY: fence passes the control socket's fd number, which this
    // process inherited and nothing else here owns.
    let mut ctl = unsafe { UnixStream::from_raw_fd(ctl_fd) };
    // SAFETY: fcntl on an fd this process owns.
    unsafe {
        libc::fcntl(ctl_fd, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    let spec: Spec = match read_line(&mut ctl)
        .map_err(|e| e.to_string())
        .and_then(|l| serde_json::from_str(&l).map_err(|e| e.to_string()))
    {
        Ok(s) => s,
        Err(e) => return fail(&mut ctl, format!("no instructions from fence: {e}")),
    };
    if cmd.is_empty() {
        return fail(&mut ctl, "no command".into());
    }

    let proxy = match TcpListener::bind("127.0.0.1:0") {
        Ok(l) => l,
        Err(e) => return fail(&mut ctl, format!("the proxy's socket: {e}")),
    };
    let port = proxy.local_addr().map(|a| a.port()).unwrap_or(0);
    let mut listeners = vec![proxy];
    for p in &spec.loopback {
        match TcpListener::bind(("127.0.0.1", *p)) {
            Ok(l) => listeners.push(l),
            Err(e) => return fail(&mut ctl, format!("loopback port {p}: {e}")),
        }
    }

    let landlock = match crate::landlock::restrict(&spec.writable) {
        Ok(s) => s,
        Err(e) => return fail(&mut ctl, e),
    };
    if let Err(e) = crate::seccomp::install(&spec.syscalls_allow) {
        return fail(&mut ctl, format!("the syscall filter: {e}"));
    }

    let report = Ready {
        port,
        landlock: landlock.enforced.into(),
        landlock_abi: landlock.abi,
        seccomp: true,
        error: None,
    };
    let mut line = serde_json::to_string(&report).unwrap_or_default();
    line.push('\n');
    let fds: Vec<RawFd> = listeners.iter().map(|l| l.as_raw_fd()).collect();
    if let Err(e) = crate::fdpass::send(ctl.as_raw_fd(), line.as_bytes(), &fds) {
        eprintln!("fence: handing the sockets out: {e}");
        return 126;
    }
    drop(listeners);
    let mut go = [0u8; 1];
    if !matches!(ctl.read(&mut go), Ok(1)) || go[0] != b'g' {
        eprintln!("fence: fence did not give the go");
        return 126;
    }
    drop(ctl);

    if spec.learn {
        let mark = std::ffi::CString::new(crate::learn::MARK).expect("no nul");
        // SAFETY: access with a valid C string; the result is irrelevant.
        unsafe {
            libc::access(mark.as_ptr(), libc::F_OK);
        }
    }
    let mut command = std::process::Command::new(&spec.program);
    command.arg0(&cmd[0]).args(&cmd[1..]);
    for (k, v) in crate::env::proxy_vars(port) {
        command.env(k, v);
    }
    let err = command.exec();
    eprintln!("fence: cannot run {}: {err}", spec.program.display());
    if err.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}
