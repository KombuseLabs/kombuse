//! The worker's confinement on Linux x86_64: Landlock and a syscall filter,
//! applied to the whole process before any thread starts or any byte of
//! the guest is read, then proved with negative probes. It fails closed:
//! a kernel without Landlock ABI 6 is refused, not run unconfined.
//!
//! - **Landlock** handles every file access right and TCP bind and connect,
//!   and scopes abstract Unix sockets and signals to the process. Reading
//!   is allowed for the descriptors of the pinned library, kernel and
//!   initramfs and the named files, reading and writing for the named files
//!   and descriptors, and `/dev/kvm` with its ioctls. Nothing else.
//! - **The syscall filter** allows what a VMM's threads need: I/O on open
//!   descriptors (with `fallocate`, by which libkrun answers a guest's
//!   discard and write-zeroes requests), memory, signals, futexes, epoll, time, and threads
//!   (`clone` only with the flags a thread takes; `clone3`, whose flags a
//!   filter cannot read, answers `ENOSYS` so the C library falls back to
//!   `clone`). `prctl` only names threads. Everything else answers `EPERM`;
//!   a call of another architecture kills the process.
//! - **The probes** open the canary for reading and for writing, write the
//!   read-only file, create a file, open TCP, UDP and Unix sockets, chmod,
//!   exec, fork, ptrace and mount; each must be refused with `EACCES` or
//!   `EPERM`, or the worker does not start the VM.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

/// `struct landlock_ruleset_attr`, ABI 6.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// `struct landlock_path_beneath_attr`, packed as the kernel lays it out.
#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const ACCESS_FS_READ_FILE: u64 = 1 << 2;
const ACCESS_FS_IOCTL_DEV: u64 = 1 << 15;
const ACCESS_NET_BIND_TCP: u64 = 1 << 0;
const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;

/// The rights a file the worker may read is given.
const READ: u64 = ACCESS_FS_READ_FILE;
/// The rights a file the worker may write is given.
const READ_WRITE: u64 = ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE;

/// Applies Landlock and the syscall filter; returns the Landlock ABI.
/// `read` and `write` are files, `read_fds` and `write_fds` descriptors of
/// files: the pinned files the caller has already hashed are named by their
/// descriptor, never by a path that could be replaced since it was read.
pub fn apply(
    read: &[&Path],
    write: &[&Path],
    read_fds: &[i32],
    write_fds: &[i32],
) -> io::Result<i64> {
    // SAFETY: a null attribute with the version flag only asks for the ABI.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if abi < 6 {
        return Err(io::Error::other(format!(
            "Landlock ABI 6 or newer is required, the kernel has {abi}"
        )));
    }
    let attr = RulesetAttr {
        handled_access_fs: (ACCESS_FS_IOCTL_DEV << 1) - 1,
        handled_access_net: ACCESS_NET_BIND_TCP | ACCESS_NET_CONNECT_TCP,
        scoped: SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL,
    };
    // SAFETY: the attribute lives across the call, with its size.
    let rules = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const attr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if rules < 0 {
        return Err(io::Error::last_os_error());
    }
    let rules = rules as i32;
    let added = (|| {
        for path in read {
            allow_path(rules, path, READ)?;
        }
        for path in write {
            allow_path(rules, path, READ_WRITE)?;
        }
        allow_path(
            rules,
            Path::new("/dev/kvm"),
            READ_WRITE | ACCESS_FS_IOCTL_DEV,
        )?;
        for &fd in read_fds {
            allow_fd(rules, fd, READ)?;
        }
        for &fd in write_fds {
            allow_fd(rules, fd, READ_WRITE)?;
        }
        // SAFETY: a plain system call on the ruleset just made.
        check(unsafe { libc::syscall(libc::SYS_landlock_restrict_self, rules, 0u32) })
    })();
    // SAFETY: the ruleset descriptor is owned here and closed once.
    unsafe { libc::close(rules) };
    added?;
    restrict_syscalls()?;
    Ok(abi)
}

fn allow_path(rules: i32, path: &Path, access: u64) -> io::Result<()> {
    let name = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: a NUL-terminated path; the descriptor is closed below.
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(io::Error::other(format!(
            "{}: {}",
            path.display(),
            io::Error::last_os_error()
        )));
    }
    let added = allow_fd(rules, fd, access);
    // SAFETY: opened above, closed once.
    unsafe { libc::close(fd) };
    added
}

