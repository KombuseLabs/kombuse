//! A pinned download into the cache, checked.
//!
//! A download goes to a temporary file beside its target and is hashed as
//! it arrives. Only a file whose SHA-256 is the pinned one is renamed into
//! place; any failure removes what was written, so the cache never holds a
//! file that is not the pinned one under the pinned name.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use microvm::hash::{self, Sha256};
use microvm::{Error, Result};
use tokio::io::AsyncWriteExt as _;

use crate::firecracker::Download;
use microvm::drive::Part;

/// Sent with every download.
const USER_AGENT: &str = concat!("microvm/", env!("CARGO_PKG_VERSION"));

/// What [`fetch()`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetched {
    /// The file was there already, with the pinned hash; nothing was
    /// downloaded.
    AlreadyThere,
    /// The file was downloaded, checked and put in place.
    Downloaded,
    /// A file of that name with other bytes was there; it was replaced by a
    /// download that matches.
    Replaced,
}

/// Puts `download` into the directory `cache`, which is made if it is
/// missing. A file that is there with the pinned hash is kept as it is; one
/// with another hash is replaced, but only by a download that matches.
pub async fn fetch(download: &Download, cache: &Path) -> Result<Fetched> {
    let target = cache.join(download.file);
    let mut fetched = Fetched::Downloaded;
    if target.exists() {
        if hash_file(target.clone()).await? == download.sha256 {
            return Ok(Fetched::AlreadyThere);
        }
        fetched = Fetched::Replaced;
    }
    if !allowed_url(download.url) {
        return Err(Error::Download {
            what: download.url.into(),
            message: "not an https:// URL (plain http:// is taken only for this machine)".into(),
        });
    }
    std::fs::create_dir_all(cache).map_err(|source| io(cache, source))?;

    let part = Part::beside(&target);
    let actual = download_to(download.url, part.path()).await?;
    if actual != download.download_sha256 {
        return Err(Error::Checksum {
            what: format!("{} (nothing was kept)", download.url),
            expected: download.download_sha256.into(),
            actual,
        });
    }
    let file = match download.member {
        None => part,
        Some(member) => {
            let unpacked = Part::beside(&target);
            unpack(part.path(), member, unpacked.path()).await?;
            drop(part);
            let actual = hash_file(unpacked.path().to_path_buf()).await?;
            if actual != download.sha256 {
                return Err(Error::Checksum {
                    what: format!("{member} (nothing was kept)"),
                    expected: download.sha256.into(),
                    actual,
                });
            }
            unpacked
        }
    };
    let mode = if download.executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(mode))
        .map_err(|source| io(file.path(), source))?;
    file.keep(&target)?;
    Ok(fetched)
}

/// Whether requests may go to `url`: `https://`, or plain `http://` to this
/// machine only (`127.0.0.1`, `localhost`, `[::1]`, with an optional port),
/// which is what tests serve from.
pub(crate) fn allowed_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return url.starts_with("https://");
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    };
    !authority.contains('@') && matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

fn io(path: &Path, source: std::io::Error) -> Error {
    Error::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// The SHA-256 of the file at `path`, on a blocking thread.
async fn hash_file(path: PathBuf) -> Result<String> {
    let at = path.clone();
    tokio::task::spawn_blocking(move || hash::sha256_file(&path))
        .await
        .unwrap_or_else(|join| Err(std::io::Error::other(join)))
        .map_err(|source| io(&at, source))
}

/// `err` and every error that caused it, as one line: reqwest's own message
/// alone often says only "error sending request".
fn error_chain(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Downloads `url` into the file `path` and returns the SHA-256 of what
/// arrived. Redirects are followed: a release on GitHub is served from
/// another host. The hash, not the transport, is what makes the bytes
/// trusted, and no credential is sent.
async fn download_to(url: &str, path: &Path) -> Result<String> {
    let failed = |err: reqwest::Error| Error::Download {
        what: url.into(),
        message: error_chain(&err),
    };
    // reqwest is built without a crypto provider of its own; ring is
    // installed for the process. One installed before stays.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()
        .map_err(failed)?;
    let mut response = client.get(url).send().await.map_err(failed)?;
    if !response.status().is_success() {
        return Err(Error::Download {
            what: url.into(),
            message: format!("the server answered {}", response.status().as_u16()),
        });
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|source| io(path, source))?;
    let mut hash = Sha256::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        hash.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|source| io(path, source))?;
    }
    file.sync_all().await.map_err(|source| io(path, source))?;
    Ok(hash.finish())
}

/// Writes the member `member` of the gzipped tar archive `archive` to the
/// file `out`, with the system's `tar`. The archive was checked against its
/// pin before.
async fn unpack(archive: &Path, member: &str, out: &Path) -> Result<()> {
    let output = tokio::process::Command::new("tar")
        .arg("-xzOf")
        .arg(archive)
        .arg(member)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|err| Error::Download {
            what: member.into(),
            message: format!("cannot run tar: {err}"),
        })?;
    if !output.status.success() {
        return Err(Error::Download {
            what: member.into(),
            message: format!(
                "tar {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    tokio::fs::write(out, output.stdout)
        .await
        .map_err(|source| io(out, source))
}

#[cfg(test)]
mod tests {
    use super::allowed_url;

    #[test]
    fn only_https_and_plain_http_to_this_machine_are_taken() {
        assert!(allowed_url("https://github.com/x"));
        assert!(allowed_url("http://127.0.0.1:8080/x"));
        assert!(allowed_url("http://localhost/x"));
        assert!(allowed_url("http://[::1]:1/x"));
        assert!(!allowed_url("http://example.com/x"));
        assert!(!allowed_url("http://127.0.0.1.example.com/x"));
        assert!(!allowed_url("http://user@127.0.0.1/x"));
        assert!(!allowed_url("ftp://127.0.0.1/x"));
    }
}
