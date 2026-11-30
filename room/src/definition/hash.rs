//! SHA-256 in lowercase hex, the form every record of this crate carries.
use sha2::Digest;

/// An incremental SHA-256 whose result is lowercase hex.
pub(crate) struct Sha256(sha2::Sha256);

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self(sha2::Sha256::new())
    }
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
    pub(crate) fn finish(self) -> String {
        format!("{:x}", self.0.finalize())
    }
}
