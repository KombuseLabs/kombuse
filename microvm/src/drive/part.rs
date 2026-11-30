//! Files on their way to their target: written beside it, renamed into
//! place, removed when dropped otherwise.

use std::path::{Path, PathBuf};

use microvm::{Error, Result};

/// A file being written beside its target, removed when dropped unless it
/// was put in place.
#[derive(Debug)]
pub struct Part(Option<PathBuf>);

impl Part {
    /// A part beside `target`, named after it, this process and a count.
    pub fn beside(target: &Path) -> Part {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        Part(Some(target.with_file_name(format!(
            ".{name}.part-{}-{n}",
            std::process::id()
        ))))
    }

    /// Where the part is being written.
    pub fn path(&self) -> &Path {
        self.0
            .as_deref()
            .expect("a part has its path until it is kept")
    }

    /// Renames the part onto `target`, replacing what is there.
    pub fn keep(mut self, target: &Path) -> Result<()> {
        let path = self.0.take().expect("kept once");
        std::fs::rename(&path, target).map_err(|source| {
            let _ = std::fs::remove_file(&path);
            Error::Io {
                path: target.to_path_buf(),
                source,
            }
        })
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}
