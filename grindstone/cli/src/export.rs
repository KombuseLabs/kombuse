//! `grindstone export`: pack all lossless `events.jsonl` session logs and captured
//! guest `/tmp` scratchpad files for an audit run (or kai burst) into a single
//! Zstd-compressed Parquet file (`kai-audit-archive/1`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use grindstone::event_parquet::{
    write_audit_archive, AuditArchiveStats, AuditEventSource, ScratchpadFileSource,
    ScratchpadSkippedSource, AUDIT_ARCHIVE_FORMAT,
};
use grindstone::glob::GlobSet;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum raw bytes accepted for a single scratchpad file during export (512 KiB).
const MAX_EXPORT_SCRATCHPAD_FILE_BYTES: u64 = 512 * 1024;
/// Maximum cumulative scratchpad bytes accepted across an entire audit export (64 MiB).
const MAX_EXPORT_SCRATCHPAD_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum subdirectory depth under `scratchpad/files/`.
const MAX_EXPORT_SCRATCHPAD_DEPTH: usize = 6;
/// Maximum raw bytes accepted for a single `events.jsonl` file (128 MiB).
const MAX_EXPORT_EVENTS_FILE_BYTES: u64 = 128 * 1024 * 1024;

/// Default relative globs when `--glob` is omitted.
const DEFAULT_EVENT_GLOBS: &[&str] = &[
    "sessions/*/runs/*/arms/*/events.jsonl",
    "sessions/*/runs/*/arms/*/events.jsonl.zst",
    "runs/*/result/*/run/events.jsonl",
    "runs/*/result/*/run/events.jsonl.zst",
];

const DEFAULT_SCRATCHPAD_MANIFEST_GLOBS: &[&str] = &[
    "sessions/*/runs/*/arms/*/scratchpad/manifest.json",
    "runs/*/result/*/run/scratchpad/manifest.json",
];

/// Options for `grindstone export`.
pub struct ExportOpts {
    pub root: PathBuf,
    pub out: PathBuf,
    pub audit_slug: Option<String>,
    pub globs: Vec<String>,
    pub include_scratchpad: bool,
    pub json: bool,
}

/// Receipt emitted by `grindstone export --json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportReceipt {
    pub format: String,
    pub archive_format: String,
    pub root: String,
    pub out_path: String,
    pub sha256: String,
    pub bytes: u64,
    pub total_rows: u64,
    pub event_rows: u64,
    pub scratchpad_file_rows: u64,
    pub scratchpad_skipped_rows: u64,
    pub sessions_count: usize,
    pub scratchpad_arms_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default)]
