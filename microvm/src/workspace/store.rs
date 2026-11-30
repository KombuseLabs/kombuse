use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result, ensure};
use microvm::file::{self, Links};

use crate::workspace::{FORMAT, Phase, Receipt, Request, Snapshot};

const MAX_SNAPSHOT: usize = 8 * 1024 * 1024;
static TEMP: AtomicU64 = AtomicU64::new(0);

pub(crate) struct Lock(File);
impl Lock {
    pub(crate) fn acquire(directory: &Path, name: &str) -> Result<Self> {
        check_directory(directory)?;
        let path = directory.join(name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)?;
        let m = file.metadata()?;
        ensure!(
            m.is_file() && m.nlink() == 1 && m.uid() == unsafe { libc::geteuid() },
            "invalid workspace lock"
        );
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error()).context("workspace busy");
        }
        Ok(Self(file))
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub(crate) fn check_directory(directory: &Path) -> Result<()> {
    ensure!(
        directory.is_absolute() && fs::canonicalize(directory)? == directory,
        "workspace path must be absolute without symlinks"
    );
    let m = fs::symlink_metadata(directory)?;
    ensure!(
        m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0,
        "workspace directory must be owned by this user and private"
    );
    Ok(())
}

pub(crate) fn mkdir(path: &Path) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    sync_dir(path.parent().context("directory has no parent")?)
}

/// Read the authoritative snapshot without starting, reconciling or changing a VM.
pub fn inspect(directory: &Path) -> Result<Snapshot> {
    check_directory(directory)?;
    let data = file::read_regular(&directory.join("workspace.json"), MAX_SNAPSHOT, Links::One)?;
    let state: Snapshot = serde_json::from_slice(&data)?;
    ensure!(state.format == FORMAT, "unsupported workspace format");
    state.profile.validate()?;
    if let Some(h) = &state.head {
        h.check()?;
        ensure!(
            h.path == directory.join("states").join(format!("{}.ext4", h.sha256)),
            "head is outside workspace states"
        );
    }
    Ok(state)
}

pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

