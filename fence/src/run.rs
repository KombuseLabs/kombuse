//! `fence run`: from a policy to a running box.
//!
//! 1. The policy: [`crate::policy::BASE`], km's part and `fence.d/` with
//!    `--km`, the `--policy` files, then `--read`, `--hide`, `--net` and
//!    `--loopback` (and the `X-Fence-*` headers with `--km`).
//! 2. The run's directory (`--box`, km's, or
//!    `$XDG_STATE_HOME/fence/<time>-<pid>`): mode 0700, with `policy.toml`,
//!    the merged policy as it applied. Writable paths below it are created.
//! 3. bubblewrap's arguments ([`crate::mounts`]) and the environment
//!    ([`crate::env`]); `--dry-run` prints both and stops.
//! 4. bubblewrap starts fence's stage inside the box ([`crate::enter`])
//!    with a control socket; the stage hands out the proxy's socket and
//!    reports Landlock and the syscall filter; fence starts the proxy,
//!    writes the start record and gives the go.
//! 5. fence waits, passing SIGINT, SIGTERM, SIGHUP and SIGQUIT on to the
//!    box, then writes the end record and exits with the command's status
//!    (128 + the signal when it was killed).
//!
//! fence exits 126 without starting anything when the box cannot be built
//! as the policy says: a policy that does not parse or check, no bubblewrap,
//! a box bubblewrap refuses. It never runs a command unboxed.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use serde_json::{Map, Value, json};

use crate::enter::{Ready, Spec};
use crate::km::Km;
use crate::ledger::Sink;
use crate::policy::{Policy, Resolved, Vars, display};

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub policies: Vec<PathBuf>,
    pub read: Vec<String>,
    pub hide: Vec<String>,
    pub net: Vec<String>,
    pub loopback: Vec<u16>,
    pub km: bool,
    pub box_dir: Option<PathBuf>,
    pub ledger: Option<PathBuf>,
    pub learn: bool,
    pub dry_run: bool,
    pub verbose: bool,
    pub cmd: Vec<OsString>,
}

/// Everything decided before the box starts.
pub struct Plan {
    pub policy: Policy,
    pub resolved: Resolved,
    pub vars: Vars,
    pub km: Option<Km>,
    pub bwrap: PathBuf,
    pub bwrap_args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub program: PathBuf,
    pub fence: PathBuf,
    pub sockets: Vec<PathBuf>,
    pub ledger: PathBuf,
    pub skipped: Vec<PathBuf>,
}

fn state_dir(home: &Path) -> PathBuf {
    match std::env::var_os("XDG_STATE_HOME") {
        Some(d) if Path::new(&d).is_absolute() => PathBuf::from(d),
        _ => home.join(".local/state"),
    }
}

fn canonical(what: &str, p: &Path) -> Result<PathBuf, String> {
    p.canonicalize()
        .map_err(|e| format!("{what} {}: {e}", p.display()))
}

