//! The job drive both backends boot their guest with: what a spec gives
//! the guest init (`microvm-guest/1`), made into an ext4 file on the host,
//! and what the guest left there read back into a `microvm-result/1`.
//!
//! The host makes and reads the drives and never mounts one:
//!
//! 1. [`prepare`] checks the image and the layers against their pins, the
//!    guest files' places under `/job/`, and that a kept upper layer's
//!    target is new; stages `job.json`, the frozen tree and the guest files,
//!    and makes `job.ext4` with `mke2fs -d`, and an empty upper drive
//!    beside its target when the spec keeps one.
//! 2. The backend boots its VM with the image, the job drive, the layers and
//!    the upper drive, in this order, and says how the VM ended ([`Ended`]).
//! 3. [`JobDrive::finish`] repairs the drive after a kill (`e2fsck -fy`),
//!    reads `out/` back with `debugfs`, makes the outcome from the init's
//!    status, hands the tree back into `out/tree`, and keeps the upper layer
//!    only after an exit with 0. A tree that is not handed back says why in
//!    the result's `reason`: on a host whose file system does not tell
//!    names apart by case, a tree with names that differ only in case is
//!    refused with those names.
//!
//! The e2fsprogs programs are the setup's pinned ones ([`prepare_with`])
//! or those of `PATH` ([`prepare`]).

use std::path::{Path, PathBuf};

use microvm::e2fsprogs::Programs;
use microvm::result::{Outcome, RunResult, Stream};
use microvm::spec::{Root, Spec};
use microvm::{Artifact, Error, Result, hash, tree};
use microvm_guest::{
    Ending, FORMAT, Job, MAX_LAYERS, OUT_DIR, STATUS_FILE, STDERR_FILE, STDOUT_FILE, Status,
    TREE_DIR,
};

mod drives;
mod part;

pub use part::Part;

/// The most ports a run takes.
pub const MAX_PORTS: usize = 8;

/// The largest file a spec copies onto the job drive.
const MAX_GUEST_FILE: usize = 1 << 30;

/// The largest `status.json` read back.
const MAX_STATUS: u64 = 64 * 1024;

/// Where the job drive is in the guest; a spec's files go under it.
const JOB: &str = "/job/";

/// The job drive's file in the run directory.
pub const JOB_DRIVE: &str = "job.ext4";

/// How a VM ended, as its backend saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// The VMM ended by itself; `vmm_failed` says why when it failed, which
    /// with no status from the guest means the VM did not run.
    Exited {
        /// The VMM's own failure, for the result's reason.
        vmm_failed: Option<String>,
    },
    /// The VMM was ended by a signal its run did not send (the OOM killer,
    /// an operator): the VM may have run, so this is never a launch
    /// failure. `reason` names the signal.
    Signalled {
        /// The VMM's status and last log line, for the result's reason.
        reason: String,
    },
    /// The VM did not end in time and was killed.
    Killed,
    /// The caller cancelled the run and the VM was killed.
    Cancelled,
}

/// A run's job drive, made, and the upper drive beside where it is kept.
#[derive(Debug)]
pub struct JobDrive {
    programs: Programs,
    dir: PathBuf,
    size_mib: u64,
    upper: Option<(Part, PathBuf)>,
}

/// Makes the job drive of `spec` in the run directory `dir`. `ports` are
/// the guest ports the init forwards (the spec's and the egress's), over
/// what `ports_over` says, and `env` is added to the command's environment
/// (the egress's variables). The spec's root must be an image, and the
/// image and every layer are hashed and refused when they are not the
/// pinned ones before the drive is made. The drives are made and read
/// with the e2fsprogs of `PATH`.
pub async fn prepare(
    spec: &Spec,
    dir: &Path,
    ports: Vec<u16>,
    ports_over: microvm_guest::PortsOver,
    env: Vec<(String, String)>,
) -> Result<JobDrive> {
    make(
        &Programs::from_path(),
        spec,
        dir,
        ports,
        ports_over,
        env,
        false,
    )
    .await
    .map(|(drive, _)| drive)
}

/// [`prepare`], with the drives made and read by `programs`.
pub async fn prepare_with(
    programs: &Programs,
    spec: &Spec,
    dir: &Path,
    ports: Vec<u16>,
    ports_over: microvm_guest::PortsOver,
    env: Vec<(String, String)>,
) -> Result<JobDrive> {
    make(programs, spec, dir, ports, ports_over, env, false)
        .await
        .map(|(drive, _)| drive)
}

