//! Pinned guest files as read-only squashfs layers.
use crate::prepare::make::{checked, pin, write};
use anyhow::{Context, Result, ensure};
use microvm::{Artifact, spec::GuestFile};
use std::{
    fs,
    path::{Component, Path},
};
use tokio::process::Command as Process;

/// Put one pinned file under `root` at its guest path, read-only and
/// executable; `/bin`, `/lib` and `/lib64` land under `/usr` (merged /usr).
/// The same path twice must hold the same bytes.
pub fn place(root: &Path, file: &GuestFile) -> Result<()> {
    let bytes = file.artifact.read(256 * 1024 * 1024)?;
    let mut path = file.guest_path.as_str();
    ensure!(
        path.starts_with('/')
            && Path::new(path)
                .components()
                .skip(1)
                .all(|c| matches!(c, Component::Normal(_))),
        "invalid IDE guest path"
    );
    let mapped;
    if path.starts_with("/bin/") || path.starts_with("/lib/") || path.starts_with("/lib64/") {
        mapped = format!("/usr{path}");
        path = &mapped;
    }
    let target = root.join(path.trim_start_matches('/'));
    fs::create_dir_all(target.parent().context("guest parent")?)?;
    if target.exists() {
        ensure!(fs::read(&target)? == bytes, "conflicting IDE bundle paths");
    } else {
        write(&target, &bytes, 0o555)?;
    }
    Ok(())
}

/// Pack `root` as a squashfs layer at `layer`, owned by root, and pin it,
/// with the `mksquashfs` of `PATH`.
pub async fn squash(root: &Path, layer: &Path) -> Result<Artifact> {
    squash_with(Path::new("mksquashfs"), root, layer).await
}

/// [`squash`] with the program `mksquashfs` (the setup's pinned one,
/// `microvm::backends::Setup::mksquashfs_program`).
pub async fn squash_with(mksquashfs: &Path, root: &Path, layer: &Path) -> Result<Artifact> {
    checked(Process::new(mksquashfs).arg(root).arg(layer).args([
        "-noappend",
        "-all-root",
        "-no-progress",
        "-processors",
        "2",
    ]))
    .await?;
    pin(layer)
}