pub fn plan(o: &Options) -> Result<Plan, String> {
    if o.cmd.is_empty() {
        return Err("no command".into());
    }
    let home = std::env::var_os("HOME")
        .filter(|h| Path::new(h).is_absolute())
        .ok_or("HOME is not set to an absolute path")?;
    let home = canonical("HOME", Path::new(&home))?;
    let cwd = std::env::current_dir().map_err(|e| format!("the working directory: {e}"))?;
    let cwd = canonical("the working directory", &cwd)?;
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let km = if o.km {
        Some(Km::from_env(&home)?)
    } else {
        None
    };

    let box_dir = match (&o.box_dir, &km) {
        (Some(d), _) => std::path::absolute(d).map_err(|e| format!("--box: {e}"))?,
        (None, Some(k)) => k.box_dir(),
        (None, None) => {
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            state_dir(&home)
                .join("fence")
                .join(format!("{}-{}", t.as_millis(), std::process::id()))
        }
    };
    // Normalize box_dir identically to $BOX variable expansion so `--box ../dir`
    // matches `$BOX/...` writable paths.
    let box_dir = crate::policy::normalize(&box_dir);

    let mut policy = Policy::base();
    if let Some(k) = &km {
        policy.merge(k.policy());
    }
    let mut dropins = Vec::new();
    if let Some(k) = &km {
        dropins = k.dropins()?;
    }
    for (_, p) in dropins {
        policy.merge(p);
    }
    for path in &o.policies {
        policy.merge(Policy::load(path)?);
    }
    let mut extra = Policy::default();
    extra.files.read = o.read.clone();
    extra.files.hide = o.hide.clone();
    extra.net.allow = o.net.clone();
    extra.net.loopback = o.loopback.clone();
    policy.merge(extra);
    if km.is_some() {
        policy.merge(Km::headers()?);
    }

    let vars = Vars {
        home: home.clone(),
        cwd: cwd.clone(),
        box_dir: box_dir.clone(),
        uid,
        km_home: km.as_ref().map(|k| k.home.clone()),
    };
    let mut resolved = policy.resolve(&vars)?;

    let mut skipped = Vec::new();
    if !o.dry_run {
        create_private(&box_dir)?;
    }
    let mut write = Vec::new();
    for w in &resolved.write {
        if w.starts_with(&box_dir) && !o.dry_run {
            std::fs::create_dir_all(w).map_err(|e| format!("{}: {e}", w.display()))?;
        }
        if w.exists() || (o.dry_run && w.starts_with(&box_dir)) {
            write.push(w.clone());
        } else {
            skipped.push(w.clone());
        }
    }
    resolved.write = write;

    let path_var = std::env::var_os("PATH");
    let bwrap = crate::mounts::which("bwrap".as_ref(), path_var.as_deref())
        .ok_or("bwrap (bubblewrap) is not installed, and fence runs nothing unboxed")?;
    let program = crate::mounts::which(&o.cmd[0], path_var.as_deref())
        .ok_or_else(|| format!("{}: command not found", o.cmd[0].to_string_lossy()))?;
    let fence = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("fence's own path: {e}"))?;

    let mut programs = crate::mounts::programs(&o.cmd, path_var.as_deref());
    programs.push(fence.clone());
    let sockets = crate::mounts::find_sockets(&resolved.hide_sockets, &resolved.roots());
    let bwrap_args = crate::mounts::bwrap_args(&resolved, &cwd, &programs, &sockets);
    let env = crate::env::filter(std::env::vars_os(), &resolved.env);
    let ledger = match (&o.ledger, &km) {
        (Some(l), _) => std::path::absolute(l).map_err(|e| format!("--ledger: {e}"))?,
        (None, Some(k)) => k.sidecar(),
        (None, None) => box_dir.join("ledger.jsonl"),
    };

    Ok(Plan {
        policy,
        resolved,
        vars,
        km,
        bwrap,
        bwrap_args,
        env,
        program,
        fence,
        sockets,
        ledger,
        skipped,
    })
}

fn create_private(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("the run's directory {}: {e}", dir.display()))?;
    if std::fs::symlink_metadata(dir)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(format!(
            "the run's directory {} is a symlink; fence will not write through it",
            dir.display()
        ));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("the run's directory {}: {e}", dir.display()))
}

/// Writes `bytes` to a fence-owned file without following a symlink and with
/// private mode `0600`.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(bytes)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn quote(s: &OsString) -> String {
    let t = s.to_string_lossy();
    if !t.is_empty()
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=@+,".contains(&b))
    {
        t.into_owned()
    } else {
        format!("'{}'", t.replace('\'', "'\\''"))
    }
}

/// What `--dry-run` prints.
pub fn describe(p: &Plan, o: &Options) -> String {
    let mut s = String::new();
    s.push_str("# The policy, merged\n");
    s.push_str(&p.policy.to_toml());
    s.push_str("\n# The environment the command gets (names)\n");
    let names: Vec<String> = p
        .env
        .iter()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    s.push_str(&format!("# {}\n", names.join(" ")));
    if !p.skipped.is_empty() {
        s.push_str("\n# Writable paths that do not exist, passed over\n");
        for w in &p.skipped {
            s.push_str(&format!("# {}\n", w.display()));
        }
    }
    s.push_str(&format!("\n# {} sockets hidden\n", p.sockets.len()));
    s.push_str("\n# bubblewrap\n");
    s.push_str(&quote(&p.bwrap.clone().into_os_string()));
    for a in &p.bwrap_args {
        s.push_str(" \\\n  ");
        s.push_str(&quote(a));
    }
    s.push_str(" \\\n  -- ");
    s.push_str(&quote(&p.fence.clone().into_os_string()));
    s.push_str(" __enter --ctl FD --");
    for a in &o.cmd {
        s.push(' ');
        s.push_str(&quote(a));
    }
    s.push('\n');
    s
}

