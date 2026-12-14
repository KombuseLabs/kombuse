//! A [`Dataset`] from sessions grindstone derived in memory
//! ([`grindstone::SessionOutput`]), so that a consumer computes reports and
//! session tables without writing or reading Parquet, and without DuckDB,
//! e.g. for the transcripts of one trial.
//!
//! The rows are the same a grindstone dataset holds, read the way
//! `crate::read` reads them (when the `duckdb` feature is enabled): a session
//! without a session row (no
//! timestamps) is left out with its items, rows are ordered as the loader
//! orders them, and every column of grindstone's contract counts as present.
//!
//! With the feature `fs` (on by default), `from_roots` reads transcript
//! roots on disk through grindstone's `fs` directly into a dataset, a
//! session at a time.

use std::collections::BTreeSet;

use grindstone::session::IDLE_THRESHOLD_MS;
use grindstone::tables::{Table, SCHEMA_VERSION};
use grindstone::SessionOutput;

use crate::analyze::iso_utc;
use crate::model::*;

/// The sessions as a dataset. Its manifest names grindstone's schema
/// version and idle threshold, UTC as the local time zone, and the span of
/// the sessions as coverage.
pub fn dataset(outputs: &[SessionOutput]) -> Dataset {
    let mut ds = Dataset::default();
    for out in outputs {
        push(&mut ds, out);
    }
    finish(ds)
}

