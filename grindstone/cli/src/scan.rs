//! `grindstone scan`: discover transcript files, sessionize new/changed ones,
//! write partitioned Parquet + manifest. Idempotent and incremental (design
//! rule 5): unchanged completed sources are skipped via sha256 + byte-length
//! checkpoints; still-growing files are re-emitted on the next run.
//!
//! Which files make up a session is the library's business
//! ([`grindstone::layout`]); this module lists the root and reads the files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use rayon::prelude::*;

use crate::manifest::{
    AdapterInfo, CliVersionStats, Config, Coverage, DiagnosticSummary, Formats, Generator,
    Manifest, ScanState, SessionDiagnostic, SessionState, Source, TableStats,
};
use crate::parquet_io;
use crate::util;
use grindstone::diagnostics::{self, Severity};
use grindstone::glob::GlobSet;
use grindstone::layout::{self, KaiFiles, Reason, SessionFiles, Unassigned};
use grindstone::session::{
    self, SessionOutput, TranscriptFile, DENIAL_PATTERNS_VERSION, IDLE_THRESHOLD_MS,
    TOOL_CATEGORY_MAP_VERSION,
};
use grindstone::tables;

pub use grindstone::adapters::Agent;

/// True when none of a session's files changed between the directory walk
/// (`walk_mtime_ms` is the group's newest mtime) and the end of this read:
/// nothing is still being written to. This detects growth, not freshness: a
/// finished file is complete however recent it is, while one that grew, was
/// truncated or vanished mid-scan is live and gets re-emitted on the next
/// run. `files` are each file's path and the length read.
fn group_settled<'a>(walk_mtime_ms: i64, files: impl Iterator<Item = (&'a Path, usize)>) -> bool {
    let mut newest = i64::MIN;
    for (abs, len) in files {
        match std::fs::metadata(abs) {
            Ok(md) if md.len() as usize == len => newest = newest.max(mtime_of(&md)),
            _ => return false,
        }
    }
    newest <= walk_mtime_ms
}

pub struct ScanOpts {
    pub agent: Agent,
    pub root: PathBuf,
    pub out: PathBuf,
    pub since: Option<String>,
    pub projects: Vec<String>,
    pub globs: Vec<String>,
    pub include_text: bool,
    pub force: bool,
}

/// A file below the scan root.
struct Found {
    /// path relative to root, e.g. `<slug>/<session-id>.jsonl`: what the
    /// layout groups by and what rows name as their source
    rel: String,
    abs: PathBuf,
}

/// One session's files, as the layout groups them.
struct Candidate {
    files: SessionFiles<Found>,
    /// max mtime across the session's files
    mtime_ms: i64,
}

impl Candidate {
    /// The main transcript's path relative to root.
    fn rel(&self) -> &str {
        &self.files.transcript().rel
    }
}

#[allow(clippy::large_enum_variant)]
enum FileOutcome {
    Skipped(Vec<Source>),
    /// Read, but outside the `--project` filter (Codex: known only after reading).
    Filtered,
    Processed {
        sources: Vec<Source>,
        output: SessionOutput,
        project: String,
        session_id: String,
    },
    Failed {
        rel: String,
        err: String,
    },
}

