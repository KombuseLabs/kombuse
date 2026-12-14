//! SHA-256, always as lower-case hex: of bytes, of a file, or of bytes that
//! arrive in pieces.
//!
//! ```
//! use microvm::hash::{Sha256, sha256_bytes};
//!
//! assert_eq!(
//!     sha256_bytes(b"abc"),
//!     "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
//! );
//! let mut pieces = Sha256::new();
//! pieces.update(b"a");
//! pieces.update(b"bc");
//! assert_eq!(pieces.finish(), sha256_bytes(b"abc"));
//! ```

use std::io::{self, Read as _};
use std::path::Path;

use sha2::Digest as _;

/// The SHA-256 of `bytes`.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex(&sha2::Sha256::digest(bytes))
}

/// The SHA-256 of the file at `path`, read in pieces.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hash.finish())
}

/// [`sha256_file`], remembered for the life of the process when the file is
/// already older than the filesystem timestamp window: a file whose device,
/// inode, size, modification and change times are unchanged is not read again,
/// and a recently written file (within one second of `now`) is never cached so
/// a same-size rewrite in the same coarse timestamp tick cannot return a stale
/// hash. Large pinned files (images, layers) are hashed once per process
/// instead of once per check.
pub fn sha256_file_remembered(path: &Path) -> io::Result<String> {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt as _;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};
    type Key = (u64, u64, u64, i64, i64, i64, i64);
    static SEEN: Mutex<Option<HashMap<Key, String>>> = Mutex::new(None);
    let key = |meta: &std::fs::Metadata| -> Key {
        (
            meta.dev(),
            meta.ino(),
            meta.size(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        )
    };
    let is_settled = |meta: &std::fs::Metadata, now_secs: u64| -> bool {
        // Require at least one full second between the file's mtime/ctime and
        // the clock read before hashing (the "racy stat" guard): any future
        // modification will receive a strictly newer ctime tick, and future
        // timestamps (clock skew) are never cached.
        let Ok(mtime) = u64::try_from(meta.mtime()) else {
            return false;
        };
        let Ok(ctime) = u64::try_from(meta.ctime()) else {
            return false;
        };
        now_secs.saturating_sub(mtime) >= 2 && now_secs.saturating_sub(ctime) >= 2
    };
    let before_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs());
    let before_meta = std::fs::metadata(path)?;
    let before = key(&before_meta);
    if before_now.is_some_and(|now| is_settled(&before_meta, now))
        && let Some(found) = SEEN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|seen| seen.get(&before))
    {
        return Ok(found.clone());
    }
    let sha256 = sha256_file(path)?;
    // Remembered only when the file did not change while it was read and both
    // timestamps were already past the racy-stat window before the read began.
    if before_now.is_some_and(|now| is_settled(&before_meta, now))
        && key(&std::fs::metadata(path)?) == before
    {
        SEEN.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(before, sha256.clone());
    }
    Ok(sha256)
}

/// Whether `text` is a SHA-256 as this crate writes one: 64 lower-case hex
/// digits.
pub fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The SHA-256 of bytes that arrive in pieces.
#[derive(Default)]
pub struct Sha256(sha2::Sha256);

impl Sha256 {
    /// Nothing hashed yet.
    pub fn new() -> Sha256 {
        Sha256::default()
    }

    /// Adds the next piece.
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// The SHA-256 of all pieces.
    pub fn finish(self) -> String {
        hex(&self.0.finalize())
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn nothing_hashes_to_the_known_value() {
        assert_eq!(sha256_bytes(b""), EMPTY);
        assert_eq!(Sha256::default().finish(), EMPTY);
        assert!(is_sha256(EMPTY));
        assert!(!is_sha256(&EMPTY.to_uppercase()));
        assert!(!is_sha256(&EMPTY[1..]));
    }

    #[test]
    fn a_remembered_hash_is_read_again_once_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("layer");
        std::fs::write(&file, b"first").unwrap();
        assert_eq!(
            sha256_file_remembered(&file).unwrap(),
            sha256_bytes(b"first")
        );
        assert_eq!(
            sha256_file_remembered(&file).unwrap(),
            sha256_bytes(b"first")
        );
        std::fs::write(&file, b"other").unwrap();
        assert_eq!(
            sha256_file_remembered(&file).unwrap(),
            sha256_bytes(b"other")
        );
    }

    #[test]
    fn rapid_same_size_rewrites_within_one_tick_never_return_a_stale_hash() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pinned");
        for i in 0..100u32 {
            let payload = format!("payload-{i:08}");
            std::fs::write(&file, payload.as_bytes()).unwrap();
            assert_eq!(
                sha256_file_remembered(&file).unwrap(),
                sha256_bytes(payload.as_bytes()),
                "stale hash on iteration {i}"
            );
        }
    }

    #[test]
    fn a_file_hashes_as_its_bytes_and_a_missing_one_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // More than one buffer, and not a multiple of it.
        let bytes: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
        let file = dir.path().join("file");
        std::fs::write(&file, &bytes).unwrap();
        assert_eq!(sha256_file(&file).unwrap(), sha256_bytes(&bytes));
        let missing = sha256_file(&dir.path().join("missing")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }
}
