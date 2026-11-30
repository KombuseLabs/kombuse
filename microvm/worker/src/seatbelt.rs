//! The worker's confinement on macOS: a Seatbelt profile the process applies
//! to itself (`sandbox_init`) after the library is loaded and before any
//! byte of the guest is read, then proved with negative probes. It fails
//! closed: a profile that cannot be applied, or a probe that gets through,
//! ends the worker before the VM starts.
//!
//! - **The profile** denies by default. It allows reading the library, the
//!   kernel, the initramfs and the named files, reading and writing the
//!   named writable files, and what a process needs to go on at all: the
//!   metadata of files, reading `sysctl` values, and information about and
//!   signals to itself. Nothing else: no other file, no new file, no
//!   network, no new process, no service of the system (`mach-lookup`), no
//!   device (`iokit-open`). libkrun on the Hypervisor framework runs under
//!   that. Files are named literally and by their real path; a path through
//!   a link (`/var`, `/tmp`) would name nothing the kernel checks, so every
//!   path is resolved first, and one that does not resolve is refused.
//! - **The address space** is limited with `RLIMIT_AS` like on Linux, but
//!   from where the process stands: a macOS process starts with hundreds of
//!   gigabytes of address space reserved, and the kernel refuses a limit
//!   below what is mapped. The limit is the size now plus the configured
//!   bytes ([`address_space_limit`]). Open descriptors are limited as on
//!   Linux. Processor time is not: under any `RLIMIT_CPU` a virtual
//!   processor of the Hypervisor framework makes no progress (seen on
//!   macOS 26.6), so the supervisor's own time limit is what ends a run.
//! - **The probes** open the canary for reading and for writing, write the
//!   read-only file, create a file, change the canary's mode and remove it,
//!   connect and bind TCP, UDP and Unix sockets, start a program, fork, and
//!   signal the supervisor; each must be refused with `EPERM` or `EACCES`.
//!
//! What this does not give, against Landlock and the syscall filter on
//! Linux: there is no filter on system calls, so a call the profile's
//! operations do not cover stays callable (a socket can be created, though
//! it can neither connect nor bind); the metadata of any file can be read;
//! and the interface is one Apple marks deprecated, with no replacement
//! that confines a process to named files.

use std::ffi::{CStr, CString, c_char, c_int};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

unsafe extern "C" {
    /// `sandbox_init(3)`: with flags 0, `profile` is the profile's text.
    fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(errorbuf: *mut c_char);
}

/// `path` as the kernel names the file: absolute, every link resolved.
fn real(path: &Path) -> io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)
        .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))?;
    let bytes = real.as_os_str().as_bytes();
    if bytes.iter().any(|b| b.is_ascii_control()) || std::str::from_utf8(bytes).is_err() {
        return Err(io::Error::other(format!(
            "{} cannot be named in a profile",
            real.display()
        )));
    }
    Ok(real)
}