/// [`prepare_with`], but the image and the layers are only checked to be
/// there with a well-formed pin; their hashes are computed on a blocking
/// thread while the caller boots, and [`Verifying`] says how that ended.
/// The guest of the run reads them before they are verified, so a caller
/// must not publish anything of the run unless [`Verifying::outcome`] is
/// `Ok`.
pub async fn prepare_verifying_later(
    programs: &Programs,
    spec: &Spec,
    dir: &Path,
    ports: Vec<u16>,
    ports_over: microvm_guest::PortsOver,
    env: Vec<(String, String)>,
) -> Result<(JobDrive, Verifying)> {
    let (drive, verifying) = make(programs, spec, dir, ports, ports_over, env, true).await?;
    Ok((drive, verifying.expect("asked for")))
}

/// The hashes of a run's image and layers, being computed while it boots.
#[derive(Clone, Debug)]
pub struct Verifying(tokio::sync::watch::Receiver<Option<std::result::Result<(), String>>>);

impl Verifying {
    /// Starts hashing `artifacts` on a blocking thread, one after another.
    fn start(artifacts: Vec<Artifact>) -> Verifying {
        let (sender, receiver) = tokio::sync::watch::channel(None);
        tokio::spawn(async move {
            let mut outcome = Ok(());
            for artifact in &artifacts {
                if let Err(err) = verify(artifact).await {
                    outcome = Err(err.to_string());
                    break;
                }
            }
            let _ = sender.send(Some(outcome));
        });
        Verifying(receiver)
    }

    /// Resolves as soon as a file is found not to be the pinned one, and
    /// never when all are.
    pub async fn failed(&self) {
        if self.outcome().await.is_ok() {
            std::future::pending::<()>().await;
        }
    }

    /// `Ok` when every file is the pinned one, else why not; waits for the
    /// hashing to end.
    pub async fn outcome(&self) -> std::result::Result<(), String> {
        let mut receiver = self.0.clone();
        loop {
            if let Some(outcome) = receiver.borrow_and_update().clone() {
                return outcome;
            }
            if receiver.changed().await.is_err() {
                return Err("the check of the pinned files ended without a verdict".into());
            }
        }
    }
}

