//! What a run on libkrun needs on this machine, whether each need is met,
//! and what fixes it. The checks look and change nothing: they open
//! `/dev/kvm` or read `kern.hv_support`, hash the pinned files, read the
//! kernel's header, and ask programs for their version (and on macOS
//! `codesign` for the worker's entitlements).

use std::path::Path;
use std::process::Command;

use microvm::Artifact;
use microvm::backend::BackendId;
use microvm::doctor::{self, Check};
use microvm::e2fsprogs::E2fsprogs;

use crate::libkrun::kernel;

/// The oldest fence whose `fence proxy` builds on this host: 0.3.0 on
/// Linux, 0.3.1 on macOS.
const FENCE_MIN: [u32; 3] = if cfg!(target_os = "macos") {
    [0, 3, 1]
} else {
    [0, 3, 0]
};

/// The entitlement the worker needs on macOS to use the Hypervisor
/// framework.
pub const HYPERVISOR_ENTITLEMENT: &str = "com.apple.security.hypervisor";

/// What a libkrun setup names; `None` for what it does not.
#[derive(Clone, Copy, Debug, Default)]
pub struct Parts<'a> {
    /// The libkrun library.
    pub library: Option<&'a Artifact>,
    /// The guest kernel.
    pub kernel: Option<&'a Artifact>,
    /// The initramfs with the guest init.
    pub initramfs: Option<&'a Artifact>,
    /// The `microvm-krun-worker` program.
    pub worker: Option<&'a Artifact>,
    /// The pinned e2fsprogs; without them, those of `PATH`.
    pub e2fsprogs: Option<&'a E2fsprogs>,
    /// The pinned mksquashfs; without it, the one of `PATH`.
    pub mksquashfs: Option<&'a Artifact>,
    /// The fence program; without it, `fence` from `PATH`.
    pub fence: Option<&'a Path>,
}

/// Every check, in the order they are best read: the host and its
/// hypervisor, the pinned files (the kernel also for its architecture, the
/// worker on macOS also for its entitlement), e2fsprogs, mksquashfs (for
/// images and layers), and fence, which only runs with an egress need.
pub fn check(parts: &Parts) -> Vec<Check> {
    let mut checks = vec![
        doctor::host(BackendId::Libkrun),
        doctor::hypervisor(),
        doctor::artifact(
            "the libkrun library",
            parts.library,
            "build libkrun 1.19.8 with block devices (`make BLK=1`) and pin it",
        ),
        kernel_check(parts.kernel),
        doctor::artifact(
            "the guest init's initramfs",
            parts.initramfs,
            "`microvm build init`, then `microvm build initramfs`, make it",
        ),
        doctor::artifact(
            "the libkrun worker",
            parts.worker,
            "build `microvm-krun-worker` of kombuse-microvm-krun-worker and pin it",
        ),
    ];
    if cfg!(target_os = "macos") {
        checks.push(entitlement(parts.worker));
    }
    checks.extend(doctor::e2fsprogs(parts.e2fsprogs));
    checks.push(doctor::mksquashfs(parts.mksquashfs));
    checks.push(
        doctor::program_at_least(
            &parts
                .fence
                .map_or("fence".into(), |path| path.display().to_string()),
            "--version",
            &FENCE_MIN,
            "install fence, for runs with an egress only",
        )
        .optional(),
    );
    checks
}

/// The guest kernel: its pinned bytes, and a kernel of this host's
/// architecture in the format libkrun loads.
fn kernel_check(kernel: Option<&Artifact>) -> Check {
    let fix = "`microvm build kernel` builds it for this machine's architecture";
    let pinned = doctor::artifact("the guest kernel", kernel, fix);
    let Some(kernel) = kernel.filter(|_| pinned.met) else {
        return pinned;
    };
    match kernel::boot(&kernel.path) {
        Ok(boot) => Check::met(
            "the guest kernel",
            format!(
                "{} ({:?}, {:?})",
                kernel.path.display(),
                boot.arch,
                boot.format
            ),
        ),
        Err(err) => Check::unmet("the guest kernel", format!("{err}: {fix}")),
    }
}

/// On macOS: the worker is signed with [`HYPERVISOR_ENTITLEMENT`], which
/// `codesign` reads from its signature.
fn entitlement(worker: Option<&Artifact>) -> Check {
    let need = "the worker's hypervisor entitlement";
    let fix = format!(
        "sign the worker with the entitlement {HYPERVISOR_ENTITLEMENT} (`codesign --entitlements`)"
    );
    let Some(worker) = worker else {
        return Check::unmet(need, format!("no worker is set up: {fix}"));
    };
    let output = Command::new("codesign")
        .args(["-d", "--entitlements", "-", "--xml"])
        .arg(&worker.path)
        .output();
    match output {
        Ok(output) if has_entitlement(&output.stdout) => {
            Check::met(need, format!("{} has it", worker.path.display()))
        }
        Ok(_) => Check::unmet(need, format!("{} has it not: {fix}", worker.path.display())),
        Err(err) => Check::unmet(need, format!("cannot run codesign: {err}")),
    }
}

/// Whether `codesign`'s entitlements (XML) grant the hypervisor.
fn has_entitlement(xml: &[u8]) -> bool {
    let text = String::from_utf8_lossy(xml);
    let compact: String = text.split_whitespace().collect();
    compact.contains(&format!("<key>{HYPERVISOR_ENTITLEMENT}</key><true/>"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_entitlement_is_read_from_codesigns_xml() {
        let granted = b"<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\n\t<key>com.apple.security.hypervisor</key>\n\t<true/>\n</dict></plist>";
        assert!(has_entitlement(granted));
        let denied = b"<dict><key>com.apple.security.hypervisor</key><false/></dict>";
        assert!(!has_entitlement(denied));
        assert!(!has_entitlement(b""));
    }

    #[test]
    fn a_setup_without_its_files_names_each_fix() {
        let checks = check(&Parts::default());
        let unmet: Vec<&str> = checks
            .iter()
            .filter(|check| !check.met && !check.optional)
            .map(|check| check.need.as_str())
            .collect();
        for need in [
            "the libkrun library",
            "the guest kernel",
            "the guest init's initramfs",
            "the libkrun worker",
        ] {
            assert!(unmet.contains(&need), "{need} in {unmet:?}");
        }
        assert!(checks.last().is_some_and(|check| check.optional));
    }

    #[test]
    fn a_kernel_of_another_architecture_is_unmet() {
        let temp = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(temp.path()).unwrap().join("kernel");
        // An arm64 Image header on x86_64, an x86-64 ELF header elsewhere.
        let mut header = vec![0u8; 64];
        if cfg!(target_arch = "x86_64") {
            header[56..60].copy_from_slice(b"ARM\x64");
        } else {
            header[..6].copy_from_slice(b"\x7fELF\x02\x01");
            header[18..20].copy_from_slice(&62u16.to_le_bytes());
        }
        std::fs::write(&path, &header).unwrap();
        let pin = Artifact {
            sha256: microvm::hash::sha256_bytes(&header),
            path,
            version: None,
        };
        let check = kernel_check(Some(&pin));
        assert!(!check.met, "{check:?}");
        assert!(check.detail.contains("microvm build kernel"), "{check:?}");
    }
}
