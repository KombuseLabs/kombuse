//! microvm's libkrun backend.
//!
//! [`Libkrun`] boots a `microvm-spec/1` with the same guest init and the
//! same job drive (`microvm::drive`) as the Firecracker backend; only the
//! VMM differs. The VM runs in a worker process (`microvm-krun-worker`)
//! that loads the pinned libkrun library, confines itself, and is taken
//! over by libkrun. A run, step by step:
//!
//! 1. The spec is checked against [`Libkrun`]'s capabilities (by
//!    `microvm::backend::prepare`), the image and layers against their pins,
//!    and the job drive is made.
//! 2. `worker.json` (`microvm-krun-worker/1`) is written: the library, the
//!    kernel, the initramfs, the command line, the drives in the order the
//!    init expects them (image, job, layers, upper), the limits, and what
//!    the confined worker may still read and write.
//! 3. The worker is started in its own process group with an empty
//!    environment, its standard input a pipe held open for as long as the
//!    run lasts, its output in `worker.log`. It is killed past the time
//!    limit plus [`GRACE`], or at once when the caller cancels.
//! 4. The job drive is read back and `result.json` written, as on
//!    Firecracker.
//!
//! The guest kernel is `microvm build kernel`'s, built from Linux 6.1.155
//! with `make allnoconfig` and the fragment of the guest's architecture
//! (`kernel/x86_64.config` or `kernel/aarch64.config` of the
//! `kombuse-microvm` package): on x86_64 libkrun names its virtio devices
//! on the kernel's command line, which Firecracker's kernel does not read;
//! on aarch64 it names them in a device tree. libkrun boots guests of the
//! host's architecture only; which one a kernel is, and so its format and
//! command line, is read from the file ([`kernel`]), and a kernel of
//! another one is refused.
//!
//! At run time this needs a hypervisor (`/dev/kvm` on Linux, the
//! Hypervisor framework on macOS, where the worker must be signed with the
//! entitlement `com.apple.security.hypervisor`), the libkrun 1.19.8 shared
//! library built with block devices (loaded with `dlopen` by the worker,
//! never linked at build time), that kernel and the initramfs.
//!
//! **On macOS** (Apple Silicon) the worker confines itself with a Seatbelt
//! profile in place of Landlock and the syscall filter, and the suites of
//! `tests/libkrun_vm.rs` and `tests/workspace_vm.rs` pass there, the egress
//! included with fence 0.3.1 or newer (`fence proxy` builds on macOS from
//! that version on). macOS has no e2fsprogs of its own: a setup names
//! pinned ones (`microvm build e2fsprogs`).
//!
//! [`doctor`] says what a run needs on this machine and what fixes what is
//! missing.
//!
//! **Ports and the egress** cannot go over vsock as on Firecracker: libkrun
//! would connect to the host's sockets from the worker, which is confined
//! and may not open one. The guest init sends its connections as
//! `microvm-ports/1` frames over one virtio console port instead; the
//! worker gets that port as a descriptor of a socket pair, and the
//! supervisor, on the pair's other end, opens what each connection leads
//! to ([`ports`]): a socket or address the spec names, or the egress,
//! `fence proxy` on `egress.sock` in the run directory.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use microvm::backend::{Backend, BackendId, Capabilities, Prepared};
use microvm::drive::{Ended, JobDrive};
use microvm::result::EgressRecord;
use microvm::result::{Outcome, RunResult};
use microvm::spec::{EGRESS_PORT, PortTarget};
use microvm::spec::{Root, Spec};
use microvm::{Artifact, Error, Result, RunDir};
use microvm_krun_worker::{Config, Confine, ConsolePort, Disk, Limits};

pub mod doctor;
pub mod kernel;
pub mod ports;

use ports::{Ports, Target};

/// The descriptor the worker gets the ports' console port on.
const PORTS_FD: i32 = 3;
const CONTROL_FD: i32 = 4;