static CHILD: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward(sig: libc::c_int) {
    let pid = CHILD.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe {
            libc::kill(pid, sig);
        }
    }
}

fn install_forwarding() {
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
        // SAFETY: installs a handler that only calls kill.
        unsafe {
            libc::signal(sig, forward as *const () as libc::sighandler_t);
        }
    }
}

/// Reads the stage's report and the sockets it hands out.
fn receive(ctl: &mut UnixStream) -> std::io::Result<Option<(Ready, Vec<TcpListener>)>> {
    let mut buf = vec![0u8; 4096];
    let (n, fds) = crate::fdpass::recv(ctl.as_raw_fd(), &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    let mut line = buf[..n].to_vec();
    while !line.ends_with(b"\n") {
        let mut b = [0u8; 1];
        if ctl.read(&mut b)? == 0 {
            break;
        }
        line.push(b[0]);
    }
    let ready: Ready = serde_json::from_slice(&line).map_err(std::io::Error::other)?;
    // SAFETY: the fds were just received and are owned here.
    let listeners = fds
        .into_iter()
        .map(|fd| unsafe { TcpListener::from_raw_fd(fd) })
        .collect();
    Ok(Some((ready, listeners)))
}

fn event(kind: &str, text: String, fields: Map<String, Value>) -> String {
    let mut m = Map::new();
    m.insert("type".into(), json!(kind));
    m.insert("text".into(), json!(text));
    m.extend(fields);
    Value::Object(m).to_string()
}

fn emit_stdout(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn net_summary(r: &Resolved) -> String {
    let mut parts: Vec<String> = r.net.iter().map(|h| h.to_string()).collect();
    parts.extend(r.loopback.iter().map(|p| format!("loopback {p}")));
    if parts.is_empty() {
        "no network".into()
    } else {
        format!("network only to {}", parts.join(", "))
    }
}

/// Runs the command in the box; returns fence's exit status.
pub fn run(o: &Options) -> i32 {
    let p = match plan(o) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("fence: {e}");
            return 126;
        }
    };
    if o.dry_run {
        print!("{}", describe(&p, o));
        return 0;
    }
    match start(&p, o) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("fence: {e}");
            126
        }
    }
}