/// Adds one session's rows; a session without a session row is left out.
fn push(ds: &mut Dataset, out: &SessionOutput) {
    let Some(s) = &out.session else {
        return;
    };
    let agent = s.agent;
    let sid = s.session_id.as_str();
    ds.sessions.push(Session {
        session_id: s.session_id.clone(),
        project: s.project.clone(),
        agent: agent.to_string(),
        parent_session_id: s.parent_session_id.clone(),
        cwd: s.cwd.clone(),
        git_branch: s.git_branch.clone(),
        entrypoint: s.entrypoint.clone(),
        cli_version: s.cli_version.clone(),
        start_ts: s.start_ts,
        end_ts: s.end_ts,
        is_complete: s.is_complete,
        models: s.models.clone(),
        n_cycles: s.n_cycles.into(),
        n_api_calls: s.n_api_calls.into(),
        n_tool_calls: s.n_tool_calls.into(),
        n_tool_errors: s.n_tool_errors.into(),
        n_denials: s.n_denials.into(),
        n_retries: s.n_retries.into(),
        n_sidechains: s.n_sidechains.into(),
        n_interrupted_cycles: s.n_interrupted_cycles.into(),
        tokens_input: s.tokens_input,
        tokens_output: s.tokens_output,
        tokens_cache_read: s.tokens_cache_read,
        tokens_cache_write: s.tokens_cache_write,
        tokens_thinking: s.tokens_thinking,
        files_touched: s.files_touched.into(),
        wall_ms: s.wall_ms,
        sum_agent_active_ms: s.sum_agent_active_ms,
        overlap_sessions: s.overlap_sessions.into(),
        declared_cost_usd: s.declared.declared_cost_usd,
        declared_cost_has_unknown_model: s.declared.declared_cost_has_unknown_model,
        declared_cost_final: s.declared.declared_cost_final,
        declared_api_ms: s.declared.declared_api_ms,
        declared_tool_ms: s.declared.declared_tool_ms,
        declared_duration_ms: s.declared.declared_duration_ms,
    });
    let unit = |path: &str| unit_of(agent, sid, Some(path));
    ds.cycles.extend(out.cycles.iter().map(|c| Cycle {
        cycle_id: c.cycle_id.clone(),
        session_id: c.session_id.clone(),
        prompt_ts: c.prompt_ts,
        prompt_kind: c.prompt_kind.to_string(),
        prompt_chars: c.prompt_chars,
        first_response_ms: c.first_response_ms,
        agent_active_ms: c.agent_active_ms,
        human_dwell_ms: c.human_dwell_ms,
        n_api_calls: c.n_api_calls.into(),
        n_tool_calls: c.n_tool_calls.into(),
        n_tool_errors: c.n_tool_errors.into(),
        n_denials: c.n_denials.into(),
        n_retries: c.n_retries.into(),
        n_sidechains: c.n_sidechains.into(),
        sidechain_tool_calls: c.sidechain_tool_calls.into(),
        interrupted: c.interrupted,
        tokens_input: c.tokens_input,
        tokens_output: c.tokens_output,
        tokens_cache_read: c.tokens_cache_read,
        tokens_cache_write: c.tokens_cache_write,
        tokens_thinking: c.tokens_thinking,
        files_touched: c.files_touched.into(),
        files_retouched: c.files_retouched.into(),
        ended_by: c.ended_by.to_string(),
    }));
    ds.api_calls.extend(out.api_calls.iter().map(|a| ApiCall {
        session_id: a.session_id.clone(),
        unit: unit(&a.source.source_path),
        ts: a.ts,
        model: a.model.clone(),
        effort: a.effort.clone(),
        stop_reason: a.stop_reason.clone(),
        input_tokens: a.input_tokens,
        output_tokens: a.output_tokens,
        cache_read_tokens: a.cache_read_tokens,
        cache_write_tokens: a.cache_write_tokens,
        cache_write_1h_tokens: a.cache_write_1h_tokens,
        cache_write_5m_tokens: a.cache_write_5m_tokens,
        thinking_tokens: a.thinking_tokens,
        n_tool_uses: a.n_tool_uses.into(),
    }));
    let cmd_by_call: std::collections::HashMap<(&str, &str), &str> = out
        .tool_inputs
        .iter()
        .filter(|ti| !ti.nested)
        .filter_map(|ti| {
            ti.command
                .as_deref()
                .map(|cmd| ((ti.session_id.as_str(), ti.tool_call_id.as_str()), cmd))
        })
        .collect();
    ds.tool_calls.extend(out.tool_calls.iter().map(|t| {
        ToolCall {
            tool_call_id: t.tool_call_id.clone(),
            session_id: t.session_id.clone(),
            unit: unit(&t.source.source_path),
            ts: t.ts,
            tool_name: t.tool_name.clone(),
            tool_category: t.tool_category.to_string(),
            command: cmd_by_call
                .get(&(t.session_id.as_str(), t.tool_call_id.as_str()))
                .map(|s| (*s).to_string()),
            is_sidechain: t.is_sidechain,
            duration_ms: t.duration_ms,
            input_bytes: t.input_bytes,
            result_bytes: t.result_bytes,
            is_error: t.is_error,
            is_denied: t.is_denied,
            is_interrupted: t.is_interrupted,
            is_retry: t.retry_of.is_some(),
            exit_code: t.exit_code.map(i64::from),
            input_sha256: t.input_sha256.clone(),
            result_sha256: t.result_sha256.clone(),
            result_source: t.result_source.map(String::from),
        }
    }));
    ds.file_touches
        .extend(out.file_touches.iter().map(|f| FileTouch {
            session_id: f.session_id.clone(),
            unit: unit(&f.source.source_path),
            ts: f.ts,
            path_sha256: f.path_sha256.clone(),
            path: f.path.clone(),
            ext: f.ext.clone(),
            op: f.op.to_string(),
        }));
    ds.file_reads
        .extend(out.file_reads.iter().map(|r| FileRead {
            session_id: r.session_id.clone(),
            unit: unit(&r.source.source_path),
            ts: r.ts,
            reader: r.reader.to_string(),
            path_sha256: r.path_sha256.clone(),
            path: r.path.clone(),
            ext: r.ext.clone(),
            kind: r.kind.clone(),
            line_start: r.line_start,
            line_end: r.line_end,
            file_lines: r.file_lines,
            lines_from: r.lines_from.map(String::from),
            whole_file: r.whole_file,
        }));
    ds.subagents.extend(out.subagents.iter().map(|a| {
        Subagent {
            session_id: a.session_id.clone(),
            unit: unit_of("claude-code", &a.session_id, Some(&a.source_path))
                .unwrap_or_else(|| format!("agent-{}", a.agent_id)),
            agent_type: a.agent_type.clone(),
            workflow: a.workflow.clone(),
            start_ts: a.start_ts,
            end_ts: a.end_ts,
        }
    }));
}

