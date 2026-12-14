//! `microvm-krun-worker <config>`: runs one libkrun VM and becomes it. The
//! steps and the exit statuses are the library's documentation
//! (`microvm_krun_worker`).

#![allow(
    clippy::print_stderr,
    reason = "the worker's standard error is its log, which the supervisor keeps"
)]

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Seek as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use microvm_krun_worker::{Config, KernelFormat, MAX_CONFIG, exit};

const LOG_LEVEL_WARN: u32 = 2;
const LOG_STYLE_NEVER: u32 = 2;
const LOG_OPTION_NO_ENV: u32 = 1;
const KERNEL_FORMAT_RAW: u32 = 0;
const KERNEL_FORMAT_ELF: u32 = 1;
/// The highest optional feature libkrun 1.19.8 knows, `KRUN_FEATURE_INIT_BLOB`.
const LAST_FEATURE: u64 = 11;

/// Where this process finds a descriptor of its own by path, so that what was
/// hashed and what is loaded are the same open file.
#[cfg(target_os = "linux")]
const FD_DIR: &str = "/proc/self/fd";
#[cfg(not(target_os = "linux"))]
const FD_DIR: &str = "/dev/fd";

/// Open a pinned artifact once as a regular file without blocking on FIFOs.
fn open_pinned_regular(path: &Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// libkrun's functions, as the pinned 1.19.8 header declares them.
struct Krun {
    init_log: unsafe extern "C" fn(c_int, u32, u32, u32) -> i32,
    create_ctx: unsafe extern "C" fn() -> i32,
    has_feature: unsafe extern "C" fn(u64) -> i32,
    set_vm_config: unsafe extern "C" fn(u32, u8, u32) -> i32,
    disable_implicit_vsock: unsafe extern "C" fn(u32) -> i32,
    set_env: unsafe extern "C" fn(u32, *const *const c_char) -> i32,
    set_kernel: unsafe extern "C" fn(u32, *const c_char, u32, *const c_char, *const c_char) -> i32,
    disable_implicit_console: unsafe extern "C" fn(u32) -> i32,
    add_serial_console_default: unsafe extern "C" fn(u32, c_int, c_int) -> i32,
    start_enter: unsafe extern "C" fn(u32) -> i32,
    /// Only when the configuration names disks: a library built without
    /// block devices does not have it.
    add_disk: Option<unsafe extern "C" fn(u32, *const c_char, *const c_char, bool) -> i32>,
    /// Only when the configuration names console ports.
    add_virtio_console_multiport: Option<unsafe extern "C" fn(u32) -> i32>,
    /// Only when the configuration names console ports.
    add_console_port_inout:
        Option<unsafe extern "C" fn(u32, u32, *const c_char, c_int, c_int) -> i32>,
}

/// Every function the worker calls for `config`, found in `library`, or
/// the name of the first that is missing.
fn load(library: *mut c_void, config: &Config) -> Result<Krun, &'static str> {
    macro_rules! find {
        ($name:literal, $ty:ty) => {{
            // SAFETY: a live handle and a NUL-terminated name.
            let symbol = unsafe { libc::dlsym(library, concat!($name, "\0").as_ptr().cast()) };
            if symbol.is_null() {
                return Err($name);
            }
            // SAFETY: the symbol has the signature the pinned header gives it,
            // which the field's type repeats.
            unsafe { std::mem::transmute::<*mut c_void, $ty>(symbol) }
        }};
    }
    Ok(Krun {
        init_log: find!(
            "krun_init_log",
            unsafe extern "C" fn(c_int, u32, u32, u32) -> i32
        ),
        create_ctx: find!("krun_create_ctx", unsafe extern "C" fn() -> i32),
        has_feature: find!("krun_has_feature", unsafe extern "C" fn(u64) -> i32),
        set_vm_config: find!(
            "krun_set_vm_config",
            unsafe extern "C" fn(u32, u8, u32) -> i32
        ),
        disable_implicit_vsock: find!(
            "krun_disable_implicit_vsock",
            unsafe extern "C" fn(u32) -> i32
        ),
        set_env: find!(
            "krun_set_env",
            unsafe extern "C" fn(u32, *const *const c_char) -> i32
        ),
        set_kernel: find!(
            "krun_set_kernel",
            unsafe extern "C" fn(u32, *const c_char, u32, *const c_char, *const c_char) -> i32
        ),
        disable_implicit_console: find!(
            "krun_disable_implicit_console",
            unsafe extern "C" fn(u32) -> i32
        ),
        add_serial_console_default: find!(
            "krun_add_serial_console_default",
            unsafe extern "C" fn(u32, c_int, c_int) -> i32
        ),
        start_enter: find!("krun_start_enter", unsafe extern "C" fn(u32) -> i32),
        add_disk: if config.disks.is_empty() {
            None
        } else {
            Some(find!(
                "krun_add_disk",
                unsafe extern "C" fn(u32, *const c_char, *const c_char, bool) -> i32
            ))
        },
        add_virtio_console_multiport: if config.ports.is_empty() {
            None
        } else {
            Some(find!(
                "krun_add_virtio_console_multiport",
                unsafe extern "C" fn(u32) -> i32
            ))
        },
        add_console_port_inout: if config.ports.is_empty() {
            None
        } else {
            Some(find!(
                "krun_add_console_port_inout",
                unsafe extern "C" fn(u32, u32, *const c_char, c_int, c_int) -> i32
            ))
        },
    })
}

