//! An image built from a recipe and probed on Firecracker. Needs Docker
//! with the base image below already pulled (no network is used),
//! `mksquashfs`, `/dev/kvm`, the downloads of `microvm fetch` and the guest
//! programs of `microvm build init`; ignored by default. Run it with
//!
//! ```sh
//! MICROVM_TEST_GUEST=/tmp/guest cargo test --release -p kombuse-microvm --features image,firecracker --test image_build -- --ignored
//! ```

use std::path::PathBuf;

use microvm::firecracker::{Firecracker, Launch};
use microvm::image::{Built, Recipe, build};
use microvm::initramfs::{Entry, newc};
use microvm::{Artifact, hash};

/// The official slim Rust image, by digest.
const BASE: &str = "rust@sha256:ff521445a372125ed4f76e1453a1f8098f2d05332d1601d30db1c1f62757e730";

#[tokio::test]
#[ignore = "needs Docker with the base image, /dev/kvm, `microvm fetch` and MICROVM_TEST_GUEST"]
async fn a_recipe_is_built_probed_on_a_backend_and_kept_once() {
    let guest = PathBuf::from(std::env::var_os("MICROVM_TEST_GUEST").unwrap());
    let cache_dir = match std::env::var_os("MICROVM_FIRECRACKER_CACHE") {
        Some(cache) => PathBuf::from(cache),
        None => PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cache/microvm/firecracker"),
    };
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let init = std::fs::read(guest.join("microvm-init")).unwrap();
    let archive = newc(&[Entry {
        name: "init",
        mode: 0o100_755,
        data: &init,
    }]);
    std::fs::write(dir.join("initramfs.cpio"), &archive).unwrap();
    let initramfs = Artifact {
        path: dir.join("initramfs.cpio"),
        version: None,
        sha256: hash::sha256_bytes(&archive),
    };
    let backend = Firecracker::new(Launch::from_cache(&cache_dir, initramfs).await.unwrap());

    // A recipe of its own per run, so that the cache of an earlier run is
    // not taken for this one.
    let recipe = Recipe {
        name: "probe-test".into(),
        text: format!("FROM {BASE}\nRUN echo {} > /built\n", std::process::id()),
    };
    let images = dir.join("images");
    let (info, how) = build(&recipe, &images, &backend).await.unwrap();
    assert_eq!(how, Built::Now);
    assert_eq!(info.id, recipe.id());
    assert!(
        info.environment()["PATH"].contains("/usr/local/cargo/bin"),
        "{info:?}"
    );
    let artifact = info.artifact(&images);
    assert_eq!(hash::sha256_file(&artifact.path).unwrap(), artifact.sha256);
    let leftovers: Vec<_> = std::fs::read_dir(&images)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let (again, how) = build(&recipe, &images, &backend).await.unwrap();
    assert_eq!((again, how), (info, Built::AlreadyThere));
}
