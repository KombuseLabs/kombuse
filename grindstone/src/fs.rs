//! A transcript root read from disk (feature `fs`).
//!
//! The rest of the library never touches a file system. This module is the
//! one place that does, for consumers that want the sessions below a Claude
//! projects root (`~/.claude/projects`), a Codex home (`~/.codex`), or an
//! Antigravity home (`~/.gemini/antigravity`) as [`SessionOutput`]s in memory,
//! without the CLI's Parquet dataset:
//!
//! - files are listed in the directories [`layout::may_hold_sessions`]
//!   allows, directories directly below the root followed through symlinks,
//!   as `grindstone scan` does;
//! - each file is named by its path relative to the root, `/`-separated:
//!   [`layout::group`] groups by it and every row's `source_path` is it,
//!   exactly as in a dataset `scan` writes;
//! - a file that cannot be read is reported in [`DirReport::problems`] and its
//!   session skipped; only an unreadable root is an error.
//!
//! Compressed rollouts (`.jsonl.zst`) need the `zstd` feature as everywhere.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::adapters::Agent;
use crate::glob::GlobSet;
use crate::layout::{self, KaiFiles, SessionFiles};
use crate::session::{SessionOutput, TranscriptFile};
use crate::util::sha256_hex;

/// What to read and derive.
#[derive(Clone, Debug, Default)]
pub struct DirOptions {
    /// Also produce `texts` and `tool_inputs` rows and the raw paths of file
    /// touches and file reads.
    pub include_text: bool,
    /// Only these projects (Claude Code: the directory below the root; Codex:
    /// the project the rollout names). Empty: all.
    pub projects: Vec<String>,
    /// Only sessions with a file modified at or after this moment
    /// (milliseconds since the epoch).
    pub modified_since_ms: Option<i64>,
    /// Hash every file read ([`SourceFile::sha256`]).
    pub hash_sources: bool,
    /// Optional relative path globs (`*`, `?`, `[...]`, `**`) filtering
    /// discovered transcripts below `root`. Empty: default agent layout.
    pub globs: Vec<String>,
}

/// A file a session was derived from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFile {
    /// Relative to the root, as rows name it in `source_path`.
    pub path: String,
    pub len: u64,
    /// Of the bytes as stored (compressed or not); with `hash_sources` only.
    pub sha256: Option<String>,
}

/// One session read from the root.
#[derive(Debug)]
pub struct DirSession {
    pub output: SessionOutput,
    pub sources: Vec<SourceFile>,
}

/// A file that could not be read or listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileProblem {
    pub path: String,
    pub error: String,
}

/// What a read of a root did besides deriving sessions.
#[derive(Clone, Debug, Default)]
pub struct DirReport {
    pub sessions_read: usize,
    /// Left out by `projects` or `modified_since_ms`.
    pub sessions_filtered: usize,
    /// Skipped because one of their files could not be read.
    pub sessions_failed: usize,
    /// Files below the root that belong to no session.
    pub files_unassigned: usize,
    pub problems: Vec<FileProblem>,
}

struct Found {
    rel: String,
    abs: PathBuf,
}

