//! New layers for a prepared copy: what its caller gives anew to every
//! session (the access layer, the caller's layers and the bootstrap scripts
//! that name them), built again from the caller as it is now, for example
//! after its editor updated itself. The copy's definition, image, keys,
//! ports, state and frozen runtime stay as they are.
//!
//! Two records name the layers: the workspace's snapshot, from which a
//! start takes them, and `prepared.json`, from which the first start of a
//! never started copy takes them and from which the caller reads its own
//! fields (an editor's commit, say). They change in three steps, so that a
//! crash never leaves the snapshot with new layers and the record with the
//! old caller fields:
//!
//! 1. the next record is written whole to `prepared.next.json`
//!    (`room-relayer/1`, with the request id), its new files in
//!    `relayer-<request id>/`;
//! 2. `microvm::workspace::relayer` commits the snapshot under the same
//!    request id, when the copy has a workspace;
//! 3. `prepared.next.json` takes the place of `prepared.json` by a rename,
//!    keeping its modification time (when the copy was prepared); then the
//!    files no record names any more are removed.
//!
//! [`recover`] finishes or rolls back a copy found between the steps: the
//! snapshot's receipt for the request id says whether step 2 happened.
use crate::prepare::{
    Caller, Config, Prepared, access, bootstrap, load, pin, status, workspace, write,
};
use anyhow::{Context, Result, ensure};
use microvm::spec::{GuestFile, Root};
use microvm::workspace::Request;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The format of `prepared.next.json`.
pub const FORMAT: &str = "room-relayer/1";
/// The staged next record.
pub const NEXT: &str = "prepared.next.json";
const STAGING: &str = "relayer-";

/// `prepared.next.json`: the record that takes the place of
/// `prepared.json` once request `request_id` is committed.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Next {
    format: String,
    request_id: String,
    prepared: Prepared,
    /// Paths inside the copy that the replaced record named and this record
    /// does not: persisted here so recovery after `prepared.json` was renamed
    /// into place still removes superseded files.
    #[serde(default)]
    superseded: Vec<PathBuf>,
}

/// What [`recover`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovered {
    /// No relayer was half done.
    Nothing,
    /// The snapshot had committed it; the record followed.
    Finished(String),
    /// It had not; the staged record and files are gone, the copy is as it
    /// was before.
    RolledBack(String),
}

/// Give the prepared copy in `directory` new layers from `caller`, under
/// request id `request_id`. From `current` the copy takes its caller fields
/// (the host merges them: what the copy keeps, what it takes anew) and the
/// host's `ssh` and `keygen`, which never enter the guest; its runtime,
/// machine, session time and ways out stay as the copy has them. The copy must not run (the workspace refuses otherwise).
/// A copy already given them under this id is left as it is, so a
/// relayer interrupted anywhere is finished by calling it again.
pub async fn relayer(
    directory: &Path,
    request_id: &str,
    caller: &impl Caller,
    current: &Config,
) -> Result<Prepared> {
    let directory = std::path::absolute(directory)?;
    ensure!(
        !request_id.is_empty()
            && request_id.len() <= 128
            && request_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid request id"
    );
    recover(&directory)?;
    let snapshot = workspace(&directory)?.join("workspace.json");
    if snapshot.exists()
        && status(&directory)?
            .receipts
            .get(request_id)
            .is_some_and(|r| r.action == "relayer" && r.error.is_none())
    {
        return load(&directory);
    }
    let old = load(&directory)?;
    caller.check().await?;
    current.ssh.read(32 * 1024 * 1024)?;
    current.keygen.read(32 * 1024 * 1024)?;
    let staging = directory.join(format!("{STAGING}{request_id}"));
    if fs::symlink_metadata(&staging).is_ok() {
        fs::remove_dir_all(&staging)?;
    }
    fs::create_dir(&staging)?;
    for name in caller.files() {
        let path = directory.join(name);
        if !path.exists() {
            write(&path, b"", 0o600)?;
        }
    }
    let mksquashfs = old.config.runtime.setup.mksquashfs_program();
    let mut layers = vec![access::layer(&caller.access_files()?, &staging, &mksquashfs).await?];
    layers.extend(caller.layers(&staging).await?);
    let scripts = bootstrap::scripts(&old.definition, &old.guest_env, || caller.bootstrap())?;
    let inputs = staging.join("inputs");
    fs::create_dir(&inputs)?;
    let mut files: Vec<GuestFile> = old
        .creation
        .profile
        .session
        .files
        .iter()
        .filter(|f| {
            !scripts
                .keys()
                .any(|name| f.guest_path == format!("/job/{name}"))
        })
        .cloned()
        .collect();
    for (name, text) in &scripts {
        let path = inputs.join(name);
        write(
            &path,
            text.as_bytes(),
            if name.ends_with(".sh") { 0o755 } else { 0o644 },
        )?;
        files.push(GuestFile {
            guest_path: format!("/job/{name}"),
            artifact: pin(&path)?,
        });
    }
    files.sort_by(|a, b| a.guest_path.cmp(&b.guest_path));
    let mut next = old.clone();
    let Root::Image { layers: named, .. } = &mut next.creation.profile.session.root else {
        anyhow::bail!("prepared session has no image root");
    };
    *named = layers.clone();
    next.creation.profile.session.files = files.clone();
    next.creation.profile.validate()?;
    next.config.caller = current.caller.clone();
    next.config.ssh = current.ssh.clone();
    next.config.keygen = current.keygen.clone();
    let kept = self::named(&next);
    let superseded = self::named(&old)
        .into_iter()
        .filter(|p| p.starts_with(&directory) && !kept.contains(p))
        .collect();
    stage(
        &directory,
        &Next {
            format: FORMAT.into(),
            request_id: request_id.into(),
            prepared: next,
            superseded,
        },
    )?;
    killed_at("staged")?;
    if snapshot.exists() {
        let request = Request {
            id: request_id.into(),
            expected_revision: status(&directory)?.revision,
        };
        let receipt = microvm::workspace::relayer(&workspace(&directory)?, &request, layers, files);
        if let Err(e) = receipt {
            // Not committed: nothing of it stays.
            recover(&directory)?;
            return Err(e);
        }
    }
    killed_at("committed")?;
    promote(&directory, &old)?;
    load(&directory)
}

