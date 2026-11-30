//! A prepared run, run: Firecracker started on `vm.json` in its own process
//! group until the guest resets the VM, killed past the time limit or when
//! the caller cancels; then what the guest wrote is read back from the job
//! drive and `result.json` written, last and once.
//!
//! The Firecracker process belongs to the run: dropping the run's future
//! kills it. A process killed outright cannot do that; the VM then ends at
//! the guest's own time limit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use microvm::Result;
use microvm::backend::{BackendId, Prepared};
use microvm::result::{EgressRecord, Outcome, RunResult};
use microvm::spec::{EGRESS_PORT, Root, Spec};
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;

use crate::firecracker::launch::Launch;
use crate::firecracker::ways_out;

/// How long a VM may run past the command's time limit before it is
/// killed: the boot before the command and the shutdown after it.
pub const GRACE: Duration = Duration::from_secs(15);

/// The kernel's command line: the serial console, a reset through the
/// keyboard controller that ends Firecracker, a reset one second after a
/// panic, no PCI, no keyboard driver, and only errors and worse on the
/// console.
///
/// `i8042.nokbd`: the AT keyboard's probe gets no answer from Firecracker's
/// i8042 and takes about 530 ms; the reset waits for it, so every run spent
/// half a second after its command. `reboot=k` writes the controller's
/// reset itself and does not need the driver.
const BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=1 pci=off i8042.nokbd loglevel=4";

/// The most of Firecracker's standard error kept.
const MAX_STDERR: usize = 64 * 1024;

/// The guest's vsock context id; the host is 2.
const GUEST_CID: u32 = 3;

/// A run Firecracker made ready: its job drive is built.
pub struct FirecrackerRun {
    pub(crate) fence: PathBuf,
    pub(crate) launch: Launch,
    pub(crate) spec: Spec,
    pub(crate) dir: PathBuf,
    pub(crate) drive: microvm::drive::JobDrive,
    /// The image's and the layers' hashes, when they are computed while
    /// the VM boots.
    pub(crate) verifying: Option<microvm::drive::Verifying>,
}

/// How Firecracker ended.
enum Ended {
    /// By itself, with this status, after this long.
    Itself(ExitStatus, Duration),
    /// Killed past the time limit, after this long.
    Killed(Duration),
    /// Killed because the caller cancelled.
    Cancelled(Duration),
}

impl Prepared for FirecrackerRun {
    async fn run_control(
        self,
        control: microvm::backend::Control<
            impl std::future::Future<Output = ()> + Send,
            impl std::future::Future<Output = ()> + Send,
        >,
    ) -> Result<RunResult> {
        let dir = self.dir.clone();
        let mut result = RunResult::new(BackendId::Firecracker, Outcome::LaunchFailed);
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
        let _sockets = ways_out::Sockets(dir.clone());
        let _incoming = match crate::firecracker::ways_in::WaysIn::open(&dir, &self.spec.ways_in) {
            Ok(incoming) => incoming,
            Err(err) => {
                result.reason = Some(format!("open incoming ports: {err}"));
                result.write(&dir)?;
                return Ok(result);
            }
        };
        let booted = match ways_out::open(&dir, &self.spec.ways_out.ports) {
            Ok(relays) => match self.open_egress().await {
                Ok(egress) => {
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
                        result.egress = egress.close().await.ok().map(|summary| EgressRecord {
                            allowed: summary.allowed,
                            refused: summary.refused,
                            refused_targets: summary.refused_targets,
                            would_deny: self
                                .spec
                                .ways_out
                                .egress
                                .as_ref()
                                .is_some_and(|e| e.learn)
                                .then_some(summary.would_deny),
                            would_deny_targets: summary.would_deny_targets,
                        });
                    }
                    relays.close();
                    booted
                }
                Err(reason) => {
                    relays.close();
                    Err(reason)
                }
            },
            Err(reason) => Err(reason),
        };
        ways_out::remove_sockets(&dir);
        let ended = match booted {
            Err(reason) => {
                result.reason = Some(reason);
                None
            }
            Ok(Ended::Cancelled(wall)) => {
                result.wall_ms = Some(millis(wall));
                Some(microvm::drive::Ended::Cancelled)
            }
            Ok(Ended::Killed(wall)) => {
                result.wall_ms = Some(millis(wall));
                Some(microvm::drive::Ended::Killed)
            }
            Ok(Ended::Itself(status, wall)) => {
                result.wall_ms = Some(millis(wall));
                let line = || failure_line(&dir.join("firecracker.log"));
                // Every kill of this run goes through Killed or Cancelled; a
                // signal here came from elsewhere, after the VM may have run.
                Some(
                    if std::os::unix::process::ExitStatusExt::signal(&status).is_some() {
                        microvm::drive::Ended::Signalled {
                            reason: format!(
                                "Firecracker ended by {status} from outside the run: {}",
                                line()
                            ),
                        }
                    } else {
                        microvm::drive::Ended::Exited {
                            vmm_failed: (!status.success())
                                .then(|| format!("Firecracker {status}: {}", line())),
                        }
                    },
                )
            }
        };
        // A run whose image or layers were not the pinned ones is a failed
        // launch whatever the guest did, and nothing of it is published:
        // no streams, no tree, no kept upper layer.
        let verified = match &self.verifying {
            Some(verifying) => verifying.outcome().await,
            None => Ok(()),
        };
        match (verified, ended) {
            (Err(reason), _) => {
                result.outcome = Outcome::LaunchFailed;
                result.reason = Some(reason);
            }
            (Ok(()), Some(ended)) => {
                self.drive.finish(&self.spec, &ended, &mut result).await;
            }
            (Ok(()), None) => {}
        }
        result.write(&dir)?;
        Ok(result)
    }
}