struct ArmCoordinates {
    phase: Option<String>,
    burst_id: Option<String>,
    run_id: Option<String>,
    arm: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawScratchpadManifest {
    #[serde(default)]
    files: Vec<RawScratchpadFile>,
    #[serde(default)]
    skipped: Vec<RawScratchpadSkipped>,
}

#[derive(Debug, Deserialize)]
struct RawScratchpadFile {
    rel_path: String,
    #[serde(default)]
    guest_path: Option<String>,
    #[serde(default)]
    executable: bool,
    #[serde(default)]
    rev: Option<u32>,
    #[serde(default)]
    first_turn: Option<u64>,
    #[serde(default)]
    last_turn: Option<u64>,
    #[serde(default)]
    last_seq: Option<u64>,
    #[serde(default)]
    mtime_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawScratchpadSkipped {
    rel_path: String,
    #[serde(default)]
    guest_path: Option<String>,
    #[serde(default)]
    size_bytes: u64,
    reason: String,
}

struct OwnedEvent {
    coords: ArmCoordinates,
    source_path: String,
    default_session_id: Option<String>,
    bytes: Vec<u8>,
}

struct OwnedScratchpadFile {
    coords: ArmCoordinates,
    source_path: String,
    rel_path: String,
    guest_path: String,
    session_id: Option<String>,
    executable: bool,
    rev: Option<u32>,
    first_turn: Option<u64>,
    last_turn: Option<u64>,
    last_seq: Option<u64>,
    mtime_ms: Option<u64>,
    bytes: Vec<u8>,
}

struct OwnedScratchpadSkipped {
    coords: ArmCoordinates,
    source_path: String,
    rel_path: String,
    guest_path: String,
    session_id: Option<String>,
    size_bytes: u64,
    reason: String,
}

fn parse_arm_coordinates(rel_arm_dir: &str) -> ArmCoordinates {
    let segs: Vec<&str> = rel_arm_dir.split('/').filter(|s| !s.is_empty()).collect();
    // Pattern 1: sessions/<phase>-<burst_id>/runs/<run_id>/arms/<arm>
    if segs.len() >= 6 && segs[0] == "sessions" && segs[2] == "runs" && segs[4] == "arms" {
        let session_key = segs[1];
        let (phase, burst_id) = match session_key.rsplit_once('-') {
            Some((p, b)) if !p.is_empty() && !b.is_empty() => {
                (Some(p.to_owned()), Some(b.to_owned()))
            }
            _ => (None, Some(session_key.to_owned())),
        };
        return ArmCoordinates {
            phase,
            burst_id,
            run_id: Some(segs[3].to_owned()),
            arm: Some(segs[5].to_owned()),
        };
    }
    // Pattern 2: runs/<run_id>/result/<arm>/run
    if segs.len() >= 5 && segs[0] == "runs" && segs[2] == "result" && segs[4] == "run" {
        return ArmCoordinates {
            phase: None,
            burst_id: None,
            run_id: Some(segs[1].to_owned()),
            arm: Some(segs[3].to_owned()),
        };
    }
    // Pattern 3: <prefix>/sessions/<phase>-<burst_id>/runs/<run_id>/arms/<arm>
    if let Some(pos) = segs.iter().position(|s| *s == "sessions") {
        if pos + 5 < segs.len() && segs[pos + 2] == "runs" && segs[pos + 4] == "arms" {
            let session_key = segs[pos + 1];
            let (phase, burst_id) = match session_key.rsplit_once('-') {
                Some((p, b)) if !p.is_empty() && !b.is_empty() => {
                    (Some(p.to_owned()), Some(b.to_owned()))
                }
                _ => (None, Some(session_key.to_owned())),
            };
            return ArmCoordinates {
                phase,
                burst_id,
                run_id: Some(segs[pos + 3].to_owned()),
                arm: Some(segs[pos + 5].to_owned()),
            };
        }
    }
    ArmCoordinates {
        arm: segs.last().map(|s| (*s).to_owned()),
        ..Default::default()
    }
}

fn validate_safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.len() > 240 || rel.starts_with('/') || rel.ends_with('/') {
        return false;
    }
    if rel.contains('\\') {
        return false;
    }
    let mut segs = 0usize;
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
        if seg.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return false;
        }
        segs = segs.saturating_add(1);
    }
    segs <= MAX_EXPORT_SCRATCHPAD_DEPTH + 1
}