/// The egress's socket in the run directory.
const EGRESS_SOCKET: &str = "egress.sock";

/// How long a VM may run past the command's time limit before it is
/// killed: the boot before the command and the shutdown after it.
pub const GRACE: Duration = Duration::from_secs(15);

/// libkrun's `KRUN_FEATURE_BLK`, the one optional feature the library must
/// have.
const FEATURE_BLK: u64 = 1;

/// The canary the confined worker's probes must not open.
const CANARY: &str = "denied-canary";

/// What runs a VM on libkrun, each file pinned.
#[derive(Clone, Debug)]
pub struct Launch {
    /// The libkrun 1.19.8 shared library, built with block devices.
    pub library: Artifact,
    /// The guest kernel from `microvm build kernel` (Linux 6.1.155 with the
    /// fragment of this machine's architecture in `kernel/` of
    /// `kombuse-microvm`).
    pub kernel: Artifact,
    /// The initramfs with the guest init.
    pub initramfs: Artifact,
    /// The `microvm-krun-worker` program.
    pub worker: Artifact,
}

impl Launch {
    /// Checks every file against its pin.
    pub async fn verify(&self) -> Result<()> {
        for artifact in [&self.library, &self.kernel, &self.initramfs, &self.worker] {
            microvm::drive::verify(artifact).await?;
        }
        Ok(())
    }
}

/// libkrun, set up with what it boots.
#[derive(Clone, Debug)]
pub struct Libkrun {
    launch: Launch,
    fence: PathBuf,
    verify_while_booting: bool,
    e2fsprogs: Option<microvm::e2fsprogs::E2fsprogs>,
}

impl Libkrun {
    /// The backend that boots with `launch`, which must have been verified;
    /// an egress runs `fence` from `PATH`.
    pub fn new(launch: Launch) -> Libkrun {
        Libkrun {
            launch,
            fence: PathBuf::from("fence"),
            verify_while_booting: false,
            e2fsprogs: None,
        }
    }

    /// The same, with the egress run by the fence program at `fence`.
    pub fn with_fence(mut self, fence: PathBuf) -> Libkrun {
        self.fence = fence;
        self
    }

    /// The same, but the image and the layers are hashed while the VM
    /// boots instead of before (`microvm::drive::prepare_verifying_later`).
    /// A file that is not the pinned one kills the VM, and the run ends as
    /// `launch-failed` with nothing of it published; a run that ends first
    /// waits for the hashes. The library, the kernel, the initramfs and the
    /// worker stay checked before.
    pub fn with_verify_while_booting(mut self) -> Libkrun {
        self.verify_while_booting = true;
        self
    }

    /// The same, with the drives made and read by the pinned e2fsprogs
    /// `programs` instead of those of `PATH`. Their pins are the caller's to
    /// verify, as `Setup::backend` (feature `backends`) does.
    pub fn with_e2fsprogs(mut self, programs: microvm::e2fsprogs::E2fsprogs) -> Libkrun {
        self.e2fsprogs = Some(programs);
        self
    }
}

impl Backend for Libkrun {
    type Prepared = LibkrunRun;

    fn id(&self) -> BackendId {
        BackendId::Libkrun
    }