impl FirecrackerRun {
    /// The egress the spec asks for, open on the socket the guest's
    /// [`EGRESS_PORT`] ends at; `None` without one.
    async fn open_egress(&self) -> Result<Option<microvm::egress::Egress>, String> {
        let Some(egress) = &self.spec.ways_out.egress else {
            return Ok(None);
        };
        let policy = microvm::egress::Policy {
            learn: egress.learn,
            fence: self.fence.clone(),
            ..microvm::egress::Policy::new(egress.allow.iter().cloned())
        };
        let socket = format!("{}_{EGRESS_PORT}", ways_out::VSOCK);
        microvm::egress::Egress::open(&self.dir, &socket, &policy)
            .await
            .map(Some)
            .map_err(|err| format!("cannot open the egress: {err}"))
    }

    /// The SHA-256 of every pinned file the VM boots or loads.
    fn pins(&self) -> BTreeMap<String, String> {
        let mut pins = BTreeMap::from([
            (
                "firecracker".to_owned(),
                self.launch.firecracker.sha256.clone(),
            ),
            ("kernel".to_owned(), self.launch.kernel.sha256.clone()),
            ("initramfs".to_owned(), self.launch.initramfs.sha256.clone()),
        ]);
        if let Root::Image { image, layers, .. } = &self.spec.root {
            pins.insert("image".into(), image.sha256.clone());
            for (index, layer) in layers.iter().enumerate() {
                pins.insert(format!("layer{index}"), layer.sha256.clone());
            }
        }
        pins
    }

    /// Writes `vm.json` and runs Firecracker on it, its notice posted
    /// while it runs ([`microvm::machines`]). `Err`: it did not start.
    async fn boot(
        &self,
        control: microvm::backend::Control<
            impl std::future::Future<Output = ()>,
            impl std::future::Future<Output = ()>,
        >,
        helpers: Vec<microvm::machines::Helper>,
    ) -> Result<Ended, String> {
        let dir = &self.dir;
        let config = vm_config(self);
        let text = serde_json::to_vec_pretty(&config).map_err(|err| err.to_string())?;
        std::fs::write(dir.join("vm.json"), text).map_err(|err| format!("write vm.json: {err}"))?;
        // Firecracker's logger writes to firecracker.log once it is set up;
        // before that, its first line goes to the console. Its last word on
        // a failure goes to standard error, which is added to
        // firecracker.log after it ended.
        let console = std::fs::File::create(dir.join("console.log"))
            .map_err(|err| format!("create console.log: {err}"))?;
        std::fs::File::create(dir.join("firecracker.log"))
            .map_err(|err| format!("create firecracker.log: {err}"))?;
        let started = Instant::now();
        let supervisor = unsafe { libc::getpid() };
        let mut command = Command::new(&self.launch.firecracker.path);
        // kill_on_drop handles Rust cancellation; PR_SET_PDEATHSIG also
        // handles abrupt owner death (Linux; Firecracker runs nowhere
        // else). Recheck the parent to close the race between fork and
        // installing the signal.
        unsafe {
            command.pre_exec(move || {
                #[cfg(target_os = "linux")]
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != supervisor {
                    return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
                }
                Ok(())
            });
        }
        let mut child = command
            .args([
                "--api-sock",
                microvm::control::SOCKET,
                "--config-file",
                "vm.json",
            ])
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(console)
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| {
                format!(
                    "cannot start {}: {err}",
                    self.launch.firecracker.path.display()
                )
            })?;
        let _notice = child.id().and_then(|pid| {
            microvm::machines::post(
                &self.spec,
                BackendId::Firecracker,
                dir,
                pid,
                helpers,
                Some(dir.join(microvm::control::SOCKET)),
            )
        });
        // Read to the end, so that Firecracker never blocks on a full pipe.
        let stderr = child.stderr.take().map(|mut stderr| {
            tokio::spawn(async move {
                let mut kept = Vec::new();
                let mut chunk = [0u8; 8192];
                while let Ok(n) = stderr.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    let take = n.min(MAX_STDERR.saturating_sub(kept.len()));
                    kept.extend_from_slice(&chunk[..take]);
                }
                kept
            })
        });
        let limit = Duration::from_millis(self.spec.command.timeout_ms) + GRACE;
        let stop = async {
            control.stop.await;
            // A request during boot retries until the init has its listener.
            // This whole path is bounded and remains cancellable.
            let _ = tokio::time::timeout(GRACE, async {
                loop {
                    if send_stop(&dir.join(ways_out::VSOCK)).await.is_ok() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                std::future::pending::<()>().await;
            })
            .await;
        };
        let ended = tokio::select! {
            biased;
            () = control.cancel => {
                let _ = child.kill().await;
                Ended::Cancelled(started.elapsed())
            }
            () = stop => {
                let _ = child.kill().await;
                Ended::Killed(started.elapsed())
            }
            waited = tokio::time::timeout(limit, child.wait()) => match waited {
                Ok(Ok(status)) => Ended::Itself(status, started.elapsed()),
                Ok(Err(err)) => return Err(format!("cannot wait for Firecracker: {err}")),
                Err(_) => {
                    let _ = child.kill().await;
                    Ended::Killed(started.elapsed())
                }
            },
        };
        if let Some(stderr) = stderr
            && let Ok(kept) = stderr.await
            && !kept.is_empty()
        {
            use std::io::Write as _;
            if let Ok(mut log) = std::fs::OpenOptions::new()
                .append(true)
                .open(dir.join("firecracker.log"))
            {
                let _ = log.write_all(&kept);
            }
        }
        Ok(ended)
    }
}