/// Orders the rows as the loader does and writes the manifest and columns.
fn finish(mut ds: Dataset) -> Dataset {
    ds.sessions.sort_by(|a, b| {
        a.start_ts
            .cmp(&b.start_ts)
            .then(a.session_id.cmp(&b.session_id))
    });
    ds.cycles.sort_by(|a, b| {
        a.prompt_ts
            .cmp(&b.prompt_ts)
            .then(a.cycle_id.cmp(&b.cycle_id))
    });
    ds.api_calls.sort_by_key(|r| r.ts);
    ds.tool_calls.sort_by_key(|r| r.ts);
    ds.file_touches.sort_by_key(|r| r.ts);
    ds.file_reads.sort_by_key(|r| r.ts);
    ds.subagents
        .sort_by(|a, b| (a.start_ts, &a.unit).cmp(&(b.start_ts, &b.unit)));

    for t in Table::ALL {
        let cols = t
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        ds.columns.insert(t.name().to_string(), cols);
    }
    let m = &mut ds.manifest;
    m.dataset = "grindstone".into();
    m.schema_version = SCHEMA_VERSION.into();
    m.generator.name = "grindstone (in memory)".into();
    m.local_tz = "UTC".into();
    m.config.idle_threshold_ms = IDLE_THRESHOLD_MS;
    m.coverage.start = ds.sessions.iter().map(|s| s.start_ts).min().map(iso_utc);
    m.coverage.end = ds.sessions.iter().map(|s| s.end_ts).max().map(iso_utc);
    let projects: BTreeSet<&str> = ds.sessions.iter().map(|s| s.project.as_str()).collect();
    m.coverage.projects = projects.into_iter().map(String::from).collect();
    for (name, rows) in [
        ("sessions", ds.sessions.len()),
        ("cycles", ds.cycles.len()),
        ("api_calls", ds.api_calls.len()),
        ("tool_calls", ds.tool_calls.len()),
        ("file_touches", ds.file_touches.len()),
        ("file_reads", ds.file_reads.len()),
        ("subagents", ds.subagents.len()),
    ] {
        m.tables.insert(
            name.into(),
            TableStats {
                rows: rows as i64,
                files: 0,
            },
        );
    }
    m.incomplete_sessions = ds
        .sessions
        .iter()
        .filter(|s| !s.is_complete)
        .map(|s| s.session_id.clone())
        .collect();
    ds
}

/// A transcript root on disk: a Claude Code projects root
/// (`~/.claude/projects`, or a trial's `agent/sessions/projects`) or a Codex
/// home (`~/.codex`).
#[cfg(feature = "fs")]
#[derive(Debug, Clone)]
pub struct Root {
    pub path: std::path::PathBuf,
    pub agent: grindstone::Agent,
}

/// The sessions below these roots, read and derived with grindstone's `fs`
/// (the files `grindstone scan` would read, each row's `source_path`
/// relative to its root), one session at a time: only the rows stay in
/// memory, no transcript text. A file that cannot be read becomes a warning
/// and its session is left out; only an unreadable root is an error.
#[cfg(feature = "fs")]
pub fn from_roots(roots: &[Root]) -> std::io::Result<Dataset> {
    Ok(read_roots(roots)?.0)
}

/// A file below a root that could not be read; its session is left out.
#[cfg(feature = "fs")]
#[derive(Debug, Clone, serde::Serialize)]
pub struct Problem {
    /// Relative to its root.
    pub path: String,
    pub error: String,
}

/// [`from_roots`], with each root's unreadable files apart (in the order of
/// the roots) as well as in the dataset's warnings.
#[cfg(feature = "fs")]
pub fn read_roots(roots: &[Root]) -> std::io::Result<(Dataset, Vec<Vec<Problem>>)> {
    use grindstone::fs::{for_each_session, DirOptions};
    let mut ds = Dataset::default();
    let mut warnings = Vec::new();
    let mut problems = Vec::new();
    for r in roots {
        let report = for_each_session(&r.path, r.agent, &DirOptions::default(), |s| {
            push(&mut ds, &s.output)
        })?;
        for p in &report.problems {
            warnings.push(format!(
                "{}: {}: {}; its session is left out",
                r.path.display(),
                p.path,
                p.error
            ));
        }
        problems.push(
            report
                .problems
                .iter()
                .map(|p| Problem {
                    path: p.path.clone(),
                    error: p.error.clone(),
                })
                .collect(),
        );
    }
    let mut ds = finish(ds);
    ds.warnings = warnings;
    Ok((ds, problems))
}
