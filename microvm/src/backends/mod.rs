//! Every backend behind one value chosen at run time ([`AnyBackend`]), and
//! the file that says how each is set up on a machine ([`Setup`],
//! `microvm-setup/1`).
//!
//! The choice is the caller's: [`Setup::backend`] builds the backend a
//! [`BackendId`] names, from the setup's section for it, and refuses when
//! that section is missing. Nothing chooses for the caller and nothing falls
//! back to another backend.
//!
//! ```json
//! {
//!   "format": "microvm-setup/1",
//!   "firecracker": {
//!     "cache": "/opt/microvm/firecracker",
//!     "initramfs": { "path": "/opt/microvm/initramfs.cpio", "sha256": "…" }
//!   },
//!   "libkrun": {
//!     "library": { "path": "/opt/libkrun/libkrun.so", "sha256": "…" },
//!     "kernel": { "path": "/opt/microvm/vmlinux-libkrun", "sha256": "…" },
//!     "initramfs": { "path": "/opt/microvm/initramfs.cpio", "sha256": "…" },
//!     "worker": { "path": "/opt/microvm/bin/microvm-krun-worker", "sha256": "…" }
//!   },
//!   "e2fsprogs": {
//!     "mke2fs": { "path": "/opt/e2fsprogs/sbin/mke2fs", "sha256": "…" },
//!     "e2fsck": { "path": "/opt/e2fsprogs/sbin/e2fsck", "sha256": "…" },
//!     "debugfs": { "path": "/opt/e2fsprogs/sbin/debugfs", "sha256": "…" },
//!     "resize2fs": { "path": "/opt/e2fsprogs/sbin/resize2fs", "sha256": "…" }
//!   },
//!   "mksquashfs": { "path": "/opt/squashfs-tools/mksquashfs", "sha256": "…" }
//! }
//! ```
//!
//! `e2fsprogs` and `mksquashfs` are optional and serve both backends and
//! the images; without them the drives are made and read, and images and
//! layers packed, with the programs of `PATH`.

use std::path::PathBuf;

use microvm::backend::{Backend, BackendId, Capabilities, Prepared};
use microvm::e2fsprogs::E2fsprogs;
use microvm::firecracker::{Firecracker, FirecrackerRun};
use microvm::libkrun::{Libkrun, LibkrunRun};
use microvm::result::RunResult;
use microvm::spec::Spec;
use microvm::{Artifact, Error, Result, RunDir};
use serde::{Deserialize, Serialize};

/// The format of a setup file.
pub const SETUP_FORMAT: &str = "microvm-setup/1";

/// How the backends are set up on a machine; a backend without its
/// section is not available.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    /// [`SETUP_FORMAT`].
    pub format: String,
    /// Firecracker: the cache `microvm fetch` (or `microvm::firecracker::fetch`)
    /// fills, and the initramfs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firecracker: Option<FirecrackerSetup>,
    /// libkrun: the library, the kernel, the initramfs and the worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub libkrun: Option<LibkrunSetup>,
    /// The e2fsprogs programs both backends make and read drives with,
    /// pinned; without them, those of `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub e2fsprogs: Option<E2fsprogs>,
    /// The `mksquashfs` images and layers are packed with, pinned;
    /// without it, the one of `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mksquashfs: Option<Artifact>,
}

/// Firecracker's section.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FirecrackerSetup {
    /// The cache with the pinned Firecracker and kernel.
    pub cache: PathBuf,
    /// The initramfs with the guest init.
    pub initramfs: Artifact,
    /// The fence program for an egress; without it, `fence` from `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fence: Option<PathBuf>,
}

/// libkrun's section.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LibkrunSetup {
    /// libkrun 1.19.8, built with block devices.
    pub library: Artifact,
    /// The kernel of `microvm build kernel` (Linux 6.1.155 with the fragment
    /// of this machine's architecture in `kernel/` of `kombuse-microvm`).
    pub kernel: Artifact,
    /// The initramfs with the guest init.
    pub initramfs: Artifact,
    /// The `microvm-krun-worker` program.
    pub worker: Artifact,
    /// The fence program for an egress; without it, `fence` from `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fence: Option<PathBuf>,
}

impl Setup {
    /// A setup from its JSON, checked: the format, and every pin
    /// well-formed.
    pub fn from_json(bytes: &[u8]) -> Result<Setup> {
        let setup: Setup = serde_json::from_slice(bytes)
            .map_err(|err| Error::Refused(format!("the setup: {err}")))?;
        if setup.format != SETUP_FORMAT {
            return Err(Error::Refused(format!(
                "the setup's format is {:?}, not {SETUP_FORMAT}",
                setup.format
            )));
        }
        let mut pins: Vec<&Artifact> = Vec::new();
        if let Some(f) = &setup.firecracker {
            pins.push(&f.initramfs);
        }
        if let Some(k) = &setup.libkrun {
            pins.extend([&k.library, &k.kernel, &k.initramfs, &k.worker]);
        }
        if let Some(e) = &setup.e2fsprogs {
            pins.extend(e.pins().map(|(_, pin)| pin));
        }
        pins.extend(&setup.mksquashfs);
        for pin in pins {
            pin.check()?;
        }
        Ok(setup)
    }

    /// The `mksquashfs` to pack images and layers with: the pinned one, or
    /// the one of `PATH`. Its pin is verified by [`Setup::backend`].
    pub fn mksquashfs_program(&self) -> PathBuf {
        self.mksquashfs
            .as_ref()
            .map_or_else(|| PathBuf::from("mksquashfs"), |pin| pin.path.clone())
    }

