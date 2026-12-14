//! The syscall filter: a seccomp program installed inside the box, just
//! before the command starts, for the command and everything it starts.
//!
//! It refuses the calls a coding agent has no use for and that widen the
//! kernel's attack surface or reach past the box:
//!
//! - **EPERM**: loading kernel modules and BPF programs, `ptrace` and
//!   reading other processes' memory, keyrings, mounting and
//!   `pivot_root`, setting the clock, swap, reboot, `perf_event_open`,
//!   `userfaultfd`, opening files by handle, `kcmp`, `syslog`, quotas;
//!   `setns`, and `clone`/`unshare` with a namespace flag (new namespaces
//!   inside the box); `ioctl(TIOCSTI)`, which types into a terminal.
//! - **ENOSYS**: `io_uring_*` and `clone3`, so that libraries fall back to
//!   threads and `clone`, as they do in Docker's default profile.
//! - Any other architecture than the one fence was built for, and x32
//!   calls on x86_64: the process is killed.
//!
//! `syscalls.allow` lets single names of this list through. Besides the
//! syscall names it knows `namespaces` (the namespace flags of `clone` and
//! `unshare`, and `setns`) and `tiocsti`.

#[cfg(target_os = "linux")]
use std::io;

#[cfg(target_os = "linux")]
const BPF_LD: u16 = 0x00;
#[cfg(target_os = "linux")]
const BPF_W: u16 = 0x00;
#[cfg(target_os = "linux")]
const BPF_ABS: u16 = 0x20;
#[cfg(target_os = "linux")]
const BPF_JMP: u16 = 0x05;
#[cfg(target_os = "linux")]
const BPF_JEQ: u16 = 0x10;
#[cfg(target_os = "linux")]
const BPF_JGE: u16 = 0x30;
#[cfg(target_os = "linux")]
const BPF_JSET: u16 = 0x40;
#[cfg(target_os = "linux")]
const BPF_K: u16 = 0x00;
#[cfg(target_os = "linux")]
const BPF_RET: u16 = 0x06;

#[cfg(target_os = "linux")]
const RET_KILL_PROCESS: u32 = 0x8000_0000;
#[cfg(target_os = "linux")]
const RET_ERRNO: u32 = 0x0005_0000;
#[cfg(target_os = "linux")]
const RET_ALLOW: u32 = 0x7fff_0000;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[cfg(target_os = "linux")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
#[cfg(target_os = "linux")]
const AUDIT_ARCH: u32 = 0xc000_00b7;

/// Offsets into `struct seccomp_data`.
#[cfg(target_os = "linux")]
const OFF_NR: u32 = 0;
#[cfg(target_os = "linux")]
const OFF_ARCH: u32 = 4;
#[cfg(target_os = "linux")]
fn off_arg_low(i: u32) -> u32 {
    16 + 8 * i
}

#[cfg(target_os = "linux")]
const CLONE_NS: u32 = (libc::CLONE_NEWNS
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET) as u32;
#[cfg(target_os = "linux")]
const CLONE_NEWTIME: u32 = 0x80;

/// Each call by name and, on Linux, its number. Off Linux (`fence proxy` on
/// macOS) only the names are needed, to check a policy's `syscalls.allow`.
#[cfg(target_os = "linux")]
macro_rules! calls {
    ($($name:ident),* $(,)?) => {
        &[$((stringify!($name), libc::$name as i64)),*]
    };
}
#[cfg(not(target_os = "linux"))]
macro_rules! calls {
    ($($name:ident),* $(,)?) => {
        &[$((stringify!($name), 0)),*]
    };
}

/// Refused with EPERM, on every architecture fence builds for.
const EPERM_COMMON: &[(&str, i64)] = calls![
    SYS_acct,
    SYS_add_key,
    SYS_bpf,
    SYS_clock_adjtime,
    SYS_clock_settime,
    SYS_delete_module,
    SYS_finit_module,
    SYS_fsconfig,
    SYS_fsmount,
    SYS_fsopen,
    SYS_fspick,
    SYS_init_module,
    SYS_kcmp,
    SYS_kexec_file_load,
    SYS_kexec_load,
    SYS_keyctl,
    SYS_lookup_dcookie,
    SYS_mount,
    SYS_mount_setattr,
    SYS_move_mount,
    SYS_name_to_handle_at,
    SYS_open_by_handle_at,
    SYS_open_tree,
    SYS_perf_event_open,
    SYS_pivot_root,
    SYS_process_vm_readv,
    SYS_process_vm_writev,
    SYS_ptrace,
    SYS_quotactl,
    SYS_reboot,
    SYS_request_key,
    SYS_settimeofday,
    SYS_swapoff,
    SYS_swapon,
    SYS_syslog,
    SYS_umount2,
    SYS_userfaultfd,
    SYS_vhangup,
];

#[cfg(target_arch = "x86_64")]
const EPERM_ARCH: &[(&str, i64)] = calls![
    SYS_ioperm,
    SYS_iopl,
    SYS_nfsservctl,
    SYS_sysfs,
    SYS__sysctl,
    SYS_uselib,
    SYS_ustat,
];
#[cfg(target_arch = "aarch64")]
const EPERM_ARCH: &[(&str, i64)] = &[];

/// Refused with ENOSYS: callers fall back.
const ENOSYS: &[(&str, i64)] = calls![
    SYS_io_uring_setup,
    SYS_io_uring_enter,
    SYS_io_uring_register,
    SYS_clone3,
];

/// The names `syscalls.allow` accepts.
pub fn names() -> Vec<&'static str> {
    let mut n: Vec<&str> = EPERM_COMMON
        .iter()
        .chain(EPERM_ARCH)
        .chain(ENOSYS)
        .map(|(name, _)| name.trim_start_matches("SYS_"))
        .collect();
    n.extend(["namespaces", "tiocsti"]);
    n.sort();
    n
}

