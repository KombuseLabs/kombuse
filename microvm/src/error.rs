//! The crate's error type.

use std::io;
use std::path::{Path, PathBuf};

/// What went wrong on the host.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// What a run was given does not fit, and nothing was made: a path that
    /// is not absolute, a link where a file is wanted, a tree over a bound.
    #[error("{0}")]
    Refused(String),
    /// The bytes are not the pinned ones.
    #[error("{what} has SHA-256 {actual}, not the pinned {expected}")]
    Checksum {
        /// The file, or what it stands for.
        what: String,
        /// The pin.
        expected: String,
        /// What the bytes hash to.
        actual: String,
    },
    /// The chosen backend cannot run the spec; every need it lacks is
    /// named. Nothing was made.
    #[error("{backend} cannot run this spec: it lacks {}", join(needs))]
    Unsupported {
        /// The backend.
        backend: crate::backend::BackendId,
        /// What the spec needs that it lacks.
        needs: Vec<crate::backend::Need>,
    },
    /// A pinned download did not arrive: the URL is not one that is taken,
    /// the network or TLS failed, the server answered with an error, or the
    /// file could not be unpacked. Nothing was kept.
    #[error("cannot download {what}: {message}")]
    Download {
        /// The URL, or the member of an archive.
        what: String,
        /// Why not, with every cause.
        message: String,
    },
    /// Reading or writing a file failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The error.
        source: io::Error,
    },
}

fn join(needs: &[crate::backend::Need]) -> String {
    needs
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A result of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// [`Error::Refused`] with `message`.
    pub(crate) fn refused(message: impl Into<String>) -> Error {
        Error::Refused(message.into())
    }
}

/// Names the path an I/O error happened at.
pub(crate) trait At<T> {
    /// The error as [`Error::Io`] at `path`.
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> At<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}
