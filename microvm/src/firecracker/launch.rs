//! What runs a VM on this machine: Firecracker, the guest kernel and the
//! initramfs with the guest init, each pinned and checked once.

use std::path::Path;

use microvm::drive::verify;
use microvm::{Artifact, Error, Result};

use crate::firecracker::{FIRECRACKER, KERNEL};

/// Firecracker, the kernel and the initramfs, each checked against its pin.
#[derive(Clone, Debug)]
pub struct Launch {
    /// The Firecracker program.
    pub firecracker: Artifact,
    /// The guest kernel, an uncompressed `vmlinux`.
    pub kernel: Artifact,
    /// The initramfs with the guest init, as `microvm build initramfs` or
    /// [`microvm::initramfs::newc`] makes it.
    pub initramfs: Artifact,
}

impl Launch {
    /// Firecracker and the kernel from `cache`, as `microvm fetch` or
    /// [`fetch()`](crate::firecracker::fetch()) left them, and `initramfs`; each file is hashed and refused when it is not
    /// the pinned one. Off Linux it refuses before reading anything.
    pub async fn from_cache(cache: &Path, initramfs: Artifact) -> Result<Launch> {
        if cfg!(not(target_os = "linux")) {
            return Err(Error::Refused(
                "Firecracker runs on Linux only (KVM); choose libkrun here".into(),
            ));
        }
        let pinned = |download: &crate::firecracker::Download| Artifact {
            path: cache.join(download.file),
            version: Some(download.name.into()),
            sha256: download.sha256.into(),
        };
        let launch = Launch {
            firecracker: pinned(&FIRECRACKER),
            kernel: pinned(&KERNEL),
            initramfs,
        };
        for artifact in [&launch.firecracker, &launch.kernel, &launch.initramfs] {
            verify(artifact).await.map_err(|err| match err {
                Error::Io { path, source } if source.kind() == std::io::ErrorKind::NotFound => {
                    Error::Refused(format!(
                        "{} is not there; `microvm fetch` (or `microvm::firecracker::fetch`) downloads Firecracker and the kernel, `microvm build initramfs` (or `microvm::initramfs::newc`) makes the initramfs",
                        path.display()
                    ))
                }
                other => other,
            })?;
        }
        Ok(launch)
    }
}
