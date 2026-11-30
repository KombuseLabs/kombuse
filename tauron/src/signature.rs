//! minisign signatures of frontend packages.
//!
//! A feed entry carries `signature`: the minisign signature of the archive,
//! base64-encoded as Tauri's `.sig` files are (the plain `.minisig` text
//! works too). Its trusted comment names the package and the version as
//! whitespace-separated `key:value` tokens, next to whatever else it holds:
//!
//! ```text
//! trusted comment: timestamp:1763460000 package:kombuse/tauron-frontend version:0.7.0
//! ```
//!
//! The signature covers the trusted comment, so a valid signature of one
//! package or version cannot be passed off for another.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use minisign_verify::{PublicKey, Signature};

/// A public key a package may be signed with.
#[derive(Debug, Clone)]
pub(crate) struct Key(PublicKey);

impl Key {
    /// A public key as `tauri signer generate` prints it (base64 of the
    /// minisign public key file), as the file's text, or as its bare
    /// `RW…` line.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let key = if text.starts_with("RW") {
            PublicKey::from_base64(text)
        } else if text.starts_with("untrusted comment:") {
            PublicKey::decode(text)
        } else {
            let decoded = decode_base64_text(text).ok_or("public key: not base64")?;
            PublicKey::decode(&decoded)
        };
        key.map(Key).map_err(|e| format!("public key: {e}"))
    }
}

fn decode_base64_text(text: &str) -> Option<String> {
    STANDARD
        .decode(text.trim())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
}

/// Check that `signature` is a signature of `archive` by one of `keys`
/// whose trusted comment names `package` and `version`.
pub(crate) fn verify(
    keys: &[Key],
    signature: &str,
    archive: &[u8],
    package: &str,
    version: &str,
) -> Result<(), String> {
    let text = if signature.trim_start().starts_with("untrusted comment:") {
        signature.to_owned()
    } else {
        decode_base64_text(signature).ok_or("signature: not base64")?
    };
    let signature = Signature::decode(&text).map_err(|e| format!("signature: {e}"))?;
    let mut last = String::from("no public key");
    let valid = keys
        .iter()
        .any(|Key(key)| match key.verify(archive, &signature, false) {
            Ok(()) => true,
            Err(e) => {
                last = e.to_string();
                false
            }
        });
    if !valid {
        return Err(format!("signature not valid: {last}"));
    }
    let comment = signature.trusted_comment();
    let field = |name: &str| {
        comment
            .split_whitespace()
            .find_map(|token| token.strip_prefix(name)?.strip_prefix(':'))
    };
    if field("package") != Some(package) {
        return Err(format!("signature is not for package {package}"));
    }
    if field("version") != Some(version) {
        return Err(format!("signature is not for version {version}"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod testing {
    //! Keys and signatures for tests, made with the `minisign` crate.

    use super::*;

    /// A fresh key pair: the public key as Tauri prints it, and a signer.
    pub fn key_pair() -> (String, impl Fn(&[u8], &str) -> String) {
        let minisign::KeyPair { pk, sk } =
            minisign::KeyPair::generate_unencrypted_keypair().expect("key pair");
        let public = STANDARD.encode(pk.to_box().expect("public key box").to_string());
        let sign = move |data: &[u8], comment: &str| {
            let signature =
                minisign::sign(Some(&pk), &sk, data, Some(comment), None).expect("signature");
            STANDARD.encode(signature.into_string())
        };
        (public, sign)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::key_pair;
    use super::*;

    const PACKAGE: &str = "me/frontend";

    #[test]
    fn signature_binds_package_and_version() {
        let (public, sign) = key_pair();
        let keys = [Key::parse(&public).unwrap()];
        let archive = b"archive bytes";
        let good = sign(archive, "timestamp:1 package:me/frontend version:0.2.0");
        verify(&keys, &good, archive, PACKAGE, "0.2.0").unwrap();
        let err = verify(&keys, &good, archive, PACKAGE, "0.3.0").unwrap_err();
        assert!(err.contains("version 0.3.0"), "{err}");
        let err = verify(&keys, &good, archive, "me/other", "0.2.0").unwrap_err();
        assert!(err.contains("package me/other"), "{err}");
        let err = verify(&keys, &good, b"other bytes", PACKAGE, "0.2.0").unwrap_err();
        assert!(err.contains("not valid"), "{err}");
        let prefix = sign(archive, "package:me/frontend version:0.2.0.1");
        assert!(verify(&keys, &prefix, archive, PACKAGE, "0.2.0").is_err());
    }

    #[test]
    fn any_trusted_key_verifies() {
        let (old, _) = key_pair();
        let (new, sign) = key_pair();
        let archive = b"x";
        let signature = sign(archive, "package:me/frontend version:1.0.0");
        let only_old = [Key::parse(&old).unwrap()];
        assert!(verify(&only_old, &signature, archive, PACKAGE, "1.0.0").is_err());
        let both = [Key::parse(&old).unwrap(), Key::parse(&new).unwrap()];
        verify(&both, &signature, archive, PACKAGE, "1.0.0").unwrap();
        assert!(verify(&[], &signature, archive, PACKAGE, "1.0.0").is_err());
    }

    #[test]
    fn key_forms() {
        let (public, sign) = key_pair();
        let file = decode_base64_text(&public).unwrap();
        let line = file.lines().nth(1).unwrap();
        let signature = sign(b"x", "package:me/frontend version:1.0.0");
        for form in [public.as_str(), &file, line] {
            let keys = [Key::parse(form).unwrap()];
            verify(&keys, &signature, b"x", PACKAGE, "1.0.0").unwrap();
        }
        assert!(Key::parse("not a key").is_err());
    }
}