fn start(p: &Plan, o: &Options) -> Result<i32, String> {
    let box_dir = &p.vars.box_dir;
    let header = format!(
        "# The policy this run applied, merged.\n# HOME={} CWD={} BOX={}\n",
        p.vars.home.display(),
        p.vars.cwd.display(),
        box_dir.display()
    );
    let policy_text = header + &p.policy.to_toml();
    write_private(&box_dir.join("policy.toml"), policy_text.as_bytes())?;
    for w in &p.skipped {
        eprintln!(
            "fence: the writable path {} does not exist; passed over",
            w.display()
        );
    }
    let sink = Arc::new(
        Sink::open(Some(&p.ledger)).map_err(|e| format!("ledger {}: {e}", p.ledger.display()))?,
    );

    let mut writable: Vec<PathBuf> = p.resolved.write.clone();
    writable.extend(p.resolved.scratch.iter().filter(|s| s.is_dir()).cloned());
    writable.extend(["/tmp", "/dev", "/proc"].map(PathBuf::from));
    let spec = Spec {
        writable,
        syscalls_allow: p.resolved.syscalls_allow.clone(),
        loopback: p.resolved.loopback.clone(),
        program: p.program.clone(),
        learn: o.learn,
    };

    let trace = box_dir.join("trace.strace");
    let (mut ctl, theirs) = UnixStream::pair().map_err(|e| format!("control socket: {e}"))?;
    let fd = theirs.as_raw_fd();
    let mut cmd = if o.learn {
        let path_var = std::env::var_os("PATH");
        let strace = crate::mounts::which("strace".as_ref(), path_var.as_deref())
            .ok_or("learn mode needs strace, which is not installed")?;
        let mut c = Command::new(strace);
        c.args(["-f", "-qq", "--seccomp-bpf", "-e", "trace=%file", "-o"])
            .arg(&trace)
            .arg("--")
            .arg(&p.bwrap);
        c
    } else {
        Command::new(&p.bwrap)
    };
    cmd.args(&p.bwrap_args)
        .arg("--")
        .arg(&p.fence)
        .arg("__enter")
        .arg("--ctl")
        .arg(fd.to_string())
        .arg("--")
        .args(&o.cmd)
        .env_clear()
        .envs(p.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    install_forwarding();
    let mut child = cmd.spawn().map_err(|e| format!("starting bwrap: {e}"))?;
    CHILD.store(child.id() as i32, Ordering::SeqCst);
    drop(theirs);

    let mut spec_line = serde_json::to_string(&spec).unwrap_or_default();
    spec_line.push('\n');
    let _ = ctl.write_all(spec_line.as_bytes());
    let received = receive(&mut ctl);
    let (ready, mut listeners) = match received {
        Ok(Some((ready, listeners))) if ready.error.is_none() && !listeners.is_empty() => {
            (ready, listeners)
        }
        other => {
            // The command never ran: 126, whatever bubblewrap exited with.
            child.wait().map_err(|e| e.to_string())?;
            let why = match other {
                Ok(Some((r, _))) => r.error.unwrap_or_else(|| "no sockets".into()),
                Ok(None) => "bubblewrap could not build the box".into(),
                Err(e) => e.to_string(),
            };
            eprintln!("fence: the box did not start: {why}");
            return Ok(126);
        }
    };

    let proxy = listeners.remove(0);
    let rules = Arc::new(p.resolved.net.clone());
    {
        let sink = sink.clone();
        let learn = o.learn;
        std::thread::spawn(move || crate::proxy::serve(proxy, rules, learn, sink));
    }
    for (listener, port) in listeners
        .into_iter()
        .zip(p.resolved.loopback.iter().copied())
    {
        let sink = sink.clone();
        std::thread::spawn(move || crate::proxy::forward(listener, port, sink));
    }

    let landlock = format!("landlock {} (ABI {})", ready.landlock, ready.landlock_abi);
    let text = format!(
        "fence: boxed; writes go to {}; {}; {}, syscall filter on{}",
        p.resolved
            .write
            .iter()
            .map(|w| display(w, &p.vars.home))
            .collect::<Vec<_>>()
            .join(", "),
        net_summary(&p.resolved),
        landlock,
        if o.learn { "; learn mode" } else { "" }
    );
    if p.km.is_some() {
        let mut f = Map::new();
        f.insert("box".into(), json!(box_dir));
        f.insert("policy".into(), json!(box_dir.join("policy.toml")));
        f.insert("ledger".into(), json!(p.ledger));
        f.insert(
            "net_allow".into(),
            json!(
                p.resolved
                    .net
                    .iter()
                    .map(|h| h.to_string())
                    .collect::<Vec<_>>()
            ),
        );
        f.insert("loopback".into(), json!(p.resolved.loopback));
        f.insert("landlock".into(), json!(ready.landlock));
        f.insert("landlock_abi".into(), json!(ready.landlock_abi));
        f.insert("seccomp".into(), json!(ready.seccomp));
        f.insert("learn".into(), json!(o.learn));
        f.insert("sockets_hidden".into(), json!(p.sockets.len()));
        emit_stdout(&event("x-fence.start", text, f));
    } else if o.verbose {
        eprintln!("{text}");
    }
    let _ = ctl.write_all(b"g");
    drop(ctl);

    let status = child.wait().map_err(|e| e.to_string())?;
    CHILD.store(0, Ordering::SeqCst);
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));

    let mut proposal_path = None;
    if o.learn {
        let text = std::fs::read_to_string(&trace).unwrap_or_default();
        let hits = crate::learn::hits(&text, &p.resolved, &p.sockets, |q| {
            q.symlink_metadata().is_ok()
        });
        let mut paths = Vec::new();
        for h in &hits {
            let mut m = Map::new();
            m.insert("path".into(), json!(h.path.to_string_lossy()));
            m.insert("op".into(), json!(h.op.as_str()));
            m.insert("count".into(), json!(h.count));
            m.insert("decision".into(), json!(h.decision));
            sink.write("file", m);
            if h.decision == "would-deny" {
                paths.push((h.path.clone(), h.count));
            }
        }
        let hosts: BTreeMap<String, u64> = sink.stats().refused.into_iter().collect();
        let proposal = crate::learn::proposal(&hosts, &paths, &p.resolved.empty, &p.vars.home, 1);
        let path = box_dir.join("proposal.toml");
        let _ = write_private(&path, proposal.as_bytes());
        eprint!("{proposal}");
        eprintln!("fence: the proposal is in {}", path.display());
        proposal_path = Some(path);
    }

    let st = sink.stats();
    let mut run_line = Map::new();
    if let Some(k) = &p.km {
        run_line.insert("session".into(), json!(k.session));
    }
    run_line.insert("learn".into(), json!(o.learn));
    run_line.insert("exit".into(), json!(code));
    run_line.insert("landlock".into(), json!(ready.landlock));
    run_line.insert("landlock_abi".into(), json!(ready.landlock_abi));
    run_line.insert("seccomp".into(), json!(ready.seccomp));
    run_line.insert("allowed".into(), json!(st.allowed));
    run_line.insert("denied".into(), json!(st.denied));
    run_line.insert("would_deny".into(), json!(st.would_deny));
    sink.write("run", run_line);

    let refused: Vec<String> = st.refused.keys().cloned().collect();
    let shown_refused: Vec<String> = refused
        .iter()
        .map(|r| r.escape_debug().to_string())
        .collect();
    let mut text = format!(
        "fence: {} connections let through",
        st.allowed + st.would_deny
    );
    if st.denied > 0 {
        text.push_str(&format!(
            ", {} refused ({})",
            st.denied,
            shown_refused.join(", ")
        ));
    }
    if p.km.is_some() {
        let mut f = Map::new();
        f.insert("allowed".into(), json!(st.allowed));
        f.insert("denied".into(), json!(st.denied));
        f.insert("would_deny".into(), json!(st.would_deny));
        f.insert("refused".into(), json!(refused));
        if let Some(pp) = proposal_path {
            f.insert("proposal".into(), json!(pp));
        }
        emit_stdout(&event("x-fence.end", text, f));
    } else if o.verbose || st.denied > 0 {
        eprintln!("{text}");
    }
    Ok(code)
}

