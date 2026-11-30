//! The e2fsprogs programs a run's drives are made and read with: `mke2fs`
//! makes the job drive and an upper drive, `e2fsck` checks and repairs
//! them, `debugfs` reads what the guest left, and `resize2fs` shrinks a
//! kept upper layer.
//!
//! A machine names them in its setup (`microvm-setup/1`, `e2fsprogs`),
//! each pinned like every other file a run depends on. Without that, they
//! are taken from `PATH`, as a Linux distribution installs them. A macOS
//! machine has no e2fsprogs of its own; `microvm build e2fsprogs` builds
//! them from the pinned source there.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Artifact, Result};

/// The oldest `mke2fs` that builds a file system from a directory the way
/// the runs need (`-d`).
pub const MKE2FS_MIN: [u32; 3] = [1, 47, 1];

/// The four programs, each pinned.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct E2fsprogs {
    /// `mke2fs`.
    pub mke2fs: Artifact,
    /// `e2fsck`.
    pub e2fsck: Artifact,
    /// `debugfs`.
    pub debugfs: Artifact,
    /// `resize2fs`.
    pub resize2fs: Artifact,
}

impl E2fsprogs {
    /// Each program's name and pin, in the order above.
    pub fn pins(&self) -> [(&'static str, &Artifact); 4] {
        [
            ("mke2fs", &self.mke2fs),
            ("e2fsck", &self.e2fsck),
            ("debugfs", &self.debugfs),
            ("resize2fs", &self.resize2fs),
        ]
    }

    /// Every pin well-formed (absolute path, a SHA-256); reads no file.
    pub fn check(&self) -> Result<()> {
        self.pins().iter().try_for_each(|(_, pin)| pin.check())
    }
}

/// The programs a run starts: the pinned ones' paths, or the names, found
/// on `PATH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Programs {
    /// `mke2fs`.
    pub mke2fs: PathBuf,
    /// `e2fsck`.
    pub e2fsck: PathBuf,
    /// `debugfs`.
    pub debugfs: PathBuf,
    /// `resize2fs`.
    pub resize2fs: PathBuf,
}

impl Programs {
    /// The programs of `PATH`.
    pub fn from_path() -> Programs {
        Programs {
            mke2fs: "mke2fs".into(),
            e2fsck: "e2fsck".into(),
            debugfs: "debugfs".into(),
            resize2fs: "resize2fs".into(),
        }
    }

    /// The pinned programs when there are any, else those of `PATH`.
    pub fn of(pinned: Option<&E2fsprogs>) -> Programs {
        match pinned {
            Some(e) => Programs {
                mke2fs: e.mke2fs.path.clone(),
                e2fsck: e.e2fsck.path.clone(),
                debugfs: e.debugfs.path.clone(),
                resize2fs: e.resize2fs.path.clone(),
            },
            None => Programs::from_path(),
        }
    }

    /// Each program's name and what is started for it.
    pub fn each(&self) -> [(&'static str, &Path); 4] {
        [
            ("mke2fs", &self.mke2fs),
            ("e2fsck", &self.e2fsck),
            ("debugfs", &self.debugfs),
            ("resize2fs", &self.resize2fs),
        ]
    }
}

impl Default for Programs {
    fn default() -> Programs {
        Programs::from_path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(path: &str) -> Artifact {
        Artifact {
            path: path.into(),
            version: None,
            sha256: "0".repeat(64),
        }
    }

    #[test]
    fn pinned_programs_are_started_by_path_and_the_rest_from_path() {
        let pinned = E2fsprogs {
            mke2fs: pin("/opt/e2fsprogs/sbin/mke2fs"),
            e2fsck: pin("/opt/e2fsprogs/sbin/e2fsck"),
            debugfs: pin("/opt/e2fsprogs/sbin/debugfs"),
            resize2fs: pin("/opt/e2fsprogs/sbin/resize2fs"),
        };
        assert!(pinned.check().is_ok());
        let programs = Programs::of(Some(&pinned));
        assert_eq!(programs.debugfs, Path::new("/opt/e2fsprogs/sbin/debugfs"));
        assert_eq!(Programs::of(None).debugfs, Path::new("debugfs"));
        let json = serde_json::to_value(&pinned).unwrap();
        assert_eq!(serde_json::from_value::<E2fsprogs>(json).unwrap(), pinned);
        let mut bad = pinned;
        bad.resize2fs.path = "resize2fs".into();
        assert!(bad.check().is_err());
    }
}
