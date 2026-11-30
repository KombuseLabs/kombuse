//! Writes that survive a crash, and the lock two instances share.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

/// The lock file in the frontends directory.
const LOCK: &str = ".lock";

/// Write `bytes` to `path` through a synced temporary file and a rename,
/// then sync the directory: a crash leaves the old file or the new one.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("no parent directory")?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("no file name")?;
    let tmp = dir.join(format!(".write-{name}-{}", std::process::id()));
    let result = (|| {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("{}: {e}", path.display()))?;
    sync_dir(dir);
    Ok(())
}

/// Sync a directory's entries. Best effort: not every platform opens
/// directories.
pub(crate) fn sync_dir(dir: &Path) {
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
}

/// Sync every file and directory under `root`, so a rename that publishes
/// it never exposes empty files after a crash.
#[cfg(feature = "updater")]
pub(crate) fn sync_tree(root: &Path) -> Result<(), String> {
    for entry in fs::read_dir(root).map_err(|e| format!("{}: {e}", root.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", root.display()))?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            File::open(entry.path())
                .and_then(|f| f.sync_all())
                .map_err(|e| format!("{}: {e}", entry.path().display()))?;
        }
    }
    sync_dir(root);
    Ok(())
}

/// The exclusive lock on the frontends directory `base`, waiting for
/// another instance to release it. Released when the file is dropped.
pub(crate) fn lock(base: &Path) -> Result<File, String> {
    let file = open_lock(base)?;
    file.lock()
        .map_err(|e| format!("lock {}: {e}", base.display()))?;
    Ok(file)
}

/// The lock if no other instance holds it.
pub(crate) fn try_lock(base: &Path) -> Option<File> {
    let file = open_lock(base).ok()?;
    file.try_lock().ok()?;
    Some(file)
}

fn open_lock(base: &Path) -> Result<File, String> {
    fs::create_dir_all(base).map_err(|e| format!("{}: {e}", base.display()))?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(base.join(LOCK))
        .map_err(|e| format!("{}: {e}", base.join(LOCK).display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::temp_dir;

    #[test]
    fn atomic_write_replaces_and_leaves_no_temporary_file() {
        let dir = temp_dir("atomic");
        let path = dir.join("active.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn second_lock_waits() {
        let dir = temp_dir("lock");
        let held = lock(&dir).unwrap();
        assert!(try_lock(&dir).is_none());
        drop(held);
        assert!(try_lock(&dir).is_some());
        fs::remove_dir_all(dir).unwrap();
    }
}
