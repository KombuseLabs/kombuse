//! What a prepared copy names outside its own directory, which has to stay
//! where it is for as long as the copy is there.
//!
//! A copy is started with the runtime it was prepared with: the owner
//! builds its backend from the runtime frozen in the copy's workspace
//! (`workspace/workspace.json`, or `prepared.json` before the first start),
//! never from the runtime configuration as it stands at that start. So a
//! newer runtime (another kernel, worker or initramfs) reaches new copies
//! only, and the files an older copy names are needed until that copy is
//! deleted. [`pins`] lists them, so that whoever installed them can tell
//! which may go.
use crate::prepare::{Prepared, load, workspace};
use anyhow::{Context, Result};
use microvm::backends::Setup;
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

/// One file or directory a copy names outside its directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Pin {
    /// What it is to the copy: `runtime.libkrun.kernel`, `ssh`, or
    /// `caller.<field>` for a field of the caller's own.
    pub role: String,
    /// Its absolute path, as the copy names it.
    pub path: PathBuf,
    /// Its SHA-256 (of the file, or of the tree for a directory), or none
    /// where the copy names it by its path alone (fence, Firecracker's cache).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// What the prepared copy in `directory` names outside it, sorted, each
/// path once per role: the runtime it starts with (as its workspace froze
/// it, and as its prepared record holds it), the session's root, layers
/// and files where they lie elsewhere, the host's `ssh` and `ssh-keygen`,
/// and the caller's fields that are pins (`{path, sha256}` or
/// `{source, sha256}`, at the top level of the field).
///
/// A copy whose records cannot be read is an error, never an empty list:
/// a caller that is clearing old files keeps them all then.
pub fn pins(directory: &Path) -> Result<Vec<Pin>> {
    let directory = std::path::absolute(directory)?;
    let prepared = load(&directory)?;
    let mut found = BTreeSet::new();
    let snapshot = workspace(&directory)?.join("workspace.json");
    if snapshot.exists() {
        let state = microvm::workspace::inspect(&workspace(&directory)?)
            .with_context(|| format!("{}", snapshot.display()))?;
        if let Some(runtime) = &state.profile.runtime {
            setup(&runtime.setup, &mut found);
        }
        session(&state.profile.session, &mut found);
    }
    setup(&prepared.config.runtime.setup, &mut found);
    session(&prepared.creation.profile.session, &mut found);
    of_the_host(&prepared, &mut found);
    Ok(found
        .into_iter()
        .filter(|pin: &Pin| !pin.path.starts_with(&directory))
        .collect())
}

fn add(found: &mut BTreeSet<Pin>, role: &str, path: &Path, sha256: Option<&str>) {
    found.insert(Pin {
        role: role.into(),
        path: path.to_path_buf(),
        sha256: sha256.map(str::to_string),
    });
}

fn setup(setup: &Setup, found: &mut BTreeSet<Pin>) {
    if let Some(k) = &setup.libkrun {
        for (name, pin) in [
            ("library", &k.library),
            ("kernel", &k.kernel),
            ("initramfs", &k.initramfs),
            ("worker", &k.worker),
        ] {
            add(
                found,
                &format!("runtime.libkrun.{name}"),
                &pin.path,
                Some(&pin.sha256),
            );
        }
        if let Some(fence) = &k.fence {
            add(found, "runtime.libkrun.fence", fence, None);
        }
    }
    if let Some(f) = &setup.firecracker {
        add(found, "runtime.firecracker.cache", &f.cache, None);
        let pin = &f.initramfs;
        add(
            found,
            "runtime.firecracker.initramfs",
            &pin.path,
            Some(&pin.sha256),
        );
        if let Some(fence) = &f.fence {
            add(found, "runtime.firecracker.fence", fence, None);
        }
    }
    if let Some(e) = &setup.e2fsprogs {
        for (name, pin) in e.pins() {
            add(
                found,
                &format!("runtime.e2fsprogs.{name}"),
                &pin.path,
                Some(&pin.sha256),
            );
        }
    }
    if let Some(pin) = &setup.mksquashfs {
        add(found, "runtime.mksquashfs", &pin.path, Some(&pin.sha256));
    }
}

fn session(spec: &microvm::spec::Spec, found: &mut BTreeSet<Pin>) {
    use microvm::spec::Root;
    match &spec.root {
        Root::Image { image, layers, .. } => {
            add(found, "session.image", &image.path, Some(&image.sha256));
            for layer in layers {
                add(found, "session.layer", &layer.path, Some(&layer.sha256));
            }
        }
        Root::Files { files } => {
            for file in files {
                let pin = &file.artifact;
                add(found, "session.root", &pin.path, Some(&pin.sha256));
            }
        }
    }
    for file in &spec.files {
        let pin = &file.artifact;
        add(found, "session.file", &pin.path, Some(&pin.sha256));
    }
}

fn of_the_host(prepared: &Prepared, found: &mut BTreeSet<Pin>) {
    let config = &prepared.config;
    add(found, "ssh", &config.ssh.path, Some(&config.ssh.sha256));
    add(
        found,
        "keygen",
        &config.keygen.path,
        Some(&config.keygen.sha256),
    );
    for (field, value) in &config.caller {
        caller_pin(&format!("caller.{field}"), value, found);
    }
}

/// A field that is a pin: an object with a string `sha256` and a string
/// `path` or `source`.
fn caller_pin(role: &str, value: &serde_json::Value, found: &mut BTreeSet<Pin>) {
    let Some(object) = value.as_object() else {
        return;
    };
    let Some(sha256) = object.get("sha256").and_then(|s| s.as_str()) else {
        return;
    };
    for key in ["path", "source"] {
        if let Some(path) = object.get(key).and_then(|p| p.as_str()) {
            add(found, role, Path::new(path), Some(sha256));
        }
    }
}

/// Whether any of `pins` lies in `root` (a runtime's directory, say).
pub fn names(pins: &[Pin], root: &Path) -> bool {
    pins.iter().any(|pin| pin.path.starts_with(root))
}

/// The directories below `registry` that hold a prepared record: the
/// copies a service keeps there (`<registry>/workspaces/<id>`). A copy
/// still being prepared has no record yet, and is left out.
pub fn copies(registry: &Path) -> Result<Vec<PathBuf>> {
    let root = registry.join("workspaces");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("{}", root.display())),
    };
    let mut copies = vec![];
    for entry in entries {
        let path = entry?.path();
        if path.join("prepared.json").is_file() {
            copies.push(path);
        }
    }
    copies.sort();
    Ok(copies)
}
