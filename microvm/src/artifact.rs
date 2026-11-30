//! Pinned files: what a run boots or loads, named by path and SHA-256.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::file::{self, Links};
use crate::hash;

/// A local file and the identity it must have before a run uses it.
///
/// Nothing is downloaded or looked up: the path is the file.
///
/// ```
/// use microvm::Artifact;
///
/// let kernel: Artifact = serde_json::from_str(r#"{
///     "path": "/var/cache/vm/vmlinux",
///     "version": "6.1.155",
///     "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
/// }"#).unwrap();
/// assert!(kernel.check().is_ok());
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    /// An absolute local path without symbolic links.
    pub path: PathBuf,
    /// The build or release, with the architecture where it matters; absent
    /// when nobody recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The SHA-256 of the whole file, lower-case hex.
    pub sha256: String,
}

impl Artifact {
    /// Checks the pin itself, without reading the file: an absolute path
    /// and a well-formed SHA-256.
    pub fn check(&self) -> Result<()> {
        if !self.path.is_absolute() {
            return Err(Error::refused(format!(
                "{}: an artifact's path must be absolute",
                self.path.display()
            )));
        }
        if !hash::is_sha256(&self.sha256) {
            return Err(Error::refused(format!(
                "{}: the pin is not a SHA-256 in lower-case hex",
                self.path.display()
            )));
        }
        Ok(())
    }

    /// The file's bytes, at most `max`, after checking they are the pinned
    /// ones.
    pub fn read(&self, max: usize) -> Result<Vec<u8>> {
        self.check()?;
        let bytes = file::read_regular(&self.path, max, Links::Any)?;
        let actual = hash::sha256_bytes(&bytes);
        if actual != self.sha256 {
            return Err(Error::Checksum {
                what: self.path.display().to_string(),
                expected: self.sha256.clone(),
                actual,
            });
        }
        Ok(bytes)
    }

    /// Copies the pinned bytes to a new file at `target`, read-only, and
    /// executable when `executable`. The copy is what a run then uses, so a
    /// change to the original afterwards does not reach it.
    pub fn freeze(&self, target: &Path, executable: bool, max: usize) -> Result<()> {
        let bytes = self.read(max)?;
        file::write_new(target, &bytes, if executable { 0o500 } else { 0o400 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pinned(dir: &Path, bytes: &[u8]) -> Artifact {
        let path = dir.join("kernel");
        std::fs::write(&path, bytes).unwrap();
        Artifact {
            path,
            version: None,
            sha256: hash::sha256_bytes(bytes),
        }
    }

    #[test]
    fn a_frozen_copy_is_the_pinned_bytes_and_ignores_later_changes() {
        let dir = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(dir.path()).unwrap();
        let artifact = pinned(&dir, b"kernel bytes");
        artifact.freeze(&dir.join("frozen"), true, 64).unwrap();
        std::fs::write(&artifact.path, b"changed").unwrap();
        assert_eq!(std::fs::read(dir.join("frozen")).unwrap(), b"kernel bytes");
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(dir.join("frozen"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o500);
    }

    #[test]
    fn other_bytes_a_bad_pin_or_a_relative_path_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(dir.path()).unwrap();
        let mut artifact = pinned(&dir, b"kernel bytes");
        std::fs::write(&artifact.path, b"other bytes!").unwrap();
        assert!(matches!(artifact.read(64), Err(Error::Checksum { .. })));
        assert!(artifact.freeze(&dir.join("frozen"), false, 64).is_err());
        assert!(!dir.join("frozen").exists());
        artifact.sha256 = artifact.sha256.to_uppercase();
        assert!(matches!(artifact.check(), Err(Error::Refused(_))));
        artifact.path = PathBuf::from("kernel");
        assert!(artifact.check().is_err());
    }

    #[test]
    fn an_unrecorded_version_stays_absent_and_unknown_fields_are_refused() {
        let artifact = Artifact {
            path: PathBuf::from("/k"),
            version: None,
            sha256: "0".repeat(64),
        };
        let json = serde_json::to_string(&artifact).unwrap();
        assert!(!json.contains("version"), "{json}");
        assert_eq!(serde_json::from_str::<Artifact>(&json).unwrap(), artifact);
        let extra = json.replace('}', r#","size":1}"#);
        assert!(serde_json::from_str::<Artifact>(&extra).is_err());
    }
}
