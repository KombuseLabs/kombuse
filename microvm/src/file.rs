//! Single files read with a bound and written once.
//!
//! A file a run reads from the host is named by an absolute path without a
//! link in it, opened without following one, and read only up to a bound,
//! so a file that grows meanwhile cannot make the reader take more. A file a
//! run writes is new: an existing one is never replaced.

use std::fs::{OpenOptions, Permissions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use crate::error::{At as _, Error, Result};

/// Whether a file read with [`read_regular`] may have more than one name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Links {
    /// Any number of hard links.
    Any,
    /// Exactly one: a second name could change the file behind the
    /// reader's back.
    One,
}

/// The bytes of the regular file at `path`, at most `max` of them.
///
/// Refused: a relative path, a path with a symbolic link in it, anything
/// that is not a regular file, a file over `max` bytes, and with
/// [`Links::One`] a file with a second hard link.
pub fn read_regular(path: &Path, max: usize, links: Links) -> Result<Vec<u8>> {
    if !path.is_absolute() || std::fs::canonicalize(path).at(path)? != path {
        return Err(Error::refused(format!(
            "{}: must be an absolute path without symbolic links",
            path.display()
        )));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .at(path)?;
    let meta = file.metadata().at(path)?;
    if !meta.is_file() || (links == Links::One && meta.nlink() != 1) || meta.len() > max as u64 {
        return Err(Error::refused(format!(
            "{}: must be a regular file of at most {max} bytes{}",
            path.display(),
            if links == Links::One {
                " with one link"
            } else {
                ""
            }
        )));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .at(path)?;
    if bytes.len() > max {
        return Err(Error::refused(format!(
            "{}: grew over {max} bytes while it was read",
            path.display()
        )));
    }
    Ok(bytes)
}

/// Writes `bytes` to a new file at `path`, flushes it to disk, then gives it
/// `mode`. A file already at `path` is an error and stays as it was.
pub fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .at(path)?;
    file.write_all(bytes).at(path)?;
    file.sync_all().at(path)?;
    file.set_permissions(Permissions::from_mode(mode)).at(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_special_files_and_relative_paths_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(dir.path()).unwrap();
        let source = dir.join("source");
        std::fs::write(&source, b"test").unwrap();
        assert_eq!(read_regular(&source, 4, Links::One).unwrap(), b"test");
        assert!(matches!(
            read_regular(&source, 3, Links::Any),
            Err(Error::Refused(_))
        ));
        assert!(read_regular(Path::new("source"), 64, Links::Any).is_err());
        std::os::unix::fs::symlink(&source, dir.join("symlink")).unwrap();
        assert!(read_regular(&dir.join("symlink"), 64, Links::Any).is_err());
        std::fs::hard_link(&source, dir.join("hardlink")).unwrap();
        assert!(read_regular(&source, 64, Links::One).is_err());
        assert!(read_regular(&source, 64, Links::Any).is_ok());
        assert!(read_regular(&dir, 64, Links::Any).is_err());
    }

    #[test]
    fn a_new_file_gets_its_mode_and_never_replaces_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new");
        write_new(&path, b"first", 0o500).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o500
        );
        assert!(matches!(
            write_new(&path, b"second", 0o600),
            Err(Error::Io { .. })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
    }
}