/// [`prepare`] and [`prepare_verifying_later`]: with `later`, the hashes
/// are left to a [`Verifying`].
async fn make(
    programs: &Programs,
    spec: &Spec,
    dir: &Path,
    ports: Vec<u16>,
    ports_over: microvm_guest::PortsOver,
    env: Vec<(String, String)>,
    later: bool,
) -> Result<(JobDrive, Option<Verifying>)> {
    let Root::Image {
        image,
        layers,
        keep_upper,
    } = &spec.root
    else {
        return Err(Error::Refused(
            "the job drive goes with an image root".into(),
        ));
    };
    if layers.len() > MAX_LAYERS as usize {
        return Err(Error::Refused(format!(
            "{} layers; a run takes at most {MAX_LAYERS}",
            layers.len()
        )));
    }
    if ports.len() > MAX_PORTS {
        return Err(Error::Refused(format!(
            "{} ports; a run takes at most {MAX_PORTS}",
            ports.len()
        )));
    }
    let files = spec
        .files
        .iter()
        .map(|file| job_path(&file.guest_path))
        .collect::<Result<Vec<_>>>()?;
    let directories = spec
        .directories
        .iter()
        .map(|path| job_path(path))
        .collect::<Result<Vec<_>>>()?;
    if let Some(target) = keep_upper
        && std::fs::symlink_metadata(target).is_ok()
    {
        return Err(Error::Refused(format!(
            "{} exists already; the upper layer is kept only as a new file",
            target.display()
        )));
    }
    let verifying = if later {
        let pinned: Vec<Artifact> = std::iter::once(image).chain(layers).cloned().collect();
        for artifact in &pinned {
            artifact.check()?;
            if !std::fs::metadata(&artifact.path).is_ok_and(|meta| meta.is_file()) {
                return Err(Error::Io {
                    path: artifact.path.clone(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "a pinned file is not there",
                    ),
                });
            }
        }
        Some(Verifying::start(pinned))
    } else {
        for artifact in std::iter::once(image).chain(layers) {
            verify(artifact).await?;
        }
        None
    };
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| Error::Io { path, source }
    };
    let dir = std::path::absolute(dir).map_err(io(dir))?;
    let stage = dir.join("job");
    std::fs::create_dir(&stage).map_err(io(&stage))?;
    match spec.tree.as_ref().and_then(|tree| tree.input.as_ref()) {
        Some(input) => {
            input.freeze(&stage.join(TREE_DIR))?;
        }
        None => std::fs::create_dir(stage.join(TREE_DIR)).map_err(io(&stage.join(TREE_DIR)))?,
    }
    for relative in &directories {
        let target = place(&stage, relative, true)?;
        if !target.is_dir() {
            std::fs::create_dir(&target).map_err(io(&target))?;
        }
    }
    for (file, relative) in spec.files.iter().zip(&files) {
        let target = place(&stage, relative, false)?;
        let executable = std::fs::metadata(&file.artifact.path).is_ok_and(|meta| {
            std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0
        });
        // Readable by the command's user: the init makes it root's, so only
        // root may change it.
        let bytes = file.artifact.read(MAX_GUEST_FILE)?;
        microvm::file::write_new(&target, &bytes, if executable { 0o755 } else { 0o644 })?;
    }
    let content_mib = size_of(&stage).div_ceil(1 << 20);
    let needed = (content_mib + content_mib / 10 + 32).max(64);
    let disk_mib = match spec.disk_mib {
        Some(size) if size < needed => {
            return Err(Error::Refused(format!(
                "a job drive of {size} MiB cannot hold the staged inputs; need at least {needed} MiB"
            )));
        }
        Some(size) => size,
        None => content_mib * 2 + 2048,
    };
    let mut command_env = spec.command.env.clone();
    command_env.extend(env);
    let home_root = spec.command.home == microvm::spec::Home::Root;
    if home_root {
        command_env.insert(
            "HOME".into(),
            format!("/home/{}", spec.command.user.map_or(0, |user| user.uid)),
        );
    }
    let job = Job {
        format: FORMAT.into(),
        kind: match spec.kind {
            microvm::spec::RunKind::Command => microvm_guest::JobKind::Command,
            microvm::spec::RunKind::Merge => microvm_guest::JobKind::Merge,
        },
        argv: spec.command.argv.clone(),
        env: command_env,
        cwd: spec.command.cwd.clone(),
        uid: spec.command.user.map_or(0, |user| user.uid),
        gid: spec.command.user.map_or(0, |user| user.gid),
        home_root,
        tree_at: spec.tree.as_ref().and_then(|tree| tree.at.clone()),
        tree_input: spec
            .tree
            .as_ref()
            .is_some_and(|tree| tree.at.is_some() && tree.input.is_some()),
        tree_output: spec
            .tree
            .as_ref()
            .is_some_and(|tree| tree.output && (tree.at.is_some() || !tree.exclude.is_empty())),
        tree_exclude: spec
            .tree
            .as_ref()
            .map(|tree| tree.exclude.clone())
            .unwrap_or_default(),
        timeout_ms: spec.command.timeout_ms,
        layers: u32::try_from(layers.len()).unwrap_or(u32::MAX),
        upper_out: keep_upper.is_some(),
        ports,
        ports_over,
        incoming: spec.ways_in.iter().map(|port| port.guest).collect(),
    };
    drives::job_drive(programs, &stage, &job, &dir, disk_mib)
        .await
        .map_err(Error::Refused)?;
    std::fs::remove_dir_all(&stage).map_err(io(&stage))?;
    let upper = match keep_upper {
        Some(target) => {
            let part = Part::beside(target);
            drives::mke2fs(programs, &dir, None, part.path(), disk_mib)
                .await
                .map_err(Error::Refused)?;
            Some((part, target.clone()))
        }
        None => None,
    };
    Ok((
        JobDrive {
            programs: programs.clone(),
            dir,
            size_mib: disk_mib,
            upper,
        },
        verifying,
    ))
}

impl JobDrive {
    /// The job drive's file.
    pub fn path(&self) -> PathBuf {
        self.dir.join(JOB_DRIVE)
    }

    /// The size of the job drive, and of the upper drive, in MiB: the
    /// largest file the VMM writes.
    pub fn size_mib(&self) -> u64 {
        self.size_mib
    }

    /// The upper drive's file, while it is being made; `None` without one.
    pub fn upper(&self) -> Option<&Path> {
        self.upper.as_ref().map(|(part, _)| part.path())
    }

