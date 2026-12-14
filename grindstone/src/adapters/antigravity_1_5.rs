//! Antigravity transcripts from Antigravity 1.5 on (`antigravity/1.5`):
//! `~/.gemini/antigravity/brain/<session>/.system_generated/logs/transcript_full.jsonl`,
//! into the same rows as Claude Code and Codex sessions. [`FORMAT`] lists what
//! this parser reads and what it has seen on real transcripts of the verified
//! CLI version. Format notes, from Antigravity 1.5.16 (2026-11):
//!
//! - Every line is `{step_index, source, type, status, created_at, ...}` with
//!   `created_at` in RFC 3339 (UTC, whole seconds).
//! - Each conversation lives under `brain/<uuid>/` and is one session, keyed
//!   by its directory UUID. Subagents are separate conversations; the parent's
//!   `brain/<parent>/.system_generated/subagents/<child>.json` links child to
//!   parent (`parent_session_id`) and carries `workspaceUris`, `spawnStepIndex`,
//!   `state`, and `subagentDescriptor {typeName, role}`.
//! - `transcript_full.jsonl` does not carry a `cwd` field; `cwd` comes from an
//!   explicit caller hint (for example the CLI reading `workspace_uris` from
//!   `conversation_summaries.db`), else the first `workspaceUris` entry of the
//!   session's subagent descriptor, decoded via [`file_uri_path`]. `project`
//!   is `project_slug(cwd)` (spelled as Claude Code does), else `"unknown"`.
//! - `USER_INPUT` opens a cycle in root sessions (`prompt_kind = "chat"`, or
//!   `"slash_command"` when the trimmed `<USER_REQUEST>` body starts with `/`).
//!   `USER_INPUT.content` wraps the prompt in `<USER_REQUEST>...</USER_REQUEST>`
//!   followed by `<ADDITIONAL_METADATA>` and optional `<USER_SETTINGS_CHANGE>`;
//!   `prompt_chars` and `prompt_sha256` measure the `<USER_REQUEST>` body (else
//!   the full content).
//! - Subagent sessions have no `USER_INPUT`: their initial `SYSTEM_MESSAGE`
//!   (and any subsequent `[Message]` `SYSTEM_MESSAGE` from another agent) opens
//!   a cycle with `prompt_kind = "agent"`. Mid-turn reminders and background
//!   task notifications stay inside the enclosing cycle.
//! - One `PLANNER_RESPONSE` is one API call (`api_calls`), with `model`,
//!   `input_tokens` (uncached input tokens), `cache_read_tokens`, and
//!   `output_tokens`. `CHECKPOINT` entries are context-compaction API calls
//!   carrying `input_tokens`, `cache_read_tokens`, and `output_tokens` (no
//!   `model` field; attributed to the session's last seen model or `"unknown"`).
//! - A `PLANNER_RESPONSE` with `status == "ERROR"` still spent tokens and is
//!   counted as an `api_calls` row (`stop_reason = "error"`), while its
//!   `tool_calls` were discarded and are not counted as executed tool calls.
//! - Executed tool calls in a `PLANNER_RESPONSE` at `step_index = P` pair with
//!   `GENERIC` steps at `step_index = P + 1 ..= P + K`. Planner windows can
//!   interleave across prompts. Reused indices select the newest eligible
//!   planner creation time, breaking ties by source order. Results following a
//!   planner take precedence over results written before it; positional fallback
//!   is limited to missing indices in the same planner window. Status revisions
//!   with the same result index and creation time update one call; only the last
//!   result contributes facts, with its original byte provenance. Unmatched
//!   results remain diagnostics. Planner/API records are not deduplicated.
//!   `GENERIC.content`
//!   opens with `Created At:` and `Completed At:` timestamps (`duration_ms`).
//!   Long tool outputs are truncated to a preview naming
//!   `.../.system_generated/steps/<step>/output.txt`; when that file is among
//!   `step_outputs`, its bytes are hashed (`result_source = "file"`) and
//!   emitted as `persisted_output` under `include_text`.
//! - `run_command` reports `Command exited with code N.` (`exit_code`); a
//!   non-zero exit code marks the call `is_error = true` (even though
//!   `GENERIC.status` stays `"DONE"`). Background commands carry
//!   `status == "RUNNING"` and `"Tool is running as a background task"`.
//! - `write_file` and `edit_file` calls that succeed produce `file_touches`
//!   (`op`: `"add"` / `"update"`). `read_file` calls that succeed produce
//!   `file_reads` (`Showing lines A-B of C`, `Partial read (lines A-B of C)`,
//!   empty file, media, or input range), and `run_command` calls that exit 0
//!   are scanned for shell file reads via `crate::reads::ReadAt::command`.
//! - Antigravity transcripts do not declare a CLI version in JSONL; `cli_version`
//!   is `None` unless a future version adds one, and `FormatCheck` reports
//!   `version_missing` honestly.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;

use crate::adapters::AntigravityInput;
use crate::diagnostics::{
    Severity, MALFORMED_LINE, MALFORMED_META, MISSING_TIMESTAMP, ORPHAN_TOOL_RESULT,
};
use crate::format::{object_keys, EntryClass, FormatCheck, FormatSpec, ObjectShape, Variants};
use crate::model;
use crate::reads::{Lines, ReadAt};
use crate::session::{
    error_class, finish, lines, make_touch, normalized_target, provenance, tool_category,
    trim_ascii, whole_file, ApiCallRow, At, CycleAcc, DeclaredCost, Envelope, Provenance,
    SessionOutput, ToolCallRow, TranscriptFile, AGENT_ANTIGRAVITY, DENIAL_PATTERNS,
};
use crate::util::{canonical_json, file_uri_path, parse_ts_ms, sha256_hex};

use super::codex_0_158::project_slug;

#[derive(Deserialize)]
struct StepRec {
    step_index: Option<i64>,
    source: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    status: Option<String>,
    created_at: Option<String>,
    model: Option<String>,
    input_tokens: Option<Value>,
    cache_read_tokens: Option<Value>,
    output_tokens: Option<Value>,
    thinking: Option<String>,
    content: Option<String>,
    error: Option<String>,
    tool_calls: Option<Vec<Value>>,
    media: Option<Vec<Value>>,
}

