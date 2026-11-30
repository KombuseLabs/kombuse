//! What running a VM needs on this machine, whether each need is met, and
//! what fixes it when it is not. A backend lists its own needs from these
//! pieces; the checks look and change nothing. A [`Report`] gathers a
//! backend's checks with the one reason a user interface shows
//! (`microvm-doctor/1`).

use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::Artifact;
use crate::backend::BackendId;
use crate::e2fsprogs::{E2fsprogs, MKE2FS_MIN};

/// The format of a [`Report`].
pub const REPORT_FORMAT: &str = "microvm-doctor/1";

/// One need, and how it stands.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    /// What is needed, for people: `/dev/kvm, readable and writable`.
    pub need: String,
    /// Whether this machine has it.
    pub met: bool,
    /// Whether only some runs need it, so that a run works without it.
    pub optional: bool,
    /// When met, what was found; otherwise what fixes it.
    pub detail: String,
}

impl Check {
    /// A need that is met, with what was found.
    pub fn met(need: impl Into<String>, detail: impl Into<String>) -> Check {
        Check {
            need: need.into(),
            met: true,
            optional: false,
            detail: detail.into(),
        }
    }

    /// A need that is not met, with what fixes it.
    pub fn unmet(need: impl Into<String>, fix: impl Into<String>) -> Check {
        Check {
            need: need.into(),
            met: false,
            optional: false,
            detail: fix.into(),
        }
    }

    /// The same check, needed only by some runs.
    pub fn optional(mut self) -> Check {
        self.optional = true;
        self
    }
}

/// Whether every check that is not optional is met.
pub fn all_met(checks: &[Check]) -> bool {
    checks.iter().all(|check| check.met || check.optional)
}

/// A backend's checks on this host, and whether it is ready
/// (`microvm-doctor/1`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// [`REPORT_FORMAT`].
    pub format: String,
    /// The backend checked.
    pub backend: BackendId,
    /// This host, as [`host_name`] names it.
    pub host: String,
    /// Whether every need that is not optional is met.
    pub ready: bool,
    /// When it is not ready, why, in one line for a user interface: the
    /// first need that is not met and what fixes it.
    pub reason: Option<String>,
    /// Every check, in the order they are best read.
    pub checks: Vec<Check>,
}

impl Report {
    /// The report of `checks` for `backend` on this host.
    pub fn new(backend: BackendId, checks: Vec<Check>) -> Report {
        let reason = checks
            .iter()
            .find(|check| !check.met && !check.optional)
            .map(|check| format!("{}: {}", check.need, check.detail));
        Report {
            format: REPORT_FORMAT.into(),
            backend,
            host: host_name(),
            ready: reason.is_none(),
            reason,
            checks,
        }
    }
}

/// This host as an operating system and an architecture, as Rust names
/// them: `linux-x86_64`, `macos-aarch64`.
pub fn host_name() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Whether `backend` runs on this host at all: Firecracker on Linux on
/// x86_64, libkrun there and on macOS with Apple Silicon (the kernels and
/// the guest init are built for those).
pub fn host(backend: BackendId) -> Check {
    let need = format!("a host {backend} runs on");
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let found = format!("{os} on {arch}");
    match (backend, os, arch) {
        (BackendId::Firecracker, "linux", "x86_64")
        | (BackendId::Libkrun, "linux", "x86_64")
        | (BackendId::Libkrun, "macos", "aarch64") => Check::met(need, found),
        (BackendId::Firecracker, "macos", _) => Check::unmet(
            need,
            format!(
                "this is {found}: Firecracker runs on Linux on x86_64 only; on a Mac, use libkrun"
            ),
        ),
        (BackendId::Firecracker, _, _) => Check::unmet(
            need,
            format!("this is {found}: Firecracker runs on Linux on x86_64 only"),
        ),
        (BackendId::Libkrun, _, _) => Check::unmet(
            need,
            format!(
                "this is {found}: libkrun runs VMs here on Linux on x86_64 and on macOS with Apple Silicon only"
            ),
        ),
        #[cfg(any(test, feature = "fake"))]
        (BackendId::Fake, _, _) => Check::met(need, found),
    }
}