    /// The backend `id` names, built from its section, every file checked
    /// against its pin, the setup's e2fsprogs too. A backend without a
    /// section is refused, and so is one this host does not run
    /// ([`microvm::doctor::host`] says why).
    pub async fn backend(&self, id: BackendId) -> Result<AnyBackend> {
        let host = microvm::doctor::host(id);
        if !host.met {
            return Err(Error::Refused(host.detail));
        }
        if let Some(e) = &self.e2fsprogs {
            for (_, pin) in e.pins() {
                microvm::drive::verify(pin).await?;
            }
        }
        if let Some(pin) = &self.mksquashfs {
            microvm::drive::verify(pin).await?;
        }
        let missing = || {
            Error::Refused(format!(
                "the setup has no section for {id}; nothing falls back to another backend"
            ))
        };
        match id {
            BackendId::Firecracker => {
                let f = self.firecracker.as_ref().ok_or_else(missing)?;
                let launch =
                    microvm::firecracker::Launch::from_cache(&f.cache, f.initramfs.clone()).await?;
                let mut backend = Firecracker::new(launch);
                if let Some(fence) = &f.fence {
                    backend = backend.with_fence(fence.clone());
                }
                if let Some(e) = &self.e2fsprogs {
                    backend = backend.with_e2fsprogs(e.clone());
                }
                Ok(AnyBackend::Firecracker(backend))
            }
            BackendId::Libkrun => {
                let k = self.libkrun.as_ref().ok_or_else(missing)?;
                let launch = microvm::libkrun::Launch {
                    library: k.library.clone(),
                    kernel: k.kernel.clone(),
                    initramfs: k.initramfs.clone(),
                    worker: k.worker.clone(),
                };
                launch.verify().await?;
                let mut backend = Libkrun::new(launch);
                if let Some(fence) = &k.fence {
                    backend = backend.with_fence(fence.clone());
                }
                if let Some(e) = &self.e2fsprogs {
                    backend = backend.with_e2fsprogs(e.clone());
                }
                Ok(AnyBackend::Libkrun(backend))
            }
            #[allow(unreachable_patterns, reason = "the fake exists only in tests")]
            _ => Err(missing()),
        }
    }
}

/// One of the backends, chosen at run time.
#[derive(Clone, Debug)]
pub enum AnyBackend {
    /// Firecracker.
    Firecracker(Firecracker),
    /// libkrun.
    Libkrun(Libkrun),
}

/// A run one of the backends made ready.
pub enum AnyRun {
    /// On Firecracker.
    Firecracker(Box<FirecrackerRun>),
    /// On libkrun.
    Libkrun(Box<LibkrunRun>),
}

impl Backend for AnyBackend {
    type Prepared = AnyRun;

    fn id(&self) -> BackendId {
        match self {
            AnyBackend::Firecracker(b) => b.id(),
            AnyBackend::Libkrun(b) => b.id(),
        }
    }

    fn capabilities(&self) -> Capabilities {
        match self {
            AnyBackend::Firecracker(b) => b.capabilities(),
            AnyBackend::Libkrun(b) => b.capabilities(),
        }
    }

    async fn prepare(&self, spec: Spec, dir: RunDir) -> Result<AnyRun> {
        Ok(match self {
            AnyBackend::Firecracker(b) => {
                AnyRun::Firecracker(Box::new(b.prepare(spec, dir).await?))
            }
            AnyBackend::Libkrun(b) => AnyRun::Libkrun(Box::new(b.prepare(spec, dir).await?)),
        })
    }
}

impl Prepared for AnyRun {
    async fn run_control(
        self,
        control: microvm::backend::Control<
            impl std::future::Future<Output = ()> + Send,
            impl std::future::Future<Output = ()> + Send,
        >,
    ) -> Result<RunResult> {
        match self {
            AnyRun::Firecracker(run) => (*run).run_control(control).await,
            AnyRun::Libkrun(run) => (*run).run_control(control).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(path: &str) -> Artifact {
        Artifact {
            path: path.into(),
            version: None,
            sha256: "0".repeat(64),
        }
    }

    #[test]
    fn a_setup_reads_back_and_refuses_another_format_or_a_bad_pin() {
        let setup = Setup {
            format: SETUP_FORMAT.into(),
            firecracker: Some(FirecrackerSetup {
                cache: "/cache".into(),
                initramfs: pin("/i.cpio"),
                fence: None,
            }),
            libkrun: None,
            e2fsprogs: None,
            mksquashfs: None,
        };
        let json = serde_json::to_vec(&setup).unwrap();
        assert_eq!(Setup::from_json(&json).unwrap(), setup);
        let mut other = setup.clone();
        other.format = "microvm-setup/2".into();
        assert!(Setup::from_json(&serde_json::to_vec(&other).unwrap()).is_err());
        let mut bad = setup;
        bad.firecracker.as_mut().unwrap().initramfs.path = "relative".into();
        assert!(Setup::from_json(&serde_json::to_vec(&bad).unwrap()).is_err());
    }

    #[test]
    fn a_backend_without_its_section_is_refused_not_replaced() {
        let setup = Setup {
            format: SETUP_FORMAT.into(),
            firecracker: None,
            libkrun: None,
            e2fsprogs: None,
            mksquashfs: None,
        };
        let runtime = std::thread::spawn(move || {
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            let mut future = std::pin::pin!(setup.backend(BackendId::Libkrun));
            match future.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(result) => result.err().map(|e| e.to_string()),
                std::task::Poll::Pending => None,
            }
        });
        let err = runtime.join().unwrap().expect("refused at once");
        assert!(err.contains("no section for libkrun"), "{err}");
    }
}
