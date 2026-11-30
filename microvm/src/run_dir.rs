//! The directory of one run: everything a run writes goes there, and
//! nothing a run left is there for the next one.

use std::path::{Path, PathBuf};

use crate::error::{At as _, Error, Result};

/// A run's directory, created empty or found empty.
#[derive(Debug)]
pub struct RunDir(PathBuf);

impl RunDir {
    /// Takes `path` as a run's directory: creates it with its parents, or
    /// takes it when it exists and is empty. A directory that holds
    /// anything is refused and left as it is. The directory is known by its
    /// canonical path from here on: no `..`, no link on the way.
    pub fn create(path: &Path) -> Result<RunDir> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).at(parent)?;
        }
        match std::fs::create_dir(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::fs::read_dir(path).at(path)?.next().is_some() {
                    return Err(Error::refused(format!(
                        "{}: the run directory exists and is not empty",
                        path.display()
                    )));
                }
            }
            Err(err) => return Err(err).at(path),
        }
        Ok(RunDir(std::fs::canonicalize(path).at(path)?))
    }

    /// A name under `parent` that is not taken yet:
    /// `<seconds since 1970>-<process id>`, then `-<kind>` when one is
    /// given, and `-<n>` while that is taken. Nothing is created.
    pub fn new_name(parent: &Path, kind: Option<&str>) -> PathBuf {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let mut base = format!("{seconds}-{}", std::process::id());
        if let Some(kind) = kind {
            base = format!("{base}-{kind}");
        }
        let mut dir = parent.join(&base);
        let mut n = 1;
        while dir.exists() {
            dir = parent.join(format!("{base}-{n}"));
            n += 1;
        }
        dir
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_directory_that_holds_something_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("run");
        RunDir::create(&dir).unwrap();
        RunDir::create(&dir).unwrap();
        std::fs::write(dir.join("result.json"), b"{}").unwrap();
        assert!(matches!(RunDir::create(&dir), Err(Error::Refused(_))));
        assert_eq!(std::fs::read(dir.join("result.json")).unwrap(), b"{}");
        let deeper = RunDir::create(&dir.join("deeper/new")).unwrap();
        assert!(deeper.path().is_dir());
        let roundabout = RunDir::create(&dir.join("deeper/../other")).unwrap();
        assert_eq!(
            roundabout.path(),
            std::fs::canonicalize(dir.join("other")).unwrap()
        );
    }

    #[test]
    fn a_new_name_is_named_by_its_kind_and_not_taken() {
        let temp = tempfile::tempdir().unwrap();
        let runs = temp.path();
        let first = RunDir::new_name(runs, Some("fetch"));
        assert_eq!(first.parent(), Some(runs));
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.ends_with(&format!("-{}-fetch", std::process::id())),
            "{name}"
        );
        std::fs::create_dir_all(&first).unwrap();
        let second = RunDir::new_name(runs, Some("fetch"));
        assert_ne!(second, first);
        assert!(!second.exists());
        let plain = RunDir::new_name(runs, None);
        let name = plain.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.ends_with(&format!("-{}", std::process::id())),
            "{name}"
        );
    }
}
