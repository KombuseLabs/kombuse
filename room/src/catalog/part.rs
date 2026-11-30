//! A directory put in place whole, and SHA-256 in lowercase hex.
use sha2::Digest;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A directory on its way to its target, named `.<target>.<process>-<n>.part`;
/// renamed into place by `keep`, removed with everything in it when dropped.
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

/// An incremental SHA-256 whose result is lowercase hex.
pub(crate) struct Sha256(sha2::Sha256);

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self(sha2::Sha256::new())
    }
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
    pub(crate) fn finish(self) -> String {
        format!("{:x}", self.0.finalize())
    }
}