/// The e2fsprogs programs the drives are made and read with: the pinned
/// ones, each with its pinned bytes and `mke2fs` new enough, or else those
/// of `PATH`. macOS has none of its own.
pub fn e2fsprogs(pinned: Option<&E2fsprogs>) -> Vec<Check> {
    let build = "`microvm build e2fsprogs` builds them from the pinned source; name them in the setup's `e2fsprogs`";
    let Some(pinned) = pinned else {
        let fix = if cfg!(target_os = "macos") {
            format!("macOS has no e2fsprogs: {build}")
        } else {
            "install e2fsprogs, or put the directory that holds it (often /usr/sbin) on PATH".into()
        };
        let mut checks = vec![program_at_least("mke2fs", "-V", &MKE2FS_MIN, &fix)];
        checks.extend(
            [
                ("debugfs", "which reads the job drive back"),
                ("e2fsck", "which checks the job drive"),
                ("resize2fs", "which shrinks a kept upper layer"),
            ]
            .map(|(name, does)| match version_line(name, "-V") {
                Some(line) => Check::met(name, line),
                None => Check::unmet(name, format!("{name} not found, {does}: {fix}")),
            }),
        );
        return checks;
    };
    let mut checks = Vec::new();
    for (name, pin) in pinned.pins() {
        let check = artifact(name, Some(pin), build);
        if check.met && name == "mke2fs" {
            checks.push(pinned_at_least(name, &pin.path, &MKE2FS_MIN, build));
        } else {
            checks.push(check);
        }
    }
    checks
}

/// `mksquashfs`, which packs images and layers: the pinned one with its
/// pinned bytes, or the one of `PATH`.
pub fn mksquashfs(pinned: Option<&Artifact>) -> Check {
    let fix = if cfg!(target_os = "macos") {
        "install squashfs-tools (Homebrew's `squashfs`) and pin its mksquashfs in the setup's `mksquashfs`"
    } else {
        "install squashfs-tools, which packs images and layers, or pin its mksquashfs in the setup's `mksquashfs`"
    };
    match pinned {
        Some(pin) => {
            let check = artifact("mksquashfs", Some(pin), fix);
            if !check.met {
                return check;
            }
            match Command::new(&pin.path).arg("-version").output() {
                Ok(_) => check,
                Err(err) => Check::unmet(
                    "mksquashfs",
                    format!("{} does not start: {err}: {fix}", pin.path.display()),
                ),
            }
        }
        None => match version_line("mksquashfs", "-version") {
            Some(line) => Check::met("mksquashfs", line),
            None => Check::unmet("mksquashfs", format!("mksquashfs not found: {fix}")),
        },
    }
}

/// A pinned program at least `min`, started by its path.
fn pinned_at_least(name: &str, path: &Path, min: &[u32], fix: &str) -> Check {
    let min_text = min.iter().map(u32::to_string).collect::<Vec<_>>().join(".");
    let need = format!("{name} {min_text} or newer");
    let line = Command::new(path).arg("-V").output().ok().map(|output| {
        let text = if output.stdout.is_empty() {
            output.stderr
        } else {
            output.stdout
        };
        String::from_utf8_lossy(&text)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_owned()
    });
    match line.as_deref().map(|line| (line, version(line))) {
        Some((line, Some(found))) if found.as_slice() >= min => {
            Check::met(need, format!("{line} at {}", path.display()))
        }
        Some((line, _)) => Check::unmet(need, format!("{} says `{line}`: {fix}", path.display())),
        None => Check::unmet(need, format!("{} does not start: {fix}", path.display())),
    }
}

/// An x86_64 machine: the pinned kernels and VMMs are built for it.
/// Firecracker's checks name the host with [`host`] now, which also says
/// which operating system.
pub fn x86_64() -> Check {
    let need = "an x86_64 machine";
    match std::env::consts::ARCH {
        "x86_64" => Check::met(need, "x86_64"),
        other => Check::unmet(need, format!("this is {other}; VMs run on x86_64 only")),
    }
}

