//! microvm's init: PID 1 of every microVM. The same program for every
//! image, so that no image has to be prepared for it. In order it:
//!
//! 1. mounts `devtmpfs`, the image (`/dev/vda`, squashfs else ext4)
//!    read-only at `/img` and the job drive (`/dev/vdb`, ext4) at `/j`;
//! 2. reads `/j/job.json` and refuses a format it does not know;
//! 3. mounts the job's layers (`/dev/vdc` on, squashfs else ext4 without
//!    replaying a journal) read-only, and lays an overlay over them and the
//!    image at `/root`, whose upper layer is on the job drive, or on a drive
//!    of its own when the job asks for one, so that what the command writes
//!    outside its tree lands there and not in memory; binds the job drive
//!    to `/root/job`; mounts `/proc`, `/sys`, `/dev` and a `/tmp` there;
//! 4. with ports, brings `lo` up and, for each, listens on
//!    `127.0.0.1:<port>` and passes every connection on to vsock, the host,
//!    the same port;
//! 5. for a user that is not root, makes the rest of the job drive root's
//!    and gives the user the tree and a home, `/job/home`, made when
//!    missing; then runs the command ([`microvm_guest::command::run`]):
//!    in a process group of its own, changed into `/root` and the job's
//!    directory, as the job's user, with the job's environment, standard
//!    input closed and its output going to `/job/out`;
//! 6. ends the command at its time limit, then kills what is left, writes
//!    `out/status.json`, unmounts everything and resets the VM.
//!
//! When a step before the command fails, it prints one line naming the step
//! and the error on the console and resets the VM. The host then finds no
//! status and reports the run as `guest-failed`.

#![allow(
    clippy::print_stderr,
    reason = "the console is where PID 1 says what went wrong"
)]

use std::ffi::{CString, OsStr};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use microvm_guest::command::{self, Layout};
use microvm_guest::{HOME_DIR, OUT_DIR, PortsOver, STATUS_FILE, TREE_DIR};

/// Where the image is mounted.
const IMAGE: &str = "/img";
/// Where the job drive is mounted.
const DRIVE: &str = "/j";
/// Where the upper drive is mounted, when the job asks for one.
const UPPER: &str = "/u";
/// The command's root: the overlay.
const ROOT: &str = "/root";

pub fn main() {
    if let Err(err) = run() {
        eprintln!("microvm-init: {err}");
    }
    shutdown();
}