/// Walk regular files below `root` matching `glob_set`, never following symlinks.
fn list_regular_files_glob(root: &Path, glob_set: &GlobSet) -> Result<Vec<(String, PathBuf)>> {
    fn walk(
        dir: &Path,
        rel_dir: &str,
        glob_set: &GlobSet,
        out: &mut Vec<(String, PathBuf)>,
    ) -> Result<()> {
        let entries = fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let rel = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            if meta.is_dir() {
                if glob_set.may_enter_dir(&rel) {
                    walk(&path, &rel, glob_set, out)?;
                }
            } else if meta.is_file() && glob_set.is_match(&rel) {
                out.push((rel, path));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, "", glob_set, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn read_regular_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        bail!("not a regular file: {}", path.display());
    }
    if meta.len() > max_bytes {
        bail!(
            "file {} ({} bytes) exceeds limit ({} bytes)",
            path.display(),
            meta.len(),
            max_bytes
        );
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if (bytes.len() as u64) > max_bytes {
        bail!(
            "file {} ({} bytes) exceeds limit ({} bytes)",
            path.display(),
            bytes.len(),
            max_bytes
        );
    }
    Ok(bytes)
}

fn read_arm_session_id(arm_dir: &Path, events_bytes: Option<&[u8]>) -> Option<String> {
    let agent_json = arm_dir.join("agent.json");
    if let Ok(bytes) = read_regular_bounded(&agent_json, 4 * 1024 * 1024) {
        if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(sid) = val
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(sid.to_owned());
            }
        }
    }
    if let Some(raw) = events_bytes {
        for line in raw.split(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_slice::<Value>(line) {
                if let Some(sid) = val
                    .get("session_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return Some(sid.to_owned());
                }
            }
        }
    }
    None
}

fn resolve_safe_regular_under(base_dir: &Path, rel_path: &str) -> Result<PathBuf> {
    if !validate_safe_rel_path(rel_path) {
        bail!("unsafe relative path: {rel_path}");
    }
    let base_canon = fs::canonicalize(base_dir)
        .with_context(|| format!("canonicalize {}", base_dir.display()))?;
    let mut cur = base_dir.to_path_buf();
    for seg in rel_path.split('/') {
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur).with_context(|| format!("stat {}", cur.display()))?;
        if meta.file_type().is_symlink() {
            bail!("symlink disallowed: {}", cur.display());
        }
    }
    let final_canon =
        fs::canonicalize(&cur).with_context(|| format!("canonicalize {}", cur.display()))?;
    if !final_canon.starts_with(&base_canon) {
        bail!("path escapes base dir: {}", cur.display());
    }
    Ok(cur)
}