/// `fence doctor`: what this machine gives fence.
pub fn doctor() -> i32 {
    let mut ok = true;
    let path_var = std::env::var_os("PATH");
    match crate::mounts::which("bwrap".as_ref(), path_var.as_deref()) {
        Some(b) => {
            let version = Command::new(&b)
                .arg("--version")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            println!("bwrap      {} ({version})", b.display());
            let probe = Command::new(&b)
                .args([
                    "--unshare-user",
                    "--unshare-pid",
                    "--unshare-net",
                    "--ro-bind",
                    "/",
                    "/",
                    "--",
                    "true",
                ])
                .stderr(Stdio::piped())
                .output();
            match probe {
                Ok(out) if out.status.success() => {
                    println!(
                        "namespaces a test box with its own user, PID and network namespaces starts"
                    )
                }
                Ok(out) => {
                    ok = false;
                    println!(
                        "namespaces a test box does not start: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                Err(e) => {
                    ok = false;
                    println!("namespaces cannot run bwrap: {e}");
                }
            }
        }
        None => {
            ok = false;
            println!("bwrap      not installed: fence cannot build a box");
        }
    }
    let abi = crate::landlock::kernel_abi();
    match abi {
        0 => println!("landlock   not available: bubblewrap's mounts are the only wall for files"),
        9.. => println!("landlock   ABI {abi}: files, scopes and pathname sockets"),
        6..=8 => println!(
            "landlock   ABI {abi} of 9: files and scopes; pathname sockets need ABI 9 (Linux 7.1), so box.hide_sockets hides them"
        ),
        _ => println!("landlock   ABI {abi} of 9: files only, the rest best effort"),
    }
    println!(
        "seccomp    filter for {} ({} names in syscalls.allow)",
        std::env::consts::ARCH,
        crate::seccomp::names().len()
    );
    match crate::mounts::which("strace".as_ref(), path_var.as_deref()) {
        Some(s) => println!("strace     {} (learn mode)", s.display()),
        None => println!("strace     not installed: learn mode records hosts, not files"),
    }
    if ok { 0 } else { 1 }
}

// `fence propose` and `fence proxy` need no box; they are in `commands`,
// which builds on macOS too.
pub use crate::commands::{ProxyOptions, propose, proxy};