    /// After the VM: what the guest left on the drive, into `result`; the
    /// tree into `out/tree` when `spec` asks for it; the upper layer kept
    /// after an exit with 0, shrunk to what it holds. The backend has set what it knows already
    /// (pins, wall time, a reason it failed to start).
    pub async fn finish(self, spec: &Spec, ended: &Ended, result: &mut RunResult) {
        let dir = &self.dir;
        let programs = &self.programs;
        match ended {
            Ended::Cancelled => {
                drives::repair(programs, dir).await;
                read_back(programs, dir, ended, result).await;
                result.outcome = Outcome::Cancelled;
            }
            Ended::Killed | Ended::Signalled { .. } => {
                drives::repair(programs, dir).await;
                read_back(programs, dir, ended, result).await;
            }
            Ended::Exited { .. } => read_back(programs, dir, ended, result).await,
        }
        if spec.tree.as_ref().is_some_and(|tree| tree.output)
            && result.outcome != Outcome::LaunchFailed
        {
            match drives::tree_out(programs, dir).await {
                Ok(()) => {
                    // A tree the guest left with a link or a special file in
                    // it is in out/tree as it was; its records are not made up,
                    // but refusal reasons (e.g. entry/payload bounds) are still
                    // surfaced on `result.reason` so callers never see an opaque
                    // "returned no tree" failure.
                    let out = dir.join(OUT_DIR).join(TREE_DIR);
                    match tree::identify(&out) {
                        Ok(identity) => {
                            result.tree = identity.records().ok();
                            result.tree_sha256 = Some(identity.sha256);
                        }
                        Err(err) if result.reason.is_none() => {
                            result.reason = Some(err.to_string());
                        }
                        Err(_) => {}
                    }
                }
                // The command's own failure, if any, says more.
                Err(reason) if result.reason.is_none() => result.reason = Some(reason),
                Err(_) => {}
            }
        }
        if let Some((upper, target)) = self.upper {
            let keep = (result.outcome == Outcome::Exited && result.exit_code == Some(0))
                || result.outcome == Outcome::Stopped;
            // Shrunk first: a layer is hashed whole on every pin. One that
            // cannot be shrunk is not kept, since resize2fs may have left
            // it half done.
            let keep = keep && drives::shrink(programs, upper.path()).await.is_ok();
            result.kept_upper = Some(keep && upper.keep(&target).is_ok());
        }
        strip_carriage_returns(&dir.join("console.log"));
    }
}

/// Checks `artifact`'s pin and hashes the file on a blocking thread; a file
/// hashed before in this process and not changed since is not read again
/// (`microvm::hash::sha256_file_remembered`).
pub async fn verify(artifact: &Artifact) -> Result<()> {
    artifact.check()?;
    let path = artifact.path.clone();
    let actual = tokio::task::spawn_blocking(move || hash::sha256_file_remembered(&path))
        .await
        .unwrap_or_else(|join| Err(std::io::Error::other(join)))
        .map_err(|source| Error::Io {
            path: artifact.path.clone(),
            source,
        })?;
    if actual != artifact.sha256 {
        return Err(Error::Checksum {
            what: artifact.path.display().to_string(),
            expected: artifact.sha256.clone(),
            actual,
        });
    }
    Ok(())
}

/// `out/status.json`, `out/stdout` and `out/stderr` from the job drive into
/// the run directory's `out/`, and the outcome they make.
async fn read_back(programs: &Programs, dir: &Path, ended: &Ended, result: &mut RunResult) {
    let killed = matches!(ended, Ended::Killed | Ended::Cancelled);
    let lost = matches!(ended, Ended::Signalled { .. });
    result.outcome = if killed {
        Outcome::Killed
    } else {
        Outcome::GuestFailed
    };
    result.reason = Some(match ended {
        Ended::Killed | Ended::Cancelled => {
            "the VM did not end in time after the command's time limit, and was killed".into()
        }
        Ended::Signalled { reason } => reason.clone(),
        Ended::Exited { .. } => "the VM ended without a status; console.log says more".into(),
    });
    if let Err(err) = std::fs::create_dir(dir.join(OUT_DIR)) {
        result.reason = Some(format!("make out/: {err}"));
        return;
    }
    for name in [STATUS_FILE, STDOUT_FILE, STDERR_FILE] {
        if let Err(reason) = drives::dump(programs, dir, name).await {
            result.reason = Some(reason);
            return;
        }
    }
    let status = read_status(&dir.join(OUT_DIR).join(STATUS_FILE));
    let complete = matches!(status, Ok(Some(_))) && !killed && !lost;
    result.stdout = stream(dir, STDOUT_FILE, complete);
    result.stderr = stream(dir, STDERR_FILE, complete);
    let status = match status {
        Ok(Some(status)) => status,
        Ok(None) => {
            // No status, and the VMM itself failed: the VM did not run. A
            // guest that resets, after its command or after a panic, ends
            // the VMM cleanly.
            if let Ended::Exited {
                vmm_failed: Some(reason),
            } = ended
            {
                result.outcome = Outcome::LaunchFailed;
                result.stdout = None;
                result.stderr = None;
                result.reason = Some(reason.clone());
            }
            return;
        }
        Err(reason) => {
            result.reason = Some(reason);
            return;
        }
    };
    if killed || lost {
        // The guest wrote a status, but the VM still had to be killed, or
        // its VMM was: the outcome stays the run's failure.
        return;
    }
    result.reason = None;
    result.command_ms = status.command_ms;
    match status.ending {
        Ending::Exited { exit_code } => {
            result.outcome = Outcome::Exited;
            result.exit_code = Some(exit_code);
        }
        Ending::Signalled { signal } => {
            result.outcome = Outcome::Signalled;
            result.signal = Some(signal);
        }
        Ending::TimedOut => result.outcome = Outcome::TimedOut,
        Ending::Stopped => result.outcome = Outcome::Stopped,
    }
}