struct PendingCall {
    /// Cycle that owns this call, even when its result arrives in a later cycle.
    cycle_idx: Option<usize>,
    /// index into `out.tool_calls`
    row_idx: usize,
    tool_call_id: String,
    tool_name: String,
    args: Option<Value>,
    target: String,
    source: Provenance,
    entry_idx: usize,
}

/// Result records are asynchronous: planner windows interleave, step indices
/// are reused, and a result can even precede its planner in physical file order.
/// Resolve them before deriving rows, without reordering prompts or API calls.
/// A result's (step, creation time) identifies its status revisions; only the
/// last revision contributes result facts. Distinct planner records remain
/// distinct API calls, even when they share a step index.
struct ResultPlan {
    calls: HashMap<i64, (i64, usize)>,
    superseded: HashSet<i64>,
    order: Vec<usize>,
}

impl ResultPlan {
    fn new(lines: &[crate::session::Line<'_>]) -> Self {
        struct Call {
            key: (i64, usize),
            ts: i64,
            result: Option<i64>,
        }
        let mut calls: Vec<Call> = Vec::new();
        let mut by_step: HashMap<Option<i64>, Vec<usize>> = HashMap::new();
        let mut results = Vec::new();
        let mut window = None;
        for line in lines {
            let Ok(rec) = serde_json::from_slice::<StepRec>(trim_ascii(line.bytes)) else {
                continue;
            };
            let Some(ts) = rec.created_at.as_deref().and_then(parse_ts_ms) else {
                continue;
            };
            match rec.kind.as_deref() {
                Some("USER_INPUT" | "SYSTEM_MESSAGE") => window = None,
                Some("PLANNER_RESPONSE") => {
                    window = Some(line.no);
                    if rec.status.as_deref() == Some("ERROR") || rec.error.is_some() {
                        continue;
                    }
                    for offset in 0..rec.tool_calls.as_ref().map_or(0, Vec::len) {
                        let step = rec
                            .step_index
                            .and_then(|s| s.checked_add(1)?.checked_add(offset as i64));
                        by_step.entry(step).or_default().push(calls.len());
                        calls.push(Call {
                            key: (line.no, offset),
                            ts,
                            result: None,
                        });
                    }
                }
                Some("GENERIC") => results.push((line.no, rec.step_index, ts, window)),
                _ => {}
            }
        }
        let mut bound: HashMap<(i64, i64), usize> = HashMap::new();
        let mut superseded = HashSet::new();
        // Give results following their planner first claim on its calls. Only
        // then consider results written before a planner, so an early unrelated
        // result cannot steal a call that already has its own later result.
        for allow_future in [false, true] {
            let mut unresolved = Vec::new();
            for (line, step, ts, window) in results {
                let eligible = |idx: usize| {
                    let call = &calls[idx];
                    call.result.is_none() && call.ts <= ts && ((call.key.0 > line) == allow_future)
                };
                // Prefer the newest preceding planner time, then physical order.
                // Do not consume an unrelated indexed call just because it is next
                // in a queue. FIFO is only for genuinely missing step indices in
                // the current planner window.
                let candidate = by_step.get(&step).and_then(|ids| {
                    ids.iter()
                        .copied()
                        .filter(|&i| eligible(i))
                        .filter(|&i| step.is_some() || Some(calls[i].key.0) == window)
                        .max_by_key(|&i| {
                            (
                                calls[i].ts,
                                calls[i].key.0,
                                std::cmp::Reverse(calls[i].key.1),
                            )
                        })
                });
                let candidate = candidate.or_else(|| {
                    calls
                        .iter()
                        .enumerate()
                        .filter(|&(i, call)| eligible(i) && Some(call.key.0) == window)
                        .filter(|&(i, _)| {
                            step.is_none() || by_step.get(&None).is_some_and(|ids| ids.contains(&i))
                        })
                        .min_by_key(|(_, call)| call.key.1)
                        .map(|(i, _)| i)
                });
                let previous = step.and_then(|s| bound.get(&(s, ts)).copied());
                let chosen = match (previous, candidate) {
                    (Some(old), Some(new))
                        if (calls[new].ts, calls[new].key.0)
                            > (calls[old].ts, calls[old].key.0) =>
                    {
                        Some(new)
                    }
                    (Some(old), _) => Some(old),
                    (None, new) => new,
                };
                if let Some(idx) = chosen {
                    match calls[idx].result {
                        Some(old_line) if old_line > line => {
                            superseded.insert(line);
                        }
                        previous => {
                            calls[idx].result = Some(line);
                            if let Some(old_line) = previous {
                                superseded.insert(old_line);
                            }
                        }
                    }
                    if let Some(step) = step {
                        bound.insert((step, ts), idx);
                    }
                } else {
                    unresolved.push((line, step, ts, window));
                }
            }
            results = unresolved;
        }
        let mut selected = HashMap::new();
        let mut deferred: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut moved = HashSet::new();
        for call in calls {
            if let Some(result_line) = call.result {
                selected.insert(result_line, call.key);
                if result_line < call.key.0 {
                    deferred
                        .entry(call.key.0 as usize - 1)
                        .or_default()
                        .push(result_line as usize - 1);
                    moved.insert(result_line);
                }
            }
        }
        let mut order = Vec::with_capacity(lines.len());
        for (idx, line) in lines.iter().enumerate() {
            if !moved.contains(&line.no) {
                order.push(idx);
            }
            if let Some(extra) = deferred.get_mut(&idx) {
                extra.sort_unstable();
                order.extend(extra.iter().copied());
            }
        }
        Self {
            calls: selected,
            superseded,
            order,
        }
    }
}

fn count_i64(v: Option<&Value>) -> i64 {
    v.and_then(Value::as_i64).unwrap_or(0)
}

fn str_field<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a str> {
    v?.get(key)?.as_str()
}

fn bool_field(v: Option<&Value>, key: &str) -> bool {
    v.and_then(|o| o.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Extract the `<USER_REQUEST>...</USER_REQUEST>` body from a `USER_INPUT`
/// step's `content`, falling back to the full content when tags are absent.
fn extract_user_request(content: &str) -> &str {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    let Some(start) = content.find(OPEN) else {
        return content;
    };
    let rest = &content[start + OPEN.len()..];
    let Some(end) = rest.find(CLOSE) else {
        return content;
    };
    rest[..end].trim()
}

/// Extract the inner body of the last `<SYSTEM_MESSAGE>...</SYSTEM_MESSAGE>`
/// block (skipping the boilerplate preamble that mentions `<SYSTEM_MESSAGE>`
/// inline).
fn extract_system_message(content: &str) -> &str {
    const OPEN: &str = "\n<SYSTEM_MESSAGE>\n";
    const CLOSE: &str = "\n</SYSTEM_MESSAGE>";
    if let Some(start) = content.find(OPEN) {
        let rest = &content[start + OPEN.len()..];
        if let Some(end) = rest.rfind(CLOSE) {
            return rest[..end].trim();
        }
    }
    content.trim()
}

fn is_agent_message_body(body: &str) -> bool {
    body.starts_with("[Message]")
}

fn is_denial_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    DENIAL_PATTERNS
        .iter()
        .any(|p| lower.contains(&p.to_ascii_lowercase()))
}

/// Parse `Created At: <rfc3339>` and `Completed At: <rfc3339>` header lines
/// from a `GENERIC` tool result's content.
fn parse_generic_times(content: &str) -> (Option<i64>, Option<i64>) {
    let mut created = None;
    let mut completed = None;
    for line in content.lines().take(6) {
        if created.is_none() {
            if let Some(ts) = line.strip_prefix("Created At:") {
                created = parse_ts_ms(ts.trim());
            }
        }
        if completed.is_none() {
            if let Some(ts) = line.strip_prefix("Completed At:") {
                completed = parse_ts_ms(ts.trim());
            }
        }
        if created.is_some() && completed.is_some() {
            break;
        }
    }
    (created, completed)
}

/// Parse `Command exited with code <N>.` from a `run_command` result.
fn parse_exit_code(content: &str) -> Option<i32> {
    for line in content.lines().take(20) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Command exited with code ") {
            let num = rest.strip_suffix('.').unwrap_or(rest);
            if let Ok(code) = num.parse::<i32>() {
                return Some(code);
            }
        }
    }
    None
}