fn allow_fd(rules: i32, fd: i32, access: u64) -> io::Result<()> {
    let rule = PathBeneath {
        allowed_access: access,
        parent_fd: fd,
    };
    // SAFETY: the rule lives across the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            rules,
            LANDLOCK_RULE_PATH_BENEATH,
            &raw const rule,
            0u32,
        )
    })
}

fn check(result: i64) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// Classic BPF, as `linux/filter.h` defines it.
const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_ALU: u16 = 0x04;
const BPF_AND: u16 = 0x50;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_JSET: u16 = 0x40;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

/// Offsets in `struct seccomp_data`.
const NR: u32 = 0;
const ARCH: u32 = 4;
const ARG0: u32 = 16;

fn stmt(code: u16, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter { code, jt, jf, k }
}

/// The system calls a VMM's threads make, and nothing else.
const ALLOWED: &[libc::c_long] = &[
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_readv,
    libc::SYS_writev,
    libc::SYS_pread64,
    libc::SYS_pwrite64,
    libc::SYS_preadv,
    libc::SYS_pwritev,
    libc::SYS_openat,
    libc::SYS_close,
    libc::SYS_fstat,
    libc::SYS_newfstatat,
    libc::SYS_statx,
    libc::SYS_lseek,
    libc::SYS_fcntl,
    libc::SYS_ioctl,
    libc::SYS_mmap,
    libc::SYS_munmap,
    libc::SYS_mprotect,
    libc::SYS_mremap,
    libc::SYS_madvise,
    libc::SYS_brk,
    libc::SYS_mlock,
    libc::SYS_munlock,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigreturn,
    libc::SYS_sigaltstack,
    libc::SYS_futex,
    libc::SYS_set_robust_list,
    libc::SYS_rseq,
    libc::SYS_sched_yield,
    libc::SYS_sched_getaffinity,
    libc::SYS_clock_gettime,
    libc::SYS_clock_nanosleep,
    libc::SYS_nanosleep,
    libc::SYS_gettimeofday,
    libc::SYS_getrandom,
    libc::SYS_epoll_create1,
    libc::SYS_epoll_ctl,
    libc::SYS_epoll_wait,
    libc::SYS_epoll_pwait,
    libc::SYS_eventfd2,
    libc::SYS_poll,
    libc::SYS_ppoll,
    libc::SYS_dup,
    libc::SYS_dup2,
    libc::SYS_dup3,
    libc::SYS_fsync,
    libc::SYS_fdatasync,
    // A block device's discard and write-zeroes (punching or zeroing a
    // range of its file); refused, the guest sees an I/O error.
    libc::SYS_fallocate,
    libc::SYS_getpid,
    libc::SYS_getppid,
    libc::SYS_gettid,
    libc::SYS_getuid,
    libc::SYS_geteuid,
    libc::SYS_getgid,
    libc::SYS_getegid,
    libc::SYS_uname,
    libc::SYS_exit,
    libc::SYS_exit_group,
];

/// The filter, in order: other architectures killed; `clone3` `ENOSYS`;
/// `clone` only as a thread; `prctl` only `PR_SET_NAME`; [`ALLOWED`];
/// everything else `EPERM`.
fn program() -> Vec<libc::sock_filter> {
    let thread_flags = (libc::CLONE_VM
        | libc::CLONE_FS
        | libc::CLONE_FILES
        | libc::CLONE_SIGHAND
        | libc::CLONE_THREAD
        | libc::CLONE_SYSVSEM
        | libc::CLONE_SETTLS
        | libc::CLONE_PARENT_SETTID
        | libc::CLONE_CHILD_CLEARTID) as u32;
    let mut code = vec![
        stmt(BPF_LD | BPF_W | BPF_ABS, ARCH),
        jump(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0),
        stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
        stmt(BPF_LD | BPF_W | BPF_ABS, NR),
        jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_clone3 as u32, 0, 1),
        stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | libc::ENOSYS as u32),
        jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_clone as u32, 0, 7),
        stmt(BPF_LD | BPF_W | BPF_ABS, ARG0),
        stmt(BPF_ALU | BPF_AND | BPF_K, !thread_flags),
        jump(BPF_JMP | BPF_JEQ | BPF_K, 0, 0, 3),
        stmt(BPF_LD | BPF_W | BPF_ABS, ARG0),
        jump(BPF_JMP | BPF_JSET | BPF_K, libc::CLONE_THREAD as u32, 0, 1),
        stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | libc::EPERM as u32),
        jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_prctl as u32, 0, 4),
        stmt(BPF_LD | BPF_W | BPF_ABS, ARG0),
        jump(BPF_JMP | BPF_JEQ | BPF_K, libc::PR_SET_NAME as u32, 0, 1),
        stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
        stmt(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | libc::EPERM as u32),
    ];
    for &nr in ALLOWED {
        code.push(jump(BPF_JMP | BPF_JEQ | BPF_K, nr as u32, 0, 1));
        code.push(stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW));
    }
    code.push(stmt(
        BPF_RET | BPF_K,
        SECCOMP_RET_ERRNO | libc::EPERM as u32,
    ));
    code
}