/// Steps 1 to 7; an error names the step.
fn run() -> Result<(), String> {
    // Give the kernel UTS nodename a resolvable local hostname instead of `(none)`
    // so runtimes such as JVM/Log4j2 calling `InetAddress.getLocalHost()` resolve
    // cleanly via `/etc/hosts` without throwing `UnknownHostException: (none)`.
    set_hostname("localhost").map_err(|err| format!("set hostname: {err}"))?;
    mount(Some("devtmpfs"), "/dev", Some("devtmpfs"), 0, None)
        .or_else(|err| {
            if err.raw_os_error() == Some(libc::EBUSY) {
                Ok(())
            } else {
                Err(err)
            }
        })
        .map_err(|err| format!("mount /dev: {err}"))?;
    mkdir(IMAGE)?;
    mount(
        Some("/dev/vda"),
        IMAGE,
        Some("squashfs"),
        libc::MS_RDONLY,
        None,
    )
    .or_else(|_| mount(Some("/dev/vda"), IMAGE, Some("ext4"), libc::MS_RDONLY, None))
    .map_err(|err| format!("mount the image /dev/vda: {err}"))?;
    mkdir(DRIVE)?;
    mount(Some("/dev/vdb"), DRIVE, Some("ext4"), 0, None)
        .map_err(|err| format!("mount the job drive /dev/vdb: {err}"))?;

    let job = command::read_job(Path::new(DRIVE))?;
    mkdir(&format!("{DRIVE}/{OUT_DIR}"))?;

    // The lower layers, top first: the layers in reverse, then the image.
    let mut lower = Vec::new();
    for index in 0..job.layers {
        let device = microvm_guest::drive(2 + index);
        let target = format!("/layer{index}");
        mkdir(&target)?;
        mount(
            Some(&device),
            &target,
            Some("squashfs"),
            libc::MS_RDONLY,
            None,
        )
        .or_else(|_| {
            mount(
                Some(&device),
                &target,
                Some("ext4"),
                libc::MS_RDONLY,
                Some("noload"),
            )
        })
        .map_err(|err| format!("mount the layer {device}: {err}"))?;
        // A layer an earlier run kept holds its upper layer in `upper/`; a
        // file system made by hand is a layer as it is.
        let upper = format!("{target}/upper");
        lower.push(if fs::metadata(&upper).is_ok_and(|meta| meta.is_dir()) {
            upper
        } else {
            target
        });
    }
    lower.reverse();
    lower.push(IMAGE.to_owned());

    let writes = if job.upper_out {
        let device = microvm_guest::drive(2 + job.layers);
        mkdir(UPPER)?;
        mount(Some(&device), UPPER, Some("ext4"), 0, None)
            .map_err(|err| format!("mount the upper drive {device}: {err}"))?;
        UPPER
    } else {
        DRIVE
    };
    if job.kind == microvm_guest::JobKind::Merge {
        let started = std::time::Instant::now();
        let base = if lower.len() == 3 {
            lower[2].clone()
        } else {
            mkdir("/base")?;
            mount(
                Some("overlay"),
                "/base",
                Some("overlay"),
                libc::MS_RDONLY,
                Some(&format!(
                    "lowerdir={},index=off,redirect_dir=off,metacopy=off",
                    lower[2..].join(":")
                )),
            )
            .map_err(|err| format!("mount merge base: {err}"))?;
            "/base".into()
        };
        for name in [microvm_guest::STDOUT_FILE, microvm_guest::STDERR_FILE] {
            fs::File::create(Path::new(DRIVE).join(OUT_DIR).join(name))
                .map_err(|err| err.to_string())?;
        }
        microvm_guest::merge::merge(
            Path::new(&base),
            Path::new(&lower[1]),
            Path::new(&lower[0]),
            &Path::new(UPPER).join("upper"),
        )
        .map_err(|err| format!("merge state: {err}"))?;
        unmount_state()?;
        return command::write_status(
            Path::new(DRIVE),
            &microvm_guest::Status {
                format: microvm_guest::FORMAT.into(),
                ending: microvm_guest::Ending::Exited { exit_code: 0 },
                command_ms: Some(started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)),
            },
        )
        .map_err(|err| format!("write merge status: {err}"));
    }
    for dir in ["upper", "work"] {
        mkdir(&format!("{writes}/{dir}"))?;
    }
    mkdir(ROOT)?;
    let layers = format!(
        "lowerdir={},upperdir={writes}/upper,workdir={writes}/work,index=off,redirect_dir=off,metacopy=off",
        lower.join(":")
    );
    mount(Some("overlay"), ROOT, Some("overlay"), 0, Some(&layers))
        .map_err(|err| format!("mount the overlay: {err}"))?;
    let inside = |path: &str| format!("{ROOT}{path}");
    for (source, target, fstype, data) in [
        (Some(DRIVE), "/job", None, None),
        (Some("proc"), "/proc", Some("proc"), None),
        (Some("sysfs"), "/sys", Some("sysfs"), None),
        (Some("devtmpfs"), "/dev", Some("devtmpfs"), None),
        (Some("tmpfs"), "/tmp", Some("tmpfs"), Some("mode=1777")),
    ] {
        let target = inside(target);
        mkdir(&target)?;
        let flags = if fstype.is_none() { libc::MS_BIND } else { 0 };
        mount(source, &target, fstype, flags, data)
            .map_err(|err| format!("mount {target}: {err}"))?;
    }

    // Every workspace may open terminals. A private devpts instance keeps
    // PTYs out of persistent state and gives SSH/editor shells a real tty.
    let pts = inside("/dev/pts");
    mkdir(&pts)?;
    mount(
        Some("devpts"),
        &pts,
        Some("devpts"),
        libc::MS_NOSUID | libc::MS_NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620,gid=5"),
    )
    .map_err(|err| format!("mount devpts: {err}"))?;
    let ptmx = inside("/dev/ptmx");
    if fs::symlink_metadata(&ptmx).is_ok() {
        fs::remove_file(&ptmx).map_err(|e| e.to_string())?;
    }
    std::os::unix::fs::symlink("pts/ptmx", &ptmx).map_err(|e| e.to_string())?;
    // Standard POSIX /dev/fd symlinks enable bash process substitution (`<(...)`)
    // and `/dev/stdin|stdout|stderr` redirections inside minimal devtmpfs guests.
    for (link, target) in [
        ("/dev/fd", "/proc/self/fd"),
        ("/dev/stdin", "/proc/self/fd/0"),
        ("/dev/stdout", "/proc/self/fd/1"),
        ("/dev/stderr", "/proc/self/fd/2"),
    ] {
        let dest = inside(link);
        if fs::symlink_metadata(&dest).is_err() {
            std::os::unix::fs::symlink(target, &dest)
                .map_err(|e| format!("symlink {dest} -> {target}: {e}"))?;
        }
    }

    if !job.ports.is_empty() || !job.incoming.is_empty() {
        loopback_up().map_err(|err| format!("bring lo up: {err}"))?;
        match job.ports_over {
            PortsOver::Vsock => {
                for port in &job.incoming {
                    forward_in(*port).map_err(|err| format!("incoming port {port}: {err}"))?;
                }
                for port in &job.ports {
                    forward(*port).map_err(|err| format!("listen on 127.0.0.1:{port}: {err}"))?;
                }
            }
            PortsOver::Console => {
                let link = console_port(microvm_guest::mux::PORT_NAME)
                    .map_err(|err| format!("open the console port for the ports: {err}"))?;
                let writer = link
                    .try_clone()
                    .map_err(|err| format!("open the console port for the ports: {err}"))?;
                microvm_guest::mux::serve_with_incoming(&job.ports, &job.incoming, link, writer)
                    .map_err(|err| format!("listen on the ports: {err}"))?;
            }
        }
    }

    // A root bootstrap may drop privileges later. Frozen job inputs must
    // still be root-owned, regardless of the initial command's uid.
    let overlay: &[&str] = if job.upper_out {
        &[]
    } else {
        &["upper", "work"]
    };
    keep_for_root(overlay).map_err(|err| format!("protect job inputs: {err}"))?;
    if job.uid != 0 {
        give_to_user(job.uid, job.gid)
            .map_err(|err| format!("prepare the job drive for {}:{}: {err}", job.uid, job.gid))?;
    }
    if let Some(at) = &job.tree_at {
        let target = microvm_guest::tree::directory(Path::new(ROOT), at, job.tree_input)
            .map_err(|err| format!("prepare tree path: {err}"))?;
        if job.tree_input {
            fs::remove_dir_all(&target).map_err(|err| format!("replace imported tree: {err}"))?;
            microvm_guest::tree::copy(
                &Path::new(DRIVE).join(TREE_DIR),
                &target,
                &[],
                Some((job.uid, job.gid)),
            )
            .map_err(|err| format!("import tree: {err}"))?;
        }
    }
    if job.home_root {
        prepare_root_home(job.uid, job.gid)?;
    }
    let layout = Layout {
        drive: DRIVE.into(),
        root: Some(ROOT.into()),
        switch_user: true,
        reap_all: true,
    };
    let stop = microvm_guest::control::Stop::default();
    control_channel(job.ports_over, stop.clone())
        .map_err(|err| format!("open control channel: {err}"))?;
    let status = command::run_control(&job, &layout, &stop)?;
    if job.tree_output {
        let source = match &job.tree_at {
            Some(at) => microvm_guest::tree::directory(Path::new(ROOT), at, false)
                .map_err(|err| format!("export tree path: {err}"))?,
            None => Path::new(DRIVE).join(TREE_DIR),
        };
        let exported = Path::new(DRIVE).join("exported-tree");
        microvm_guest::tree::copy(&source, &exported, &job.tree_exclude, None)
            .map_err(|err| format!("export tree: {err}"))?;
        fs::remove_dir_all(Path::new(DRIVE).join(TREE_DIR))
            .map_err(|err| format!("replace tree export: {err}"))?;
        fs::rename(exported, Path::new(DRIVE).join(TREE_DIR))
            .map_err(|err| format!("publish tree export: {err}"))?;
    }
    // Publish success only after all root/upper mounts were unmounted
    // normally. Lazy detach is for failed cleanup, never check-in evidence.
    unmount_state()?;
    command::write_status(Path::new(DRIVE), &status)
        .map_err(|err| format!("write {OUT_DIR}/{STATUS_FILE}: {err}"))
}

