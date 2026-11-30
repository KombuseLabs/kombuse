//! Files and directories put in place whole: filled under a part name beside
//! their target, then renamed, or removed when dropped before that.
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A new part's path for `target`: `.<target>.<process>-<n>.part`.
fn part_path(target: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = target.file_name().map_or_else(
        || "file".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    target.with_file_name(format!(".{name}.{}-{n}.part", std::process::id()))
}

/// A directory on its way to its target, removed with everything in it when dropped.
pub(crate) struct PartDir {
    path: PathBuf,
}

impl PartDir {
    /// Makes the directory for `target`, empty.
    pub(crate) fn beside(target: &Path) -> io::Result<PartDir> {
        let path = part_path(target);
        std::fs::create_dir(&path)?;
        Ok(PartDir { path })
    }
    /// Where the directory lies, to be filled.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PartDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Writes `bytes` to `path` whole: into a part beside it, then renamed over it.
pub(crate) fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let part = part_path(path);
    if let Err(e) = std::fs::write(&part, bytes).and_then(|()| std::fs::rename(&part, path)) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    Ok(())
}

/// Flushes a directory, so a rename in it outlives a crash.
pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}
