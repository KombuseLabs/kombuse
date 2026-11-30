//! The backend: a spec checked against what Firecracker can do, its inputs
//! frozen onto the job drive (`microvm::drive`), then a run ([`crate::firecracker::run`]).

use std::path::PathBuf;

use microvm::backend::{Backend, BackendId, Capabilities};
use microvm::spec::Spec;
use microvm::{Error, Result, RunDir};

use crate::firecracker::launch::Launch;
use crate::firecracker::run::FirecrackerRun;

/// Firecracker, set up with what it boots.
#[derive(Clone, Debug)]
pub struct Firecracker {
    launch: Launch,
    fence: PathBuf,
    verify_while_booting: bool,
    e2fsprogs: Option<microvm::e2fsprogs::E2fsprogs>,
}

impl Firecracker {
    /// The backend that boots with `launch`; an egress runs `fence` from
    /// `PATH`.
    pub fn new(launch: Launch) -> Firecracker {
        Firecracker {
            launch,
            fence: PathBuf::from("fence"),
            verify_while_booting: false,
            e2fsprogs: None,
        }
    }

    /// The same, with the egress run by the fence program at `fence`.
    pub fn with_fence(mut self, fence: PathBuf) -> Firecracker {
        self.fence = fence;
        self
    }

    /// The same, but the image and the layers are hashed while the VM
    /// boots instead of before (`microvm::drive::prepare_verifying_later`).
    /// A file that is not the pinned one kills the VM, and the run ends as
    /// `launch-failed` with nothing of it published; a run that ends first
    /// waits for the hashes. Firecracker, the kernel and the initramfs
    /// stay as the [`Launch`] checked them.
    pub fn with_verify_while_booting(mut self) -> Firecracker {
        self.verify_while_booting = true;
        self
    }

    /// The same, with the drives made and read by the pinned e2fsprogs
    /// `programs` instead of those of `PATH`. Their pins are the caller's to
    /// verify, as `Setup::backend` (feature `backends`) does.
    pub fn with_e2fsprogs(mut self, programs: microvm::e2fsprogs::E2fsprogs) -> Firecracker {
        self.e2fsprogs = Some(programs);
        self
    }
}

impl Backend for Firecracker {
    type Prepared = FirecrackerRun;

    fn id(&self) -> BackendId {
        BackendId::Firecracker
    }

    /// Up to 32 processors (Firecracker's range), 64 GiB and a day; a root
    /// from an image with layers and a kept upper layer, not a root of
    /// single files; guest files under `/job/`; trees in and out; a user;
    /// ports; an egress through `fence proxy`.
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            max_cpus: 32,
            max_memory_mib: 64 * 1024,
            max_timeout_ms: 24 * 3600 * 1000,
            image_root: true,
            layers: true,
            keep_upper: true,
            files_root: false,
            guest_files: true,
            tree_in: true,
            tree_out: true,
            user: true,
            ports: true,
            incoming_ports: true,
            merge_layers: true,
            egress: true,
            max_drives: None,
        }
    }

    async fn prepare(&self, spec: Spec, dir: RunDir) -> Result<FirecrackerRun> {
        let egress = spec.ways_out.egress.is_some();
        let ports = spec
            .ways_out
            .ports
            .iter()
            .map(|port| port.guest)
            .chain(egress.then_some(microvm::spec::EGRESS_PORT))
            .collect();
        let env = if egress {
            microvm::egress::guest_env()
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect()
        } else {
            Vec::new()
        };
        let programs = microvm::e2fsprogs::Programs::of(self.e2fsprogs.as_ref());
        let (drive, verifying) = if self.verify_while_booting {
            let (drive, verifying) = microvm::drive::prepare_verifying_later(
                &programs,
                &spec,
                dir.path(),
                ports,
                microvm_guest::PortsOver::Vsock,
                env,
            )
            .await?;
            (drive, Some(verifying))
        } else {
            let drive = microvm::drive::prepare_with(
                &programs,
                &spec,
                dir.path(),
                ports,
                microvm_guest::PortsOver::Vsock,
                env,
            )
            .await?;
            (drive, None)
        };
        let dir = std::path::absolute(dir.path()).map_err(|source| Error::Io {
            path: dir.path().to_path_buf(),
            source,
        })?;
        Ok(FirecrackerRun {
            fence: self.fence.clone(),
            launch: self.launch.clone(),
            spec,
            dir,
            drive,
            verifying,
        })
    }
}