/// Prepare persistent home without following image-provided symlinks.
fn prepare_root_home(uid: u32, gid: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    let home = format!("{ROOT}/home/{uid}");
    for path in [format!("{ROOT}/home"), home.clone()] {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("home path {path} is not a directory")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&path).map_err(|err| format!("create {path}: {err}"))?;
            }
            Err(err) => return Err(format!("read {path}: {err}")),
        }
    }
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("chmod home: {err}"))?;
    std::os::unix::fs::lchown(&home, Some(uid), Some(gid))
        .map_err(|err| format!("chown home: {err}"))
}

/// Start a transport reader separate from every forwarded stream.
fn control_channel(over: PortsOver, stop: microvm_guest::control::Stop) -> io::Result<()> {
    match over {
        PortsOver::Console => {
            let link = console_port(microvm_guest::control::PORT_NAME)?;
            std::thread::spawn(move || {
                let _ = stop.receive(link);
            });
        }
        PortsOver::Vsock => {
            // SAFETY: plain system calls; the owned fd is closed on errors.
            let raw = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
            let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
            address.svm_family = AF_VSOCK as libc::sa_family_t;
            address.svm_cid = libc::VMADDR_CID_ANY;
            address.svm_port = microvm_guest::control::VSOCK_PORT;
            check(unsafe {
                libc::bind(
                    fd.as_raw_fd(),
                    (&raw const address).cast(),
                    std::mem::size_of_val(&address) as _,
                )
            })?;
            check(unsafe { libc::listen(fd.as_raw_fd(), 1) })?;
            std::thread::spawn(move || {
                loop {
                    let raw = unsafe {
                        libc::accept4(
                            fd.as_raw_fd(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            libc::SOCK_CLOEXEC,
                        )
                    };
                    if raw < 0 {
                        break;
                    }
                    let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(raw) };
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                    if stop.receive(stream).is_ok() {
                        break;
                    }
                }
            });
        }
    }
    Ok(())
}

