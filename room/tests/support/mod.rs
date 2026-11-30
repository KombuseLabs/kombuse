//! A test's own directory, removed with everything in it when dropped.
use std::path::Path;

/// It reads as its path: `dir.join("file")`, `&dir` where a `&Path` is wanted.
pub struct TestDir(tempfile::TempDir);

impl TestDir {
    /// A fresh, empty directory; `name` only labels it.
    pub fn new(name: &str) -> TestDir {
        TestDir(
            tempfile::Builder::new()
                .prefix(&format!("room-{name}-"))
                .tempdir()
                .unwrap(),
        )
    }
    /// The directory's path.
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl std::ops::Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        self.0.path()
    }
}
