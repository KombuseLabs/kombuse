//! The commands that need no box, and so build on macOS as well as on
//! Linux: `fence proxy`, the proxy alone on a Unix socket for a caller that
//! brings its own box (microvm's egress), and `fence propose`, a policy
//! from ledgers. Everything that builds or enters a box (`run`, `enter`,
//! `doctor`, Landlock, the syscall filter, the mounts) is Linux only.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ledger::Sink;
use crate::policy::Policy;

/// `fence propose LEDGER...`.
pub fn propose(ledgers: &[PathBuf]) -> i32 {
    let home = match std::env::var_os("HOME") {
        Some(h) if Path::new(&h).is_absolute() => match Path::new(&h).canonicalize() {
            Ok(h) => h,
            Err(e) => {
                eprintln!("fence: HOME {}: {e}", Path::new(&h).display());
                return 1;
            }
        },
        _ => {
            eprintln!("fence: HOME is not set to an absolute path");
            return 1;
        }
    };
    let (mut hosts, mut paths) = (BTreeMap::new(), BTreeMap::new());
    for l in ledgers {
        match std::fs::read_to_string(l) {
            Ok(text) => crate::learn::from_ledger(&text, &mut hosts, &mut paths),
            Err(e) => {
                eprintln!("fence: {}: {e}", l.display());
                return 1;
            }
        }
    }
    let paths: Vec<(PathBuf, u64)> = paths.into_iter().collect();
    print!(
        "{}",
        crate::learn::proposal(
            &hosts,
            &paths,
            std::slice::from_ref(&home),
            &home,
            ledgers.len()
        )
    );
    0
}

/// What `fence proxy` takes.
pub struct ProxyOptions {
    /// `unix:<path>`: where it listens, relative to the working directory.
    pub listen: String,
    /// Policy files; only their `net.allow` is used.
    pub policies: Vec<PathBuf>,
    /// `HOST:PORT` rules on top of the policies'.
    pub net: Vec<String>,
    /// Where ledger lines go.
    pub ledger: Option<PathBuf>,
    /// Let every host through and record those outside the rules.
    pub learn: bool,
}

/// `fence proxy`: the proxy alone, on a Unix socket, for a caller that
/// brings its own box. It writes one line on stdout, `listening
/// unix:<path>`, once the socket listens, and nothing else there. It ends
/// with 0 when its standard input closes or on SIGTERM or SIGINT, after
/// removing its socket; open tunnels end with it. 2: a command line or
/// policy it refuses; 1: it cannot open the ledger or bind, before the
/// ready line.
pub fn proxy(o: &ProxyOptions) -> i32 {
    let mut texts = Vec::new();
    for path in &o.policies {
        match Policy::load(path) {
            Ok(policy) => texts.extend(policy.net.allow),
            Err(e) => {
                eprintln!("fence: {e}");
                return 2;
            }
        }
    }
    texts.extend(o.net.iter().cloned());
    let mut rules = Vec::new();
    for text in &texts {
        match text.parse::<crate::net::HostRule>() {
            Ok(rule) => rules.push(rule),
            Err(e) => {
                eprintln!("fence: {e}");
                return 2;
            }
        }
    }
    let Some(path) = o.listen.strip_prefix("unix:").filter(|p| !p.is_empty()) else {
        eprintln!("fence: --listen takes unix:<path>, not {}", o.listen);
        return 2;
    };
    let path = PathBuf::from(path);

    // SIGTERM and SIGINT wait for `sigwait` below: blocked here, before any
    // thread starts, so every thread inherits the mask.
    // SAFETY: plain calls on a signal set owned here.
    let signals = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };

    let sink = match Sink::open(o.ledger.as_deref()) {
        Ok(sink) => Arc::new(sink),
        Err(e) => {
            eprintln!(
                "fence: cannot open the ledger {}: {e}",
                o.ledger.as_deref().unwrap_or(Path::new("")).display()
            );
            return 1;
        }
    };
    if std::fs::symlink_metadata(&path).is_ok() {
        eprintln!(
            "fence: {} exists; fence proxy never takes over a file",
            path.display()
        );
        return 1;
    }
    // Keep the Unix socket private (0600) from the moment `bind` creates it;
    // no worker thread has spawned yet so temporarily tightening umask is race-free.
    // SAFETY: plain umask calls; previous mask is restored immediately.
    let old_umask = unsafe { libc::umask(0o177) };
    let bound = std::os::unix::net::UnixListener::bind(&path);
    // SAFETY: restore process umask.
    unsafe { libc::umask(old_umask) };
    let listener = match bound {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("fence: cannot listen on {}: {e}", path.display());
            return 1;
        }
    };
    // Restrict via the open listener descriptor rather than by path, and fail closed.
    // SAFETY: fchmod on an owned socket descriptor.
    if unsafe { libc::fchmod(listener.as_raw_fd(), 0o600) } != 0 {
        let e = std::io::Error::last_os_error();
        eprintln!("fence: cannot restrict {}: {e}", path.display());
        let _ = std::fs::remove_file(&path);
        return 1;
    }
    {
        let rules = Arc::new(rules);
        let learn = o.learn;
        std::thread::spawn(move || crate::proxy::serve_unix(listener, rules, learn, sink));
    }
    std::thread::spawn(|| {
        let mut sink = [0u8; 4096];
        let mut stdin = std::io::stdin();
        while matches!(stdin.read(&mut sink), Ok(n) if n > 0) {}
        // SAFETY: a plain system call to this process.
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    });
    let mut out = std::io::stdout();
    let _ = writeln!(out, "listening {}", o.listen);
    let _ = out.flush();

    let mut signal = 0;
    // SAFETY: the set was made above and is blocked in every thread.
    unsafe { libc::sigwait(&signals, &mut signal) };
    let _ = std::fs::remove_file(&path);
    0
}