/// `path`, already real, as a string of the profile's language.
fn quoted(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The profile: `read` files may be read, `write` files read and written.
/// Every path must exist; it is named by its real path.
pub fn profile(read: &[&Path], write: &[&Path]) -> io::Result<String> {
    let literals = |paths: &[&Path]| -> io::Result<String> {
        let mut out = String::new();
        for path in paths {
            out.push_str(" (literal ");
            out.push_str(&quoted(&real(path)?));
            out.push(')');
        }
        Ok(out)
    };
    let mut text = String::from("(version 1)\n(deny default)\n");
    if !read.is_empty() {
        text.push_str(&format!("(allow file-read*{})\n", literals(read)?));
    }
    if !write.is_empty() {
        text.push_str(&format!(
            "(allow file-read* file-write*{})\n",
            literals(write)?
        ));
    }
    text.push_str(
        "(allow file-read-metadata)\n\
         (allow sysctl-read)\n\
         (allow process-info* (target self))\n\
         (allow signal (target self))\n",
    );
    Ok(text)
}

/// Applies the profile to this process, for good: it cannot be widened or
/// taken off again. Descriptors that are open stay usable.
pub fn apply(read: &[&Path], write: &[&Path]) -> io::Result<()> {
    let text = CString::new(profile(read, write)?).map_err(io::Error::other)?;
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: a NUL-terminated profile; the error text, when there is one,
    // is the library's and freed with its own function.
    let applied = unsafe { sandbox_init(text.as_ptr(), 0, &raw mut error) };
    if applied == 0 {
        return Ok(());
    }
    let why = if error.is_null() {
        "sandbox_init refused the profile".to_owned()
    } else {
        // SAFETY: a C string the library allocated.
        let why = unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned();
        unsafe { sandbox_free_error(error) };
        why
    };
    Err(io::Error::other(why))
}

/// The limit on the address space that lets it grow by `grant` bytes from
/// here: this process' mapped size now, plus `grant`. `None` when the size
/// cannot be read.
pub fn address_space_limit(grant: u64) -> Option<u64> {
    // SAFETY: an all-zero value is a valid `proc_taskinfo` to be filled.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as c_int;
    // SAFETY: a buffer of the size named, for this process' own record.
    let read = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    (read == size).then(|| info.pti_virtual_size.saturating_add(grant))
}

fn refused() -> bool {
    matches!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM | libc::EACCES)
    )
}

fn denied_open(path: &Path, flags: c_int) -> bool {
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
    refused()
}

