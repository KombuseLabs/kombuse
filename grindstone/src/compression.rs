//! Compressed transcripts.
//!
//! Codex compresses a rollout once it is closed (`.jsonl.zst`, Codex
//! 0.158–0.166), and a store may keep any transcript compressed. Derivation
//! ([`crate::derive_session`], [`crate::derive_codex_session`]) recognizes
//! zstd by the frame magic at the start of a file's bytes, never by its name,
//! and decompresses before parsing; row provenance then indexes the
//! decompressed bytes. Decompressing needs the `zstd` feature (the binary turns it on).
//! Without it, or when the stream is corrupt, the file is read as empty and
//! the session gets an `undecodable` diagnostic.

use std::borrow::Cow;
use std::fmt;

use crate::diagnostics::UNDECODABLE;
use crate::format::FormatCheck;
use crate::session::{whole_file, Provenance, TranscriptFile};

/// The first four bytes of every zstd frame (magic number 0xFD2FB528,
/// little-endian).
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Whether `bytes` are a zstd stream.
pub fn is_zstd(bytes: &[u8]) -> bool {
    bytes.starts_with(&ZSTD_MAGIC)
}

/// Why compressed bytes could not be decompressed: the compression, then the
/// cause (`zstd: …`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeError(String);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DecodeError {}

/// The transcript bytes behind `bytes`: what a zstd stream decompresses to,
/// anything else as it is. Provenance byte ranges index these bytes.
pub fn decompress(bytes: &[u8]) -> Result<Cow<'_, [u8]>, DecodeError> {
    if is_zstd(bytes) {
        zstd_decode(bytes).map(Cow::Owned)
    } else {
        Ok(Cow::Borrowed(bytes))
    }
}

#[cfg(feature = "zstd")]
fn zstd_decode(bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
    zstd::stream::decode_all(bytes).map_err(|e| DecodeError(format!("zstd: {e}")))
}

#[cfg(not(feature = "zstd"))]
fn zstd_decode(_: &[u8]) -> Result<Vec<u8>, DecodeError> {
    Err(DecodeError(
        "zstd: grindstone built without the zstd feature".into(),
    ))
}

/// Decompresses the files of one session and remembers the ones that could
/// not be, for its diagnostics.
#[derive(Default)]
pub(crate) struct Decoder {
    failed: Vec<(Provenance, DecodeError)>,
}

/// A file with its transcript bytes, decompressed if need be.
pub(crate) struct Decoded<'a> {
    path: &'a str,
    bytes: Cow<'a, [u8]>,
}

impl Decoded<'_> {
    pub(crate) fn as_file(&self) -> TranscriptFile<'_> {
        TranscriptFile {
            path: self.path,
            bytes: &self.bytes,
        }
    }
}

impl Decoder {
    /// `file` with its transcript bytes; empty if they cannot be
    /// decompressed.
    pub(crate) fn file<'a>(&mut self, file: TranscriptFile<'a>) -> Decoded<'a> {
        let bytes = decompress(file.bytes).unwrap_or_else(|e| {
            self.failed.push((whole_file(file.path, file.bytes), e));
            Cow::Borrowed(&[])
        });
        Decoded {
            path: file.path,
            bytes,
        }
    }

    /// One `undecodable` diagnostic per file that could not be decompressed.
    pub(crate) fn report(self, check: &mut FormatCheck) {
        for (at, e) in self.failed {
            check.note(UNDECODABLE, &e.0, &at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{derive_codex_session, CodexInput};

    const ROLLOUT: &[u8] = include_bytes!(
        "../tests/fixtures/codex/sessions/2026/08/10/rollout-2026-08-10T11-00-00-0199a6f0-0000-7000-8000-0000000000a1.jsonl"
    );

    fn derive(path: &str, bytes: &[u8]) -> crate::SessionOutput {
        derive_codex_session(&CodexInput {
            transcript: TranscriptFile { path, bytes },
            session_id_hint: "hint",
            include_text: true,
        })
    }

    #[test]
    fn plain_bytes_pass_through() {
        assert!(!is_zstd(ROLLOUT));
        assert!(matches!(decompress(ROLLOUT), Ok(Cow::Borrowed(b)) if b == ROLLOUT));
        assert!(matches!(decompress(b""), Ok(Cow::Borrowed(b"")))); // shorter than the magic
    }

    /// A corrupt stream, or any stream in a build without the feature, reads
    /// as an empty file with a warning that names it.
    #[test]
    fn undecodable_bytes_are_a_diagnostic() {
        let mut corrupt = ZSTD_MAGIC.to_vec();
        corrupt.extend_from_slice(b"not a zstd frame");
        let e = decompress(&corrupt).unwrap_err();
        assert!(e.to_string().starts_with("zstd: "), "{e}");

        let out = derive("archived_sessions/rollout.jsonl.zst", &corrupt);
        assert_eq!(out.session_id, "hint");
        assert!(out.session.is_none() && out.api_calls.is_empty());
        let d = &out.diagnostics[0];
        assert_eq!((d.kind, d.severity), (UNDECODABLE, "warning"));
        assert_eq!(d.detail, e.to_string());
        assert_eq!(d.first.source_path, "archived_sessions/rollout.jsonl.zst");
        assert_eq!(d.first.byte_end, corrupt.len() as i64);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn compressed_bytes_derive_like_plain_ones() {
        let compressed = zstd::stream::encode_all(ROLLOUT, 3).unwrap();
        assert!(is_zstd(&compressed));
        assert_eq!(decompress(&compressed).unwrap(), ROLLOUT);
        let json = |bytes: &[u8]| serde_json::to_string(&derive("r.jsonl", bytes)).unwrap();
        assert_eq!(json(&compressed), json(ROLLOUT));
    }

    #[cfg(not(feature = "zstd"))]
    #[test]
    fn without_the_feature_compressed_bytes_are_undecodable() {
        let compressed = include_bytes!(
            "../tests/fixtures/codex/archived_sessions/rollout-2026-08-09T09-00-00-0199a6f0-0000-7000-8000-0000000000e1.jsonl.zst"
        );
        let e = decompress(compressed).unwrap_err();
        assert!(e.to_string().contains("without the zstd feature"), "{e}");
    }
}
