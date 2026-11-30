//! A directory put in place whole: filled under a part name beside its
//! target, then renamed, or removed when dropped before that.
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A directory on its way to its target, named `.<target>.<process>-<n>.part`.
#[derive(Debug)]
pub(crate) struct PartDir {
    path: PathBuf,
    target: PathBuf,
}

impl PartDir {
    /// Makes the directory for `target`, empty.
    pub(crate) fn beside(target: &Path) -> io::Result<PartDir> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = target.file_name().map_or_else(
            || "file".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        let path = target.with_file_name(format!(".{name}.{}-{n}.part", std::process::id()));
        std::fs::create_dir(&path)?;
        Ok(PartDir {
            path,
            target: target.to_path_buf(),
        })
    }

    /// Where the directory lies, to be filled.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Renames the directory to its target; like `rename(2)`, it replaces an
    /// empty directory there and fails on one that holds something.
    pub(crate) fn keep(mut self) -> io::Result<()> {
        std::fs::rename(&self.path, &self.target)?;
        self.path = PathBuf::new();
        Ok(())
    }
}

impl Drop for PartDir {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Flushes a directory, so a rename in it outlives a crash.
pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}
