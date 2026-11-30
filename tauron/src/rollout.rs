//! Staged rollouts: which installations get a release first.
//!
//! A release may carry `rollout: 0–100`, the share of installations that
//! get it (absent means all). Each installation draws a bucket from 0 to
//! 99 once and keeps it in `<data_dir>/<identifier>/rollout.json`; a
//! release reaches it when `bucket < rollout`. Raising the share reaches
//! the installations that had it before plus new ones. The bucket never
//! leaves the machine.

use std::hash::{BuildHasher, Hasher};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The file below the app's data directory.
pub const FILE: &str = "rollout.json";

#[derive(Serialize, Deserialize)]
struct Stored {
    bucket: u8,
}

/// This installation's bucket, kept in `dir` (the app's data directory,
/// `<data_dir>/<identifier>`). Drawn and stored on first use; if it cannot
/// be stored, a new one is drawn next time.
#[must_use]
pub fn bucket(dir: &Path) -> u8 {
    let path = dir.join(FILE);
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(stored) = serde_json::from_str::<Stored>(&text)
        && stored.bucket < 100
    {
        return stored.bucket;
    }
    let bucket = draw();
    let body = serde_json::to_vec(&Stored { bucket }).unwrap_or_default();
    if let Err(error) = std::fs::create_dir_all(dir)
        .map_err(|e| e.to_string())
        .and_then(|()| crate::disk::write_atomic(&path, &body))
    {
        log::warn!("rollout bucket not stored: {error}");
    }
    bucket
}

/// Whether a release with `rollout` reaches `bucket`. Absent, or 100 and
/// above, reaches everyone; 0 nobody.
#[must_use]
pub fn includes(bucket: u8, rollout: Option<u64>) -> bool {
    rollout.is_none_or(|share| u64::from(bucket) < share)
}

/// A number from 0 to 99 from the standard library's random hasher keys.
fn draw() -> u8 {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    hasher.write_u32(std::process::id());
    u8::try_from(hasher.finish() % 100).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::temp_dir;

    #[test]
    fn bucket_is_drawn_once() {
        let dir = temp_dir("rollout");
        let first = bucket(&dir);
        assert!(first < 100);
        assert_eq!(bucket(&dir), first);
        std::fs::write(dir.join(FILE), r#"{"bucket":200}"#).unwrap();
        assert!(bucket(&dir) < 100);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn share_decides() {
        assert!(includes(99, None));
        assert!(includes(99, Some(100)));
        assert!(includes(4, Some(5)));
        assert!(!includes(5, Some(5)));
        assert!(!includes(0, Some(0)));
    }
}