/// Every regular file below `root` in the directories where the agent's
/// layout can place session files ([`layout::may_hold_sessions`]).
/// Directories directly below the root are followed through symlinks (a Codex
/// home's `sessions/` may be one), deeper ones are not.
fn list_files(agent: Agent, root: &Path) -> Result<Vec<Found>> {
    fn walk(agent: Agent, dir: &Path, rel_dir: &str, out: &mut Vec<Found>) -> Result<()> {
        let entries =
            std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            let ft = entry.file_type()?;
            let is_dir =
                ft.is_dir() || (rel_dir.is_empty() && ft.is_symlink() && entry.path().is_dir());
            if is_dir {
                if layout::may_hold_sessions(agent, &rel) {
                    walk(agent, &entry.path(), &rel, out)?;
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
    let mut out = Vec::new();
    walk(agent, root, "", &mut out)?;
    Ok(out)
}

/// Every regular file below `root` matching `glob_set`, pruning directories
/// that cannot contain any matching path (`GlobSet::may_enter_dir`).
/// Directories directly below `root` are followed through symlinks; deeper
/// symlinks are never followed.
fn list_files_glob(root: &Path, glob_set: &GlobSet) -> Result<Vec<Found>> {
    fn walk(dir: &Path, rel_dir: &str, glob_set: &GlobSet, out: &mut Vec<Found>) -> Result<()> {
        let entries =
            std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            let ft = entry.file_type()?;
            let is_dir =
                ft.is_dir() || (rel_dir.is_empty() && ft.is_symlink() && entry.path().is_dir());
            if is_dir {
                if glob_set.may_enter_dir(&rel) {
                    walk(&entry.path(), &rel, glob_set, out)?;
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
    let mut out = Vec::new();
    walk(root, "", glob_set, &mut out)?;
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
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

/// The sessions below `root` that the `--project` and `--glob` filters keep,
/// each with the newest mtime of its files. Subagent transcripts without their
/// session's main transcript are skipped with a warning per directory.
fn discover(
    agent: Agent,
    root: &Path,
    projects: &[String],
    glob_set: &GlobSet,
) -> Result<Vec<Candidate>> {
    let wanted = |project: &str| projects.is_empty() || projects.iter().any(|p| p == project);
    let sessions: Vec<SessionFiles<Found>> = if agent == Agent::Kai && !glob_set.is_empty() {
        list_files_glob(root, glob_set)?
            .into_iter()
            .map(|transcript| {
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
                SessionFiles::Kai(files)
            })
            .collect()
    } else {
        let grouping = layout::group(agent, list_files(agent, root)?, |f| f.rel.as_str());
        warn_orphans(root, &grouping.unassigned, wanted);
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
    let mut candidates = Vec::new();
    for files in sessions {
        // Codex/Antigravity/Kai may refine project from content: filter ClaudeCode early
        if let SessionFiles::ClaudeCode(c) = &files {
            if !wanted(&c.project) {
                continue;
            }
        }
        let mut mtime_ms = i64::MIN;
        for f in files.files() {
            mtime_ms = mtime_ms.max(mtime_of(&std::fs::metadata(&f.abs)?));
        }
        candidates.push(Candidate { files, mtime_ms });
    }
    Ok(candidates)
}

fn warn_orphans(root: &Path, unassigned: &[Unassigned<Found>], wanted: impl Fn(&str) -> bool) {
    // `<project>/<session>/subagents/…`
    let dirs: BTreeSet<(&str, &str)> = unassigned
        .iter()
        .filter(|u| u.reason == Reason::NoMainTranscript)
        .filter(|u| u.file.rel.split('/').nth(2) == Some("subagents"))
        .filter_map(|u| {
            let mut parts = u.file.rel.split('/');
            Some((parts.next()?, parts.next()?))
        })
        .filter(|(project, _)| wanted(project))
        .collect();
    for (project, session_id) in dirs {
        let dir = root.join(project).join(session_id).join("subagents");
        eprintln!(
            "warning: orphan subagent dir {} (no {session_id}.jsonl), skipping",
            dir.display()
        );
    }
}

pub fn run(opts: ScanOpts) -> Result<()> {
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    let since_cutoff = opts
        .since
        .as_deref()
        .map(|s| util::parse_since(s, now_ms))
        .transpose()?;

    let glob_set = GlobSet::new(&opts.globs)?;

    if !opts.root.is_dir() {
        bail!("root {} is not a directory", opts.root.display());
    }

    if opts.force {
        for sub in std::iter::once(&"facts").chain(tables::CONTENT_TABLES) {
            let p = opts.out.join(sub);
            if p.exists() {
                std::fs::remove_dir_all(&p).with_context(|| format!("removing {}", p.display()))?;
            }
        }
        for f in ["manifest.json", "state.json"] {
            let p = opts.out.join(f);
            if p.exists() {
                std::fs::remove_file(&p)?;
            }
        }
    }

    let prev_manifest = Manifest::load(&opts.out)?;
    if let Some(m) = &prev_manifest {
        if m.config.agent != opts.agent.name() {
            bail!(
                "existing dataset holds {} transcripts, this run reads {}; use another --out",
                m.config.agent,
                opts.agent.name()
            );
        }
        if m.config.include_text != opts.include_text {
            bail!(
                "existing dataset was written with include_text={}, this run asks for {}; \
                 re-run with --force to rebuild",
                m.config.include_text,
                opts.include_text
            );
        }
    }
    let mut state = ScanState::load(&opts.out)?;
    let prev_sources: BTreeMap<String, Source> = prev_manifest
        .as_ref()
        .map(|m| {
            m.sources
                .iter()
                .map(|s| (s.path.clone(), s.clone()))
                .collect()
        })
        .unwrap_or_default();

    // ---- discover ----
    let ag_workspaces = if opts.agent == Agent::Antigravity {
        load_antigravity_workspaces(&opts.root)
    } else {
        BTreeMap::new()
    };
    let mut candidates = discover(opts.agent, &opts.root, &opts.projects, &glob_set)?;
    if let Some(cutoff) = since_cutoff {
        candidates.retain(|c| c.mtime_ms >= cutoff);
    }

    // ---- parse (parallel per session group) ----
    let include_text = opts.include_text;
    let agent = opts.agent;
    let projects = &opts.projects;
    let outcomes: Vec<FileOutcome> = candidates
        .par_iter()
        .map(|c| {
            // every file of the group as on disk (hashed, checkpointed), in
            // source order: main, then each subagent transcript followed by
            // its meta file
            let read = c.files.as_ref().try_map(|f| {
                std::fs::read(&f.abs)
                    .map(|bytes| (f, bytes))
                    .map_err(|e| (f, e))
            });
            let read = match read {
                Ok(read) => read,
                Err((f, e)) => {
                    return FileOutcome::Failed {
                        rel: f.rel.clone(),
                        err: e.to_string(),
                    }
                }
            };
            let files: Vec<(&str, &[u8])> = read
                .files()
                .map(|(f, bytes)| (f.rel.as_str(), bytes.as_slice()))
                .collect();
            let shas: Vec<String> = files.iter().map(|(_, b)| util::sha256_hex(b)).collect();
            let complete = group_settled(
                c.mtime_ms,
                read.files()
                    .map(|(f, bytes)| (f.abs.as_path(), bytes.len())),
            );

            // checkpoint: skip only if the whole group is unchanged & complete
            let unchanged = |rel: &str, sha: &str, bytes: u64| {
                prev_sources
                    .get(rel)
                    .is_some_and(|p| p.sha256 == sha && p.bytes == bytes && p.complete)
            };
            if files
                .iter()
                .zip(&shas)
                .all(|((rel, b), sha)| unchanged(rel, sha, b.len() as u64))
            {
                let sources = files.iter().map(|(rel, _)| prev_sources[*rel].clone());
                return FileOutcome::Skipped(sources.collect());
            }

            let cwd_hint = match &read {
                SessionFiles::Antigravity(a) => {
                    ag_workspaces.get(&a.session_id).map(String::as_str)
                }
                _ => None,
            };
            // derivation decompresses compressed transcripts (`.jsonl.zst`)
            let output = read
                .as_ref()
                .map(|(f, bytes)| TranscriptFile {
                    path: &f.rel,
                    bytes,
                })
                .derive_with_cwd(cwd_hint, include_text);
            if agent != Agent::ClaudeCode
                && !projects.is_empty()
                && !projects.contains(&output.project)
            {
                return FileOutcome::Filtered;
            }
            // rows_emitted counts these five facts tables only; file reads,
            // subagents and diagnostics are derived from the same lines, and
            // the content tables are optional: none is part of the accounting.
            let total_rows = output.cycles.len()
                + output.api_calls.len()
                + output.tool_calls.len()
                + output.file_touches.len()
                + output.session.is_some() as usize;
            let sub_rows: u64 = output.sub_stats.iter().map(|s| s.rows_emitted).sum();
            let sub_skipped: u64 = output.sub_stats.iter().map(|s| s.skipped_lines).sum();
            // meta files emit no rows of their own
            let mut stats: BTreeMap<&str, (u64, u64)> = output
                .sub_stats
                .iter()
                .map(|st| (st.path.as_str(), (st.rows_emitted, st.skipped_lines)))
                .collect();
            stats.insert(
                c.rel(),
                (
                    total_rows as u64 - sub_rows,
                    output.skipped_lines - sub_skipped,
                ),
            );
            let sources: Vec<Source> = files
                .iter()
                .zip(&shas)
                .map(|((rel, bytes), sha)| {
                    let (rows_emitted, skipped_lines) = stats.get(rel).copied().unwrap_or_default();
                    Source {
                        path: rel.to_string(),
                        sha256: sha.clone(),
                        bytes: bytes.len() as u64,
                        rows_emitted,
                        skipped_lines,
                        complete,
                    }
                })
                .collect();
            FileOutcome::Processed {
                sources,
                project: output.project.clone(),
                session_id: output.session_id.clone(),
                output,
            }
        })
        .collect();

    // ---- overlap_sessions: needs every known span (spec §4.4) ----
    // only root sessions count as overlapping: a Codex subagent or review
    // thread is part of its parent's work, as Claude's subagents are
    let mut spans: Vec<(String, i64, i64)> = Vec::new();
    let processed_ids: BTreeSet<&str> = outcomes
        .iter()
        .filter_map(|o| match o {
            FileOutcome::Processed { session_id, .. } => Some(session_id.as_str()),
            _ => None,
        })
        .collect();
    for (sid, s) in &state.sessions {
        if let (false, Some(start), Some(end), None) = (
            processed_ids.contains(sid.as_str()),
            s.start_ms,
            s.end_ms,
            &s.parent_session_id,
        ) {
            spans.push((sid.clone(), start, end));
        }
    }
    for o in &outcomes {
        if let FileOutcome::Processed {
            output, session_id, ..
        } = o
        {
            if let Some(s) = output
                .session
                .as_ref()
                .filter(|s| s.parent_session_id.is_none())
            {
                spans.push((session_id.clone(), s.start_ts, s.end_ts));
            }
        }
    }

    // ---- emit ----
    // Deduplicate source records by path: shared ancestor metadata (such as
    // Kai's burst.json / manifest.json) is referenced by every arm in a burst
    // but must appear once in manifest.sources.
    let mut new_sources_by_path: BTreeMap<String, Source> = BTreeMap::new();
    let mut record_sources = |srcs: Vec<Source>| {
        for src in srcs {
            new_sources_by_path
                .entry(src.path.clone())
                .and_modify(|existing| {
                    existing.rows_emitted = existing.rows_emitted.saturating_add(src.rows_emitted);
                    existing.skipped_lines =
                        existing.skipped_lines.saturating_add(src.skipped_lines);
                    existing.complete = existing.complete && src.complete;
                })
                .or_insert(src);
        }
    };
    let mut n_processed = 0u64;
    let mut n_skipped = 0u64;
    let mut n_failed = 0u64;
    let mut incomplete_now: BTreeSet<String> = prev_manifest
        .as_ref()
        .map(|m| m.incomplete_sessions.iter().cloned().collect())
        .unwrap_or_default();

    for o in outcomes {
        match o {
            FileOutcome::Skipped(srcs) => {
                n_skipped += 1;
                record_sources(srcs);
            }
            FileOutcome::Filtered => {}
            FileOutcome::Failed { rel, err } => {
                n_failed += 1;
                eprintln!("warning: failed to read {rel}: {err}");
            }
            FileOutcome::Processed {
                sources,
                mut output,
                project,
                session_id,
            } => {
                n_processed += 1;
                let complete = sources[0].complete;
                if complete {
                    incomplete_now.remove(&session_id);
                } else {
                    incomplete_now.insert(session_id.clone());
                }
                let mut emitted: Vec<String> = Vec::new();
                // a file without any timestamped entry has no session row, but
                // its diagnostics are still written, under date=unknown
                let date = match &mut output.session {
                    Some(sess) => {
                        sess.is_complete = complete;
                        sess.overlap_sessions = spans
                            .iter()
                            .filter(|(sid, s, e)| {
                                sid != &session_id && *s < sess.end_ts && sess.start_ts < *e
                            })
                            .count() as i32;
                        util::local_date(sess.start_ts)
                    }
                    None => "unknown".to_string(),
                };
                let part = |table: &str| {
                    format!("facts/{table}/project={project}/date={date}/{session_id}.parquet")
                };
                let batches = tables::session_batches(&output)?;
                let content =
                    batches
                        .content()
                        .into_iter()
                        .filter(|_| include_text)
                        .map(|(t, b)| {
                            let rel =
                                format!("{t}/project={project}/date={date}/{session_id}.parquet");
                            (rel, b)
                        });
                let writes = batches
                    .facts()
                    .into_iter()
                    .map(|(t, b)| (part(t), b))
                    .chain(content);
                for (rel, batch) in writes {
                    if batch.num_rows() == 0 {
                        continue;
                    }
                    parquet_io::write_parquet(&opts.out.join(&rel), batch)?;
                    emitted.push(rel);
                }
                // clean up files a previous emit of this session wrote elsewhere
                if let Some(prev) = state.sessions.get(&session_id) {
                    for old in &prev.emitted_files {
                        if !emitted.contains(old) {
                            let _ = std::fs::remove_file(opts.out.join(old));
                        }
                    }
                }
                state.sessions.insert(
                    session_id.clone(),
                    SessionState {
                        project,
                        start_ms: output.session.as_ref().map(|s| s.start_ts),
                        end_ms: output.session.as_ref().map(|s| s.end_ts),
                        parent_session_id: output
                            .session
                            .as_ref()
                            .and_then(|s| s.parent_session_id.clone()),
                        unknown_types: output.unknown_types.clone(),
                        emitted_files: emitted,
                        format_adapter: output.format.adapter.to_string(),
                        format_fit: output.format.fit.to_string(),
                        cli_versions: output.format.cli_versions.clone(),
                        diagnostics: output
                            .diagnostics
                            .iter()
                            .map(|d| SessionDiagnostic {
                                severity: d.severity.to_string(),
                                kind: d.kind.to_string(),
                                detail: d.detail.clone(),
                                count: d.count as u64,
                                first: format!("{}:{}", d.first.source_path, d.first.source_line),
                            })
                            .collect(),
                    },
                );
                record_sources(sources);
            }
        }
    }

    // keep checkpoint entries for previously seen sources outside this run's
    // filter (e.g. --project/--since/--glob narrowed scans must not forget them)
    for (path, src) in &prev_sources {
        new_sources_by_path
            .entry(path.clone())
            .or_insert_with(|| src.clone());
    }
    let new_sources: Vec<Source> = new_sources_by_path.into_values().collect();

    // ---- recount tables from what is actually on disk ----
    let mut table_stats: BTreeMap<String, TableStats> = BTreeMap::new();
    for table in tables::FACT_TABLES {
        let dir = opts.out.join("facts").join(table);
        table_stats.insert(table.to_string(), count_parquet(&dir)?);
    }
    if include_text {
        for table in tables::CONTENT_TABLES {
            table_stats.insert(table.to_string(), count_parquet(&opts.out.join(table))?);
        }
    }

    // ---- manifest ----
    let mut unknown_types: BTreeMap<String, u64> = BTreeMap::new();
    let mut projects: BTreeSet<String> = BTreeSet::new();
    let (mut cov_start, mut cov_end): (Option<i64>, Option<i64>) = (None, None);
    for s in state.sessions.values() {
        for (k, v) in &s.unknown_types {
            *unknown_types.entry(k.clone()).or_default() += v;
        }
        projects.insert(s.project.clone());
        if let (Some(start), Some(end)) = (s.start_ms, s.end_ms) {
            cov_start = Some(cov_start.map_or(start, |c: i64| c.min(start)));
            cov_end = Some(cov_end.map_or(end, |c: i64| c.max(end)));
        }
    }
    let skipped_lines_total: u64 = new_sources.iter().map(|s| s.skipped_lines).sum();
    let (formats, diagnostics) = format_report(opts.agent, &state);

    let manifest = Manifest {
        dataset: "grindstone".into(),
        schema_version: tables::SCHEMA_VERSION.into(),
        generator: Generator {
            name: "grindstone".into(),
            version: tables::GENERATOR_VERSION.into(),
        },
        generated_at: util::ms_to_rfc3339(now_ms),
        local_tz: util::local_tz_name(),
        config: Config {
            agent: opts.agent.name().to_string(),
            idle_threshold_ms: IDLE_THRESHOLD_MS,
            queue_wait_threshold_ms: session::QUEUE_WAIT_THRESHOLD_MS,
            include_text,
            tool_category_map_version: TOOL_CATEGORY_MAP_VERSION.into(),
            denial_patterns_version: DENIAL_PATTERNS_VERSION.into(),
        },
        coverage: Coverage {
            start: cov_start.map(util::ms_to_rfc3339),
            end: cov_end.map(util::ms_to_rfc3339),
            projects: projects.into_iter().collect(),
        },
        sources: new_sources,
        tables: table_stats,
        unknown_types,
        incomplete_sessions: incomplete_now.into_iter().collect(),
        formats,
        diagnostics,
    };
    manifest.save(&opts.out)?;
    state.save(&opts.out)?;

    // ---- summary ----
    let t = |name: &str| manifest.tables.get(name).copied().unwrap_or_default();
    println!(
        "grindstone scan v{} → {}",
        tables::GENERATOR_VERSION,
        opts.out.display()
    );
    println!(
        "  files:     {} candidate(s) — {} processed, {} unchanged (skipped), {} failed",
        n_processed + n_skipped + n_failed,
        n_processed,
        n_skipped,
        n_failed
    );
    println!(
        "  sessions:  {} ({} incomplete/live)",
        t("sessions").rows,
        manifest.incomplete_sessions.len()
    );
    println!(
        "  cycles:    {}   api_calls: {}   tool_calls: {}   file_touches: {}   file_reads: {}",
        t("cycles").rows,
        t("api_calls").rows,
        t("tool_calls").rows,
        t("file_touches").rows,
        t("file_reads").rows
    );
    if include_text {
        println!(
            "  texts:     {}   tool_inputs: {}",
            t("texts").rows,
            t("tool_inputs").rows
        );
    }
    println!("  skipped lines: {}", skipped_lines_total);
    if manifest.unknown_types.is_empty() {
        println!("  unknown types: none");
    } else {
        let s: Vec<String> = manifest
            .unknown_types
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        println!("  unknown types: {}", s.join(", "));
    }
    let findings = manifest.format_findings(12);
    let (warnings, infos) =
        manifest
            .diagnostics
            .iter()
            .fold((0, 0), |(w, i), d| match d.severity.as_str() {
                "warning" => (w + 1, i),
                _ => (w, i + 1),
            });
    println!(
        "  formats:   {}; {warnings} warning and {infos} info diagnostic kind(s) (manifest.json: diagnostics)",
        manifest.format_line()
    );
    for (severity, line) in findings {
        let prefix = match severity {
            Severity::Warning => "warning",
            Severity::Info => "note",
        };
        eprintln!("{prefix}: {line}");
    }
    Ok(())
}

/// The manifest's format report from every session's state: the adapters,
/// the CLI versions sessions name, and their diagnostics summed up.
fn format_report(agent: Agent, state: &ScanState) -> (Formats, Vec<DiagnosticSummary>) {
    let mut formats = Formats {
        adapters: agent
            .formats()
            .into_iter()
            .map(|f| AdapterInfo {
                id: f.id.to_string(),
                verified_min: f.verified_min.to_string(),
                verified_max: f.verified_max.to_string(),
            })
            .collect(),
        ..Formats::default()
    };
    let mut summary: BTreeMap<(String, String, String), DiagnosticSummary> = BTreeMap::new();
    for s in state.sessions.values() {
        let drift = s
            .diagnostics
            .iter()
            .any(|d| diagnostics::DRIFT.contains(&d.kind.as_str()));
        if s.cli_versions.is_empty() {
            formats.sessions_without_version += 1;
        }
        *formats
            .sessions_by_fit
            .entry(s.format_fit.clone())
            .or_default() += 1;
        for v in &s.cli_versions {
            let stats = formats.cli_versions.entry(v.clone()).or_insert_with(|| {
                let spec = agent.format_for(v);
                CliVersionStats {
                    adapter: spec.id.to_string(),
                    fit: spec.fit(v).as_str().to_string(),
                    ..CliVersionStats::default()
                }
            });
            stats.sessions += 1;
            stats.sessions_with_drift += drift as u64;
        }
        for d in &s.diagnostics {
            let key = (d.severity.clone(), d.kind.clone(), d.detail.clone());
            let e = summary.entry(key).or_insert_with(|| DiagnosticSummary {
                severity: d.severity.clone(),
                kind: d.kind.clone(),
                detail: d.detail.clone(),
                sessions: 0,
                count: 0,
                first: d.first.clone(),
            });
            e.sessions += 1;
            e.count += d.count;
        }
    }
    let mut diagnostics: Vec<DiagnosticSummary> = summary.into_values().collect();
    diagnostics.sort_by(|a, b| {
        (b.severity == "warning")
            .cmp(&(a.severity == "warning"))
            .then(b.count.cmp(&a.count))
            .then_with(|| (&a.kind, &a.detail).cmp(&(&b.kind, &b.detail)))
    });
    (formats, diagnostics)
}

fn mtime_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn count_parquet(dir: &Path) -> Result<TableStats> {
    let mut files = Vec::new();
    collect_parquet(dir, &mut files)?;
    let rows: i64 = files
        .par_iter()
        .map(|f| parquet_io::parquet_footer_info(f).map(|(r, _)| r))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .sum();
    Ok(TableStats {
        rows,
        files: files.len() as u64,
    })
}

pub fn collect_parquet(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        if e.file_type()?.is_dir() {
            collect_parquet(&p, out)?;
        } else if p.extension().and_then(|x| x.to_str()) == Some("parquet") {
            out.push(p);
        }
    }
    Ok(())
}

/// Optional read-only lookup of workspace paths from Antigravity's
/// `conversation_summaries.db` (`workspace_uris` JSON array of `file://` URIs).
/// Missing or unreadable databases are non-fatal; subagents also carry
/// `workspaceUris` in their parent-written `subagents/<child>.json`.
fn load_antigravity_workspaces(root: &Path) -> BTreeMap<String, String> {
    let db_path = root.join("conversation_summaries.db");
    if !db_path.is_file() {
        return BTreeMap::new();
    }
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match rusqlite::Connection::open_with_flags(&db_path, flags) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("warning: could not open {}: {e}", db_path.display());
            return BTreeMap::new();
        }
    };
    let _ = conn.busy_timeout(Duration::from_millis(2000));
    let mut stmt = match conn.prepare(
        "SELECT conversation_id, workspace_uris FROM conversation_summaries WHERE workspace_uris != ''",
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("warning: could not query {}: {e}", db_path.display());
            return BTreeMap::new();
        }
    };
    let mut out = BTreeMap::new();
    let rows = match stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("warning: could not read {}: {e}", db_path.display());
            return BTreeMap::new();
        }
    };
    for row in rows.flatten() {
        let (cid, uris_json) = row;
        if let Ok(uris) = serde_json::from_str::<Vec<String>>(&uris_json) {
            if let Some(first) = uris.into_iter().find(|u| !u.is_empty()) {
                out.insert(cid, grindstone::util::file_uri_path(&first));
            }
        }
    }
    out
}