/// Derives each session below `root` and hands it to `each`, one at a time,
/// in the order of their main transcripts' paths.
pub fn for_each_session(
    root: &Path,
    agent: Agent,
    opts: &DirOptions,
    mut each: impl FnMut(DirSession),
) -> std::io::Result<DirReport> {
    let glob_set = GlobSet::new(&opts.globs)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut report = DirReport::default();
    let sessions: Vec<SessionFiles<Found>> = if agent == Agent::Kai && !glob_set.is_empty() {
        let mut matched = Vec::new();
        walk_glob(
            root,
            "",
            true,
            &glob_set,
            &mut matched,
            &mut report.problems,
        )?;
        matched.sort_by(|a, b| a.rel.cmp(&b.rel));
        matched
            .into_iter()
            .map(|f| SessionFiles::Kai(build_kai_files_from_transcript(root, f)))
            .collect()
    } else {
        let mut found = Vec::new();
        walk(agent, root, "", true, &mut found, &mut report.problems)?;
        let grouping = layout::group(agent, found, |f: &Found| f.rel.as_str());
        report.files_unassigned = grouping.unassigned.len();
        grouping
            .sessions
            .into_iter()
            .filter(|s| glob_set.is_empty() || glob_set.is_match(&s.transcript().rel))
            .map(|s| match s {
                SessionFiles::Kai(mut k) => {
                    attach_kai_companions(root, &mut k);
                    SessionFiles::Kai(k)
                }
                other => other,
            })
            .collect()
    };
    let wanted =
        |project: &str| opts.projects.is_empty() || opts.projects.iter().any(|p| p == project);
    for session in sessions {
        if let SessionFiles::ClaudeCode(c) = &session {
            if !wanted(&c.project) {
                report.sessions_filtered += 1;
                continue;
            }
        }
        if let Some(since) = opts.modified_since_ms {
            let newest = session
                .files()
                .filter_map(|f| std::fs::metadata(&f.abs).ok())
                .filter_map(|m| m.modified().ok())
                .filter_map(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .max();
            if newest.is_some_and(|n| n < since) {
                report.sessions_filtered += 1;
                continue;
            }
        }
        let mut store: Vec<(String, Vec<u8>)> = Vec::new();
        let read = session.try_map(|f| match std::fs::read(&f.abs) {
            Ok(bytes) => {
                store.push((f.rel, bytes));
                Ok(store.len() - 1)
            }
            Err(e) => Err(FileProblem {
                path: f.rel,
                error: e.to_string(),
            }),
        });
        let indexed = match read {
            Ok(indexed) => indexed,
            Err(problem) => {
                report.problems.push(problem);
                report.sessions_failed += 1;
                continue;
            }
        };
        let files = indexed.map(|k| TranscriptFile {
            path: &store[k].0,
            bytes: &store[k].1,
        });
        let output = files.derive(opts.include_text);
        if !matches!(files, SessionFiles::ClaudeCode(_)) && !wanted(&output.project) {
            report.sessions_filtered += 1;
            continue;
        }
        let sources = store
            .iter()
            .map(|(path, bytes)| SourceFile {
                path: path.clone(),
                len: bytes.len() as u64,
                sha256: opts.hash_sources.then(|| sha256_hex(bytes)),
            })
            .collect();
        report.sessions_read += 1;
        each(DirSession { output, sources });
    }
    Ok(report)
}

/// [`for_each_session`], collected. A whole Claude home with text can take
/// gigabytes in memory; prefer the callback for those.
pub fn derive_dir(
    root: &Path,
    agent: Agent,
    opts: &DirOptions,
) -> std::io::Result<(Vec<DirSession>, DirReport)> {
    let mut sessions = Vec::new();
    let report = for_each_session(root, agent, opts, |s| sessions.push(s))?;
    Ok((sessions, report))
}

fn walk(
    agent: Agent,
    dir: &Path,
    rel_dir: &str,
    is_root: bool,
    out: &mut Vec<Found>,
    problems: &mut Vec<FileProblem>,
) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if is_root => return Err(e),
        Err(e) => {
            problems.push(FileProblem {
                path: rel_dir.to_string(),
                error: e.to_string(),
            });
            return Ok(());
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                problems.push(FileProblem {
                    path: rel_dir.to_string(),
                    error: e.to_string(),
                });
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if rel_dir.is_empty() {
            name
        } else {
            format!("{rel_dir}/{name}")
        };
        let Ok(ft) = entry.file_type() else { continue };
        let is_dir = ft.is_dir() || (is_root && ft.is_symlink() && entry.path().is_dir());
        if is_dir {
            if layout::may_hold_sessions(agent, &rel) {
                walk(agent, &entry.path(), &rel, false, out, problems)?;
            }
        } else if ft.is_file() {
            out.push(Found {
                rel,
                abs: entry.path(),
            });
        }
    }
    Ok(())
}

fn walk_glob(
    dir: &Path,
    rel_dir: &str,
    is_root: bool,
    glob_set: &GlobSet,
    out: &mut Vec<Found>,
    problems: &mut Vec<FileProblem>,
) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if is_root => return Err(e),
        Err(e) => {
            problems.push(FileProblem {
                path: rel_dir.to_string(),
                error: e.to_string(),
            });
            return Ok(());
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                problems.push(FileProblem {
                    path: rel_dir.to_string(),
                    error: e.to_string(),
                });
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if rel_dir.is_empty() {
            name
        } else {
            format!("{rel_dir}/{name}")
        };
        let Ok(ft) = entry.file_type() else { continue };
        let is_dir = ft.is_dir() || (is_root && ft.is_symlink() && entry.path().is_dir());
        if is_dir {
            if glob_set.may_enter_dir(&rel) {
                walk_glob(&entry.path(), &rel, false, glob_set, out, problems)?;
            }
        } else if ft.is_file() && glob_set.is_match(&rel) {
            out.push(Found {
                rel,
                abs: entry.path(),
            });
        }
    }
    Ok(())
}

fn first_regular_file(root: &Path, candidates: &[String]) -> Option<Found> {
    for rel in candidates {
        let abs = root.join(rel);
        if let Ok(md) = std::fs::symlink_metadata(&abs) {
            if md.file_type().is_file() {
                return Some(Found {
                    rel: rel.clone(),
                    abs,
                });
            }
        }
    }
    None
}

fn attach_kai_companions(root: &Path, files: &mut KaiFiles<Found>) {
    let paths = layout::kai_companion_paths(&files.transcript.rel);
    if files.agent_meta.is_none() {
        files.agent_meta = first_regular_file(root, &paths.agent_meta);
    }
    if files.vm_result.is_none() {
        files.vm_result = first_regular_file(root, &paths.vm_result);
    }
    if files.burst_meta.is_none() {
        files.burst_meta = first_regular_file(root, &paths.burst_meta);
    }
    if files.manifest_meta.is_none() {
        files.manifest_meta = first_regular_file(root, &paths.manifest_meta);
    }
}

fn build_kai_files_from_transcript(root: &Path, transcript: Found) -> KaiFiles<Found> {
    let hints = layout::kai_path_hints(&transcript.rel);
    let mut files = KaiFiles {
        session_id_hint: hints.session_id_hint,
        project_hint: hints.project_hint,
        run_id_hint: hints.run_id_hint,
        transcript,
        agent_meta: None,
        vm_result: None,
        burst_meta: None,
        manifest_meta: None,
    };
    attach_kai_companions(root, &mut files);
    files
}