/// A stream the guest wrote, as read back into `out/`; absent when it is
/// not there.
fn stream(dir: &Path, name: &str, complete: bool) -> Option<Stream> {
    let path = dir.join(OUT_DIR).join(name);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let sha256 = hash::sha256_file(&path).ok()?;
    Some(Stream {
        file: format!("{OUT_DIR}/{name}"),
        bytes: meta.len(),
        sha256,
        complete,
    })
}

/// The status the init wrote, if it wrote one. What came back from the
/// guest is data: a status that is not a plain file of sane size, or not
/// this format, is refused.
fn read_status(path: &Path) -> Result<Option<Status>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("read status.json: {err}")),
    };
    if !meta.file_type().is_file() || meta.len() > MAX_STATUS {
        return Err("status.json is not a plain file of at most 64 KiB".into());
    }
    let text = std::fs::read(path).map_err(|err| format!("read status.json: {err}"))?;
    let status: Status =
        serde_json::from_slice(&text).map_err(|err| format!("read status.json: {err}"))?;
    if status.format != FORMAT {
        return Err(format!(
            "status.json has format {:?}; this host reads {FORMAT}",
            status.format
        ));
    }
    Ok(Some(status))
}

/// The console as the VMM wrote it, without the carriage returns of the
/// serial line.
fn strip_carriage_returns(path: &Path) {
    if let Ok(text) = std::fs::read(path)
        && text.contains(&b'\r')
    {
        let text: Vec<u8> = text.into_iter().filter(|byte| *byte != b'\r').collect();
        let _ = std::fs::write(path, text);
    }
}

/// Where a guest file goes on the job drive: its path below `/job/`, plain
/// names, not `job.json` and not under `out/`. Under `tree/` it goes into
/// the frozen tree, over what is there.
fn job_path(guest_path: &str) -> Result<PathBuf> {
    let relative = guest_path.strip_prefix(JOB).unwrap_or("");
    let first = relative.split('/').next().unwrap_or("");
    if relative.is_empty() || relative == microvm_guest::JOB_FILE || first == OUT_DIR {
        return Err(Error::Refused(format!(
            "{guest_path:?}: guest files go under /job/, not job.json and not under out/"
        )));
    }
    Ok(PathBuf::from(relative))
}

/// Where the guest file at `relative` goes in `stage`, made ready: every
/// directory on the way must be a directory of the stage, made when it is
/// missing, never a link (the tree may hold links pointing anywhere on the
/// host), and whatever lies at the place goes, so that the file replaces it
/// and nothing is written through a link. For a `directory`, a directory
/// already at the place stays.
fn place(stage: &Path, relative: &Path, directory: bool) -> Result<PathBuf> {
    let names: Vec<_> = relative.iter().collect();
    let Some((last, directories)) = names.split_last() else {
        return Err(Error::Refused("a guest file without a path".into()));
    };
    let mut path = stage.to_path_buf();
    for (depth, name) in directories.iter().enumerate() {
        path.push(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                let on_the_way: PathBuf = names[..=depth].iter().collect();
                return Err(Error::Refused(format!(
                    "{}: {} is a link or a file in the job drive, not a directory",
                    relative.display(),
                    on_the_way.display()
                )));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&path).map_err(|source| Error::Io {
                    path: path.clone(),
                    source,
                })?;
            }
            Err(source) => return Err(Error::Io { path, source }),
        }
    }
    path.push(last);
    let cleared = match std::fs::symlink_metadata(&path) {
        Ok(meta) if directory && meta.is_dir() => Ok(()),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
        Ok(_) => std::fs::remove_file(&path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    };
    cleared.map_err(|source| Error::Io {
        path: path.clone(),
        source,
    })?;
    Ok(path)
}