/// Unmount everything above the job drive, including the writable upper.
/// Remove a successful mount from the cleanup list so shutdown never
/// detaches it a second time. On failure no status is published.
fn unmount_state() -> Result<(), String> {
    let mut mounted = MOUNTED.lock().map_err(|_| "mount list poisoned")?;
    while let Some(target) = mounted.last() {
        if target == DRIVE {
            break;
        }
        let path = CString::new(target.as_str()).map_err(|err| err.to_string())?;
        // SAFETY: normal unmount; a busy filesystem must fail the check-in.
        check(unsafe { libc::umount2(path.as_ptr(), 0) })
            .map_err(|err| format!("unmount {target}: {err}"))?;
        mounted.pop();
    }
    Ok(())
}

/// Calls `each` for `top` and every name below it, never following a link
/// and never entering a directory of another file system than the job
/// drive's.
fn walk(
    top: &str,
    mut each: impl FnMut(&std::path::Path, &fs::Metadata) -> Result<(), String>,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;

    let drive = fs::metadata(DRIVE)
        .map_err(|err| format!("read {DRIVE}: {err}"))?
        .dev();
    let mut todo = vec![std::path::PathBuf::from(top)];
    while let Some(path) = todo.pop() {
        let meta =
            fs::symlink_metadata(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
        if meta.dev() != drive {
            continue;
        }
        each(&path, &meta)?;
        if meta.is_dir() {
            for entry in
                fs::read_dir(&path).map_err(|err| format!("read {}: {err}", path.display()))?
            {
                todo.push(
                    entry
                        .map_err(|err| format!("read {}: {err}", path.display()))?
                        .path(),
                );
            }
        }
    }
    Ok(())
}

/// Step 5, for a job whose user is not root, first: the job drive and
/// everything on it but the tree, the home and the names in `skip` become
/// root's, and nobody but root may write them. The drive keeps the uids of
/// the host's files it was made from, so without this `job.json` and the
/// files given with `--file` would be the user's whenever the host's user
/// has the job's uid. A link is changed itself, never what it points to,
/// and keeps its mode.
fn keep_for_root(skip: &[&str]) -> Result<(), String> {
    let mut tops = vec![DRIVE.to_owned()];
    for entry in fs::read_dir(DRIVE).map_err(|err| format!("read {DRIVE}: {err}"))? {
        let name = entry
            .map_err(|err| format!("read {DRIVE}: {err}"))?
            .file_name()
            .to_string_lossy()
            .into_owned();
        if name != TREE_DIR && name != HOME_DIR && !skip.contains(&name.as_str()) {
            tops.push(format!("{DRIVE}/{name}"));
        }
    }
    let (first, rest) = tops.split_first().expect("the drive is the first");
    // The drive's own root, not what is below it: that is the rest.
    let root = fs::symlink_metadata(first).map_err(|err| format!("read {first}: {err}"))?;
    root_only(std::path::Path::new(first), &root)?;
    for top in rest {
        walk(top, root_only)?;
    }
    Ok(())
}

/// Makes `path` root's with the mode [`root_mode`] makes of its own; a
/// link keeps its mode, since a mode set on a link is set on what it points
/// to.
fn root_only(path: &std::path::Path, meta: &fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    std::os::unix::fs::lchown(path, Some(0), Some(0))
        .map_err(|err| format!("lchown {}: {err}", path.display()))?;
    if !meta.file_type().is_symlink() {
        let mode = root_mode(meta.permissions().mode());
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|err| format!("chmod {}: {err}", path.display()))?;
    }
    Ok(())
}