/// Extract the `<step>` index from a truncated tool output notice naming
/// `.../.system_generated/steps/<step>/output.txt`.
fn parse_truncated_step(content: &str) -> Option<i64> {
    if !content.contains("The tool's output was truncated due to being too long.") {
        return None;
    }
    const MARKER: &str = "/.system_generated/steps/";
    let pos = content.find(MARKER)?;
    let rest = &content[pos + MARKER.len()..];
    let (step_str, tail) = rest.split_once('/')?;
    if !tail.starts_with("output.txt") {
        return None;
    }
    step_str.parse::<i64>().ok()
}

/// Extract `<step>` from a relative path like
/// `brain/<id>/.system_generated/steps/<step>/output.txt`.
fn step_from_output_path(path: &str) -> Option<i64> {
    let mut parts = path.rsplit('/');
    if parts.next()? != "output.txt" {
        return None;
    }
    let step_str = parts.next()?;
    if parts.next()? != "steps" {
        return None;
    }
    step_str.parse::<i64>().ok()
}

/// Parse `Showing lines A-B of C` or `Partial read (lines A-B of C)` from a
/// `read_file` result.
fn parse_read_file_lines(content: &str) -> Option<(Lines, i64)> {
    for line in content.lines().take(12) {
        let trimmed = line.trim();
        let rest = trimmed
            .strip_prefix("Showing lines ")
            .or_else(|| trimmed.strip_prefix("Partial read (lines "));
        let Some(rest) = rest else {
            continue;
        };
        let (range_part, after_of) = rest.split_once(" of ")?;
        let (a_str, b_str) = range_part.split_once('-')?;
        let c_digits: String = after_of
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let (Ok(a), Ok(b), Ok(c)) = (
            a_str.parse::<i64>(),
            b_str.parse::<i64>(),
            c_digits.parse::<i64>(),
        ) else {
            continue;
        };
        if a >= 1 && b >= a && c >= 0 {
            return Some((
                Lines {
                    start: a,
                    end: Some(b),
                },
                c,
            ));
        }
    }
    None
}

fn is_empty_read_result(content: &str) -> bool {
    content.lines().take(12).any(|line| {
        let l = line.trim().to_ascii_lowercase();
        l.contains("file is empty") || l.contains("empty file") || l == "0 lines"
    })
}

/// The JSON text of `tool_calls[idx].args` from a `PLANNER_RESPONSE` line, as
/// written.
fn raw_tool_call_args(line: &[u8], idx: usize) -> Option<&str> {
    let s = std::str::from_utf8(line).ok()?;
    let calls = model::raw_field(s, "tool_calls")?;
    let elems = model::raw_elements(calls)?;
    model::raw_field(elems.get(idx)?, "args")
}

