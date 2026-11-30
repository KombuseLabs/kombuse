//! Recipes read from files and images found in a cache made here. Building
//! an image needs Docker, `mksquashfs` and a backend; that test is in
//! `tests/build.rs`, ignored by default.

use std::path::Path;

use microvm::image::{IMAGE_FORMAT, ImageInfo, Recipe, built, by_id};

fn recipe() -> Recipe {
    Recipe {
        name: "rust".into(),
        text: format!("FROM rust@sha256:{}\nRUN true\n", "a".repeat(64)),
    }
}

/// Puts a made-up image of `recipe` into `cache`: a file and its JSON.
fn put(cache: &Path, recipe: &Recipe) -> ImageInfo {
    let id = recipe.id();
    let hex = id.trim_start_matches("sha256:").to_owned();
    std::fs::write(cache.join(format!("{hex}.sqfs")), b"an invented image").unwrap();
    let info = ImageInfo {
        format: IMAGE_FORMAT.to_owned(),
        recipe: recipe.name.clone(),
        id,
        sha256: microvm::hash::sha256_bytes(b"an invented image"),
        docker_image: format!("sha256:{}", "5".repeat(64)),
        env: vec!["PATH=/usr/local/cargo/bin:/usr/bin:/bin".to_owned()],
        working_dir: None,
        user: None,
    };
    std::fs::write(
        cache.join(format!("{hex}.json")),
        serde_json::to_vec(&info).unwrap(),
    )
    .unwrap();
    info
}

#[test]
fn a_recipe_is_named_after_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rust.Dockerfile");
    std::fs::write(&path, "FROM x\n").unwrap();
    let read = Recipe::read(&path).unwrap();
    assert_eq!(
        (read.name.as_str(), read.text.as_str()),
        ("rust", "FROM x\n")
    );
    std::fs::write(dir.path().join("a b.Dockerfile"), "FROM x\n").unwrap();
    assert!(Recipe::read(&dir.path().join("a b.Dockerfile")).is_err());
}

#[test]
fn a_built_recipe_and_its_id_name_the_same_image_pinned() {
    let cache = tempfile::tempdir().unwrap();
    let recipe = recipe();
    assert_eq!(built(&recipe, cache.path()).unwrap(), None);
    let info = put(cache.path(), &recipe);
    assert_eq!(built(&recipe, cache.path()).unwrap().as_ref(), Some(&info));
    assert_eq!(by_id(&info.id, cache.path()).unwrap(), Some(info.clone()));
    let artifact = info.artifact(cache.path());
    assert_eq!(
        microvm::hash::sha256_file(&artifact.path).unwrap(),
        artifact.sha256
    );
}

#[test]
fn an_image_without_its_file_or_of_another_format_is_not_built() {
    let cache = tempfile::tempdir().unwrap();
    let recipe = recipe();
    let info = put(cache.path(), &recipe);
    std::fs::remove_file(info.artifact(cache.path()).path).unwrap();
    assert_eq!(built(&recipe, cache.path()).unwrap(), None);

    let info = put(cache.path(), &recipe);
    let json = cache
        .path()
        .join(format!("{}.json", info.id.trim_start_matches("sha256:")));
    let other = serde_json::to_string(&info)
        .unwrap()
        .replace(IMAGE_FORMAT, "microvm-image/0");
    std::fs::write(json, other).unwrap();
    assert_eq!(built(&recipe, cache.path()).unwrap(), None);
}