/// The mode of a file or directory that has become root's, from the mode it
/// came with: the owner's bits, group's and others' read and execute, and a
/// directory's sticky bit stay; setuid and setgid go, so that nothing the
/// host brought runs as root, and group's and others' write go. `mode` was
/// read before the `lchown` that made it root's, and still holds the bits
/// that `lchown` cleared.
fn root_mode(mode: u32) -> u32 {
    mode & 0o1755
}

/// Step 5, for a job whose user is not root, then: makes the home, mode
/// 0700, when it is missing, and gives every name under the home and the
/// tree to `uid` and `gid`. `lchown` changes a link and never what it
/// points to. Nothing of the tree has run yet: the command starts after.
fn give_to_user(uid: u32, gid: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let home = format!("{DRIVE}/{HOME_DIR}");
    match fs::symlink_metadata(&home) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(&home).map_err(|err| format!("mkdir {home}: {err}"))?;
        }
        Err(err) => return Err(format!("read {home}: {err}")),
        Ok(meta) if !meta.is_dir() => return Err(format!("{home} is not a directory")),
        Ok(_) => {}
    }
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("chmod {home}: {err}"))?;
    for top in [format!("{DRIVE}/{TREE_DIR}"), home] {
        walk(&top, |path, _| {
            std::os::unix::fs::lchown(path, Some(uid), Some(gid))
                .map_err(|err| format!("lchown {}: {err}", path.display()))
        })?;
    }
    Ok(())
}