/// Bytes `path` takes on its disk, everything below it included, plus a
/// block for each entry; links are not followed.
fn size_of(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    let mut total = meta.blocks() * 512 + 4096;
    if meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        for entry in entries.flatten() {
            total += size_of(&entry.path());
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_is_read_only_from_a_plain_file_of_this_format() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("status.json");
        assert_eq!(read_status(&path), Ok(None));
        std::fs::write(
            &path,
            r#"{"format":"microvm-guest/1","outcome":"exited","exit_code":7,"command_ms":3}"#,
        )
        .unwrap();
        let status = read_status(&path).unwrap().unwrap();
        assert_eq!(status.ending, Ending::Exited { exit_code: 7 });
        std::fs::write(
            &path,
            r#"{"format":"microvm-guest/2","outcome":"timed-out"}"#,
        )
        .unwrap();
        assert!(read_status(&path).unwrap_err().contains("microvm-guest/2"));
        // What came back from the guest may point anywhere on this machine.
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", &path).unwrap();
        assert!(read_status(&path).unwrap_err().contains("not a plain file"));
    }

    #[test]
    fn a_guest_file_is_placed_in_the_stage_and_never_through_a_link() {
        let base = tempfile::tempdir().unwrap();
        let host = base.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("x"), "the host's").unwrap();
        let stage = base.path().join("stage");
        std::fs::create_dir_all(stage.join("tree/real")).unwrap();
        std::fs::write(stage.join("tree/file"), "the tree's").unwrap();
        std::os::unix::fs::symlink(&host, stage.join("tree/linked")).unwrap();
        std::os::unix::fs::symlink(host.join("x"), stage.join("tree/x")).unwrap();
        assert_eq!(
            place(&stage, Path::new("hidden/deep/a"), false).unwrap(),
            stage.join("hidden/deep/a")
        );
        assert!(stage.join("hidden/deep").is_dir());
        let err = place(&stage, Path::new("tree/linked/x"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("tree/linked is a link"), "{err}");
        let err = place(&stage, Path::new("tree/file/x"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("tree/file is a link or a file"), "{err}");
        for name in ["tree/x", "tree/file", "tree/real"] {
            assert_eq!(
                place(&stage, Path::new(name), false).unwrap(),
                stage.join(name)
            );
            assert!(
                std::fs::symlink_metadata(stage.join(name)).is_err(),
                "{name}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(host.join("x")).unwrap(),
            "the host's"
        );
        assert_eq!(std::fs::read_dir(&host).unwrap().count(), 1);
    }

    #[test]
    fn a_guest_directory_keeps_a_directory_at_its_place_and_refuses_a_link() {
        let base = tempfile::tempdir().unwrap();
        let stage = base.path().join("stage");
        std::fs::create_dir_all(stage.join("tree/kept")).unwrap();
        std::fs::write(stage.join("tree/kept/a"), "a").unwrap();
        std::os::unix::fs::symlink("/", stage.join("tree/root")).unwrap();
        let kept = place(&stage, Path::new("tree/kept"), true).unwrap();
        assert!(kept.join("a").is_file());
        assert!(place(&stage, Path::new("tree/root/x"), true).is_err());
        let made = place(&stage, Path::new("given/empty"), true).unwrap();
        assert!(!made.exists() && made.parent().unwrap().is_dir());
    }

    #[test]
    fn guest_files_go_under_job_and_nowhere_else() {
        assert_eq!(
            job_path("/job/hidden/tests.rs").unwrap(),
            Path::new("hidden/tests.rs")
        );
        assert_eq!(job_path("/job/tool").unwrap(), Path::new("tool"));
        for bad in [
            "/etc/x",
            "/job/",
            "/job/job.json",
            "/job/out/stdout",
            "/jobs/x",
        ] {
            assert!(job_path(bad).is_err(), "{bad}");
        }
    }
}