    /// Up to 16 processors, 64 GiB and a day; a root from an image with
    /// layers and a kept upper layer; guest files under `/job/`; trees in
    /// and out; a user; ports and an egress over the console port. No root
    /// of single files yet.
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            max_cpus: 16,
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
            // Measured with libkrun 1.19.8: on x86_64 a ninth block device
            // ends the launch (IrqsExhausted; its devices take the legacy
            // interrupts 5 to 15). On aarch64 (the Hypervisor framework) it
            // has interrupts 32 to 159, and the guest init's own limit holds.
            max_drives: Some(if cfg!(target_arch = "x86_64") {
                8
            } else {
                2 + microvm_guest::MAX_LAYERS + 1
            }),
        }
    }

    async fn prepare(&self, spec: Spec, dir: RunDir) -> Result<LibkrunRun> {
        let boot = kernel::boot(&self.launch.kernel.path)?;
        let egress = spec.ways_out.egress.is_some();
        let ports = spec
            .ways_out
            .ports
            .iter()
            .map(|port| port.guest)
            .chain(egress.then_some(EGRESS_PORT))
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
                microvm_guest::PortsOver::Console,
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
                microvm_guest::PortsOver::Console,
                env,
            )
            .await?;
            (drive, None)
        };
        let dir = std::path::absolute(dir.path()).map_err(|source| Error::Io {
            path: dir.path().to_path_buf(),
            source,
        })?;
        microvm::file::write_new(&dir.join(CANARY), b"an invented canary\n", 0o600)?;
        let Root::Image { image, layers, .. } = &spec.root else {
            return Err(Error::Refused("libkrun boots an image".into()));
        };
        let mut targets: HashMap<u16, Target> = spec
            .ways_out
            .ports
            .iter()
            .map(|port| {
                let target = match &port.to {
                    PortTarget::Unix(path) => Target::Unix(path.clone()),
                    PortTarget::Tcp(address) => Target::Tcp(address.clone()),
                };
                (port.guest, target)
            })
            .collect();
        if egress {
            targets.insert(EGRESS_PORT, Target::Unix(dir.join(EGRESS_SOCKET)));
        }
        Ok(LibkrunRun {
            fence: self.fence.clone(),
            targets,
            launch: self.launch.clone(),
            boot,
            image: image.clone(),
            layers: layers.clone(),
            spec,
            dir,
            drive,
            verifying,
        })
    }
}

/// A run libkrun made ready: its job drive is built.
pub struct LibkrunRun {
    fence: PathBuf,
    targets: HashMap<u16, Target>,
    launch: Launch,
    boot: kernel::Boot,
    image: Artifact,
    layers: Vec<Artifact>,
    spec: Spec,
    dir: PathBuf,
    drive: JobDrive,
    /// The image's and the layers' hashes, when they are computed while
    /// the VM boots.
    verifying: Option<microvm::drive::Verifying>,
}

impl LibkrunRun {
    /// The egress the spec asks for, open on [`EGRESS_SOCKET`]; `None`
    /// without one.
    async fn open_egress(&self) -> Result<Option<microvm::egress::Egress>, String> {
        let Some(egress) = &self.spec.ways_out.egress else {
            return Ok(None);
        };
        let policy = microvm::egress::Policy {
            learn: egress.learn,
            fence: self.fence.clone(),
            ..microvm::egress::Policy::new(egress.allow.iter().cloned())
        };
        microvm::egress::Egress::open(&self.dir, EGRESS_SOCKET, &policy)
            .await
            .map(Some)
            .map_err(|err| format!("cannot open the egress: {err}"))
    }

