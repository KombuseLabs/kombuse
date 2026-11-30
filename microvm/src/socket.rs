//! A host Unix listener owned by one run, with identity-checked cleanup,
//! and a way to name a socket whose path is too long for a socket address
//! ([`Short`]).

use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

/// Removes only the socket created by this run, never a replacement.
pub struct Socket {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Socket {
    /// Bind a new pathname without unlinking existing entries. The listener
    /// is nonblocking so backends can hand it to their async runtime.
    pub fn bind(path: &Path) -> io::Result<(Self, UnixListener)> {
        let listener = at_short_path(path, |path| UnixListener::bind(path))?;
        let meta = std::fs::symlink_metadata(path)?;
        let owned = Self {
            path: path.into(),
            device: meta.dev(),
            inode: meta.ino(),
        };
        listener.set_nonblocking(true)?;
        Ok((owned, listener))
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.dev() == self.device && m.ino() == self.inode)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn at_short_path<T>(path: &Path, op: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let short = Short::of(path)?;
    op(short.path())
}

/// A name for the socket file at `path` that fits a socket address (108
/// bytes on Linux, 104 on macOS): the path itself when it is short, else
/// one through its directory. It holds for as long as this value lives,
/// which a bind or connect has to outlast.
///
/// On Linux the directory is opened and named as `/proc/self/fd/<n>`,
/// which leaves nothing behind. Elsewhere there is no such name: a link to
/// the directory is made in a new directory of the user's own under
/// `/tmp`, and both are removed when the value is dropped.
pub struct Short {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    _directory: Option<std::fs::File>,
    #[cfg(not(target_os = "linux"))]
    made: Option<PathBuf>,
}

impl Short {
    /// The name for `path`, which need not exist yet; its directory must.
    pub fn of(path: &Path) -> io::Result<Short> {
        if path.as_os_str().len() < 100 {
            return Ok(Short {
                path: path.to_path_buf(),
                #[cfg(target_os = "linux")]
                _directory: None,
                #[cfg(not(target_os = "linux"))]
                made: None,
            });
        }
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::other("no socket file named"));
        };
        Self::through(parent, name)
    }

    #[cfg(target_os = "linux")]
    fn through(parent: &Path, name: &std::ffi::OsStr) -> io::Result<Short> {
        use std::os::fd::AsRawFd as _;
        let directory = std::fs::File::open(parent)?;
        Ok(Short {
            path: Path::new("/proc/self/fd")
                .join(directory.as_raw_fd().to_string())
                .join(name),
            _directory: Some(directory),
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn through(parent: &Path, name: &std::ffi::OsStr) -> io::Result<Short> {
        let mut template = *b"/tmp/microvm.XXXXXX\0";
        // SAFETY: a writable, NUL-terminated template; mkdtemp makes a new
        // directory, mode 0700, and writes its name into the template.
        if unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        let made = PathBuf::from(
            std::str::from_utf8(&template[..template.len() - 1])
                .map_err(io::Error::other)?
                .to_owned(),
        );
        let short = Short {
            path: made.join("d").join(name),
            made: Some(made),
        };
        // A failure from here on drops `short`, which removes the directory.
        std::os::unix::fs::symlink(parent, short.path.parent().unwrap_or(&short.path))?;
        Ok(short)
    }

    /// The name to bind or connect to.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for Short {
    fn drop(&mut self) {
        if let Some(made) = &self.made {
            let _ = std::fs::remove_file(made.join("d"));
            let _ = std::fs::remove_dir(made);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_never_replaces_or_unlinks_someone_elses_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("listener.sock");
        let (owned, listener) = Socket::bind(&path).unwrap();
        assert!(Socket::bind(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "replacement").unwrap();
        drop((owned, listener));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement");
    }

    #[test]
    fn a_socket_behind_a_long_path_is_bound_and_reached_and_nothing_is_left() {
        let temp = tempfile::tempdir().unwrap();
        let deep = temp.path().join("a".repeat(60)).join("b".repeat(60));
        std::fs::create_dir_all(&deep).unwrap();
        let path = deep.join("listener.sock");
        assert!(path.as_os_str().len() > 108);
        let (owned, listener) = Socket::bind(&path).unwrap();
        let short = Short::of(&path).unwrap();
        let name = short.path().to_path_buf();
        assert!(name.as_os_str().len() < 100, "{name:?}");
        std::os::unix::net::UnixStream::connect(&name).unwrap();
        listener.set_nonblocking(false).unwrap();
        listener.accept().unwrap();
        drop(short);
        // What was made for the name is gone; the socket is the run's.
        #[cfg(not(target_os = "linux"))]
        assert!(!name.parent().unwrap().parent().unwrap().exists());
        assert!(path.exists());
        drop((owned, listener));
        assert!(!path.exists());
    }
}