fn collect_unindexed_scratchpad_files(files_dir: &Path) -> Result<Vec<String>> {
    fn walk(dir: &Path, rel_prefix: &str, depth: usize, out: &mut Vec<String>) -> Result<()> {
        if depth > MAX_EXPORT_SCRATCHPAD_DEPTH {
            return Ok(());
        }
        let entries = fs::read_dir(dir)?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            let rel = if rel_prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{rel_prefix}/{name}")
            };
            if !validate_safe_rel_path(&rel) {
                continue;
            }
            if meta.is_dir() {
                walk(&path, &rel, depth + 1, out)?;
            } else if meta.is_file() {
                out.push(rel);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if let Ok(meta) = fs::symlink_metadata(files_dir) {
        if !meta.file_type().is_symlink() && meta.is_dir() {
            walk(files_dir, "", 0, &mut out)?;
        }
    }
    out.sort();
    Ok(out)
}

fn set_private_mode(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn write_atomic_parquet<F>(out_path: &Path, write_fn: F) -> Result<AuditArchiveStats>
where
    F: FnOnce(File) -> Result<AuditArchiveStats>,
{
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
    }
    let file_name = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .context("output path has no valid file name")?;
    let tmp_name = format!(".{file_name}.{}.tmp", std::process::id());
    let tmp_path = out_path.with_file_name(tmp_name);
    let file = File::create(&tmp_path)
        .with_context(|| format!("creating temp archive {}", tmp_path.display()))?;
    let result = (|| -> Result<AuditArchiveStats> {
        let stats = write_fn(file)?;
        set_private_mode(&tmp_path)?;
        let f_sync = File::open(&tmp_path)?;
        f_sync.sync_all()?;
        fs::rename(&tmp_path, out_path).with_context(|| {
            format!("renaming {} -> {}", tmp_path.display(), out_path.display())
        })?;
        Ok(stats)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Execute `grindstone export` and return the export receipt.
pub fn run(opts: ExportOpts) -> Result<ExportReceipt> {
    let root_meta = fs::symlink_metadata(&opts.root)
        .with_context(|| format!("stat root {}", opts.root.display()))?;
    if !root_meta.is_dir() {
        bail!("root is not a directory: {}", opts.root.display());
    }
    let root = fs::canonicalize(&opts.root)
        .with_context(|| format!("canonicalize root {}", opts.root.display()))?;

    let glob_patterns: Vec<String> = if opts.globs.is_empty() {
        DEFAULT_EVENT_GLOBS
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        opts.globs.clone()
    };
    let event_globs = GlobSet::new(&glob_patterns)?;
    let found_events = list_regular_files_glob(&root, &event_globs)?;

    let mut warnings: Vec<String> = Vec::new();
    let mut owned_events: Vec<OwnedEvent> = Vec::new();
    let mut arm_dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut arm_session_ids: BTreeMap<String, Option<String>> = BTreeMap::new();

    for (rel_path, abs_path) in found_events {
        let arm_rel_dir = Path::new(&rel_path)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("")
            .to_owned();
        let arm_abs_dir = abs_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.clone());
        let coords = parse_arm_coordinates(&arm_rel_dir);

        let raw_bytes = match read_regular_bounded(&abs_path, MAX_EXPORT_EVENTS_FILE_BYTES) {
            Ok(b) => b,
            Err(e) => {
                warnings.push(format!("skipped {rel_path}: {e}"));
                continue;
            }
        };
        let bytes = match grindstone::compression::decompress(&raw_bytes) {
            Ok(cow) => cow.into_owned(),
            Err(e) => {
                warnings.push(format!("failed decompressing {rel_path}: {e}"));
                continue;
            }
        };

        let sid = read_arm_session_id(&arm_abs_dir, Some(&bytes));
        arm_dirs.insert(arm_rel_dir.clone(), arm_abs_dir);
        arm_session_ids.insert(arm_rel_dir, sid.clone());

        owned_events.push(OwnedEvent {
            coords,
            source_path: rel_path,
            default_session_id: sid,
            bytes,
        });
    }

    // Also discover any arm directories that contain scratchpad/manifest.json even if events.jsonl was absent.
    if opts.include_scratchpad {
        let sp_globs = GlobSet::new(
            &DEFAULT_SCRATCHPAD_MANIFEST_GLOBS
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>(),
        )?;
        for (rel_manifest, abs_manifest) in list_regular_files_glob(&root, &sp_globs)? {
            // `<arm_rel>/scratchpad/manifest.json` -> `<arm_rel>`
            let Some(sp_dir) = Path::new(&rel_manifest).parent() else {
                continue;
            };
            let Some(arm_rel) = sp_dir.parent().and_then(Path::to_str) else {
                continue;
            };
            if !arm_dirs.contains_key(arm_rel) {
                if let Some(arm_abs) = abs_manifest.parent().and_then(Path::parent) {
                    let sid = read_arm_session_id(arm_abs, None);
                    arm_dirs.insert(arm_rel.to_owned(), arm_abs.to_path_buf());
                    arm_session_ids.insert(arm_rel.to_owned(), sid);
                }
            }
        }
    }

    let mut owned_sp_files: Vec<OwnedScratchpadFile> = Vec::new();
    let mut owned_sp_skipped: Vec<OwnedScratchpadSkipped> = Vec::new();
    let mut scratchpad_arms: BTreeSet<String> = BTreeSet::new();
    let mut scratchpad_total_bytes: u64 = 0;

    if opts.include_scratchpad {
        for (arm_rel_dir, arm_abs_dir) in &arm_dirs {
            let sp_dir = arm_abs_dir.join("scratchpad");
            let Ok(sp_meta) = fs::symlink_metadata(&sp_dir) else {
                continue;
            };
            if sp_meta.file_type().is_symlink() || !sp_meta.is_dir() {
                warnings.push(format!("skipped unsafe scratchpad dir under {arm_rel_dir}"));
                continue;
            }
            let files_dir = sp_dir.join("files");
            let coords = parse_arm_coordinates(arm_rel_dir);
            let session_id = arm_session_ids.get(arm_rel_dir).cloned().flatten();
            let manifest_path = sp_dir.join("manifest.json");
            let mut seen_rel_paths: BTreeSet<String> = BTreeSet::new();

            if let Ok(m_bytes) = read_regular_bounded(&manifest_path, 4 * 1024 * 1024) {
                match serde_json::from_slice::<RawScratchpadManifest>(&m_bytes) {
                    Ok(manifest) => {
                        for f in manifest.files {
                            if !validate_safe_rel_path(&f.rel_path) {
                                warnings.push(format!(
                                    "skipped unsafe scratchpad manifest path in {arm_rel_dir}: {}",
                                    f.rel_path
                                ));
                                continue;
                            }
                            let Ok(abs_file) = resolve_safe_regular_under(&files_dir, &f.rel_path)
                            else {
                                warnings.push(format!(
                                    "missing or unsafe scratchpad file in {arm_rel_dir}: {}",
                                    f.rel_path
                                ));
                                continue;
                            };
                            let file_bytes = match read_regular_bounded(
                                &abs_file,
                                MAX_EXPORT_SCRATCHPAD_FILE_BYTES,
                            ) {
                                Ok(b) => b,
                                Err(e) => {
                                    warnings.push(format!(
                                        "skipped scratchpad file {}/{}: {e}",
                                        arm_rel_dir, f.rel_path
                                    ));
                                    continue;
                                }
                            };
                            let next_total =
                                scratchpad_total_bytes.saturating_add(file_bytes.len() as u64);
                            if next_total > MAX_EXPORT_SCRATCHPAD_TOTAL_BYTES {
                                warnings.push(format!(
                                    "scratchpad export reached {} MiB limit; remaining files skipped",
                                    MAX_EXPORT_SCRATCHPAD_TOTAL_BYTES / (1024 * 1024)
                                ));
                                break;
                            }
                            scratchpad_total_bytes = next_total;
                            seen_rel_paths.insert(f.rel_path.clone());
                            scratchpad_arms.insert(arm_rel_dir.clone());
                            let source_path = if arm_rel_dir.is_empty() {
                                format!("scratchpad/files/{}", f.rel_path)
                            } else {
                                format!("{arm_rel_dir}/scratchpad/files/{}", f.rel_path)
                            };
                            let guest_path = f
                                .guest_path
                                .unwrap_or_else(|| format!("/tmp/{}", f.rel_path));
                            owned_sp_files.push(OwnedScratchpadFile {
                                coords: coords.clone(),
                                source_path,
                                rel_path: f.rel_path,
                                guest_path,
                                session_id: session_id.clone(),
                                executable: f.executable,
                                rev: f.rev,
                                first_turn: f.first_turn,
                                last_turn: f.last_turn,
                                last_seq: f.last_seq,
                                mtime_ms: f.mtime_ms,
                                bytes: file_bytes,
                            });
                        }

                        for sk in manifest.skipped {
                            if !validate_safe_rel_path(&sk.rel_path) {
                                continue;
                            }
                            scratchpad_arms.insert(arm_rel_dir.clone());
                            let source_path = if arm_rel_dir.is_empty() {
                                "scratchpad/manifest.json".to_owned()
                            } else {
                                format!("{arm_rel_dir}/scratchpad/manifest.json")
                            };
                            let guest_path = sk
                                .guest_path
                                .unwrap_or_else(|| format!("/tmp/{}", sk.rel_path));
                            owned_sp_skipped.push(OwnedScratchpadSkipped {
                                coords: coords.clone(),
                                source_path,
                                rel_path: sk.rel_path,
                                guest_path,
                                session_id: session_id.clone(),
                                size_bytes: sk.size_bytes,
                                reason: sk.reason,
                            });
                        }
                    }
                    Err(e) => {
                        warnings.push(format!("invalid scratchpad manifest in {arm_rel_dir}: {e}"));
                    }
                }
            }

            // Also pick up any regular files directly under `scratchpad/files/` not listed in manifest.json.
            if let Ok(extra_rels) = collect_unindexed_scratchpad_files(&files_dir) {
                for rel in extra_rels {
                    if seen_rel_paths.contains(&rel) {
                        continue;
                    }
                    let Ok(abs_file) = resolve_safe_regular_under(&files_dir, &rel) else {
                        continue;
                    };
                    let Ok(file_bytes) =
                        read_regular_bounded(&abs_file, MAX_EXPORT_SCRATCHPAD_FILE_BYTES)
                    else {
                        continue;
                    };
                    let next_total = scratchpad_total_bytes.saturating_add(file_bytes.len() as u64);
                    if next_total > MAX_EXPORT_SCRATCHPAD_TOTAL_BYTES {
                        break;
                    }
                    scratchpad_total_bytes = next_total;
                    scratchpad_arms.insert(arm_rel_dir.clone());
                    let source_path = if arm_rel_dir.is_empty() {
                        format!("scratchpad/files/{rel}")
                    } else {
                        format!("{arm_rel_dir}/scratchpad/files/{rel}")
                    };
                    owned_sp_files.push(OwnedScratchpadFile {
                        coords: coords.clone(),
                        source_path,
                        guest_path: format!("/tmp/{rel}"),
                        rel_path: rel,
                        session_id: session_id.clone(),
                        executable: false,
                        rev: None,
                        first_turn: None,
                        last_turn: None,
                        last_seq: None,
                        mtime_ms: None,
                        bytes: file_bytes,
                    });
                }
            }
        }
    }

    let audit_slug = opts.audit_slug.as_deref();
    let event_refs: Vec<AuditEventSource<'_>> = owned_events
        .iter()
        .map(|e| AuditEventSource {
            audit_slug,
            phase: e.coords.phase.as_deref(),
            burst_id: e.coords.burst_id.as_deref(),
            run_id: e.coords.run_id.as_deref(),
            arm: e.coords.arm.as_deref(),
            source_path: &e.source_path,
            default_session_id: e.default_session_id.as_deref(),
            bytes: &e.bytes,
        })
        .collect();
    let sp_file_refs: Vec<ScratchpadFileSource<'_>> = owned_sp_files
        .iter()
        .map(|f| ScratchpadFileSource {
            audit_slug,
            phase: f.coords.phase.as_deref(),
            burst_id: f.coords.burst_id.as_deref(),
            run_id: f.coords.run_id.as_deref(),
            arm: f.coords.arm.as_deref(),
            source_path: &f.source_path,
            rel_path: &f.rel_path,
            guest_path: &f.guest_path,
            session_id: f.session_id.as_deref(),
            executable: f.executable,
            rev: f.rev,
            first_turn: f.first_turn,
            last_turn: f.last_turn,
            last_seq: f.last_seq,
            mtime_ms: f.mtime_ms,
            bytes: &f.bytes,
        })
        .collect();
    let sp_skipped_refs: Vec<ScratchpadSkippedSource<'_>> = owned_sp_skipped
        .iter()
        .map(|s| ScratchpadSkippedSource {
            audit_slug,
            phase: s.coords.phase.as_deref(),
            burst_id: s.coords.burst_id.as_deref(),
            run_id: s.coords.run_id.as_deref(),
            arm: s.coords.arm.as_deref(),
            source_path: &s.source_path,
            rel_path: &s.rel_path,
            guest_path: &s.guest_path,
            session_id: s.session_id.as_deref(),
            size_bytes: s.size_bytes,
            reason: &s.reason,
        })
        .collect();

    // Ensure no `..` parent traversal in output path? Output path is caller-chosen, just validate non-empty.
    if opts
        .out
        .components()
        .all(|c| !matches!(c, Component::Normal(_)))
    {
        bail!("invalid output path: {}", opts.out.display());
    }

    let stats = write_atomic_parquet(&opts.out, |file| {
        write_audit_archive(file, &event_refs, &sp_file_refs, &sp_skipped_refs)
            .map_err(|e| anyhow::anyhow!("writing parquet archive: {e}"))
    })?;

    let out_bytes =
        fs::read(&opts.out).with_context(|| format!("reading back {}", opts.out.display()))?;
    let sha256 = grindstone::util::sha256_hex(&out_bytes);
    let out_abs = fs::canonicalize(&opts.out).unwrap_or_else(|_| opts.out.clone());

    let receipt = ExportReceipt {
        format: "grindstone-export/1".to_owned(),
        archive_format: AUDIT_ARCHIVE_FORMAT.to_owned(),
        root: root.display().to_string(),
        out_path: out_abs.display().to_string(),
        sha256,
        bytes: out_bytes.len() as u64,
        total_rows: stats.total_rows,
        event_rows: stats.event_rows,
        scratchpad_file_rows: stats.scratchpad_file_rows,
        scratchpad_skipped_rows: stats.scratchpad_skipped_rows,
        sessions_count: owned_events.len(),
        scratchpad_arms_count: scratchpad_arms.len(),
        warnings,
    };

    if opts.json {
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer(&mut stdout, &receipt)?;
        stdout.write_all(b"\n")?;
    } else {
        println!(
            "exported {} ({} bytes, sha256={}..): {} events + {} scratchpad files + {} skipped across {} session(s)",
            receipt.out_path,
            receipt.bytes,
            &receipt.sha256[..12],
            receipt.event_rows,
            receipt.scratchpad_file_rows,
            receipt.scratchpad_skipped_rows,
            receipt.sessions_count,
        );
    }

    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use grindstone::arrow::array::{Array, BinaryArray, StringArray};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    #[test]
    fn export_roundtrips_events_and_tmp_scratchpad_files() {
        let base =
            std::env::temp_dir().join(format!("grindstone-export-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let arm_dir = base.join("sessions/hunt-deadbeef01/runs/1/arms/agent");
        let sp_files = arm_dir.join("scratchpad/files/repro");
        fs::create_dir_all(&sp_files).unwrap();

        let ev_bytes = concat!(
            "{\"format\":\"kai-agent-session/1\",\"seq\":1,\"kind\":\"ready\",\"payload\":{\"agent\":\"dsh\"}}\n",
            "{\"format\":\"kai-agent-session/1\",\"seq\":2,\"kind\":\"event\",\"turn\":1,\"session_id\":\"sid-exp-1\",\"ts_ms\":1700000001000,\"payload\":{\"type\":\"status\",\"phase\":\"turn_start\"}}\n",
            "{\"format\":\"kai-agent-session/1\",\"seq\":3,\"kind\":\"scratchpad_sync\",\"turn\":1,\"session_id\":\"sid-exp-1\",\"ts_ms\":1700000002000,\"payload\":{\"format\":\"kai-scratchpad-batch/1\",\"status\":\"accepted\",\"accepted_count\":2}}\n",
        );
        fs::write(arm_dir.join("events.jsonl"), ev_bytes).unwrap();
        fs::write(
            arm_dir.join("agent.json"),
            r#"{"agent":"dsh","session_id":"sid-exp-1"}"#,
        )
        .unwrap();

        let py_src = "import urllib.request\nprint('poc')\n";
        let sh_src = "#!/bin/sh\npython3 /tmp/poc.py\n";
        fs::write(arm_dir.join("scratchpad/files/poc.py"), py_src).unwrap();
        fs::write(sp_files.join("run.sh"), sh_src).unwrap();
        fs::write(
            arm_dir.join("scratchpad/manifest.json"),
            serde_json::json!({
                "format": "kai-scratchpad-manifest/1",
                "guest_root": "/tmp",
                "file_count": 2,
                "files": [
                    {
                        "rel_path": "poc.py",
                        "guest_path": "/tmp/poc.py",
                        "sha256": grindstone::util::sha256_hex(py_src.as_bytes()),
                        "size_bytes": py_src.len(),
                        "executable": true,
                        "rev": 2,
                        "first_turn": 1,
                        "last_turn": 1,
                        "last_seq": 3,
                        "mtime_ms": 1700000002000u64,
                    },
                    {
                        "rel_path": "repro/run.sh",
                        "guest_path": "/tmp/repro/run.sh",
                        "sha256": grindstone::util::sha256_hex(sh_src.as_bytes()),
                        "size_bytes": sh_src.len(),
                        "executable": true,
                        "rev": 1,
                        "first_turn": 1,
                        "last_turn": 1,
                        "last_seq": 3,
                    }
                ],
                "skipped": [
                    {
                        "rel_path": "huge.bin",
                        "guest_path": "/tmp/huge.bin",
                        "size_bytes": 500000,
                        "reason": "file_size_limit"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let out_parquet = base.join("exports/session-logs.parquet");
        let receipt = run(ExportOpts {
            root: base.clone(),
            out: out_parquet.clone(),
            audit_slug: Some("demo-repo-standard".into()),
            globs: vec![],
            include_scratchpad: true,
            json: false,
        })
        .unwrap();

        assert_eq!(receipt.format, "grindstone-export/1");
        assert_eq!(receipt.archive_format, AUDIT_ARCHIVE_FORMAT);
        assert_eq!(receipt.event_rows, 3);
        assert_eq!(receipt.scratchpad_file_rows, 2);
        assert_eq!(receipt.scratchpad_skipped_rows, 1);
        assert_eq!(receipt.total_rows, 6);
        assert_eq!(receipt.sessions_count, 1);
        assert_eq!(receipt.scratchpad_arms_count, 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&out_parquet).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(&out_parquet).unwrap())
            .unwrap()
            .build()
            .unwrap();
        let mut restored_events = Vec::new();
        let mut restored_scratch: BTreeMap<String, String> = BTreeMap::new();
        for batch in reader {
            let batch = batch.unwrap();
            let col_str = |name: &str| {
                batch
                    .column_by_name(name)
                    .unwrap()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
            };
            let rec_type = col_str("record_type");
            let guest_path = col_str("guest_path");
            let text_content = col_str("text_content");
            let phase = col_str("phase");
            let burst_id = col_str("burst_id");
            let session_id = col_str("session_id");
            let raw = batch
                .column_by_name("raw_bytes")
                .unwrap()
                .as_any()
                .downcast_ref::<BinaryArray>()
                .unwrap();

            for i in 0..batch.num_rows() {
                assert_eq!(phase.value(i), "hunt");
                assert_eq!(burst_id.value(i), "deadbeef01");
                assert_eq!(session_id.value(i), "sid-exp-1");
                match rec_type.value(i) {
                    "session_event" => restored_events.extend_from_slice(raw.value(i)),
                    "scratchpad_file" => {
                        restored_scratch.insert(
                            guest_path.value(i).to_owned(),
                            text_content.value(i).to_owned(),
                        );
                    }
                    "scratchpad_skipped" => {
                        assert_eq!(guest_path.value(i), "/tmp/huge.bin");
                    }
                    other => panic!("unexpected record_type {other}"),
                }
            }
        }
        assert_eq!(restored_events, ev_bytes.as_bytes());
        assert_eq!(restored_scratch.get("/tmp/poc.py").unwrap(), py_src);
        assert_eq!(restored_scratch.get("/tmp/repro/run.sh").unwrap(), sh_src);

        let _ = fs::remove_dir_all(&base);
    }
}