/// Step 6, last: unmounts what was mounted, innermost first, so that the job
/// drive is clean for the launcher, and resets the VM.
fn shutdown() -> ! {
    let mounted = MOUNTED
        .lock()
        .map(|mounted| mounted.clone())
        .unwrap_or_default();
    for target in mounted.iter().rev() {
        let Ok(target) = CString::new(target.as_str()) else {
            continue;
        };
        // SAFETY: plain system calls; a busy mount is detached.
        unsafe {
            if libc::umount2(target.as_ptr(), 0) != 0 {
                libc::umount2(target.as_ptr(), libc::MNT_DETACH);
            }
        }
    }
    // SAFETY: plain system calls. With `reboot=k` on the kernel's command
    // line the reset ends Firecracker.
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
    }
    // Only when the reset failed; the kernel panics when PID 1 exits, and
    // `panic=1` resets the VM as well.
    std::process::exit(1)
}

fn mkdir(path: &str) -> Result<(), String> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(format!("mkdir {path}: {err}")),
    }
}

/// The address family of vsock, which the libc crate names for glibc only.
const AF_VSOCK: libc::c_int = 40;

/// The virtio console port named `name`, opened for reading and writing:
/// the device whose name `/sys/class/virtio-ports/*/name` gives.
fn console_port(name: &str) -> io::Result<fs::File> {
    for entry in fs::read_dir(format!("{ROOT}/sys/class/virtio-ports"))? {
        let entry = entry?;
        let named = fs::read_to_string(entry.path().join("name")).unwrap_or_default();
        if named.trim_end() == name {
            let device = format!("/dev/{}", entry.file_name().to_string_lossy());
            return fs::OpenOptions::new().read(true).write(true).open(device);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no console port {name}"),
    ))
}

/// Brings the loopback device up, so that the forwarders can listen on
/// `127.0.0.1`.
fn loopback_up() -> io::Result<()> {
    /// `struct ifreq`, as far as `SIOCGIFFLAGS` and `SIOCSIFFLAGS` use it.
    #[repr(C)]
    struct IfReq {
        name: [u8; 16],
        flags: libc::c_short,
        pad: [u8; 22],
    }
    // SAFETY: a plain system call.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor was just made and is owned here alone.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let mut request = IfReq {
        name: [0; 16],
        flags: 0,
        pad: [0; 22],
    };
    request.name[..2].copy_from_slice(b"lo");
    // SAFETY: the request is a properly sized `ifreq` that lives across the
    // calls.
    unsafe {
        check(libc::ioctl(
            fd.as_raw_fd(),
            libc::SIOCGIFFLAGS as _,
            &mut request,
        ))?;
        request.flags |= libc::IFF_UP as libc::c_short;
        check(libc::ioctl(
            fd.as_raw_fd(),
            libc::SIOCSIFFLAGS as _,
            &mut request,
        ))
    }
}

/// Listens on `127.0.0.1:<port>` and passes each connection on to vsock
/// port `port` of the host, in threads of its own, for as long as the VM
/// runs.
fn forward(port: u16) -> io::Result<()> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            std::thread::spawn(move || match vsock_connect(port) {
                Ok(host) => relay(client, host),
                Err(err) => eprintln!("microvm-init: port {port}: cannot reach the host: {err}"),
            });
        }
    });
    Ok(())
}

