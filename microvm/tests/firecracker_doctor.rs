//! `doctor` on caches made here. What the machine has (`/dev/kvm`, the
//! programs) differs between machines, so only the checks of the cache and
//! the initramfs are asserted.

use microvm::Artifact;
use microvm::firecracker::doctor::{self, Check};
use microvm::firecracker::{DOWNLOADS, Download};
use microvm::hash::sha256_bytes;

fn invented(sha256: &'static str) -> Download {
    Download {
        name: "invented kernel",
        file: "vmlinux-invented",
        url: "https://example.com/vmlinux-invented",
        download_sha256: sha256,
        member: None,
        sha256,
        executable: false,
    }
}

#[test]
fn with_an_empty_cache_every_download_is_unmet_and_microvm_fetch_is_named() {
    let cache = tempfile::tempdir().unwrap();
    let checks = doctor::check(cache.path(), None);
    for download in DOWNLOADS {
        let check: &Check = checks.iter().find(|c| c.need == download.name).unwrap();
        assert!(!check.met, "{check:?}");
        assert!(check.detail.contains("`microvm fetch`"), "{check:?}");
    }
    let init = checks
        .iter()
        .find(|c| c.need == "the guest init's initramfs")
        .unwrap();
    assert!(
        !init.met && init.detail.contains("`microvm build init`"),
        "{init:?}"
    );
}

#[test]
fn a_set_up_initramfs_with_its_pinned_bytes_is_met() {
    let dir = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(dir.path())
        .unwrap()
        .join("initramfs.cpio");
    std::fs::write(&path, b"an invented archive").unwrap();
    let pin = Artifact {
        path,
        version: None,
        sha256: sha256_bytes(b"an invented archive"),
    };
    let checks = doctor::check(dir.path(), Some(&pin));
    let init = checks
        .iter()
        .find(|c| c.need == "the guest init's initramfs")
        .unwrap();
    assert!(init.met, "{init:?}");
}

#[test]
fn a_download_with_its_pinned_hash_is_met_and_another_is_named_for_replacing() {
    let cache = tempfile::tempdir().unwrap();
    std::fs::write(cache.path().join("vmlinux-invented"), b"an invented kernel").unwrap();
    let hash: &'static str = Box::leak(sha256_bytes(b"an invented kernel").into_boxed_str());
    assert!(doctor::download(&invented(hash), cache.path()).met);

    let check = doctor::download(
        &invented("0000000000000000000000000000000000000000000000000000000000000000"),
        cache.path(),
    );
    assert!(!check.met, "{check:?}");
    assert!(
        check.detail.contains("`microvm fetch` replaces it"),
        "{check:?}"
    );
}