    /// The worker's configuration for this run.
    fn config(&self) -> Config {
        let (image, layers) = (&self.image, &self.layers);
        let mut disks = vec![
            Disk {
                id: "image".into(),
                path: image.path.clone(),
                read_only: true,
            },
            Disk {
                id: "job".into(),
                path: self.drive.path(),
                read_only: false,
            },
        ];
        for (index, layer) in layers.iter().enumerate() {
            disks.push(Disk {
                id: format!("layer{index}"),
                path: layer.path.clone(),
                read_only: true,
            });
        }
        if let Some(upper) = self.drive.upper() {
            disks.push(Disk {
                id: "upper".into(),
                path: upper.to_path_buf(),
                read_only: false,
            });
        }
        let read = disks
            .iter()
            .filter(|d| d.read_only)
            .map(|d| d.path.clone())
            .collect();
        let write = disks
            .iter()
            .filter(|d| !d.read_only)
            .map(|d| d.path.clone())
            .collect();
        let machine = self.spec.machine;
        let seconds = self.spec.command.timeout_ms.div_ceil(1000) + GRACE.as_secs();
        Config {
            format: microvm_krun_worker::FORMAT.into(),
            library: pinned(&self.launch.library),
            kernel: pinned(&self.launch.kernel),
            kernel_format: self.boot.format,
            initramfs: pinned(&self.launch.initramfs),
            cmdline: self.boot.cmdline.into(),
            cpus: u8::try_from(machine.cpus).unwrap_or(u8::MAX),
            memory_mib: machine.memory_mib,
            console: self.dir.join("console.log"),
            disks,
            ports: if self.targets.is_empty() && self.spec.ways_in.is_empty() {
                vec![ConsolePort {
                    name: microvm_guest::control::PORT_NAME.into(),
                    fd: CONTROL_FD,
                }]
            } else {
                vec![
                    ConsolePort {
                        name: microvm_guest::mux::PORT_NAME.into(),
                        fd: PORTS_FD,
                    },
                    ConsolePort {
                        name: microvm_guest::control::PORT_NAME.into(),
                        fd: CONTROL_FD,
                    },
                ]
            },
            features: vec![FEATURE_BLK],
            supervisor_pid: std::process::id(),
            limits: Limits {
                file_bytes: self.drive.size_mib() << 20,
                // Guest memory, and room for the VMM beside it.
                address_space_bytes: (u64::from(machine.memory_mib) << 20) + (8 << 30),
                cpu_seconds: seconds * u64::from(machine.cpus) + 60,
                descriptors: 256,
            },
            confine: Some(Confine {
                read,
                write,
                write_fds: Vec::new(),
                canary: CANARY.into(),
                read_only_probe: image.path.clone(),
            }),
        }
    }

    /// The SHA-256 of every pinned file the VM boots or loads.
    fn pins(&self) -> BTreeMap<String, String> {
        let mut pins = BTreeMap::from([
            ("library".to_owned(), self.launch.library.sha256.clone()),
            ("kernel".to_owned(), self.launch.kernel.sha256.clone()),
            ("initramfs".to_owned(), self.launch.initramfs.sha256.clone()),
            ("worker".to_owned(), self.launch.worker.sha256.clone()),
        ]);
        pins.insert("image".into(), self.image.sha256.clone());
        for (index, layer) in self.layers.iter().enumerate() {
            pins.insert(format!("layer{index}"), layer.sha256.clone());
        }
        pins
    }

