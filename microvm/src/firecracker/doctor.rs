//! What a run on Firecracker needs on this machine, whether each need is
//! met, and what fixes it. The checks look and change nothing: they open
//! `/dev/kvm`, hash the files in the cache and ask programs for their
//! version.

use std::path::Path;

use microvm::backend::BackendId;
use microvm::doctor;
pub use microvm::doctor::Check;
use microvm::e2fsprogs::E2fsprogs;
use microvm::{Artifact, hash};

use crate::firecracker::{DOWNLOADS, Download};

/// The oldest fence with `fence proxy`.
const FENCE_MIN: [u32; 3] = [0, 3, 0];

/// Every check, in the order they are best read: the machine, the guest
/// init's initramfs, the downloads in `cache`, the programs, e2fsprogs and
/// fence from `PATH`.
pub fn check(cache: &Path, initramfs: Option<&Artifact>) -> Vec<Check> {
    check_with(cache, initramfs, None, None, None)
}

/// [`check`], with the setup's pinned e2fsprogs, mksquashfs and its fence
/// when it names them.
pub fn check_with(
    cache: &Path,
    initramfs: Option<&Artifact>,
    e2fsprogs: Option<&E2fsprogs>,
    mksquashfs: Option<&Artifact>,
    fence: Option<&Path>,
) -> Vec<Check> {
    let mut checks = vec![
        doctor::host(BackendId::Firecracker),
        doctor::kvm(),
        doctor::artifact(
            "the guest init's initramfs",
            initramfs,
            "`microvm build init`, then `microvm build initramfs`, make it (or build `microvm-init` of kombuse-microvm-guest for x86_64-unknown-linux-musl and pack it with `microvm::initramfs::newc`)",
        ),
    ];
    checks.extend(
        DOWNLOADS
            .iter()
            .map(|download| self::download(download, cache)),
    );
    checks.extend(doctor::e2fsprogs(e2fsprogs));
    checks.push(doctor::mksquashfs(mksquashfs));
    checks.push(doctor::program(
        "tar",
        "--version",
        "tar, which unpacks Firecracker's release",
    ));
    checks.push(
        doctor::program_at_least(
            &fence.map_or("fence".into(), |path| path.display().to_string()),
            "--version",
            &FENCE_MIN,
            "install fence, for runs with an egress only",
        )
        .optional(),
    );
    checks
}

/// Whether `download` is in `cache` with its pinned hash.
pub fn download(download: &Download, cache: &Path) -> Check {
    let path = cache.join(download.file);
    let need = download.name;
    match hash::sha256_file(&path) {
        Ok(found) if found == download.sha256 => Check::met(need, path.display().to_string()),
        Ok(_) => Check::unmet(
            need,
            format!(
                "{} is not the pinned file; `microvm fetch` replaces it (or `microvm::firecracker::fetch`)",
                path.display()
            ),
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Check::unmet(
            need,
            format!(
                "not in {}; `microvm fetch` downloads it (or `microvm::firecracker::fetch`)",
                cache.display()
            ),
        ),
        Err(err) => Check::unmet(need, format!("cannot read {}: {err}", path.display())),
    }
}