pub(crate) fn publish(directory: &Path, state: &Snapshot) -> Result<()> {
    publish_at(directory, state, |_| Ok(()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Boundary {
    BeforeWrite,
    FileFlushed,
    Renamed,
    DirectoryFlushed,
}

fn publish_at(
    directory: &Path,
    state: &Snapshot,
    checkpoint: impl Fn(Boundary) -> Result<()>,
) -> Result<()> {
    checkpoint(Boundary::BeforeWrite)?;
    let bytes = serde_json::to_vec_pretty(state)?;
    ensure!(
        bytes.len() <= MAX_SNAPSHOT,
        "workspace snapshot exceeds 8 MiB"
    );
    let temp = directory.join(format!(
        ".snapshot-{}-{}",
        std::process::id(),
        TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    file::write_new(&temp, &bytes, 0o600)?;
    checkpoint(Boundary::FileFlushed)?;
    if let Err(e) = fs::rename(&temp, directory.join("workspace.json")) {
        let _ = fs::remove_file(&temp);
        return Err(e.into());
    }
    checkpoint(Boundary::Renamed)?;
    sync_dir(directory).context(
        "snapshot renamed but directory flush failed; outcome unknown, reread before retry",
    )?;
    checkpoint(Boundary::DirectoryFlushed)
}

pub(crate) fn update<T>(
    directory: &Path,
    generation: u64,
    f: impl FnOnce(&mut Snapshot) -> Result<T>,
) -> Result<T> {
    let _lock = Lock::acquire(directory, "state.lock")?;
    let mut s = inspect(directory)?;
    ensure!(
        s.generation == generation,
        "stale workspace owner generation"
    );
    s.revision = s.revision.checked_add(1).context("revision exhausted")?;
    let result = f(&mut s)?;
    publish(directory, &s)?;
    Ok(result)
}

pub(crate) fn install(directory: &Path, path: &Path) -> Result<microvm::Artifact> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.nlink() == 1,
        "state output is not a private regular file"
    );
    File::open(path)?.sync_all()?;
    let sha256 = microvm::hash::sha256_file(path)?;
    let target = directory.join("states").join(format!("{sha256}.ext4"));
    // link is an atomic no-replace installation on the same filesystem.
    // Never overwrite a digest name, even if another file appeared there.
    fs::set_permissions(path, fs::Permissions::from_mode(0o400))?;
    match fs::hard_link(path, &target) {
        Ok(()) => {
            fs::remove_file(path)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                microvm::hash::sha256_file(&target)? == sha256,
                "existing state digest mismatch"
            );
            fs::remove_file(path)?;
        }
        Err(e) => return Err(e.into()),
    }
    sync_dir(&directory.join("states"))?;
    Ok(microvm::Artifact {
        path: target,
        sha256,
        version: None,
    })
}

/// Recover an abandoned session only when no owner holds its kernel lock.
/// Completed receipts replay before concurrency checks.
pub fn reconcile(directory: &Path, request: &Request) -> Result<Receipt> {
    let _owner = Lock::acquire(directory, "owner.lock")?;
    let _state = Lock::acquire(directory, "state.lock")?;
    let mut s = inspect(directory)?;
    if let Some(r) = s.replay("reconcile", request)? {
        return Ok(r);
    }
    ensure!(s.phase != Phase::Deleted, "workspace is deleted");
    s.revision += 1;
    s.generation += 1;
    let lost = s.phase != Phase::Stopped || !s.pending.is_empty();
    s.phase = Phase::Stopped;
    if lost {
        s.error = Some("owner lost; uncommitted session discarded".into());
    }
    let pending: Vec<_> = s.pending.keys().cloned().collect();
    for id in pending {
        s.finish(&id, Some("owner lost; operation did not complete".into()))?;
    }
    s.admit("reconcile", request);
    let r = s.finish(&request.id, None)?;
    publish(directory, &s)?;
    cleanup(directory, &s)?;
    Ok(r)
}

/// Tombstone a stopped workspace, preserving receipts for replay.
pub fn delete(directory: &Path, request: &Request) -> Result<Receipt> {
    let _owner = Lock::acquire(directory, "owner.lock")?;
    let _state = Lock::acquire(directory, "state.lock")?;
    let mut s = inspect(directory)?;
    if let Some(r) = s.replay("delete", request)? {
        return Ok(r);
    }
    ensure!(
        s.phase == Phase::Stopped,
        "workspace must be stopped before deletion"
    );
    s.revision += 1;
    s.phase = Phase::Deleted;
    s.head = None;
    s.admit("delete", request);
    let r = s.finish(&request.id, None)?;
    publish(directory, &s)?;
    cleanup(directory, &s)?;
    Ok(r)
}

/// Give a stopped workspace's sessions new layers and guest files: what is
/// given anew to every session (an editor's layer and the scripts that name
/// it), never what its state is kept against. The image, the layers below
/// [`Profile::base_layers`](crate::workspace::Profile::base_layers) and the
/// rest of the profile stay as they are, and so do the head and the
/// generation. Each new artifact must match its pin. Replayed by request id.
pub fn relayer(
    directory: &Path,
    request: &Request,
    layers: Vec<microvm::Artifact>,
    files: Vec<microvm::spec::GuestFile>,
) -> Result<Receipt> {
    use microvm::spec::Root;
    let _owner = Lock::acquire(directory, "owner.lock")?;
    let _state = Lock::acquire(directory, "state.lock")?;
    let mut s = inspect(directory)?;
    if let Some(r) = s.replay("relayer", request)? {
        return Ok(r);
    }
    ensure!(
        s.phase == Phase::Stopped && s.pending.is_empty(),
        "workspace must be stopped, with nothing pending, before its layers change"
    );
    let mut profile = s.profile.clone();
    let Root::Image {
        layers: current, ..
    } = &mut profile.session.root
    else {
        anyhow::bail!("workspace session has no image root");
    };
    let base = profile.base_layers.unwrap_or(current.len());
    ensure!(
        layers.len() >= base && layers[..base] == current[..base],
        "the {base} base layers the state is kept against cannot change"
    );
    *current = layers;
    profile.session.files = files;
    profile.validate()?;
    let Root::Image { layers, .. } = &profile.session.root else {
        unreachable!("checked above");
    };
    for artifact in layers
        .iter()
        .chain(profile.session.files.iter().map(|f| &f.artifact))
    {
        artifact.check()?;
        let actual = microvm::hash::sha256_file(&artifact.path)
            .with_context(|| format!("{}", artifact.path.display()))?;
        ensure!(
            actual == artifact.sha256,
            "{} does not match its pin",
            artifact.path.display()
        );
    }
    s.profile = profile;
    s.revision += 1;
    s.admit("relayer", request);
    let r = s.finish(&request.id, None)?;
    publish(directory, &s)?;
    Ok(r)
}

pub(crate) fn cleanup(directory: &Path, s: &Snapshot) -> Result<()> {
    // Call only while holding owner.lock, after snapshot publication. Receipts
    // retain digests, not history artifacts. Never traverse arbitrary paths.
    for e in fs::read_dir(directory.join("states"))? {
        let e = e?;
        if s.head.as_ref().is_some_and(|h| h.path == e.path()) {
            continue;
        }
        if e.file_type()?.is_file() {
            fs::remove_file(e.path())?;
        }
    }
    sync_dir(&directory.join("states"))?;
    for e in fs::read_dir(directory.join("sessions"))? {
        let e = e?;
        if s.phase != Phase::Deleted && e.file_name() == s.generation.to_string().as_str() {
            continue;
        }
        if e.file_type()?.is_dir() {
            fs::remove_dir_all(e.path())?;
        }
    }
    if s.phase == Phase::Deleted {
        for e in fs::read_dir(directory.join("captures"))? {
            let e = e?;
            if e.file_type()?.is_dir() {
                fs::remove_dir_all(e.path())?;
            }
        }
        sync_dir(&directory.join("captures"))?;
    }
    sync_dir(&directory.join("sessions"))?;
    Ok(())
}

pub(crate) fn session_dir(directory: &Path, generation: u64) -> PathBuf {
    directory.join("sessions").join(generation.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    #[test]
    fn publication_boundaries_never_split_head_from_receipt_or_revision() {
        for boundary in [
            Boundary::BeforeWrite,
            Boundary::FileFlushed,
            Boundary::Renamed,
            Boundary::DirectoryFlushed,
        ] {
            let temp = crate::workspace::tests::temp();
            let dir = temp.path().join("workspace");
            mkdir(&dir).unwrap();
            mkdir(&dir.join("states")).unwrap();
            let old_file = dir.join("old");
            fs::write(&old_file, "old state").unwrap();
            let old_head = install(&dir, &old_file).unwrap();
            let old = Snapshot {
                format: FORMAT.into(),
                creation_sha256: "0".repeat(64),
                profile: crate::workspace::tests::input(temp.path()).profile,
                head: Some(old_head),
                revision: 5,
                generation: 2,
                phase: Phase::Stopping,
                error: None,
                receipts: BTreeMap::new(),
                pending: BTreeMap::new(),
            };
            publish(&dir, &old).unwrap();
            let new_file = dir.join("new");
            fs::write(&new_file, "new state").unwrap();
            let new_head = install(&dir, &new_file).unwrap();
            // Installed state alone cannot change the authoritative head.
            assert_eq!(inspect(&dir).unwrap().head, old.head);
            let mut next = old.clone();
            next.revision += 1;
            next.phase = Phase::Stopped;
            next.head = Some(new_head);
            let request = Request {
                id: "stop".into(),
                expected_revision: 4,
            };
            next.admit("stop", &request);
            let receipt = next.finish("stop", None).unwrap();
            let result = publish_at(&dir, &next, |at| {
                if at == boundary {
                    anyhow::bail!("injected interruption at {at:?}");
                }
                Ok(())
            });
            assert!(result.is_err());
            let actual = inspect(&dir).unwrap();
            if matches!(boundary, Boundary::BeforeWrite | Boundary::FileFlushed) {
                assert_eq!(actual.head, old.head);
                assert_eq!(actual.revision, old.revision);
                assert!(!actual.receipts.contains_key("stop"));
            } else {
                assert_eq!(actual.head, next.head);
                assert_eq!(actual.revision, next.revision);
                assert_eq!(actual.replay("stop", &request).unwrap(), Some(receipt));
            }
        }
    }
}