    /// Writes `worker.json` and runs the worker until the VM ends, the time
    /// limit passes, or `cancel` completes, its notice posted while it runs
    /// ([`microvm::machines`]). `Err`: it did not start.
    async fn boot(
        &self,
        control: microvm::backend::Control<
            impl std::future::Future<Output = ()>,
            impl std::future::Future<Output = ()>,
        >,
        helpers: Vec<microvm::machines::Helper>,
    ) -> Result<(Ended, Duration), String> {
        let config_path = self.dir.join("worker.json");
        let text = serde_json::to_vec_pretty(&self.config()).map_err(|err| err.to_string())?;
        std::fs::write(&config_path, text).map_err(|err| format!("write worker.json: {err}"))?;
        let log = std::fs::File::create(self.dir.join("worker.log"))
            .map_err(|err| format!("create worker.log: {err}"))?;
        let log_err = log.try_clone().map_err(|err| err.to_string())?;
        // The ports' console port: one end of a socket pair for the worker
        // at descriptor 3, the other served here.
        let mut ports = None;
        let mut worker_end = None;
        if !self.targets.is_empty() || !self.spec.ways_in.is_empty() {
            let (worker, host) = std::os::unix::net::UnixStream::pair()
                .and_then(|(w, h)| h.set_nonblocking(true).map(|()| (w, h)))
                .map_err(|err| format!("make the ports' socket pair: {err}"))?;
            let host = tokio::net::UnixStream::from_std(host).map_err(|err| err.to_string())?;
            ports = Some(
                Ports::start_with_incoming(host, self.targets.clone(), &self.spec.ways_in)
                    .map_err(|err| format!("open incoming ports: {err}"))?,
            );
            worker_end = Some(worker);
        }
        let (control_worker, control_host) =
            std::os::unix::net::UnixStream::pair().map_err(|err| err.to_string())?;
        control_host
            .set_nonblocking(true)
            .map_err(|err| err.to_string())?;
        let mut control_host =
            tokio::net::UnixStream::from_std(control_host).map_err(|err| err.to_string())?;
        // Keep source fds above all child destinations; dup2 cannot clobber
        // another source even when the caller started with closed streams.
        use std::os::fd::{AsRawFd as _, FromRawFd as _};
        let duplicate = |fd| -> Result<std::os::fd::OwnedFd, String> {
            let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10) };
            if raw < 0 {
                return Err(std::io::Error::last_os_error().to_string());
            }
            Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) })
        };
        let control_fd = duplicate(control_worker.as_raw_fd())?;
        let ports_fd = worker_end
            .as_ref()
            .map(|worker| duplicate(worker.as_raw_fd()))
            .transpose()?;
        let mut command = tokio::process::Command::new(&self.launch.worker.path);
        let fd = control_fd.as_raw_fd();
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(fd, CONTROL_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        if let Some(worker) = &ports_fd {
            use std::os::fd::AsRawFd as _;
            let fd = worker.as_raw_fd();
            // SAFETY: dup2 between fork and exec, on a descriptor that lives
            // until the child is spawned; it allocates nothing.
            unsafe {
                command.pre_exec(move || {
                    // dup2 onto itself keeps close-on-exec; clear it then.
                    let done = if fd == PORTS_FD {
                        libc::fcntl(fd, libc::F_SETFD, 0)
                    } else {
                        libc::dup2(fd, PORTS_FD)
                    };
                    if done < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let started = Instant::now();
        let mut child = command
            .arg(&config_path)
            .env_clear()
            .current_dir(&self.dir)
            // The lifetime pipe: held open here, closed when the run's
            // future is dropped, which ends the worker.
            .stdin(Stdio::piped())
            .stdout(log)
            .stderr(log_err)
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| format!("cannot start {}: {err}", self.launch.worker.path.display()))?;
        let _notice = child.id().and_then(|pid| {
            microvm::machines::post(
                &self.spec,
                BackendId::Libkrun,
                &self.dir,
                pid,
                helpers,
                None,
            )
        });
        // Taken out of the child, since waiting for it would close it: the
        // worker reads this pipe's end as its supervisor's death.
        let lifetime = child.stdin.take();
        let limit = Duration::from_millis(self.spec.command.timeout_ms) + GRACE;
        let stop = async {
            control.stop.await;
            if let Some(ports) = ports.as_mut() {
                ports.quiesce();
            }
            use tokio::io::AsyncWriteExt as _;
            let _ = tokio::time::timeout(GRACE, async {
                control_host.write_all(microvm_guest::control::STOP).await?;
                std::future::pending::<std::io::Result<()>>().await
            })
            .await;
        };
        let ended = tokio::select! {
            biased;
            () = control.cancel => {
                let _ = child.kill().await;
                Ended::Cancelled
            }
            () = stop => {
                let _ = child.kill().await;
                Ended::Killed
            }
            waited = tokio::time::timeout(limit, child.wait()) => match waited {
                // Every kill of this run goes through the arms above; a
                // signal here came from elsewhere, after the VM may have run.
                Ok(Ok(status)) if std::os::unix::process::ExitStatusExt::signal(&status).is_some() => {
                    Ended::Signalled {
                        reason: format!(
                            "the libkrun worker was ended by {status} from outside the run: {}",
                            last_line(&self.dir.join("worker.log"))
                        ),
                    }
                }
                Ok(Ok(status)) => Ended::Exited {
                    vmm_failed: (!status.success()).then(|| {
                        format!(
                            "the libkrun worker ended with {status}: {}",
                            last_line(&self.dir.join("worker.log"))
                        )
                    }),
                },
                Ok(Err(err)) => return Err(format!("cannot wait for the worker: {err}")),
                Err(_) => {
                    let _ = child.kill().await;
                    Ended::Killed
                }
            },
        };
        drop(lifetime);
        drop(worker_end);
        if let Some(ports) = ports {
            ports.close();
        }
        Ok((ended, started.elapsed()))
    }
}

impl Prepared for LibkrunRun {
    async fn run_control(
        self,
        control: microvm::backend::Control<
            impl std::future::Future<Output = ()> + Send,
            impl std::future::Future<Output = ()> + Send,
        >,
    ) -> Result<RunResult> {
        let mut result = RunResult::new(BackendId::Libkrun, Outcome::LaunchFailed);
        result.pins = self.pins();
        // A file found not to be the pinned one cancels the VM as the caller
        // would.
        let verifying = self.verifying.clone();
        let control = microvm::backend::Control {
            stop: control.stop,
            cancel: async {
                match &verifying {
                    Some(verifying) => tokio::select! {
                        () = control.cancel => {}
                        () = verifying.failed() => {}
                    },
                    None => control.cancel.await,
                }
            },
        };
        let mut egress_opened = false;
        let booted = match self.open_egress().await {
            Ok(egress) => {
                egress_opened = egress.is_some();
                let helpers = egress
                    .as_ref()
                    .and_then(microvm::egress::Egress::pid)
                    .map(|pid| microvm::machines::Helper::new("egress", pid))
                    .into_iter()
                    .collect();
                let booted = self.boot(control, helpers).await;
                if let Some(egress) = egress {
                    // A ledger that cannot be counted leaves no record,
                    // never one of zeros.
                    let learn = self.spec.ways_out.egress.as_ref().is_some_and(|e| e.learn);
                    result.egress = egress.close().await.ok().map(|summary| EgressRecord {
                        allowed: summary.allowed,
                        refused: summary.refused,
                        refused_targets: summary.refused_targets,
                        would_deny: learn.then_some(summary.would_deny),
                        would_deny_targets: summary.would_deny_targets,
                    });
                }
                booted
            }
            Err(reason) => Err(reason),
        };
        if egress_opened {
            // Only remove the socket this run actually opened: never unlink a
            // pre-existing file when open_egress refused to take it over or
            // when egress was not configured.
            let _ = std::fs::remove_file(self.dir.join(EGRESS_SOCKET));
        }
        // A run whose image or layers were not the pinned ones is a failed
        // launch whatever the guest did, and nothing of it is published.
        let verified = match &self.verifying {
            Some(verifying) => verifying.outcome().await,
            None => Ok(()),
        };
        match (verified, booted) {
            (Err(reason), booted) => {
                if let Ok((_, wall)) = booted {
                    result.wall_ms = Some(u64::try_from(wall.as_millis()).unwrap_or(u64::MAX));
                }
                result.outcome = Outcome::LaunchFailed;
                result.reason = Some(reason);
            }
            (Ok(()), Err(reason)) => result.reason = Some(reason),
            (Ok(()), Ok((ended, wall))) => {
                result.wall_ms = Some(u64::try_from(wall.as_millis()).unwrap_or(u64::MAX));
                self.drive.finish(&self.spec, &ended, &mut result).await;
            }
        }
        result.write(&self.dir)?;
        Ok(result)
    }
}

/// The last line of the worker's log that is not one of libkrun's own
/// warnings, or a note that there is none.
fn last_line(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .rev()
        .find(|line| !line.trim().is_empty() && !line.contains(" WARN "))
        .map(str::trim)
        .unwrap_or("its log says nothing")
        .to_owned()
}

/// `artifact` as the worker's configuration names a pinned file.
fn pinned(artifact: &Artifact) -> microvm_krun_worker::Artifact {
    microvm_krun_worker::Artifact {
        path: artifact.path.clone(),
        version: artifact.version.clone(),
        sha256: artifact.sha256.clone(),
    }
}