/// `/dev/kvm`, opened for reading and writing. Opening it is the test:
/// access may come from a group or from an access control list, and only
/// the open says which applies.
pub fn kvm() -> Check {
    let need = "/dev/kvm, readable and writable";
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
    {
        Ok(_) => Check::met(need, "opened"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Check::unmet(
            need,
            "there is no /dev/kvm: turn on virtualization in the firmware, or load the kvm module",
        ),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Check::unmet(
            need,
            "you may not open it: add yourself to the group that owns it (usually kvm), then log in again",
        ),
        Err(err) => Check::unmet(need, format!("cannot open it: {err}")),
    }
}

/// What runs a VM on this machine: `/dev/kvm` on Linux ([`kvm`]), the
/// Hypervisor framework on macOS, which the kernel reports as
/// `kern.hv_support`. On macOS the program that starts the VM must also be
/// signed with the entitlement `com.apple.security.hypervisor`; that is a
/// property of a program, not of the machine, and is not checked here.
pub fn hypervisor() -> Check {
    #[cfg(target_os = "macos")]
    {
        let need = "the Hypervisor framework";
        let mut supported: libc::c_int = 0;
        let mut size = std::mem::size_of::<libc::c_int>();
        // SAFETY: a NUL-terminated name, and a buffer of the size named.
        let read = unsafe {
            libc::sysctlbyname(
                c"kern.hv_support".as_ptr(),
                (&raw mut supported).cast(),
                &raw mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        match (read, supported) {
            (0, 1) => Check::met(need, "kern.hv_support is 1"),
            (0, _) => Check::unmet(
                need,
                "this Mac does not support it (kern.hv_support is 0): a VM needs Apple Silicon, or an Intel Mac with VT-x, and no VM around this system that hides it",
            ),
            _ => Check::unmet(
                need,
                format!(
                    "cannot read kern.hv_support: {}",
                    std::io::Error::last_os_error()
                ),
            ),
        }
    }
    #[cfg(not(target_os = "macos"))]
    kvm()
}

/// A pinned file named `need`: there, with its pinned bytes. `fix` says
/// what makes it.
pub fn artifact(need: &str, artifact: Option<&Artifact>, fix: &str) -> Check {
    let Some(artifact) = artifact else {
        return Check::unmet(need, format!("none is set up: {fix}"));
    };
    if let Err(err) = artifact.check() {
        return Check::unmet(need, format!("{err}: {fix}"));
    }
    match crate::hash::sha256_file(&artifact.path) {
        Ok(found) if found == artifact.sha256 => {
            Check::met(need, artifact.path.display().to_string())
        }
        Ok(_) => Check::unmet(
            need,
            format!("{} is not the pinned file: {fix}", artifact.path.display()),
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Check::unmet(
            need,
            format!("{} is not there: {fix}", artifact.path.display()),
        ),
        Err(err) => Check::unmet(
            need,
            format!("cannot read {}: {err}", artifact.path.display()),
        ),
    }
}

/// A program that has to be there, found by `name flag` starting; `what`
/// names what installs it and what it is for.
pub fn program(name: &str, flag: &str, what: &str) -> Check {
    match version_line(name, flag) {
        Some(line) => Check::met(name, line),
        None => Check::unmet(name, format!("{name} not found: install {what}")),
    }
}

/// A program at least `min`, read from the first version on its first
/// line; `fix` says what installs it.
pub fn program_at_least(name: &str, flag: &str, min: &[u32], fix: &str) -> Check {
    let min_text = min.iter().map(u32::to_string).collect::<Vec<_>>().join(".");
    let need = format!("{name} {min_text} or newer");
    let Some(line) = version_line(name, flag) else {
        return Check::unmet(need, format!("{name} not found: {fix}"));
    };
    match version(&line) {
        Some(found) if found.as_slice() >= min => Check::met(need, line),
        Some(_) => Check::unmet(need, format!("found {line}: {fix}")),
        None => Check::unmet(
            need,
            format!("cannot read the version of {name} from `{line}`: {fix}"),
        ),
    }
}

/// The first line `name flag` prints on standard output, or else on
/// standard error; `None` when the program does not start.
pub fn version_line(name: &str, flag: &str) -> Option<String> {
    let output = Command::new(name).arg(flag).output().ok()?;
    let text = if output.stdout.is_empty() {
        output.stderr
    } else {
        output.stdout
    };
    let text = String::from_utf8_lossy(&text);
    Some(text.lines().next().unwrap_or("").trim().to_owned())
}

/// The first word of `line` that is a version, `1.47.2` in
/// `mke2fs 1.47.2 (1-Jan-2025)`, as its numbers.
pub fn version(line: &str) -> Option<Vec<u32>> {
    line.split_whitespace().find_map(|word| {
        let numbers: Option<Vec<u32>> = word.split('.').map(|part| part.parse().ok()).collect();
        numbers.filter(|numbers| numbers.len() >= 2)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_from_the_programs_first_lines() {
        assert_eq!(version("mke2fs 1.47.2 (1-Jan-2025)"), Some(vec![1, 47, 2]));
        assert_eq!(
            version("mksquashfs version 4.7.5 (2026/03/01)"),
            Some(vec![4, 7, 5])
        );
        assert_eq!(version("tar (GNU tar) 1.35"), Some(vec![1, 35]));
        assert_eq!(version("no version here 7"), None);
    }

    #[test]
    fn versions_compare_number_by_number() {
        let min: &[u32] = &[1, 47, 1];
        assert!(version("mke2fs 1.47.2 (1-Jan-2025)").unwrap().as_slice() >= min);
        assert!(version("mke2fs 1.47.1 (20-May-2024)").unwrap().as_slice() >= min);
        assert!(version("mke2fs 1.46.5 (30-Dec-2021)").unwrap().as_slice() < min);
        assert!(version("mke2fs 1.100.0 (1-Jan-2030)").unwrap().as_slice() >= min);
    }

    #[test]
    fn an_artifact_is_met_only_with_its_pinned_bytes_and_the_fix_is_named() {
        let temp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(temp.path())
            .unwrap()
            .join("initramfs");
        std::fs::write(&path, b"archive").unwrap();
        let mut pin = Artifact {
            path: path.clone(),
            version: None,
            sha256: crate::hash::sha256_bytes(b"archive"),
        };
        assert!(artifact("the initramfs", Some(&pin), "build it").met);
        pin.sha256 = "0".repeat(64);
        let check = artifact("the initramfs", Some(&pin), "build it");
        assert!(
            !check.met && check.detail.ends_with("build it"),
            "{check:?}"
        );
        let check = artifact("the initramfs", None, "build it");
        assert!(
            !check.met && check.detail.contains("none is set up"),
            "{check:?}"
        );
        std::fs::remove_file(&path).unwrap();
        pin.sha256 = crate::hash::sha256_bytes(b"archive");
        assert!(!artifact("the initramfs", Some(&pin), "build it").met);
    }

    #[test]
    fn the_hypervisor_check_names_this_systems_own() {
        let check = hypervisor();
        if cfg!(target_os = "macos") {
            assert_eq!(check.need, "the Hypervisor framework");
        } else {
            assert_eq!(check.need, "/dev/kvm, readable and writable");
        }
        // Met or not, it says what was found or what fixes it.
        assert!(!check.detail.is_empty());
    }

    #[test]
    fn a_backend_runs_only_on_the_hosts_it_is_built_for() {
        let firecracker = host(BackendId::Firecracker);
        let libkrun = host(BackendId::Libkrun);
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => assert!(firecracker.met && libkrun.met),
            ("macos", "aarch64") => {
                assert!(!firecracker.met && libkrun.met);
                assert!(
                    firecracker.detail.contains("use libkrun"),
                    "{firecracker:?}"
                );
            }
            _ => assert!(!firecracker.met && !libkrun.met),
        }
        assert_eq!(firecracker.need, "a host firecracker runs on");
    }

    #[test]
    fn a_report_gives_the_first_unmet_need_as_its_reason() {
        let report = Report::new(
            BackendId::Libkrun,
            vec![
                Check::met("a", "found"),
                Check::unmet("fence", "install fence").optional(),
                Check::unmet("the kernel", "build it"),
                Check::unmet("the worker", "build it too"),
            ],
        );
        assert!(!report.ready);
        assert_eq!(report.reason.as_deref(), Some("the kernel: build it"));
        assert_eq!(report.format, REPORT_FORMAT);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["backend"], "libkrun");
        assert_eq!(serde_json::from_value::<Report>(json).unwrap(), report);
        let ready = Report::new(BackendId::Libkrun, vec![Check::met("a", "found")]);
        assert!(ready.ready && ready.reason.is_none());
    }

    #[test]
    fn pinned_e2fsprogs_are_checked_by_their_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let pin = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, name).unwrap();
            Artifact {
                path,
                version: None,
                sha256: crate::hash::sha256_bytes(name.as_bytes()),
            }
        };
        let mut pinned = E2fsprogs {
            mke2fs: pin("mke2fs"),
            e2fsck: pin("e2fsck"),
            debugfs: pin("debugfs"),
            resize2fs: pin("resize2fs"),
        };
        pinned.debugfs.sha256 = "0".repeat(64);
        let checks = e2fsprogs(Some(&pinned));
        assert_eq!(checks.len(), 4);
        // mke2fs is no program here, so its version cannot be read.
        assert!(
            !checks[0].met && checks[0].need.starts_with("mke2fs 1.47.1"),
            "{:?}",
            checks[0]
        );
        assert!(checks[1].met, "{:?}", checks[1]);
        assert!(
            !checks[2].met && checks[2].detail.contains("not the pinned file"),
            "{:?}",
            checks[2]
        );
        assert!(e2fsprogs(None).len() == 4);
    }

    #[test]
    fn optional_needs_do_not_keep_a_machine_from_being_ready() {
        let checks = [
            Check::met("a", "found"),
            Check::unmet("b", "install b").optional(),
        ];
        assert!(all_met(&checks));
        assert!(!all_met(&[Check::unmet("c", "install c")]));
    }
}