/// Accept only a declared vsock port, forwarding to guest loopback.
fn forward_in(port: u16) -> io::Result<()> {
    let raw = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
    let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    address.svm_family = AF_VSOCK as libc::sa_family_t;
    address.svm_cid = libc::VMADDR_CID_ANY;
    address.svm_port = u32::from(port);
    check(unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&raw const address).cast(),
            std::mem::size_of_val(&address) as _,
        )
    })?;
    check(unsafe { libc::listen(fd.as_raw_fd(), 16) })?;
    std::thread::spawn(move || {
        loop {
            let raw = unsafe {
                libc::accept4(
                    fd.as_raw_fd(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if raw < 0 {
                break;
            }
            let host = unsafe { std::os::unix::net::UnixStream::from_raw_fd(raw) };
            std::thread::spawn(move || {
                if let Ok(client) = std::net::TcpStream::connect_timeout(
                    &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                    std::time::Duration::from_secs(1),
                ) {
                    relay(client, host);
                }
            });
        }
    });
    Ok(())
}

/// A stream to vsock port `port` of the host.
fn vsock_connect(port: u16) -> io::Result<std::os::unix::net::UnixStream> {
    // SAFETY: a plain system call.
    let fd = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor was just made and is owned here alone.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    // SAFETY: an all-zero `sockaddr_vm` is valid; the fields that matter are
    // set below.
    let mut address: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    address.svm_family = AF_VSOCK as libc::sa_family_t;
    address.svm_cid = libc::VMADDR_CID_HOST;
    address.svm_port = u32::from(port);
    let size = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
    // SAFETY: the address is a `sockaddr_vm` of the size given.
    check(unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&raw const address).cast::<libc::sockaddr>(),
            size,
        )
    })?;
    // A vsock stream reads, writes and shuts down as any stream socket.
    Ok(std::os::unix::net::UnixStream::from(fd))
}

/// Copies both ways until each side is done, closing each direction as its
/// source ends.
fn relay(client: std::net::TcpStream, host: std::os::unix::net::UnixStream) {
    let (Ok(mut client_in), Ok(mut host_out)) = (client.try_clone(), host.try_clone()) else {
        return;
    };
    let upward = std::thread::spawn(move || {
        let _ = io::copy(&mut client_in, &mut host_out);
        let _ = host_out.shutdown(std::net::Shutdown::Write);
    });
    let (mut host_in, mut client_out) = (host, client);
    let _ = io::copy(&mut host_in, &mut client_out);
    let _ = client_out.shutdown(std::net::Shutdown::Write);
    let _ = upward.join();
}

/// Every mount made, in order, so that the shutdown undoes them innermost
/// first.
static MOUNTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// mount(2); a mount that succeeds is remembered for the shutdown.
fn mount(
    source: Option<&str>,
    target: &str,
    fstype: Option<&str>,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let text = |text: &str| CString::new(OsStr::new(text).as_bytes()).map_err(io::Error::other);
    let source = source.map(text).transpose()?;
    let target = text(target)?;
    let fstype = fstype.map(text).transpose()?;
    let data = data.map(text).transpose()?;
    let pointer = |text: &Option<CString>| text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
    // SAFETY: every pointer is to a NUL-terminated string that lives until
    // the call returns, or null where mount(2) takes null.
    let result = unsafe {
        libc::mount(
            pointer(&source),
            target.as_ptr(),
            pointer(&fstype),
            flags,
            pointer(&data).cast(),
        )
    };
    check(result)?;
    if let Ok(mut mounted) = MOUNTED.lock() {
        mounted.push(target.to_string_lossy().into_owned());
    }
    Ok(())
}

/// sethostname(2); sets the guest UTS nodename during PID 1 bootstrap.
fn set_hostname(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() > 64 || name.as_bytes().contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid hostname",
        ));
    }
    // SAFETY: `name.as_ptr()` is valid for `name.len()` readable bytes.
    let result = unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) };
    check(result)
}

/// A system call's result as an `io::Result`.
fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::root_mode;

    #[test]
    fn a_mode_made_roots_keeps_its_ordinary_bits_and_loses_setuid_and_setgid() {
        for (came, became) in [
            (0o4755, 0o755),
            (0o2755, 0o755),
            (0o6755, 0o755),
            (0o4644, 0o644),
            (0o2775, 0o755),
            (0o755, 0o755),
            (0o644, 0o644),
            (0o666, 0o644),
            (0o777, 0o755),
            (0o600, 0o600),
            (0o1777, 0o1755),
            // The file type's bits, as Metadata gives them, are dropped too.
            (0o100_4755, 0o755),
            (0o040_2775, 0o755),
        ] {
            assert_eq!(root_mode(came), became, "{came:o}");
        }
    }
}