/// Derive one Antigravity session. What it holds beyond [`FORMAT`] goes to `check`.
pub fn derive(input: &AntigravityInput<'_>, check: &mut FormatCheck) -> SessionOutput {
    let AntigravityInput {
        session_id,
        parent_session_id,
        cwd: explicit_cwd,
        transcript,
        subagent_meta,
        step_outputs,
        include_text,
    } = *input;

    let mut out = SessionOutput::default();

    // Parse optional subagent descriptor (`brain/<parent>/.system_generated/subagents/<child>.json`).
    let mut meta_cwd: Option<String> = None;
    let mut entrypoint: Option<String> = None;
    if let Some(meta_file) = subagent_meta {
        let meta_prov = whole_file(meta_file.path, meta_file.bytes);
        match serde_json::from_slice::<Value>(meta_file.bytes) {
            Ok(v) => {
                check.object("subagent_meta", &v, &meta_prov);
                if let Some(desc) = v.get("subagentDescriptor") {
                    check.object("subagent_meta.subagentDescriptor", desc, &meta_prov);
                    entrypoint = desc
                        .get("typeName")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                }
                if let Some(state) = v.get("state").and_then(Value::as_str) {
                    check.variant("subagent_meta.state", Some(state), &meta_prov);
                }
                if let Some(uri) = v
                    .get("workspaceUris")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                {
                    meta_cwd = Some(file_uri_path(uri));
                }
            }
            Err(e) => {
                check.note(MALFORMED_META, error_class(&e), &meta_prov);
            }
        }
    }

    let cwd: Option<String> = explicit_cwd.map(file_uri_path).or(meta_cwd);
    let project = cwd
        .as_deref()
        .map(project_slug)
        .unwrap_or_else(|| "unknown".into());

    // Map `<step>` -> `TranscriptFile` for persisted truncated tool outputs.
    let step_map: HashMap<i64, TranscriptFile<'_>> = step_outputs
        .iter()
        .filter_map(|f| Some((step_from_output_path(f.path)?, *f)))
        .collect();

    let mut cycles: Vec<CycleAcc> = Vec::new();
    let mut pending: HashMap<(i64, usize), PendingCall> = HashMap::new();
    let mut touch_entry_idx: Vec<usize> = Vec::new();
    let mut models: Vec<String> = Vec::new();
    let mut last_model: Option<String> = None;
    let mut start_ts: Option<i64> = None;
    let mut end_ts: Option<i64> = None;
    let mut entry_idx: usize = 0;

    let mut bump_span = |ts: i64| {
        start_ts = Some(start_ts.map_or(ts, |s| s.min(ts)));
        end_ts = Some(end_ts.map_or(ts, |e| e.max(ts)));
    };

    let source_lines: Vec<_> = lines(transcript.bytes).collect();
    let result_plan = ResultPlan::new(&source_lines);
    for &line_idx in &result_plan.order {
        let line = &source_lines[line_idx];
        let trimmed = trim_ascii(line.bytes);
        if trimmed.is_empty() {
            continue;
        }
        let here = provenance(transcript.path, line);
        let rec: StepRec = match serde_json::from_slice(trimmed) {
            Ok(r) => r,
            Err(e) => {
                out.skipped_lines += 1;
                check.note(MALFORMED_LINE, error_class(&e), &here);
                continue;
            }
        };
        let Some(kind) = rec.kind.as_deref() else {
            out.skipped_lines += 1;
            check.note(MALFORMED_LINE, "missing_type", &here);
            continue;
        };
        match check.entry_type(kind, &here) {
            EntryClass::Modeled => {}
            EntryClass::Known | EntryClass::Unknown => continue,
        }

        // Format checks on the line's top-level keys, counts, and tag variants.
        if let Some(keys) = object_keys(trimmed) {
            check.keys(kind, keys.iter().map(|k| k.as_ref()), &here);
        }
        check.variant("source", rec.source.as_deref(), &here);
        check.variant("status", rec.status.as_deref(), &here);
        if matches!(kind, "PLANNER_RESPONSE" | "CHECKPOINT") {
            check.counts(
                kind,
                |k| match k {
                    "input_tokens" => rec.input_tokens.as_ref(),
                    "cache_read_tokens" => rec.cache_read_tokens.as_ref(),
                    "output_tokens" => rec.output_tokens.as_ref(),
                    _ => None,
                },
                &here,
            );
        }
        if let Some(media) = &rec.media {
            for m in media {
                check.object("media", m, &here);
            }
        }

        let Some(ts) = rec.created_at.as_deref().and_then(parse_ts_ms) else {
            check.note(MISSING_TIMESTAMP, kind, &here);
            continue;
        };
        bump_span(ts);
        entry_idx += 1;
        let event_uuid = format!("line-{}", line.no);

        match kind {
            "USER_INPUT" => {
                // Unanswered pending tool calls right before a new USER_INPUT
                // indicate the user interrupted the previous cycle.
                if pending
                    .values()
                    .any(|call| call.cycle_idx == cycles.len().checked_sub(1))
                {
                    if let Some(prev) = cycles.last_mut() {
                        prev.interrupted = true;
                    }
                }
                let raw_content = rec.content.as_deref().unwrap_or("");
                let prompt = extract_user_request(raw_content);
                let prompt_kind = if prompt.trim_start().starts_with('/') {
                    "slash_command"
                } else {
                    "chat"
                };
                let cycle_id = format!("{session_id}:c{}", cycles.len());
                cycles.push(CycleAcc {
                    prompt_id: event_uuid.clone(),
                    cycle_id: cycle_id.clone(),
                    prompt_ts: ts,
                    prompt_kind,
                    prompt_chars: prompt.chars().count() as i64,
                    prompt_sha256: sha256_hex(prompt.as_bytes()),
                    first_response_ts: None,
                    last_ts: ts,
                    interrupted: false,
                    n_sidechains: 0,
                    sidechain_tool_calls: 0,
                    last_error_by_target: HashMap::new(),
                    source: here.clone(),
                });
                if include_text && !prompt.is_empty() {
                    let at = At {
                        session_id,
                        cycle_id: Some(cycle_id),
                        event_uuid,
                        ts,
                        inherited: false,
                        source: &here,
                    };
                    at.text(
                        &mut out.texts,
                        "prompt",
                        Some("user"),
                        None,
                        prompt.to_string(),
                    );
                }
            }
            "SYSTEM_MESSAGE" => {
                let raw_content = rec.content.as_deref().unwrap_or("");
                let body = extract_system_message(raw_content);
                let opens_agent_cycle = (parent_session_id.is_some()
                    && (cycles.is_empty() || is_agent_message_body(body)))
                    || (cycles.is_empty() && is_agent_message_body(body));
                if opens_agent_cycle {
                    let cycle_id = format!("{session_id}:c{}", cycles.len());
                    cycles.push(CycleAcc {
                        prompt_id: event_uuid.clone(),
                        cycle_id,
                        prompt_ts: ts,
                        prompt_kind: "agent",
                        prompt_chars: body.chars().count() as i64,
                        prompt_sha256: sha256_hex(body.as_bytes()),
                        first_response_ts: None,
                        last_ts: ts,
                        interrupted: false,
                        n_sidechains: 0,
                        sidechain_tool_calls: 0,
                        last_error_by_target: HashMap::new(),
                        source: here.clone(),
                    });
                } else if let Some(c) = cycles.last_mut() {
                    c.last_ts = c.last_ts.max(ts);
                }
                if include_text && !raw_content.is_empty() {
                    let at = At {
                        session_id,
                        cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                        event_uuid,
                        ts,
                        inherited: false,
                        source: &here,
                    };
                    at.text(
                        &mut out.texts,
                        "message",
                        Some("system"),
                        None,
                        raw_content.to_string(),
                    );
                }
            }
            "PLANNER_RESPONSE" => {
                let is_err = rec.status.as_deref() == Some("ERROR") || rec.error.is_some();
                let model_name = rec.model.as_deref().unwrap_or("unknown");
                if model_name != "unknown" {
                    if !models.iter().any(|m| m == model_name) {
                        models.push(model_name.to_string());
                    }
                    last_model = Some(model_name.to_string());
                }
                if let Some(c) = cycles.last_mut() {
                    if c.first_response_ts.is_none() {
                        c.first_response_ts = Some(ts);
                    }
                    c.last_ts = c.last_ts.max(ts);
                }
                let cycle_id = cycles.last().map(|c| c.cycle_id.clone());

                let raw_calls = rec.tool_calls.as_deref().unwrap_or(&[]);
                for tc in raw_calls {
                    check.object("PLANNER_RESPONSE.tool_calls", tc, &here);
                }
                // Discarded tool calls on an errored PLANNER_RESPONSE never ran.
                let executed_calls = if is_err { &[][..] } else { raw_calls };
                let has_text = rec.content.as_deref().is_some_and(|s| !s.is_empty());
                let stop_reason = if is_err {
                    "error"
                } else if !executed_calls.is_empty() {
                    "tool_use"
                } else {
                    "end_turn"
                };

                out.api_calls.push(ApiCallRow {
                    request_id: event_uuid.clone(),
                    session_id: session_id.to_string(),
                    cycle_id: cycle_id.clone(),
                    ts,
                    model: model_name.to_string(),
                    effort: None,
                    service_tier: None,
                    speed: None,
                    stop_reason: stop_reason.to_string(),
                    input_tokens: count_i64(rec.input_tokens.as_ref()),
                    output_tokens: count_i64(rec.output_tokens.as_ref()),
                    cache_read_tokens: count_i64(rec.cache_read_tokens.as_ref()),
                    cache_write_tokens: 0,
                    cache_write_1h_tokens: 0,
                    cache_write_5m_tokens: 0,
                    thinking_tokens: 0,
                    n_tool_uses: executed_calls.len() as i32,
                    n_text_blocks: i32::from(has_text),
                    n_entries: 1,
                    source: here.clone(),
                    message_id: None,
                });

                let at = At {
                    session_id,
                    cycle_id: cycle_id.clone(),
                    event_uuid: event_uuid.clone(),
                    ts,
                    inherited: false,
                    source: &here,
                };
                if include_text {
                    if let Some(thinking) = &rec.thinking {
                        at.text(&mut out.texts, "thinking", None, None, thinking.clone());
                    }
                    if let Some(text) = rec.content.as_deref().filter(|s| !s.is_empty()) {
                        at.text(
                            &mut out.texts,
                            "assistant_text",
                            Some("assistant"),
                            None,
                            text.to_string(),
                        );
                    }
                }

                for (i, tc) in executed_calls.iter().enumerate() {
                    let tool_name = tc.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = tc.get("args");
                    let call_id = format!("line-{}-{i}", line.no);
                    let input_json = args
                        .map(|v| serde_json::to_string(v).unwrap_or_default())
                        .unwrap_or_default();
                    let input_bytes = input_json.len() as i64;
                    let input_sha256 = args.map(|v| sha256_hex(canonical_json(v).as_bytes()));
                    let target = normalized_target(tool_name, args, &input_json);
                    let retry_of = cycles.last().and_then(|c| {
                        c.last_error_by_target
                            .get(&(tool_name.to_string(), target.clone()))
                            .map(|&idx| out.tool_calls[idx].tool_call_id.clone())
                    });

                    let row_idx = out.tool_calls.len();
                    out.tool_calls.push(ToolCallRow {
                        tool_call_id: call_id.clone(),
                        session_id: session_id.to_string(),
                        cycle_id: cycle_id.clone(),
                        event_uuid: event_uuid.clone(),
                        ts,
                        tool_name: tool_name.to_string(),
                        tool_category: tool_category(tool_name),
                        is_sidechain: false,
                        duration_ms: None,
                        input_bytes,
                        result_bytes: 0,
                        is_error: false,
                        is_denied: false,
                        is_interrupted: false,
                        retry_of,
                        source: here.clone(),
                        cwd: cwd.clone(),
                        exit_code: None,
                        input_sha256,
                        result_sha256: None,
                        result_source: None,
                    });

                    if include_text {
                        let mut ti = at.tool_input(call_id.clone(), "tool_call");
                        ti.tool_name = Some(tool_name.to_string());
                        ti.wire_name = Some(tool_name.to_string());
                        ti.block = Some(i as i32);
                        if tool_name == "run_command" {
                            ti.command = str_field(args, "CommandLine").map(String::from);
                            ti.workdir = cwd.clone();
                        }
                        if matches!(tool_name, "write_file" | "edit_file") {
                            if let Some(p) = str_field(args, "Path") {
                                ti.paths.push(p.to_string());
                            }
                        }
                        ti.input = model::input_text(args, || raw_tool_call_args(trimmed, i));
                        out.tool_inputs.push(ti);
                    }

                    pending.insert(
                        (line.no, i),
                        PendingCall {
                            cycle_idx: cycles.len().checked_sub(1),
                            row_idx,
                            tool_call_id: call_id,
                            tool_name: tool_name.to_string(),
                            args: args.cloned(),
                            target,
                            source: here.clone(),
                            entry_idx,
                        },
                    );
                }
            }
            "CHECKPOINT" => {
                // Context-compaction LLM call.
                let model_name = last_model.as_deref().unwrap_or("unknown");
                if let Some(c) = cycles.last_mut() {
                    c.last_ts = c.last_ts.max(ts);
                }
                out.api_calls.push(ApiCallRow {
                    request_id: event_uuid,
                    session_id: session_id.to_string(),
                    cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                    ts,
                    model: model_name.to_string(),
                    effort: None,
                    service_tier: None,
                    speed: None,
                    stop_reason: "checkpoint".to_string(),
                    input_tokens: count_i64(rec.input_tokens.as_ref()),
                    output_tokens: count_i64(rec.output_tokens.as_ref()),
                    cache_read_tokens: count_i64(rec.cache_read_tokens.as_ref()),
                    cache_write_tokens: 0,
                    cache_write_1h_tokens: 0,
                    cache_write_5m_tokens: 0,
                    thinking_tokens: 0,
                    n_tool_uses: 0,
                    n_text_blocks: 0,
                    n_entries: 1,
                    source: here,
                    message_id: None,
                });
            }
            "ERROR_MESSAGE" => {
                if let Some(c) = cycles.last_mut() {
                    c.last_ts = c.last_ts.max(ts);
                }
                if include_text {
                    if let Some(text) = rec
                        .content
                        .as_deref()
                        .or(rec.error.as_deref())
                        .filter(|s| !s.is_empty())
                    {
                        let at = At {
                            session_id,
                            cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                            event_uuid,
                            ts,
                            inherited: false,
                            source: &here,
                        };
                        at.text(
                            &mut out.texts,
                            "message",
                            Some("system"),
                            None,
                            text.to_string(),
                        );
                    }
                }
            }
            "GENERIC" => {
                // Keep format diagnostics and span evidence for every revision,
                // but derive result facts only from the selected final revision.
                if result_plan.superseded.contains(&line.no) {
                    continue;
                }
                let call = result_plan
                    .calls
                    .get(&line.no)
                    .and_then(|key| pending.remove(key));
                let Some(call) = call else {
                    check.note(ORPHAN_TOOL_RESULT, "", &here);
                    continue;
                };

                let content = rec.content.as_deref().unwrap_or("");
                let (created_ms, completed_ms) = parse_generic_times(content);
                let end_event_ts = completed_ms.unwrap_or(ts);
                bump_span(end_event_ts);
                if let Some(c) = call.cycle_idx.and_then(|idx| cycles.get_mut(idx)) {
                    c.last_ts = c.last_ts.max(end_event_ts);
                }

                let call_ts = out.tool_calls[call.row_idx].ts;
                let duration_ms = match (created_ms, completed_ms) {
                    (Some(c), Some(d)) => (d - c).max(0),
                    (_, Some(d)) => (d - call_ts).max(0),
                    _ => (ts - call_ts).max(0),
                };

                // Persisted truncated tool output?
                let persisted =
                    parse_truncated_step(content).map(|step| step_map.get(&step).copied());
                let (result_source, result_sha256) = match persisted {
                    Some(Some(file)) => (Some("file"), Some(sha256_hex(file.bytes))),
                    Some(None) => (Some("missing"), None),
                    None => (Some("transcript"), Some(sha256_hex(content.as_bytes()))),
                };

                let exit_code = if call.tool_name == "run_command" {
                    parse_exit_code(content).or_else(|| {
                        persisted
                            .flatten()
                            .and_then(|f| std::str::from_utf8(f.bytes).ok())
                            .and_then(parse_exit_code)
                    })
                } else {
                    None
                };

                let step_error = rec.status.as_deref() == Some("ERROR") || rec.error.is_some();
                let is_error = step_error || exit_code.is_some_and(|c| c != 0);
                let is_denied = is_error
                    && (rec.error.as_deref().is_some_and(is_denial_text)
                        || is_denial_text(content));

                let tc_row = &mut out.tool_calls[call.row_idx];
                tc_row.duration_ms = Some(duration_ms);
                tc_row.result_bytes = content.len() as i64;
                tc_row.is_error = is_error;
                tc_row.is_denied = is_denied;
                tc_row.exit_code = exit_code;
                tc_row.result_sha256 = result_sha256;
                tc_row.result_source = result_source;

                let cycle_id_owned = tc_row.cycle_id.clone();

                if is_error {
                    if let Some(c) = call.cycle_idx.and_then(|idx| cycles.get_mut(idx)) {
                        c.last_error_by_target
                            .insert((call.tool_name.clone(), call.target.clone()), call.row_idx);
                    }
                }

                if include_text {
                    let at = At {
                        session_id,
                        cycle_id: cycle_id_owned.clone(),
                        event_uuid: event_uuid.clone(),
                        ts,
                        inherited: false,
                        source: &here,
                    };
                    at.tool_result(
                        &mut out.texts,
                        "tool_result",
                        None,
                        &call.tool_call_id,
                        content.to_string(),
                    );
                    if let Some(Some(file)) = persisted {
                        let fprov = whole_file(file.path, file.bytes);
                        let fat = at.with_source(&fprov);
                        fat.tool_result(
                            &mut out.texts,
                            "persisted_output",
                            None,
                            &call.tool_call_id,
                            String::from_utf8_lossy(file.bytes).into_owned(),
                        );
                    }
                }

                // File touches & file reads on non-error tool completions.
                if !is_error && !matches!(rec.status.as_deref(), Some("RUNNING" | "PENDING")) {
                    match call.tool_name.as_str() {
                        "write_file" => {
                            if let Some(path) = str_field(call.args.as_ref(), "Path") {
                                let op = if bool_field(call.args.as_ref(), "Append")
                                    || bool_field(call.args.as_ref(), "Overwrite")
                                {
                                    "update"
                                } else {
                                    "add"
                                };
                                out.file_touches.push(make_touch(
                                    session_id,
                                    cycle_id_owned.clone(),
                                    call_ts,
                                    path,
                                    op,
                                    include_text,
                                    &call.source,
                                ));
                                touch_entry_idx.push(call.entry_idx);
                            }
                        }
                        "edit_file" => {
                            if let Some(path) = str_field(call.args.as_ref(), "Path") {
                                out.file_touches.push(make_touch(
                                    session_id,
                                    cycle_id_owned.clone(),
                                    call_ts,
                                    path,
                                    "update",
                                    include_text,
                                    &call.source,
                                ));
                                touch_entry_idx.push(call.entry_idx);
                            }
                        }
                        "read_file" => {
                            if let Some(path) = str_field(call.args.as_ref(), "Path") {
                                let whole = call.args.as_ref().is_none_or(|a| {
                                    a.get("StartLine").is_none()
                                        && a.get("EndLine").is_none()
                                        && a.get("ByteOffset").is_none()
                                });
                                let rat = ReadAt {
                                    tool_call_id: &call.tool_call_id,
                                    session_id,
                                    cycle_id: cycle_id_owned.as_deref(),
                                    ts: call_ts,
                                    is_sidechain: false,
                                    source: &call.source,
                                    include_text,
                                };
                                if let Some((lines, total)) = parse_read_file_lines(content) {
                                    rat.explicit(
                                        &mut out.file_reads,
                                        "read_file",
                                        path,
                                        "text",
                                        Some(lines),
                                        Some(total),
                                        Some("result"),
                                        whole,
                                    );
                                } else if let Some(media) =
                                    rec.media.as_deref().filter(|m| !m.is_empty())
                                {
                                    let mime = media[0]
                                        .get("mime_type")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let kind = if mime.starts_with("image/") {
                                        "image"
                                    } else {
                                        "media"
                                    };
                                    rat.explicit(
                                        &mut out.file_reads,
                                        "read_file",
                                        path,
                                        kind,
                                        None,
                                        None,
                                        None,
                                        whole,
                                    );
                                } else if is_empty_read_result(content) {
                                    rat.explicit(
                                        &mut out.file_reads,
                                        "read_file",
                                        path,
                                        "text",
                                        None,
                                        Some(0),
                                        Some("result"),
                                        whole,
                                    );
                                } else {
                                    let start = call
                                        .args
                                        .as_ref()
                                        .and_then(|a| a.get("StartLine"))
                                        .and_then(Value::as_i64)
                                        .unwrap_or(1)
                                        .max(1);
                                    let end = call
                                        .args
                                        .as_ref()
                                        .and_then(|a| a.get("EndLine"))
                                        .and_then(Value::as_i64)
                                        .filter(|&e| e >= start);
                                    rat.explicit(
                                        &mut out.file_reads,
                                        "read_file",
                                        path,
                                        "text",
                                        Some(Lines { start, end }),
                                        None,
                                        Some("input"),
                                        whole,
                                    );
                                }
                            }
                        }
                        "run_command" if exit_code == Some(0) => {
                            if let Some(script) = str_field(call.args.as_ref(), "CommandLine") {
                                let rat = ReadAt {
                                    tool_call_id: &call.tool_call_id,
                                    session_id,
                                    cycle_id: cycle_id_owned.as_deref(),
                                    ts: call_ts,
                                    is_sidechain: false,
                                    source: &call.source,
                                    include_text,
                                };
                                rat.command(&mut out.file_reads, script, cwd.as_deref());
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    finish(
        &mut out,
        &cycles,
        &touch_entry_idx,
        Envelope {
            session_id,
            project: &project,
            agent: AGENT_ANTIGRAVITY,
            parent_session_id: parent_session_id.map(String::from),
            cwd,
            git_branch: None,
            entrypoint,
            cli_version: None,
            models,
            start_ts,
            end_ts,
            declared: DeclaredCost::default(),
        },
    );
    out
}

// ---------------------------------------------------------------------------
// Format spec (`antigravity/1.5`), verified on Antigravity 1.5.16 (2026-11)
// ---------------------------------------------------------------------------

pub static FORMAT: FormatSpec = FormatSpec {
    id: "antigravity/1.5",
    agent: AGENT_ANTIGRAVITY,
    verified_min: "1.5.16",
    verified_max: "1.5.16",
    modeled: &[
        "CHECKPOINT",
        "ERROR_MESSAGE",
        "GENERIC",
        "PLANNER_RESPONSE",
        "SYSTEM_MESSAGE",
        "USER_INPUT",
    ],
    known: &[],
    objects: OBJECTS,
    variants: VARIANTS,
};

static OBJECTS: &[ObjectShape] = &[
    ObjectShape {
        path: "CHECKPOINT",
        known: &[
            "cache_read_tokens",
            "content",
            "created_at",
            "input_tokens",
            "output_tokens",
            "source",
            "status",
            "step_index",
            "type",
        ],
        required: &["created_at", "type"],
        counts: &["cache_read_tokens", "input_tokens", "output_tokens"],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "ERROR_MESSAGE",
        known: &[
            "content",
            "created_at",
            "error",
            "source",
            "status",
            "step_index",
            "type",
        ],
        required: &["created_at", "type"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "GENERIC",
        known: &[
            "content",
            "created_at",
            "error",
            "media",
            "source",
            "status",
            "step_index",
            "type",
        ],
        required: &["created_at", "type"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "PLANNER_RESPONSE",
        known: &[
            "cache_read_tokens",
            "content",
            "created_at",
            "error",
            "input_tokens",
            "model",
            "output_tokens",
            "source",
            "status",
            "step_index",
            "thinking",
            "tool_calls",
            "type",
        ],
        required: &["created_at", "model", "type"],
        counts: &["cache_read_tokens", "input_tokens", "output_tokens"],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "PLANNER_RESPONSE.tool_calls",
        known: &["args", "name"],
        required: &["name"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "SYSTEM_MESSAGE",
        known: &[
            "content",
            "created_at",
            "source",
            "status",
            "step_index",
            "type",
        ],
        required: &["created_at", "type"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "USER_INPUT",
        known: &[
            "content",
            "created_at",
            "media",
            "source",
            "status",
            "step_index",
            "type",
        ],
        required: &["created_at", "type"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "media",
        known: &["mime_type", "uri"],
        required: &[],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "subagent_meta",
        known: &[
            "conversationId",
            "spawnStepIndex",
            "state",
            "subagentDescriptor",
            "workspaceUris",
        ],
        required: &["conversationId"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "subagent_meta.subagentDescriptor",
        known: &["role", "typeName"],
        required: &[],
        counts: &[],
        unknown: Severity::Info,
    },
];

static VARIANTS: &[Variants] = &[
    Variants {
        path: "source",
        known: &["MODEL", "SYSTEM", "USER_EXPLICIT"],
        unknown: Severity::Info,
    },
    Variants {
        path: "status",
        known: &["DONE", "ERROR", "INVALID", "RUNNING"],
        unknown: Severity::Info,
    },
    Variants {
        path: "subagent_meta.state",
        known: &["SUBAGENT_STATE_ALIVE", "SUBAGENT_STATE_KILLED"],
        unknown: Severity::Info,
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::derive_antigravity_session;
    use serde_json::json;

    fn jsonl(lines: &[Value]) -> Vec<u8> {
        let mut buf = Vec::new();
        for l in lines {
            buf.extend(serde_json::to_vec(l).unwrap());
            buf.push(b'\n');
        }
        buf
    }

    #[test]
    fn helpers_parse_antigravity_markers() {
        assert_eq!(
            extract_user_request("<USER_REQUEST>\nFix bug\n</USER_REQUEST>\n<ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>"),
            "Fix bug"
        );
        assert_eq!(extract_user_request("plain text"), "plain text");

        let sys = "The following is a <SYSTEM_MESSAGE> not actually sent.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-25T10:00:00Z sender=parent\nDo work\n</SYSTEM_MESSAGE>";
        assert!(is_agent_message_body(extract_system_message(sys)));

        assert_eq!(
            parse_exit_code("Created At: 2026-11-25T10:00:00Z\nCommand exited with code 0.\n"),
            Some(0)
        );
        assert_eq!(
            parse_exit_code("Command exited with code 127.\n"),
            Some(127)
        );
        assert_eq!(
            parse_exit_code("Tool is running as a background task"),
            None
        );

        assert_eq!(
            parse_truncated_step("The tool's output was truncated due to being too long. You can find the full output in a file at file:///home/dev/.gemini/antigravity/brain/abc/.system_generated/steps/42/output.txt."),
            Some(42)
        );
        assert_eq!(
            step_from_output_path("brain/abc/.system_generated/steps/42/output.txt"),
            Some(42)
        );

        assert_eq!(
            parse_read_file_lines(
                "Created At: 2026-11-25T10:00:00Z\nShowing lines 10-40 of 200\n10: hi"
            ),
            Some((
                Lines {
                    start: 10,
                    end: Some(40)
                },
                200
            ))
        );
        assert_eq!(
            parse_read_file_lines("Partial read (lines 1-800 of 965). Showing bytes 0-46080"),
            Some((
                Lines {
                    start: 1,
                    end: Some(800)
                },
                965
            ))
        );
    }

    #[test]
    fn errored_planner_counts_tokens_but_skips_discarded_tool_calls() {
        let bytes = jsonl(&[
            json!({
                "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                "status": "DONE", "created_at": "2026-11-25T10:00:00Z",
                "content": "<USER_REQUEST>\nCheck\n</USER_REQUEST>"
            }),
            json!({
                "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                "status": "ERROR", "created_at": "2026-11-25T10:00:01Z",
                "model": "gemini-4-neon-high",
                "input_tokens": 500, "cache_read_tokens": 0, "output_tokens": 20,
                "error": "malformed function call",
                "tool_calls": [{"name": "read_file", "args": {"Path": "/repo/a.rs"}}]
            }),
            json!({
                "step_index": 2, "source": "SYSTEM", "type": "ERROR_MESSAGE",
                "status": "DONE", "created_at": "2026-11-25T10:00:02Z",
                "error": "discarded", "content": "Error: discarded"
            }),
            json!({
                "step_index": 3, "source": "MODEL", "type": "PLANNER_RESPONSE",
                "status": "DONE", "created_at": "2026-11-25T10:00:03Z",
                "model": "gemini-4-neon-high",
                "input_tokens": 100, "cache_read_tokens": 500, "output_tokens": 30,
                "content": "Done."
            }),
        ]);
        let out = derive_antigravity_session(&AntigravityInput {
            session_id: "s1",
            parent_session_id: None,
            cwd: Some("/repo"),
            transcript: TranscriptFile {
                path: "brain/s1/.system_generated/logs/transcript_full.jsonl",
                bytes: &bytes,
            },
            subagent_meta: None,
            step_outputs: &[],
            include_text: true,
        });
        assert_eq!(out.api_calls.len(), 2);
        assert_eq!(out.api_calls[0].stop_reason, "error");
        assert_eq!(out.api_calls[0].n_tool_uses, 0);
        assert_eq!(out.api_calls[1].stop_reason, "end_turn");
        assert!(out.tool_calls.is_empty());
        let sess = out.session.as_ref().unwrap();
        assert_eq!(sess.tokens_input, 600);
        assert_eq!(sess.tokens_cache_read, 500);
        assert_eq!(sess.tokens_output, 50);
    }

    #[test]
    fn interrupted_tool_calls_and_rewound_step_indices() {
        let bytes = jsonl(&[
            json!({
                "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                "status": "DONE", "created_at": "2026-11-25T10:00:00Z",
                "content": "<USER_REQUEST>\nFirst\n</USER_REQUEST>"
            }),
            json!({
                "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                "status": "DONE", "created_at": "2026-11-25T10:00:01Z",
                "model": "gemini-4-neon-high",
                "input_tokens": 100, "cache_read_tokens": 0, "output_tokens": 10,
                "tool_calls": [
                    {"name": "read_file", "args": {"Path": "/repo/a.rs"}},
                    {"name": "run_command", "args": {"CommandLine": "cargo test", "WaitMsBeforeAsync": 5000}}
                ]
            }),
            json!({
                "step_index": 2, "source": "MODEL", "type": "GENERIC",
                "status": "DONE", "created_at": "2026-11-25T10:00:02Z",
                "content": "Created At: 2026-11-25T10:00:01Z\nCompleted At: 2026-11-25T10:00:02Z\nShowing lines 1-5 of 5\n1: fn a() {}"
            }),
            // step 3 never arrived: user interrupted with a new prompt
            json!({
                "step_index": 4, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                "status": "DONE", "created_at": "2026-11-25T10:00:10Z",
                "content": "<USER_REQUEST>\n/compact\n</USER_REQUEST>"
            }),
            // rewound step_index 1 after retry
            json!({
                "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                "status": "DONE", "created_at": "2026-11-25T10:00:11Z",
                "model": "gemini-4-neon-high",
                "input_tokens": 50, "cache_read_tokens": 100, "output_tokens": 10,
                "tool_calls": [{"name": "read_file", "args": {"Path": "/repo/b.rs"}}]
            }),
            json!({
                "step_index": 2, "source": "MODEL", "type": "GENERIC",
                "status": "DONE", "created_at": "2026-11-25T10:00:12Z",
                "content": "Created At: 2026-11-25T10:00:11Z\nCompleted At: 2026-11-25T10:00:12Z\nShowing lines 1-3 of 3\n1: fn b() {}"
            }),
        ]);
        let out = derive_antigravity_session(&AntigravityInput {
            session_id: "s1",
            parent_session_id: None,
            cwd: Some("/repo"),
            transcript: TranscriptFile {
                path: "brain/s1/.system_generated/logs/transcript_full.jsonl",
                bytes: &bytes,
            },
            subagent_meta: None,
            step_outputs: &[],
            include_text: false,
        });
        assert_eq!(out.cycles.len(), 2);
        assert!(out.cycles[0].interrupted);
        assert_eq!(out.cycles[0].ended_by, "interrupt");
        assert_eq!(out.cycles[1].prompt_kind, "slash_command");
        assert_eq!(out.tool_calls.len(), 3);
        assert!(!out.tool_calls[0].is_interrupted);
        assert!(out.tool_calls[1].is_interrupted);
        assert!(!out.tool_calls[2].is_interrupted);
        assert_ne!(
            out.tool_calls[0].tool_call_id,
            out.tool_calls[2].tool_call_id
        );
        assert_eq!(out.file_reads.len(), 2);
    }
}