fn main() -> ExitCode {
    ExitCode::from(run() as u8)
}

fn c_path(path: &Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

/// The steps; the value is the exit status, when the VM did not take the
/// process over.
fn run() -> i32 {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() != 2 || std::env::vars_os().next().is_some() {
        eprintln!("usage: microvm-krun-worker <config>, with an empty environment");
        return exit::SETUP;
    }
    let config = match std::fs::read(&args[1])
        .map_err(|err| err.to_string())
        .and_then(|bytes| {
            if bytes.len() > MAX_CONFIG {
                return Err("the configuration is too large".into());
            }
            Config::from_json(&bytes)
        }) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("configuration: {err}");
            return exit::SETUP;
        }
    };
    close_others(&config.kept_fds());
    if let Err(err) = limit(libc::RLIMIT_CORE, 0)
        .and_then(|()| limit(libc::RLIMIT_FSIZE, config.limits.file_bytes))
    {
        eprintln!("limits: {err}");
        return exit::SETUP;
    }
    // SAFETY: plain system calls. The parent is checked after the signal is
    // set, so a supervisor that died in between is noticed.
    #[cfg(target_os = "linux")]
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
            return exit::ORPHANED;
        }
    }
    // SAFETY: a plain system call.
    if unsafe { libc::getppid() } as u32 != config.supervisor_pid {
        return exit::ORPHANED;
    }
    // SAFETY: a plain system call. Only Linux has it; elsewhere the worker
    // can gain nothing either, since it never executes another program.
    #[cfg(target_os = "linux")]
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return exit::SETUP;
        }
    }
    // Every pinned file is opened once as a regular file and hashed through
    // that descriptor; the same descriptor is rewound, loaded and handed to
    // libkrun, so the bytes hashed are the bytes used and no path is opened
    // twice.
    let mut pinned = Vec::with_capacity(3);
    for artifact in [&config.library, &config.kernel, &config.initramfs] {
        let Ok(mut file) = open_pinned_regular(&artifact.path) else {
            eprintln!(
                "{} cannot be read as a regular file",
                artifact.path.display()
            );
            return exit::SETUP;
        };
        let pinned_hash = microvm_krun_worker::sha256_reader(&mut file)
            .is_ok_and(|actual| actual == artifact.sha256);
        if !pinned_hash {
            eprintln!("{} is not the pinned file", artifact.path.display());
            return exit::SETUP;
        }
        if file.rewind().is_err() {
            eprintln!("{} cannot be rewound", artifact.path.display());
            return exit::SETUP;
        }
        pinned.push(file);
    }
    let pinned_fds: Vec<i32> = pinned.iter().map(std::fs::File::as_raw_fd).collect();
    let Some(library_path) = c_path(&PathBuf::from(format!("{FD_DIR}/{}", pinned_fds[0]))) else {
        return exit::SETUP;
    };
    // SAFETY: a NUL-terminated path; the handle is never closed, since the
    // VM runs in this process until it ends.
    let library = unsafe { libc::dlopen(library_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if library.is_null() {
        eprintln!("dlopen {} failed", config.library.path.display());
        return exit::LOAD;
    }
    let krun = match load(library, &config) {
        Ok(krun) => krun,
        Err(name) => {
            eprintln!("missing API: {name}");
            return exit::LOAD;
        }
    };
    let Some(console_path) = c_path(&config.console) else {
        return exit::SETUP;
    };
    // SAFETY: a NUL-terminated path; the descriptor is libkrun's from here.
    let console = unsafe {
        libc::open(
            console_path.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600,
        )
    };
    if console < 0 {
        eprintln!(
            "console {}: {}",
            config.console.display(),
            std::io::Error::last_os_error()
        );
        return exit::SETUP;
    }
    if let Some(confine) = &config.confine {
        let status = confine_self(&config, confine, &pinned_fds);
        if status != 0 {
            return status;
        }
    }
    let probes = config.confine.clone();
    if std::thread::Builder::new()
        .name("supervisor".into())
        .spawn(move || watch(probes))
        .is_err()
    {
        return exit::SETUP;
    }
    let Some(kernel) = c_path(&PathBuf::from(format!("{FD_DIR}/{}", pinned_fds[1]))) else {
        return exit::SETUP;
    };
    let Some(initramfs) = c_path(&PathBuf::from(format!("{FD_DIR}/{}", pinned_fds[2]))) else {
        return exit::SETUP;
    };
    let result = match build(&krun, &config, console, &kernel, &initramfs) {
        Ok(ctx) => {
            // SAFETY: a configured context; it does not return while the VM
            // runs.
            let rc = unsafe { (krun.start_enter)(ctx) };
            if cfg!(target_os = "macos") {
                // Without the entitlement the Hypervisor framework makes no
                // VM, and libkrun says only that it could not be built.
                eprintln!(
                    "krun_start_enter returned {rc}; on macOS this program must be signed with the entitlement com.apple.security.hypervisor"
                );
            } else {
                eprintln!("krun_start_enter returned {rc}");
            }
            exit::RETURNED
        }
        Err((call, rc)) => {
            eprintln!("{call}: {rc}");
            exit::KRUN
        }
    };
    drop(pinned);
    result
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn confine_self(
    config: &Config,
    confine: &microvm_krun_worker::Confine,
    pinned_fds: &[i32],
) -> i32 {
    use microvm_krun_worker::confine;
    let l = config.limits;
    if limit(libc::RLIMIT_AS, l.address_space_bytes)
        .and_then(|()| limit(libc::RLIMIT_NOFILE, l.descriptors))
        .and_then(|()| limit(libc::RLIMIT_CPU, l.cpu_seconds))
        .is_err()
    {
        return exit::CONFINE;
    }
    let read: Vec<&Path> = confine.read.iter().map(|p| p.as_path()).collect();
    let write: Vec<&Path> = confine.write.iter().map(|p| p.as_path()).collect();
    // The pinned files are named by the descriptors that were hashed, not by
    // a path that could have been replaced since.
    let abi = match confine::apply(&read, &write, pinned_fds, &confine.write_fds) {
        Ok(abi) => abi,
        Err(err) => {
            eprintln!("confinement failed: {err}");
            return exit::CONFINE;
        }
    };
    if let Err(what) = confine::probe(&confine.canary, &confine.read_only_probe) {
        eprintln!("confinement failed: {what} got through");
        return exit::CONFINE;
    }
    eprintln!("MICROVM_CONFINEMENT v1 checks=passed landlock={abi}");
    0
}

/// On macOS: the limits, then the Seatbelt profile, then its probes
/// (`microvm_krun_worker::seatbelt`). Descriptors the supervisor passed
/// stay usable under the profile, so `write_fds` need no rule.
///
/// Processor time is not limited here: with any `RLIMIT_CPU`, however
/// large, a virtual processor of the Hypervisor framework makes no
/// progress and the guest never prints a line (seen on macOS 26.6). What
/// bounds a run there is the supervisor, which kills the worker past the
/// time limit, and the lifetime pipe.
#[cfg(target_os = "macos")]
fn confine_self(
    config: &Config,
    confine: &microvm_krun_worker::Confine,
    pinned_fds: &[i32],
) -> i32 {
    use microvm_krun_worker::seatbelt;
    let l = config.limits;
    let Some(address_space) = seatbelt::address_space_limit(l.address_space_bytes) else {
        eprintln!("confinement failed: cannot read the size of the address space");
        return exit::CONFINE;
    };
    if let Err(err) = limit(libc::RLIMIT_AS, address_space)
        .and_then(|()| limit(libc::RLIMIT_NOFILE, l.descriptors))
    {
        eprintln!("confinement failed: limits: {err}");
        return exit::CONFINE;
    }
    let pinned: Vec<PathBuf> = pinned_fds
        .iter()
        .map(|fd| PathBuf::from(format!("{FD_DIR}/{fd}")))
        .collect();
    let read: Vec<&Path> = pinned
        .iter()
        .map(|p| p.as_path())
        .chain(confine.read.iter().map(|p| p.as_path()))
        .collect();
    let write: Vec<&Path> = confine.write.iter().map(|p| p.as_path()).collect();
    if let Err(err) = seatbelt::apply(&read, &write) {
        eprintln!("confinement failed: {err}");
        return exit::CONFINE;
    }
    if let Err(what) = seatbelt::probe(&confine.canary, &confine.read_only_probe) {
        eprintln!("confinement failed: {what} got through");
        return exit::CONFINE;
    }
    eprintln!("MICROVM_CONFINEMENT v1 checks=passed seatbelt=1");
    0
}

#[cfg(not(any(all(target_os = "linux", target_arch = "x86_64"), target_os = "macos")))]
fn confine_self(_: &Config, _: &microvm_krun_worker::Confine, _: &[i32]) -> i32 {
    eprintln!("confinement is built for Linux x86_64 and macOS only");
    exit::CONFINE
}

/// The supervisor watch, in a thread of its own: the probes again, as a
/// second thread sees the restrictions, then a read of standard input,
/// which returns only when the supervisor is gone.
fn watch(probes: Option<microvm_krun_worker::Confine>) {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(confine) = probes {
        if microvm_krun_worker::confine::probe(&confine.canary, &confine.read_only_probe).is_err() {
            // SAFETY: ends the process at once, as a failed probe must.
            unsafe { libc::_exit(exit::CONFINE) };
        }
        eprintln!("MICROVM_CONFINEMENT thread-checks=passed");
    }
    #[cfg(target_os = "macos")]
    if let Some(confine) = probes {
        if microvm_krun_worker::seatbelt::probe(&confine.canary, &confine.read_only_probe).is_err()
        {
            // SAFETY: ends the process at once, as a failed probe must.
            unsafe { libc::_exit(exit::CONFINE) };
        }
        eprintln!("MICROVM_CONFINEMENT thread-checks=passed");
    }
    #[cfg(not(any(all(target_os = "linux", target_arch = "x86_64"), target_os = "macos")))]
    drop(probes);
    let mut byte = 0u8;
    // SAFETY: reads into a local byte; standard input is the lifetime pipe.
    while unsafe { libc::read(0, (&raw mut byte).cast(), 1) } < 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
    {}
    // SAFETY: ends the process, VM included, without unwinding.
    unsafe { libc::_exit(exit::ORPHANED) };
}

/// The VM, configured; `Err` names the call that refused and its result.
fn build(
    krun: &Krun,
    config: &Config,
    console: c_int,
    kernel: &CStr,
    initramfs: &CStr,
) -> Result<u32, (&'static str, i32)> {
    let ok = |name: &'static str, rc: i32| if rc < 0 { Err((name, rc)) } else { Ok(rc) };
    // SAFETY: every call is libkrun's own, with the context it returned,
    // NUL-terminated strings that live across the call, and descriptors the
    // supervisor passed.
    unsafe {
        ok(
            "krun_init_log",
            (krun.init_log)(2, LOG_LEVEL_WARN, LOG_STYLE_NEVER, LOG_OPTION_NO_ENV),
        )?;
        for feature in 0..=LAST_FEATURE {
            let present = (krun.has_feature)(feature) == 1;
            if present != config.features.contains(&feature) {
                return Err(("krun_has_feature: an unexpected feature", feature as i32));
            }
        }
        let ctx = ok("krun_create_ctx", (krun.create_ctx)())? as u32;
        ok(
            "krun_set_vm_config",
            (krun.set_vm_config)(ctx, config.cpus, config.memory_mib),
        )?;
        ok(
            "krun_disable_implicit_vsock",
            (krun.disable_implicit_vsock)(ctx),
        )?;
        let empty: [*const c_char; 1] = [std::ptr::null()];
        ok("krun_set_env", (krun.set_env)(ctx, empty.as_ptr()))?;
        ok(
            "krun_disable_implicit_console",
            (krun.disable_implicit_console)(ctx),
        )?;
        ok(
            "krun_add_serial_console_default",
            (krun.add_serial_console_default)(ctx, -1, console),
        )?;
        if let (Some(multiport), Some(add_port)) = (
            krun.add_virtio_console_multiport,
            krun.add_console_port_inout,
        ) {
            let multiport = ok("krun_add_virtio_console_multiport", multiport(ctx))? as u32;
            for port in &config.ports {
                let name = CString::new(port.name.as_str()).map_err(|_| ("a port's name", -1))?;
                ok(
                    "krun_add_console_port_inout",
                    add_port(ctx, multiport, name.as_ptr(), port.fd, port.fd),
                )?;
            }
        }
        if let Some(add_disk) = krun.add_disk {
            for disk in &config.disks {
                let id = CString::new(disk.id.as_str()).map_err(|_| ("a disk's id", -1))?;
                let path = c_path(&disk.path).ok_or(("a disk's path", -1))?;
                ok(
                    "krun_add_disk",
                    add_disk(ctx, id.as_ptr(), path.as_ptr(), disk.read_only),
                )?;
            }
        }
        let cmdline =
            CString::new(config.cmdline.as_str()).map_err(|_| ("the command line", -1))?;
        let format = match config.kernel_format {
            KernelFormat::Elf => KERNEL_FORMAT_ELF,
            KernelFormat::Raw => KERNEL_FORMAT_RAW,
        };
        ok(
            "krun_set_kernel",
            (krun.set_kernel)(
                ctx,
                kernel.as_ptr(),
                format,
                initramfs.as_ptr(),
                cmdline.as_ptr(),
            ),
        )?;
        Ok(ctx)
    }
}

/// Closes every descriptor beyond the standard streams but `keep`, sorted.
fn close_others(keep: &[i32]) {
    let mut from = 3u32;
    for &fd in keep {
        let fd = fd as u32;
        if fd > from {
            close_range(from, fd - 1);
        }
        from = fd + 1;
    }
    close_range(from, u32::MAX);
}

/// Closes the descriptors `first` to `last`, both included.
#[cfg(target_os = "linux")]
fn close_range(first: u32, last: u32) {
    // SAFETY: closes a range of this process' own descriptors.
    unsafe { libc::syscall(libc::SYS_close_range, first, last, 0u32) };
}

/// Closes the descriptors `first` to `last`, both included. Without
/// `close_range`: the open ones are those `/dev/fd` lists, and, should it
/// not be readable, every number below the limit on descriptors.
#[cfg(not(target_os = "linux"))]
fn close_range(first: u32, last: u32) {
    // Listed whole before any is closed: the listing has a descriptor of
    // its own, which is closed again by the time the loop runs.
    let open: Vec<u32> = match std::fs::read_dir("/dev/fd") {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect(),
        Err(_) => {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: a plain system call with a local.
            let known = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0;
            let end = if known {
                limit.rlim_cur.min(1 << 20)
            } else {
                1 << 16
            };
            (0..end as u32).collect()
        }
    };
    for fd in open {
        if (first..=last).contains(&fd) {
            // SAFETY: closes one of this process' own descriptors; a number
            // that is not open is refused and changes nothing.
            unsafe { libc::close(fd as c_int) };
        }
    }
}

/// The type `setrlimit` names a resource with.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
type Resource = libc::__rlimit_resource_t;
/// The type `setrlimit` names a resource with.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
type Resource = c_int;

fn limit(resource: Resource, value: u64) -> std::io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    // SAFETY: a plain system call with a local.
    if unsafe { libc::setrlimit(resource, &raw const limit) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