pub fn known(name: &str) -> bool {
    names().contains(&name)
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum To {
    Next,
    Label(usize),
}

#[cfg(target_os = "linux")]
struct Asm {
    code: Vec<(u16, u32, To, To)>,
    labels: Vec<Option<usize>>,
}

#[cfg(target_os = "linux")]
impl Asm {
    fn new() -> Self {
        Asm {
            code: Vec::new(),
            labels: Vec::new(),
        }
    }
    fn label(&mut self) -> usize {
        self.labels.push(None);
        self.labels.len() - 1
    }
    fn place(&mut self, l: usize) {
        self.labels[l] = Some(self.code.len());
    }
    fn stmt(&mut self, code: u16, k: u32) {
        self.code.push((code, k, To::Next, To::Next));
    }
    fn jump(&mut self, op: u16, k: u32, jt: To, jf: To) {
        self.code.push((BPF_JMP | op | BPF_K, k, jt, jf));
    }
    fn finish(self) -> Vec<libc::sock_filter> {
        let at = |i: usize, to: To| -> u8 {
            match to {
                To::Next => 0,
                To::Label(l) => {
                    let target = self.labels[l].expect("every label is placed");
                    assert!(target > i, "a jump of the filter goes forward");
                    u8::try_from(target - i - 1).expect("a jump of the filter is short")
                }
            }
        };
        self.code
            .iter()
            .enumerate()
            .map(|(i, &(code, k, jt, jf))| libc::sock_filter {
                code,
                jt: at(i, jt),
                jf: at(i, jf),
                k,
            })
            .collect()
    }
}

/// The filter, with the names in `allow` let through.
#[cfg(target_os = "linux")]
pub fn program(allow: &[String]) -> Vec<libc::sock_filter> {
    let allowed = |name: &str| allow.iter().any(|a| a == name.trim_start_matches("SYS_"));
    let mut a = Asm::new();
    let (eperm, enosys, kill) = (a.label(), a.label(), a.label());
    let (clone, unshare, ioctl) = (a.label(), a.label(), a.label());
    let namespaces = allowed("namespaces");

    a.stmt(BPF_LD | BPF_W | BPF_ABS, OFF_ARCH);
    a.jump(BPF_JEQ, AUDIT_ARCH, To::Next, To::Label(kill));
    a.stmt(BPF_LD | BPF_W | BPF_ABS, OFF_NR);
    #[cfg(target_arch = "x86_64")]
    a.jump(BPF_JGE, 0x4000_0000, To::Label(kill), To::Next);
    if !namespaces {
        a.jump(BPF_JEQ, libc::SYS_clone as u32, To::Label(clone), To::Next);
        a.jump(
            BPF_JEQ,
            libc::SYS_unshare as u32,
            To::Label(unshare),
            To::Next,
        );
        a.jump(BPF_JEQ, libc::SYS_setns as u32, To::Label(eperm), To::Next);
    }
    if !allowed("tiocsti") {
        a.jump(BPF_JEQ, libc::SYS_ioctl as u32, To::Label(ioctl), To::Next);
    }
    for (name, nr) in EPERM_COMMON.iter().chain(EPERM_ARCH) {
        if !allowed(name) {
            a.jump(BPF_JEQ, *nr as u32, To::Label(eperm), To::Next);
        }
    }
    for (name, nr) in ENOSYS {
        // `clone3` reads flags from a pointer-borne struct that BPF cannot inspect,
        // so naming `clone3` must never lift the namespace gate unless `namespaces`
        // itself is explicitly allowed.
        let gated = *name == "SYS_clone3" && !namespaces;
        if !allowed(name) || gated {
            a.jump(BPF_JEQ, *nr as u32, To::Label(enosys), To::Next);
        }
    }
    a.stmt(BPF_RET | BPF_K, RET_ALLOW);

    // Every block returns on its own: BPF jumps only forward.
    a.place(clone);
    a.stmt(BPF_LD | BPF_W | BPF_ABS, off_arg_low(0));
    a.jump(BPF_JSET, CLONE_NS, To::Label(eperm), To::Next);
    a.stmt(BPF_RET | BPF_K, RET_ALLOW);
    a.place(unshare);
    a.stmt(BPF_LD | BPF_W | BPF_ABS, off_arg_low(0));
    a.jump(
        BPF_JSET,
        CLONE_NS | CLONE_NEWTIME,
        To::Label(eperm),
        To::Next,
    );
    a.stmt(BPF_RET | BPF_K, RET_ALLOW);
    a.place(ioctl);
    a.stmt(BPF_LD | BPF_W | BPF_ABS, off_arg_low(1));
    a.jump(BPF_JEQ, libc::TIOCSTI as u32, To::Label(eperm), To::Next);
    // TIOCLINUX (e.g. TIOCL_PASTE) injects input into a virtual console like TIOCSTI.
    a.jump(BPF_JEQ, libc::TIOCLINUX as u32, To::Label(eperm), To::Next);
    a.stmt(BPF_RET | BPF_K, RET_ALLOW);

    a.place(eperm);
    a.stmt(BPF_RET | BPF_K, RET_ERRNO | libc::EPERM as u32);
    a.place(enosys);
    a.stmt(BPF_RET | BPF_K, RET_ERRNO | libc::ENOSYS as u32);
    a.place(kill);
    a.stmt(BPF_RET | BPF_K, RET_KILL_PROCESS);
    a.finish()
}

/// Installs the filter on the calling thread, after setting
/// `no_new_privs`; it holds for everything the thread executes.
#[cfg(target_os = "linux")]
pub fn install(allow: &[String]) -> io::Result<()> {
    let mut filter = program(allow);
    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: prctl with valid arguments; `prog` points into `filter`, which
    // outlives the call, and the kernel copies the program.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &prog as *const libc::sock_fprog,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn program_assembles() {
        let p = program(&[]);
        assert!(p.len() > 50 && p.len() < 200);
        assert_eq!(p.last().unwrap().k, RET_KILL_PROCESS);
        let fewer = program(&["ptrace".into(), "namespaces".into(), "clone3".into()]);
        assert_eq!(fewer.len(), p.len() - 5);
    }

    #[test]
    fn names_are_known() {
        assert!(known("ptrace"));
        assert!(known("namespaces"));
        assert!(known("io_uring_setup"));
        assert!(!known("read"));
        assert!(!known("SYS_ptrace"));
    }

    /// The filter as the kernel runs it, in a child process: `unshare`
    /// with a namespace flag is refused, other calls are not.
    #[cfg(target_os = "linux")]
    #[test]
    fn filter_refuses_in_a_child() {
        program(&[]);
        // SAFETY: fork in a test; the child only makes raw syscalls and
        // exits with _exit.
        unsafe {
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                if install(&[]).is_err() {
                    libc::_exit(10);
                }
                let r = libc::unshare(libc::CLONE_NEWUSER);
                let e = *libc::__errno_location();
                if r != -1 || e != libc::EPERM {
                    libc::_exit(11);
                }
                let r = libc::syscall(libc::SYS_io_uring_setup, 1, std::ptr::null_mut::<u8>());
                let e = *libc::__errno_location();
                if r != -1 || e != libc::ENOSYS {
                    libc::_exit(12);
                }
                if libc::getpid() <= 0 {
                    libc::_exit(13);
                }
                libc::_exit(0);
            }
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
            assert!(libc::WIFEXITED(status), "status {status}");
            assert_eq!(libc::WEXITSTATUS(status), 0);
        }
    }

    #[test]
    fn clone3_stays_enosys_without_namespaces_and_tioclinux_is_filtered() {
        let prog_clone3_only = program(&["clone3".into()]);
        assert!(
            prog_clone3_only
                .iter()
                .any(|i| i.k == libc::SYS_clone3 as u32),
            "clone3 must remain gated when namespaces is not allowed"
        );
        let prog_both = program(&["clone3".into(), "namespaces".into()]);
        assert!(
            !prog_both.iter().any(|i| i.k == libc::SYS_clone3 as u32),
            "clone3 is permitted only when both clone3 and namespaces are allowed"
        );
        let prog_default = program(&[]);
        assert!(
            prog_default.iter().any(|i| i.k == libc::TIOCLINUX as u32),
            "TIOCLINUX must be blocked alongside TIOCSTI"
        );
    }
}