/// `vm.json`: the drives appear in the guest in this order: the image is
/// `/dev/vda`, the job drive `/dev/vdb`, then the layers, read-only, then
/// the upper drive. No network device; with a way out, a vsock device.
fn vm_config(run: &FirecrackerRun) -> serde_json::Value {
    let drive = |id: String, path: &Path, read_only: bool| serde_json::json!({ "drive_id": id, "path_on_host": path, "is_root_device": false, "is_read_only": read_only });
    let mut drives = Vec::new();
    if let Root::Image { image, .. } = &run.spec.root {
        drives.push(drive("image".into(), &image.path, true));
    }
    drives.push(drive("job".into(), &run.drive.path(), false));
    if let Root::Image { layers, .. } = &run.spec.root {
        for (index, layer) in layers.iter().enumerate() {
            drives.push(drive(format!("layer{index}"), &layer.path, true));
        }
    }
    if let Some(upper) = run.drive.upper() {
        drives.push(drive("upper".into(), upper, false));
    }
    let mut config = serde_json::json!({
        "boot-source": {
            "kernel_image_path": run.launch.kernel.path,
            "initrd_path": run.launch.initramfs.path,
            "boot_args": BOOT_ARGS,
        },
        "drives": drives,
        "machine-config": {
            "vcpu_count": run.spec.machine.cpus,
            "mem_size_mib": run.spec.machine.memory_mib,
        },
        "logger": { "log_path": "firecracker.log", "level": "Warning" },
        // Empty at start; the guest reports its memory through it every
        // second, and memory it takes is given back to the host
        // (microvm::control). It gives way when the guest runs short.
        "balloon": { "amount_mib": 0, "deflate_on_oom": true, "stats_polling_interval_s": 1 },
    });
    {
        // The init control listener is available even without forwarded ports.
        // A guest's connection to the host's port N reaches the Unix socket
        // `v.sock_N` beside `uds_path`; a relative path, since an absolute
        // one may be too long for a socket address.
        config["vsock"] =
            serde_json::json!({ "guest_cid": GUEST_CID, "uds_path": ways_out::VSOCK });
    }
    config
}

/// Firecracker's host-initiated vsock handshake, then a bounded stop frame.
async fn send_stop(socket: &Path) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let mut link =
        crate::firecracker::ways_in::connect(socket, microvm_guest::control::VSOCK_PORT).await?;
    link.write_all(microvm_guest::control::STOP).await
}

/// The first line of Firecracker's log that names an error, without its
/// time and thread, or a note that there is none.
fn failure_line(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .find(|line| line.to_ascii_lowercase().contains("error"))
        .map(|line| match line.split_once("] ") {
            Some((_, message)) => message.trim().to_owned(),
            None => line.trim().to_owned(),
        })
        .unwrap_or_else(|| "its log names no error".into())
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_failure_line_is_the_first_that_names_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("firecracker.log");
        std::fs::write(&log, "[a:b] fine\n[x:main] Error: no kvm\n[y] error two\n").unwrap();
        assert_eq!(failure_line(&log), "Error: no kvm");
        std::fs::write(&log, "nothing\n").unwrap();
        assert_eq!(failure_line(&log), "its log names no error");
    }
}