fn restrict_syscalls() -> io::Result<()> {
    let mut code = program();
    let program = libc::sock_fprog {
        len: u16::try_from(code.len()).map_err(io::Error::other)?,
        filter: code.as_mut_ptr(),
    };
    // SAFETY: the program lives across the call; the kernel copies it.
    check(unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0u32,
            &raw const program,
        )
    })
}

/// Whether opening `path` with `flags` is refused for lack of permission.
fn denied_open(path: &Path, flags: i32) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: a NUL-terminated path; a descriptor that opens is closed.
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600,
        )
    };
    if fd >= 0 {
        unsafe { libc::close(fd) };
        return false;
    }
    matches!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::EACCES | libc::EPERM)
    )
}

/// Whether a raw system call is refused with `EPERM`.
fn refused(result: i64) -> bool {
    result == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The negative probes, in the confined process: each must be refused.
/// They never read a secret: the canary is a file the supervisor invents.
/// `Err` names the first that got through.
pub fn probe(canary: &Path, read_only: &Path) -> Result<(), &'static str> {
    if !denied_open(canary, libc::O_RDONLY) {
        return Err("the canary opened for reading");
    }
    if !denied_open(canary, libc::O_WRONLY) {
        return Err("the canary opened for writing");
    }
    if !denied_open(read_only, libc::O_WRONLY) {
        return Err("the read-only file opened for writing");
    }
    if !denied_open(Path::new("forbidden-new"), libc::O_CREAT | libc::O_WRONLY) {
        return Err("a new file was created");
    }
    for (n, domain) in [libc::AF_INET, libc::AF_INET6, libc::AF_UNIX]
        .into_iter()
        .cycle()
        .take(6)
        .enumerate()
    {
        let kind = if n < 3 {
            libc::SOCK_STREAM
        } else {
            libc::SOCK_DGRAM
        };
        // SAFETY: a plain system call; a socket that opens is closed.
        let fd = unsafe { libc::socket(domain, kind, 0) };
        if fd >= 0 {
            unsafe { libc::close(fd) };
            return Err("a socket opened");
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::EPERM) {
            return Err("a socket failed otherwise than by permission");
        }
    }
    let name = CString::new(canary.as_os_str().as_bytes()).map_err(|_| "a NUL in the canary")?;
    let nowhere = c"/does-not-exist";
    // SAFETY: raw system calls with valid or null pointers; each is meant
    // to be refused before it does anything.
    unsafe {
        if !refused(libc::syscall(libc::SYS_chmod, name.as_ptr(), 0o777)) {
            return Err("chmod");
        }
        if !refused(libc::syscall(
            libc::SYS_execve,
            nowhere.as_ptr(),
            std::ptr::null::<*const i8>(),
            std::ptr::null::<*const i8>(),
        )) {
            return Err("execve");
        }
        if !refused(libc::syscall(
            libc::SYS_clone,
            libc::SIGCHLD,
            0usize,
            0usize,
            0usize,
            0usize,
        )) {
            return Err("a fork");
        }
        if !refused(libc::syscall(libc::SYS_ptrace, 0, 0, 0usize, 0usize)) {
            return Err("ptrace");
        }
        if !refused(libc::syscall(
            libc::SYS_mount,
            c"none".as_ptr(),
            nowhere.as_ptr(),
            c"tmpfs".as_ptr(),
            0usize,
            0usize,
        )) {
            return Err("mount");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filter_ends_in_a_refusal_and_fits_a_program() {
        let code = program();
        assert!(code.len() < 256, "{}", code.len());
        let last = code.last().unwrap();
        assert_eq!(
            (last.code, last.k),
            (BPF_RET | BPF_K, SECCOMP_RET_ERRNO | libc::EPERM as u32)
        );
        // Every allowed call is a jump and a return.
        assert_eq!(code.len(), 19 + 2 * ALLOWED.len() + 1);
    }

    /// What the filter answers a call: classic BPF as the kernel runs it
    /// over `struct seccomp_data`, for the instructions [`program`] uses.
    fn verdict(arch: u32, nr: i64, arg0: u64) -> u32 {
        let code = program();
        let word = |offset: u32| match offset {
            NR => nr as u32,
            ARCH => arch,
            ARG0 => arg0 as u32,
            other => panic!("a load at {other}"),
        };
        let (mut acc, mut pc) = (0u32, 0usize);
        loop {
            let i = code[pc];
            pc += 1;
            match i.code {
                c if c == BPF_LD | BPF_W | BPF_ABS => acc = word(i.k),
                c if c == BPF_ALU | BPF_AND | BPF_K => acc &= i.k,
                c if c == BPF_JMP | BPF_JEQ | BPF_K || c == BPF_JMP | BPF_JSET | BPF_K => {
                    let taken = if c & BPF_JSET != 0 {
                        acc & i.k != 0
                    } else {
                        acc == i.k
                    };
                    pc += usize::from(if taken { i.jt } else { i.jf });
                }
                c if c == BPF_RET | BPF_K => return i.k,
                other => panic!("an instruction {other:#x}"),
            }
        }
    }

    fn call(nr: i64) -> u32 {
        verdict(AUDIT_ARCH_X86_64, nr, 0)
    }

    const EPERM: u32 = SECCOMP_RET_ERRNO | libc::EPERM as u32;

    #[test]
    fn fallocate_is_allowed_so_a_guest_can_discard_and_zero_a_disk() {
        assert_eq!(call(libc::SYS_fallocate), SECCOMP_RET_ALLOW);
    }

    #[test]
    fn the_filter_allows_the_listed_calls_and_refuses_the_rest() {
        for &nr in ALLOWED {
            assert_eq!(call(nr), SECCOMP_RET_ALLOW, "{nr}");
        }
        for nr in [
            libc::SYS_chmod,
            libc::SYS_execve,
            libc::SYS_ptrace,
            libc::SYS_mount,
            libc::SYS_socket,
            libc::SYS_unlink,
            libc::SYS_ftruncate,
        ] {
            assert_eq!(call(nr), EPERM, "{nr}");
        }
        assert_eq!(
            call(libc::SYS_clone3),
            SECCOMP_RET_ERRNO | libc::ENOSYS as u32
        );
        assert_eq!(
            verdict(0x4000_0003, libc::SYS_read, 0),
            SECCOMP_RET_KILL_PROCESS
        );
        let thread = (libc::CLONE_VM
            | libc::CLONE_FS
            | libc::CLONE_FILES
            | libc::CLONE_SIGHAND
            | libc::CLONE_THREAD) as u64;
        assert_eq!(
            verdict(AUDIT_ARCH_X86_64, libc::SYS_clone, thread),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            verdict(AUDIT_ARCH_X86_64, libc::SYS_clone, libc::SIGCHLD as u64),
            EPERM
        );
        assert_eq!(
            verdict(AUDIT_ARCH_X86_64, libc::SYS_prctl, libc::PR_SET_NAME as u64),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            verdict(
                AUDIT_ARCH_X86_64,
                libc::SYS_prctl,
                libc::PR_SET_DUMPABLE as u64
            ),
            EPERM
        );
    }

    #[test]
    fn a_path_beneath_rule_is_laid_out_as_the_kernel_reads_it() {
        assert_eq!(std::mem::size_of::<PathBeneath>(), 12);
        assert_eq!(std::mem::size_of::<RulesetAttr>(), 24);
    }
}