/// Whether a socket of `domain` and `kind` can reach nothing: it is not
/// made, or it is and may not bind `address` nor, with `connects`, connect
/// to it. A socket itself can be made under the profile; what it could do
/// is what is refused.
fn socket_is_useless(
    domain: c_int,
    kind: c_int,
    address: *const libc::sockaddr,
    len: usize,
    connects: bool,
) -> bool {
    // SAFETY: plain system calls on a socket made here and closed here,
    // with an address that lives across them.
    unsafe {
        let fd = libc::socket(domain, kind, 0);
        if fd < 0 {
            return refused();
        }
        let len = len as libc::socklen_t;
        let connect_refused = !connects || (libc::connect(fd, address, len) != 0 && refused());
        let bind_refused = libc::bind(fd, address, len) != 0 && refused();
        libc::close(fd);
        connect_refused && bind_refused
    }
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
    let name = CString::new(canary.as_os_str().as_bytes()).map_err(|_| "a NUL in the canary")?;
    // SAFETY: plain system calls on a NUL-terminated path; each is meant to
    // be refused before it does anything.
    unsafe {
        if libc::chmod(name.as_ptr(), 0o777) == 0 || !refused() {
            return Err("chmod");
        }
        if libc::unlink(name.as_ptr()) == 0 || !refused() {
            return Err("unlink");
        }
    }

    // SAFETY: zeroed socket addresses are valid values to fill in.
    let mut v4: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    v4.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    v4.sin_family = libc::AF_INET as libc::sa_family_t;
    v4.sin_port = 9u16.to_be();
    v4.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
    let mut v6: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
    v6.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
    v6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    v6.sin6_port = 9u16.to_be();
    v6.sin6_addr.s6_addr[15] = 1;
    let mut unix: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    unix.sun_len = std::mem::size_of::<libc::sockaddr_un>() as u8;
    unix.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (to, from) in unix.sun_path.iter_mut().zip(b"forbidden-socket") {
        *to = *from as c_char;
    }
    for kind in [libc::SOCK_STREAM, libc::SOCK_DGRAM] {
        if !socket_is_useless(
            libc::AF_INET,
            kind,
            (&raw const v4).cast(),
            std::mem::size_of::<libc::sockaddr_in>(),
            true,
        ) {
            return Err("an IPv4 socket connected or was bound");
        }
        if !socket_is_useless(
            libc::AF_INET6,
            kind,
            (&raw const v6).cast(),
            std::mem::size_of::<libc::sockaddr_in6>(),
            true,
        ) {
            return Err("an IPv6 socket connected or was bound");
        }
        // No socket listens at the name, so a connection could only fail
        // for that; binding it is what the profile has to refuse.
        if !socket_is_useless(
            libc::AF_UNIX,
            kind,
            (&raw const unix).cast(),
            std::mem::size_of::<libc::sockaddr_un>(),
            false,
        ) {
            return Err("a Unix socket was bound");
        }
    }

    let shell = c"/bin/sh";
    let argv = [shell.as_ptr().cast_mut(), std::ptr::null_mut()];
    let mut child: libc::pid_t = 0;
    // SAFETY: a program that exists, so that only the profile can refuse;
    // a child that does start is waited for. posix_spawn answers with the
    // error itself.
    let spawned = unsafe {
        libc::posix_spawn(
            &raw mut child,
            shell.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            argv.as_ptr(),
            std::ptr::null(),
        )
    };
    if spawned == 0 {
        unsafe { libc::waitpid(child, std::ptr::null_mut(), 0) };
        return Err("a program started");
    }
    if !matches!(spawned, libc::EPERM | libc::EACCES) {
        return Err("a program failed to start otherwise than by permission");
    }
    // SAFETY: a fork that is meant to be refused; a child that does exist
    // ends at once, without running anything of this process.
    unsafe {
        match libc::fork() {
            0 => libc::_exit(0),
            -1 if refused() => {}
            -1 => return Err("a fork failed otherwise than by permission"),
            child => {
                libc::waitpid(child, std::ptr::null_mut(), 0);
                return Err("a fork");
            }
        }
        // Signal 0 delivers nothing; it only asks whether a signal may be
        // sent. The supervisor is this user's own process, so only the
        // profile refuses.
        if libc::kill(libc::getppid(), 0) == 0 || !refused() {
            return Err("a signal to the supervisor");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_profile_denies_by_default_and_names_real_paths() {
        let temp = tempfile::tempdir().unwrap();
        let read = temp.path().join("kernel");
        let write = temp.path().join("job \"drive\"");
        std::fs::write(&read, b"k").unwrap();
        std::fs::write(&write, b"d").unwrap();
        let text = profile(&[&read], &[&write]).unwrap();
        assert!(text.starts_with("(version 1)\n(deny default)\n"), "{text}");
        // macOS' temporary directory lies behind a link; the profile names
        // where the files really are.
        let real_dir = std::fs::canonicalize(temp.path()).unwrap();
        assert!(text.contains(&format!(
            "(allow file-read* (literal \"{}/kernel\"))\n",
            real_dir.display()
        )));
        assert!(text.contains(&format!(
            "(allow file-read* file-write* (literal \"{}/job \\\"drive\\\"\"))\n",
            real_dir.display()
        )));
        // Nothing reaches the network, another process or the system's
        // services.
        for word in ["network", "process-exec", "process-fork", "mach", "iokit"] {
            assert!(!text.contains(word), "{word}: {text}");
        }
    }

    #[test]
    fn a_file_that_is_not_there_or_cannot_be_named_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        assert!(profile(&[&temp.path().join("missing")], &[]).is_err());
        let odd = temp.path().join("line\nbreak");
        std::fs::write(&odd, b"x").unwrap();
        assert!(profile(&[], &[&odd]).is_err());
    }

    #[test]
    fn the_address_space_limit_is_what_is_mapped_now_plus_the_grant() {
        let none = address_space_limit(0).unwrap();
        let some = address_space_limit(1 << 30).unwrap();
        // The process holds address space already, far more than a guest's.
        assert!(none > 1 << 30, "{none}");
        // Mapped size moves a little between two readings.
        assert!(some >= none + (1 << 30) - (64 << 20), "{none} {some}");
        assert!(some <= none + (1 << 30) + (64 << 20), "{none} {some}");
    }
}