#[cfg(test)]
thread_local! {
    /// The step after which a test's relayer ends as if killed: nothing of
    /// it is cleaned up.
    pub(crate) static KILL: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

fn killed_at(_step: &'static str) -> Result<()> {
    #[cfg(test)]
    if KILL.with(|k| k.get()) == Some(_step) {
        anyhow::bail!("killed after {_step}");
    }
    Ok(())
}

/// Finish or roll back a relayer found half done in `directory`.
pub fn recover(directory: &Path) -> Result<Recovered> {
    let directory = std::path::absolute(directory)?;
    let path = directory.join(NEXT);
    let next: Next = match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("{}", path.display()))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            leftovers(&directory, &load(&directory)?)?;
            return Ok(Recovered::Nothing);
        }
        Err(e) => return Err(e.into()),
    };
    ensure!(
        next.format == FORMAT,
        "{}: unsupported format",
        path.display()
    );
    // If `promote` was killed between renaming `prepared.json` and removing
    // `NEXT`, the staged record is already in place (including for a copy that
    // has never started and therefore has no workspace receipt yet).
    let promoted =
        serde_json::to_value(load(&directory)?)? == serde_json::to_value(&next.prepared)?;
    let committed = promoted
        || (workspace(&directory)?.join("workspace.json").exists()
            && status(&directory)?
                .receipts
                .get(&next.request_id)
                .is_some_and(|r| r.action == "relayer" && r.error.is_none()));
    if committed {
        let old = load(&directory)?;
        promote(&directory, &old)?;
        Ok(Recovered::Finished(next.request_id))
    } else {
        fs::remove_file(&path)?;
        fs::File::open(&directory)?.sync_all()?;
        leftovers(&directory, &load(&directory)?)?;
        Ok(Recovered::RolledBack(next.request_id))
    }
}

/// Write `next` whole beside the record, then put it in place by a rename.
fn stage(directory: &Path, next: &Next) -> Result<()> {
    let temp = directory.join(format!(".{NEXT}.part"));
    let _ = fs::remove_file(&temp);
    write(&temp, &serde_json::to_vec_pretty(next)?, 0o600)?;
    fs::rename(&temp, directory.join(NEXT))?;
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

/// `prepared.next.json` takes the place of `prepared.json`; then what
/// `old` named in the copy and the new record does not is removed.
fn promote(directory: &Path, old: &Prepared) -> Result<()> {
    let next: Next = serde_json::from_slice(&fs::read(directory.join(NEXT))?)?;
    let temp = directory.join(".prepared.json.part");
    let _ = fs::remove_file(&temp);
    write(&temp, &serde_json::to_vec_pretty(&next.prepared)?, 0o600)?;
    // The record's time stays the time the copy was prepared.
    let prepared = fs::metadata(directory.join("prepared.json"))?.modified()?;
    fs::File::options()
        .write(true)
        .open(&temp)?
        .set_modified(prepared)?;
    fs::rename(&temp, directory.join("prepared.json"))?;
    fs::File::open(directory)?.sync_all()?;
    killed_at("promoted")?;
    fs::remove_file(directory.join(NEXT))?;
    fs::File::open(directory)?.sync_all()?;
    let kept = named(&next.prepared);
    for path in named(old)
        .into_iter()
        .chain(next.superseded.iter().cloned())
    {
        if path.starts_with(directory) && !kept.contains(&path) {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    leftovers(directory, &next.prepared)
}

/// The layers and session files a record names.
fn named(prepared: &Prepared) -> BTreeSet<PathBuf> {
    let session = &prepared.creation.profile.session;
    let mut paths: BTreeSet<_> = session
        .files
        .iter()
        .map(|f| f.artifact.path.clone())
        .collect();
    if let Root::Image { layers, .. } = &session.root {
        paths.extend(layers.iter().map(|l| l.path.clone()));
    }
    paths
}

/// Remove the staging directories of relayers the record does not name: a
/// rolled back one, or one whose layers were replaced since.
fn leftovers(directory: &Path, prepared: &Prepared) -> Result<()> {
    let named = named(prepared);
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(STAGING) || !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        if !named.iter().any(|p| p.starts_with(&path)) {
            fs::remove_dir_all(&path)?;
        }
    }
    Ok(())
}
