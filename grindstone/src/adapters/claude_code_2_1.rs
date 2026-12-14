//! Claude Code transcripts of the CLI 2.1 line (`claude-code/2.1`).
//!
//! A session is `<project>/<session-id>.jsonl` plus the subagent transcripts
//! below `<session-id>/subagents/` (workflow agents in
//! `subagents/workflows/<run>/`), each with an `agent-<id>.meta.json`. Every
//! line is one entry `{type, uuid, timestamp, version, ...}`; `version` is
//! the CLI release that wrote it. [`FORMAT`] lists what this parser reads and
//! what it has seen on real transcripts of the verified CLI versions.
//!
//! A cycle is a `user` entry with a fresh `promptId`, `isMeta = false` and no
//! `tool_result` blocks, plus everything until the next one. One API response
//! spans 1–4 `assistant` entries sharing a `requestId` and a `message.id`;
//! their usage keeps each field's maximum. `request_key` says which entries
//! form one request. Older CLIs wrote sidechains inline
//! (`isSidechain = true`); those still attach to the enclosing cycle.
//!
//! Texts (`include_text`): every non-empty `text` block of a `user` or
//! `assistant` entry, or its string content, is a text of its own, with the
//! role `message.role` names; the user texts that open no cycle (meta
//! entries, interrupt markers, continuations, text beside tool results) are
//! `user_text`. Tool inputs are the `tool_use` blocks' `input` JSON text,
//! exactly as the line holds it.

use std::collections::HashMap;

use serde_json::Value;

use crate::diagnostics::{
    Severity, MALFORMED_LINE, MALFORMED_META, MISSING_TIMESTAMP, ORPHAN_TOOL_RESULT,
    UNRESOLVED_SPAWN,
};
use crate::format::{object_keys, EntryClass, FormatCheck, FormatSpec, ObjectShape, Variants};
use crate::model::{self, RawEntry, SubagentMeta};
use crate::reads::ClaudeReads;
use crate::session::{
    error_class, finish, lines, make_touch, normalized_target, provenance, tool_category,
    trim_ascii, whole_file, ApiCallRow, At, CycleAcc, DeclaredCost, Envelope, Provenance,
    SessionInput, SessionOutput, SubagentRow, SubagentStats, TextRow, ToolCallRow, TranscriptFile,
    AGENT_CLAUDE_CODE, DENIAL_PATTERNS, INTERRUPT_MARKER, QUEUE_WAIT_THRESHOLD_MS,
};
use crate::util::{canonical_json, sha256_hex};

/// The model name Claude Code gives assistant entries it writes itself (API
/// errors, interruptions); they carry no `requestId`, but a `message.id` of
/// their own.
const SYNTHETIC_MODEL: &str = "<synthetic>";

/// Entry types whose meaning depends on their own timestamp.
const TIMED_TYPES: &[&str] = &[
    "user",
    "assistant",
    "system",
    "attachment",
    "queue-operation",
    "file-history-delta",
];

/// The exit status an error result states: Claude Code opens the result of
/// a Bash command that exited non-zero with `Exit code N`, then a newline
/// and the output, or nothing (CLI 2.1.318–2.1.322, 2026-11). The
/// `toolUseResult` beside it has `stdout`, `stderr` and `interrupted` but no
/// status, and a result without error states none.
fn stated_exit_code(is_error: bool, text: &str) -> Option<i32> {
    if !is_error {
        return None;
    }
    let rest = text.strip_prefix("Exit code ")?;
    let end = rest.find('\n').unwrap_or(rest.len());
    rest[..end].trim_end_matches('\r').parse().ok()
}

/// The file a result's output was moved to: the CLI moves an output it
/// finds too large to `<session>/tool-results/<name>`, names the file in
/// the entry's `toolUseResult.persistedOutputPath` and keeps as the result a
/// `<persisted-output>` preview that names it too (Bash, CLI 2.1.310 to
/// 2.1.322). `toolUseResult` describes one result, so an entry carrying
/// several says nothing about any of them.
fn persisted_output(entry: &RawEntry, n_results: usize) -> Option<&str> {
    if n_results != 1 {
        return None;
    }
    entry
        .tool_use_result
        .as_ref()?
        .get("persistedOutputPath")?
        .as_str()
}

/// The entry's `toolUseResult` when it describes the result at hand: the
/// CLI's own record of one result, so it says nothing in an entry that
/// carries several (a `Read` result always sat alone, CLI 2.1.245–2.1.322).
fn stated_result(entry: &RawEntry, n_results: usize) -> Option<&Value> {
    entry.tool_use_result.as_ref().filter(|_| n_results == 1)
}

/// A call's result hash and where its whole text is: the transcript, the
/// file the CLI moved the output to (`moved_to`, found by its name among the
/// session's `moved` files), or neither when that file is not there.
/// Returns the file when it was found.
fn set_result<'a>(
    tc: &mut ToolCallRow,
    text: &str,
    moved_to: Option<&str>,
    moved: &HashMap<&str, TranscriptFile<'a>>,
) -> Option<TranscriptFile<'a>> {
    let Some(path) = moved_to else {
        tc.result_source = Some("transcript");
        tc.result_sha256 = Some(sha256_hex(text.as_bytes()));
        return None;
    };
    let name = path.rsplit('/').next().unwrap_or(path);
    match moved.get(name) {
        Some(file) => {
            tc.result_source = Some("file");
            tc.result_sha256 = Some(sha256_hex(file.bytes));
            Some(*file)
        }
        None => {
            tc.result_source = Some("missing");
            tc.result_sha256 = None;
            None
        }
    }
}

/// The whole output of a moved result as a text of its own (`kind`
/// `persisted_output`), beside the `tool_result` text that holds the
/// preview; its provenance is the file.
fn push_moved_output(
    texts: &mut Vec<TextRow>,
    at: &At<'_>,
    kind: &str,
    block: usize,
    tool_call_id: &str,
    file: TranscriptFile<'_>,
) {
    let source = whole_file(file.path, file.bytes);
    let text = String::from_utf8_lossy(file.bytes).into_owned();
    at.with_source(&source)
        .tool_result(texts, kind, Some(block), tool_call_id, text);
}

/// Parse and derive one session: the main transcript plus any subagent
/// transcripts. Iteration is single-pass in file order; result matching and
/// retry linkage are resolved as results arrive. `is_complete` and
/// `overlap_sessions` describe the dataset, not the transcript: they stay at
/// `true` and `0` here and are set by whoever knows every session. What
/// the transcript holds beyond [`FORMAT`] goes to `check`.
pub fn derive(input: &SessionInput<'_>, check: &mut FormatCheck) -> SessionOutput {
    let SessionInput {
        session_id,
        project,
        transcript,
        subagents,
        tool_results,
        include_text,
    } = *input;
    let content = transcript.bytes;
    // the files moved outputs were written to, by file name
    let moved: HashMap<&str, TranscriptFile<'_>> = tool_results
        .iter()
        .map(|f| (f.path.rsplit('/').next().unwrap_or(f.path), *f))
        .collect();
    let mut out = SessionOutput::default();

    // envelope facts (first non-null wins; cli_version: last wins, tracks upgrades)
    let mut cwd: Option<String> = None;
    let mut git_branch: Option<String> = None;
    let mut entrypoint: Option<String> = None;
    let mut cli_version: Option<String> = None;
    let mut models: Vec<String> = Vec::new();
    let mut start_ts: Option<i64> = None;
    let mut end_ts: Option<i64> = None;

    let mut cycles: Vec<CycleAcc> = Vec::new();
    let mut api_index: HashMap<String, usize> = HashMap::new(); // request_id -> api_calls idx
    let mut tool_index: HashMap<String, usize> = HashMap::new(); // tool_use_id -> tool_calls idx
                                                                 // tool_use_id -> cycle it ran in, across every file (spawn attribution)
    let mut tool_cycle: HashMap<String, Option<usize>> = HashMap::new();
    let mut cost_runs: Vec<(String, DeclaredCost)> = Vec::new(); // per startTime, first seen first
                                                                 // per run as in cost_runs: its startTime (ms) and the entry index of its last cost-state
    let mut cost_marks: Vec<(Option<i64>, usize)> = Vec::new();
    // main-transcript responses: (timestamp, entry index)
    let mut responses: Vec<(Option<i64>, usize)> = Vec::new();
    let mut tool_target: Vec<(String, String)> = Vec::new(); // per tool_call: (name, target key)
    let mut reads = ClaudeReads::default(); // what the calls read, for file_reads
    let mut touch_entry_idx: Vec<usize> = Vec::new(); // per file_touch: global entry index
    let mut enqueue_fifo: std::collections::VecDeque<i64> = Default::default();
    let mut pending_queued = false;
    let mut entry_idx: usize = 0; // global index over successfully parsed entries

    for line in lines(content) {
        let trimmed = trim_ascii(line.bytes);
        if trimmed.is_empty() {
            continue;
        }
        let here = provenance(transcript.path, &line);
        let entry: RawEntry = match serde_json::from_slice(trimmed) {
            Ok(e) => e,
            Err(e) => {
                out.skipped_lines += 1;
                check.note(MALFORMED_LINE, error_class(&e), &here);
                continue;
            }
        };
        entry_idx += 1;
        if let Some(v) = &entry.version {
            check.version(v, &here);
        }
        let kind = entry.kind.as_deref().unwrap_or("<none>");
        if check.entry_type(kind, &here) != EntryClass::Modeled {
            continue;
        }
        observe(check, kind, &entry, trimmed, &here);

        let ts = entry.ts_ms();
        if ts.is_none() && TIMED_TYPES.contains(&kind) {
            check.note(MISSING_TIMESTAMP, kind, &here);
        }
        if let Some(t) = ts {
            start_ts = Some(start_ts.map_or(t, |s: i64| s.min(t)));
            end_ts = Some(end_ts.map_or(t, |e: i64| e.max(t)));
        }
        if cwd.is_none() {
            cwd = entry.cwd.clone();
        }
        if git_branch.is_none() {
            git_branch = entry.git_branch.clone();
        }
        if entrypoint.is_none() {
            entrypoint = entry.entrypoint.clone();
        }
        if entry.version.is_some() {
            cli_version = entry.version.clone();
        }

        let current = cycles.len().checked_sub(1);
        let current_cycle_id = current.map(|i| cycles[i].cycle_id.clone());

        match kind {
            "user" => {
                let content = model::extract_user_content(entry.message.as_ref());
                let has_tool_result = !content.tool_results.is_empty();
                // where this entry's texts go: a prompt opens a cycle, every
                // other user text stays in the current one
                let mut at = At {
                    session_id,
                    cycle_id: current_cycle_id.clone(),
                    event_uuid: entry.uuid.clone().unwrap_or_default(),
                    ts: ts.unwrap_or(0),
                    inherited: false,
                    source: &here,
                };
                let mut text_kind = "user_text";

                if has_tool_result {
                    // Result carrier: match to pending tool_use blocks.
                    let moved_to = persisted_output(&entry, content.tool_results.len());
                    for tr in &content.tool_results {
                        let Some(&ti) = tool_index.get(tr.tool_use_id) else {
                            check.note(ORPHAN_TOOL_RESULT, "", &here);
                            continue;
                        };
                        let tc = &mut out.tool_calls[ti];
                        if let Some(t) = ts {
                            tc.duration_ms = Some((t - tc.ts).max(0));
                        }
                        tc.result_bytes = tr.content_bytes;
                        tc.is_error = tr.is_error;
                        tc.exit_code = stated_exit_code(tr.is_error, &tr.content_text);
                        let moved_file = set_result(tc, &tr.content_text, moved_to, &moved);
                        let denied = entry.tool_denial_kind.is_some()
                            || DENIAL_PATTERNS.iter().any(|p| tr.content_text.contains(p));
                        tc.is_denied = denied;
                        if !tr.is_error && entry.tool_denial_kind.is_none() {
                            let stated = stated_result(&entry, content.tool_results.len());
                            reads.result(ti, stated, &tr.content_text, tr.has_image);
                        }
                        // retry_of bookkeeping: an errored/denied call becomes a
                        // retry target; a successful one clears the slot.
                        if let Some(ci) = current {
                            let key = tool_target[ti].clone();
                            if tc.is_error || denied {
                                cycles[ci].last_error_by_target.insert(key, ti);
                            } else {
                                cycles[ci].last_error_by_target.remove(&key);
                            }
                        }
                        if include_text {
                            let (id, text) = (tr.tool_use_id, tr.content_text.clone());
                            at.tool_result(&mut out.texts, "tool_result", Some(tr.block), id, text);
                            if let Some(file) = moved_file {
                                let kind = "persisted_output";
                                push_moved_output(&mut out.texts, &at, kind, tr.block, id, file);
                            }
                        }
                    }
                    if let (Some(ci), Some(t)) = (current, ts) {
                        cycles[ci].last_ts = cycles[ci].last_ts.max(t);
                    }
                } else if content.text.starts_with(INTERRUPT_MARKER) {
                    if let Some(ci) = current {
                        cycles[ci].interrupted = true;
                        if let Some(t) = ts {
                            cycles[ci].last_ts = cycles[ci].last_ts.max(t);
                        }
                    }
                } else if entry.is_meta {
                    // caveat/meta wrapper — not a human prompt, not agent work
                } else if entry.is_sidechain {
                    // subagent prompt: parallelism signal for the enclosing cycle
                    if let Some(ci) = current {
                        cycles[ci].n_sidechains += 1;
                        if let Some(t) = ts {
                            cycles[ci].last_ts = cycles[ci].last_ts.max(t);
                        }
                    }
                } else {
                    let fresh = current
                        .map(|i| entry.prompt_id.as_deref().unwrap_or("") != cycles[i].prompt_id)
                        .unwrap_or(true);
                    if fresh {
                        // A human prompt: open a new cycle.
                        let prompt_id = entry
                            .prompt_id
                            .clone()
                            .or_else(|| entry.uuid.clone())
                            .unwrap_or_else(|| format!("line-{entry_idx}"));
                        let mut cycle_id = format!("{session_id}:{prompt_id}");
                        if cycles.iter().any(|c| c.cycle_id == cycle_id) {
                            cycle_id = format!("{cycle_id}#{}", cycles.len());
                        }
                        let kind = if content.text.contains("<command-name>") {
                            "slash_command"
                        } else if pending_queued {
                            "queued"
                        } else {
                            "chat"
                        };
                        pending_queued = false;
                        let t = ts.unwrap_or(0);
                        text_kind = "prompt";
                        at.cycle_id = Some(cycle_id.clone());
                        cycles.push(CycleAcc {
                            prompt_id,
                            cycle_id,
                            prompt_ts: t,
                            prompt_kind: kind,
                            prompt_chars: content.text.chars().count() as i64,
                            prompt_sha256: sha256_hex(content.text.as_bytes()),
                            first_response_ts: None,
                            last_ts: t,
                            interrupted: false,
                            n_sidechains: 0,
                            sidechain_tool_calls: 0,
                            last_error_by_target: HashMap::new(),
                            source: here.clone(),
                        });
                    } else if let (Some(ci), Some(t)) = (current, ts) {
                        // continuation entry within the same promptId
                        cycles[ci].last_ts = cycles[ci].last_ts.max(t);
                    }
                }
                if include_text {
                    // every text on its own, beside tool results, meta and
                    // interrupt markers too
                    let role = model::message_role(entry.message.as_ref(), kind);
                    for &(block, text) in &content.texts {
                        at.text(&mut out.texts, text_kind, Some(role), block, text.into());
                    }
                }
            }
            "assistant" => {
                let msg = model::extract_assistant_message(entry.message.as_ref(), include_text);
                if !entry.is_sidechain {
                    responses.push((ts, entry_idx));
                }
                let ci = cycles.len().checked_sub(1);
                if let (Some(i), Some(t)) = (ci, ts) {
                    let c = &mut cycles[i];
                    c.last_ts = c.last_ts.max(t);
                    if !entry.is_sidechain && c.first_response_ts.is_none() {
                        c.first_response_ts = Some(t);
                    }
                }
                if let Some(m) = msg.model {
                    if !models.iter().any(|x| x == m) {
                        models.push(m.to_string());
                    }
                }

                // api_calls: one row per request (see `request_key`).
                // Streaming writes one entry per content block; usage usually
                // repeats but can grow from entry to entry, so every token
                // field keeps its maximum.
                let request_id = request_key(&entry, msg.id, || format!("req-{entry_idx}"));
                let u = msg.usage;
                let idx = *api_index.entry(request_id.clone()).or_insert_with(|| {
                    out.api_calls.push(ApiCallRow {
                        request_id,
                        session_id: session_id.to_string(),
                        cycle_id: ci.map(|i| cycles[i].cycle_id.clone()),
                        ts: ts.unwrap_or(0),
                        model: msg.model.unwrap_or("unknown").to_string(),
                        effort: entry.effort.clone(),
                        service_tier: model::usage_str(u, "service_tier").map(String::from),
                        speed: model::usage_str(u, "speed").map(String::from),
                        stop_reason: String::new(),
                        input_tokens: model::usage_i64(u, "input_tokens"),
                        output_tokens: model::usage_i64(u, "output_tokens"),
                        cache_read_tokens: model::usage_i64(u, "cache_read_input_tokens"),
                        cache_write_tokens: model::usage_i64(u, "cache_creation_input_tokens"),
                        cache_write_1h_tokens: model::usage_nested_i64(
                            u,
                            "cache_creation",
                            "ephemeral_1h_input_tokens",
                        ),
                        cache_write_5m_tokens: model::usage_nested_i64(
                            u,
                            "cache_creation",
                            "ephemeral_5m_input_tokens",
                        ),
                        thinking_tokens: model::usage_nested_i64(
                            u,
                            "output_tokens_details",
                            "thinking_tokens",
                        ),
                        n_tool_uses: 0,
                        n_text_blocks: 0,
                        n_entries: 0,
                        source: here.clone(),
                        message_id: None,
                    });
                    out.api_calls.len() - 1
                });
                {
                    let row = &mut out.api_calls[idx];
                    merge_entry(row, u, msg.id, msg.model, entry.effort.as_deref());
                    row.n_entries += 1;
                    row.n_tool_uses += msg.tool_uses.len() as i32;
                    row.n_text_blocks += msg.n_text_blocks;
                    if let Some(sr) = msg.stop_reason {
                        row.stop_reason = sr.to_string();
                    }
                }

                // tool_calls: one row per tool_use block
                for tu in &msg.tool_uses {
                    let input_json = tu
                        .input
                        .map(|v| serde_json::to_string(v).unwrap_or_default())
                        .unwrap_or_default();
                    let target = normalized_target(tu.name, tu.input, &input_json);
                    let key = (tu.name.to_string(), target);
                    let retry_of = ci
                        .and_then(|i| cycles[i].last_error_by_target.get(&key))
                        .map(|&pi| out.tool_calls[pi].tool_call_id.clone());
                    if entry.is_sidechain {
                        if let Some(i) = ci {
                            cycles[i].sidechain_tool_calls += 1;
                        }
                    }
                    tool_index.insert(tu.id.to_string(), out.tool_calls.len());
                    tool_cycle.insert(tu.id.to_string(), ci);
                    tool_target.push(key);
                    reads.call(out.tool_calls.len(), tu.name, tu.input);
                    out.tool_calls.push(ToolCallRow {
                        tool_call_id: tu.id.to_string(),
                        session_id: session_id.to_string(),
                        cycle_id: ci.map(|i| cycles[i].cycle_id.clone()),
                        event_uuid: entry.uuid.clone().unwrap_or_default(),
                        ts: ts.unwrap_or(0),
                        tool_name: tu.name.to_string(),
                        tool_category: tool_category(tu.name),
                        is_sidechain: entry.is_sidechain,
                        duration_ms: None,
                        input_bytes: input_json.len() as i64,
                        result_bytes: 0,
                        is_error: false,
                        is_denied: false,
                        is_interrupted: false,
                        retry_of,
                        source: here.clone(),
                        cwd: entry.cwd.clone(),
                        exit_code: None,
                        input_sha256: tu.input.map(|v| sha256_hex(canonical_json(v).as_bytes())),
                        result_sha256: None,
                        result_source: None,
                    });
                }

                if include_text {
                    let at = At {
                        session_id,
                        cycle_id: ci.map(|i| cycles[i].cycle_id.clone()),
                        event_uuid: entry.uuid.clone().unwrap_or_default(),
                        ts: ts.unwrap_or(0),
                        inherited: false,
                        source: &here,
                    };
                    assistant_content(&mut out, &at, &entry, msg, trimmed, "");
                }
            }
            "system" | "attachment" => {
                if let (Some(ci), Some(t)) = (current, ts) {
                    cycles[ci].last_ts = cycles[ci].last_ts.max(t);
                }
            }
            "queue-operation" => match entry.operation.as_deref() {
                Some("enqueue") => {
                    if let Some(t) = ts {
                        enqueue_fifo.push_back(t);
                    }
                }
                Some("dequeue") => {
                    if let (Some(t), Some(enq)) = (ts, enqueue_fifo.pop_front()) {
                        if t - enq > QUEUE_WAIT_THRESHOLD_MS {
                            pending_queued = true;
                        }
                    }
                }
                Some("remove") => {
                    enqueue_fifo.pop_back();
                }
                _ => {}
            },
            "file-history-delta" => {
                if let Some(path) = &entry.tracking_path {
                    touch_entry_idx.push(entry_idx);
                    out.file_touches.push(make_touch(
                        session_id,
                        current_cycle_id.clone(),
                        ts.unwrap_or(0),
                        path,
                        "delta",
                        include_text,
                        &here,
                    ));
                }
            }
            "file-history-snapshot" => {
                let snap_ts = entry
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.get("timestamp"))
                    .and_then(Value::as_str)
                    .and_then(crate::util::parse_ts_ms)
                    .or(ts)
                    .unwrap_or(0);
                if let Some(Value::Object(backups)) = entry
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.get("trackedFileBackups"))
                {
                    for path in backups.keys() {
                        touch_entry_idx.push(entry_idx);
                        out.file_touches.push(make_touch(
                            session_id,
                            current_cycle_id.clone(),
                            snap_ts,
                            path,
                            "snapshot",
                            include_text,
                            &here,
                        ));
                    }
                }
            }
            "permission-mode" => {} // modeled (friction signal), no fact rows in v0
            "cost-state" => {
                let run = entry
                    .start_time
                    .as_ref()
                    .map(Value::to_string)
                    .unwrap_or_default();
                let at = match cost_runs.iter().position(|(r, _)| *r == run) {
                    Some(at) => at,
                    None => {
                        cost_runs.push((run, DeclaredCost::default()));
                        let start = entry.start_time.as_ref().and_then(Value::as_i64);
                        cost_marks.push((start, entry_idx));
                        cost_runs.len() - 1
                    }
                };
                cost_marks[at].1 = entry_idx;
                let acc = &mut cost_runs[at].1;
                *acc = acc.combine(&declared_cost(&entry), Combine::Max);
            }
            _ => unreachable!(),
        }
    }

    // ---- sidechain pass: subagent transcripts attach to the parent cycle ----
    // Sidechains attach to their parent cycle but are tallied separately
    // (spec §2: they are the parallelism signal). A whole subagent file goes
    // to the cycle of the tool call that spawned it, as named by its
    // meta.json; failing that, to the cycle active at its first timestamped
    // entry. Shallower agents go first so nested spawns can resolve.
    let metas: Vec<Option<SubagentMeta>> = subagents
        .iter()
        .map(|sub| {
            let m = sub.meta?;
            match serde_json::from_slice::<SubagentMeta>(m.bytes) {
                Ok(meta) => {
                    if let Some(keys) = object_keys(m.bytes) {
                        let whole = whole_file(m.path, m.bytes);
                        check.keys("meta.json", keys.iter().map(|k| k.as_ref()), &whole);
                    }
                    Some(meta)
                }
                Err(e) => {
                    let whole = whole_file(m.path, m.bytes);
                    check.note(MALFORMED_META, error_class(&e), &whole);
                    None
                }
            }
        })
        .collect();
    let depth = |i: usize| {
        metas[i]
            .as_ref()
            .and_then(|m| m.spawn_depth.as_ref())
            .and_then(Value::as_i64)
    };
    let mut order: Vec<usize> = (0..subagents.len()).collect();
    order.sort_by_key(|&i| (depth(i).unwrap_or(1), i));
    let mut sub_rows: Vec<(usize, SubagentRow)> = Vec::new();
    let mut sub_stats: Vec<(usize, SubagentStats)> = Vec::new();
    for i in order {
        let sub = subagents[i].transcript;
        let meta = metas[i].as_ref();
        let (sub_path, sub_content) = (sub.path, sub.bytes);
        // texts rows are not part of the source accounting (see scan.rs)
        let rows_before = out.api_calls.len() + out.tool_calls.len();
        let (api_before, tools_before) = (out.api_calls.len(), out.tool_calls.len());
        let skipped_before = out.skipped_lines;
        let mut sub_cycle: Option<usize> = None; // index into `cycles`
        let mut counted = false;
        let mut attribution = "none";
        let spawn_id = meta.and_then(|m| m.tool_use_id.clone());
        if let Some(id) = &spawn_id {
            match tool_cycle.get(id) {
                Some(&ci) => {
                    sub_cycle = ci;
                    attribution = "spawn_tool_call";
                    if let Some(ci) = ci {
                        cycles[ci].n_sidechains += 1;
                    }
                    counted = true;
                }
                None => {
                    // the spawn id comes from the meta file: point at all of it
                    let m = subagents[i].meta.unwrap_or(sub);
                    check.note(UNRESOLVED_SPAWN, "", &whole_file(m.path, m.bytes));
                }
            }
        }
        let (mut agent_id, mut sub_start, mut sub_end): (Option<String>, Option<i64>, Option<i64>) =
            (None, None, None);
        let mut sub_tool_index: HashMap<String, usize> = HashMap::new();
        let mut sub_api_index: HashMap<String, usize> = HashMap::new();
        let mut sub_last_error: HashMap<(String, String), usize> = HashMap::new();
        let mut sub_entry_idx = 0usize;
        for line in lines(sub_content) {
            let trimmed = trim_ascii(line.bytes);
            if trimmed.is_empty() {
                continue;
            }
            let here = provenance(sub_path, &line);
            let entry: RawEntry = match serde_json::from_slice(trimmed) {
                Ok(e) => e,
                Err(e) => {
                    out.skipped_lines += 1;
                    check.note(MALFORMED_LINE, error_class(&e), &here);
                    continue;
                }
            };
            sub_entry_idx += 1;
            if let Some(v) = &entry.version {
                check.version(v, &here);
            }
            let kind = entry.kind.as_deref().unwrap_or("<none>");
            if check.entry_type(kind, &here) != EntryClass::Modeled {
                continue;
            }
            observe(check, kind, &entry, trimmed, &here);
            let ts = entry.ts_ms();
            if ts.is_none() && TIMED_TYPES.contains(&kind) {
                check.note(MISSING_TIMESTAMP, kind, &here);
            }
            if agent_id.is_none() {
                agent_id = entry.agent_id.clone();
            }
            if let Some(t) = ts {
                start_ts = Some(start_ts.map_or(t, |s: i64| s.min(t)));
                end_ts = Some(end_ts.map_or(t, |e: i64| e.max(t)));
                sub_start = Some(sub_start.map_or(t, |s: i64| s.min(t)));
                sub_end = Some(sub_end.map_or(t, |e: i64| e.max(t)));
                if !counted {
                    // attribute the subagent to the cycle active at launch
                    sub_cycle = cycles.iter().rposition(|c| c.prompt_ts <= t);
                    if let Some(ci) = sub_cycle {
                        cycles[ci].n_sidechains += 1;
                        attribution = "first_timestamp";
                    }
                    counted = true;
                }
                if let Some(ci) = sub_cycle {
                    cycles[ci].last_ts = cycles[ci].last_ts.max(t);
                }
            }
            let cycle_id = sub_cycle.map(|ci| cycles[ci].cycle_id.clone());
            match kind {
                "assistant" => {
                    let msg =
                        model::extract_assistant_message(entry.message.as_ref(), include_text);
                    if let Some(m) = msg.model {
                        if !models.iter().any(|x| x == m) {
                            models.push(m.to_string());
                        }
                    }
                    let request_id =
                        request_key(&entry, msg.id, || format!("{sub_path}-req-{sub_entry_idx}"));
                    let u = msg.usage;
                    let idx = *sub_api_index.entry(request_id.clone()).or_insert_with(|| {
                        out.api_calls.push(ApiCallRow {
                            request_id,
                            session_id: session_id.to_string(),
                            cycle_id: cycle_id.clone(),
                            ts: ts.unwrap_or(0),
                            model: msg.model.unwrap_or("unknown").to_string(),
                            effort: entry.effort.clone(),
                            service_tier: model::usage_str(u, "service_tier").map(String::from),
                            speed: model::usage_str(u, "speed").map(String::from),
                            stop_reason: String::new(),
                            input_tokens: model::usage_i64(u, "input_tokens"),
                            output_tokens: model::usage_i64(u, "output_tokens"),
                            cache_read_tokens: model::usage_i64(u, "cache_read_input_tokens"),
                            cache_write_tokens: model::usage_i64(u, "cache_creation_input_tokens"),
                            cache_write_1h_tokens: model::usage_nested_i64(
                                u,
                                "cache_creation",
                                "ephemeral_1h_input_tokens",
                            ),
                            cache_write_5m_tokens: model::usage_nested_i64(
                                u,
                                "cache_creation",
                                "ephemeral_5m_input_tokens",
                            ),
                            thinking_tokens: model::usage_nested_i64(
                                u,
                                "output_tokens_details",
                                "thinking_tokens",
                            ),
                            n_tool_uses: 0,
                            n_text_blocks: 0,
                            n_entries: 0,
                            source: here.clone(),
                            message_id: None,
                        });
                        out.api_calls.len() - 1
                    });
                    {
                        let row = &mut out.api_calls[idx];
                        merge_entry(row, u, msg.id, msg.model, entry.effort.as_deref());
                        row.n_entries += 1;
                        row.n_tool_uses += msg.tool_uses.len() as i32;
                        row.n_text_blocks += msg.n_text_blocks;
                        if let Some(sr) = msg.stop_reason {
                            row.stop_reason = sr.to_string();
                        }
                    }
                    for tu in &msg.tool_uses {
                        let input_json = tu
                            .input
                            .map(|v| serde_json::to_string(v).unwrap_or_default())
                            .unwrap_or_default();
                        let target = normalized_target(tu.name, tu.input, &input_json);
                        let key = (tu.name.to_string(), target);
                        let retry_of = sub_last_error
                            .get(&key)
                            .map(|&pi| out.tool_calls[pi].tool_call_id.clone());
                        if let Some(ci) = sub_cycle {
                            cycles[ci].sidechain_tool_calls += 1;
                        }
                        sub_tool_index.insert(tu.id.to_string(), out.tool_calls.len());
                        tool_cycle.insert(tu.id.to_string(), sub_cycle);
                        tool_target.push(key);
                        reads.call(out.tool_calls.len(), tu.name, tu.input);
                        out.tool_calls.push(ToolCallRow {
                            tool_call_id: tu.id.to_string(),
                            session_id: session_id.to_string(),
                            cycle_id: cycle_id.clone(),
                            event_uuid: entry.uuid.clone().unwrap_or_default(),
                            ts: ts.unwrap_or(0),
                            tool_name: tu.name.to_string(),
                            tool_category: tool_category(tu.name),
                            is_sidechain: true,
                            duration_ms: None,
                            input_bytes: input_json.len() as i64,
                            result_bytes: 0,
                            is_error: false,
                            is_denied: false,
                            is_interrupted: false,
                            retry_of,
                            source: here.clone(),
                            cwd: entry.cwd.clone(),
                            exit_code: None,
                            input_sha256: tu
                                .input
                                .map(|v| sha256_hex(canonical_json(v).as_bytes())),
                            result_sha256: None,
                            result_source: None,
                        });
                    }
                    if include_text {
                        let at = At {
                            session_id,
                            cycle_id: cycle_id.clone(),
                            event_uuid: entry.uuid.clone().unwrap_or_default(),
                            ts: ts.unwrap_or(0),
                            inherited: false,
                            source: &here,
                        };
                        assistant_content(&mut out, &at, &entry, msg, trimmed, "sidechain_");
                    }
                }
                "user" => {
                    let content = model::extract_user_content(entry.message.as_ref());
                    let at = At {
                        session_id,
                        cycle_id: cycle_id.clone(),
                        event_uuid: entry.uuid.clone().unwrap_or_default(),
                        ts: ts.unwrap_or(0),
                        inherited: false,
                        source: &here,
                    };
                    let moved_to = persisted_output(&entry, content.tool_results.len());
                    for tr in &content.tool_results {
                        let Some(&ti) = sub_tool_index.get(tr.tool_use_id) else {
                            check.note(ORPHAN_TOOL_RESULT, "", &here);
                            continue;
                        };
                        let tc = &mut out.tool_calls[ti];
                        if let Some(t) = ts {
                            tc.duration_ms = Some((t - tc.ts).max(0));
                        }
                        tc.result_bytes = tr.content_bytes;
                        tc.is_error = tr.is_error;
                        tc.exit_code = stated_exit_code(tr.is_error, &tr.content_text);
                        let moved_file = set_result(tc, &tr.content_text, moved_to, &moved);
                        tc.is_denied = entry.tool_denial_kind.is_some()
                            || DENIAL_PATTERNS.iter().any(|p| tr.content_text.contains(p));
                        if !tr.is_error && entry.tool_denial_kind.is_none() {
                            let stated = stated_result(&entry, content.tool_results.len());
                            reads.result(ti, stated, &tr.content_text, tr.has_image);
                        }
                        let key = tool_target[ti].clone();
                        if tc.is_error || tc.is_denied {
                            sub_last_error.insert(key, ti);
                        } else {
                            sub_last_error.remove(&key);
                        }
                        if include_text {
                            let (id, text) = (tr.tool_use_id, tr.content_text.clone());
                            let kind = "sidechain_tool_result";
                            at.tool_result(&mut out.texts, kind, Some(tr.block), id, text);
                            if let Some(file) = moved_file {
                                let kind = "sidechain_persisted_output";
                                push_moved_output(&mut out.texts, &at, kind, tr.block, id, file);
                            }
                        }
                    }
                    if include_text {
                        // user entries without tool results are the agent's
                        // prompts (`sidechain_prompt`, every text of them)
                        let text_kind = if content.tool_results.is_empty() {
                            "sidechain_prompt"
                        } else {
                            "sidechain_user_text"
                        };
                        let role = model::message_role(entry.message.as_ref(), kind);
                        for &(block, text) in &content.texts {
                            at.text(&mut out.texts, text_kind, Some(role), block, text.into());
                        }
                    }
                }
                _ => {} // system/attachment/etc: timing already handled above
            }
        }
        sub_stats.push((
            i,
            SubagentStats {
                path: sub_path.to_string(),
                rows_emitted: (out.api_calls.len() + out.tool_calls.len() - rows_before) as u64,
                skipped_lines: out.skipped_lines - skipped_before,
            },
        ));
        let api = &out.api_calls[api_before..];
        let tools = &out.tool_calls[tools_before..];
        let agent_id = agent_id.unwrap_or_else(|| {
            let stem = sub_path.rsplit('/').next().unwrap_or(sub_path);
            let stem = stem.strip_suffix(".jsonl").unwrap_or(stem);
            stem.strip_prefix("agent-").unwrap_or(stem).to_string()
        });
        sub_rows.push((
            i,
            SubagentRow {
                session_id: session_id.to_string(),
                agent_id,
                cycle_id: sub_cycle.map(|ci| cycles[ci].cycle_id.clone()),
                attribution,
                spawn_tool_call_id: spawn_id,
                parent_agent_id: meta.and_then(|m| m.parent_agent_id.clone()),
                agent_type: meta.and_then(|m| m.agent_type.clone()),
                workflow: workflow_of(sub_path),
                spawn_depth: depth(i).and_then(|d| i32::try_from(d).ok()),
                finished: meta.and_then(|m| m.finished),
                start_ts: sub_start,
                end_ts: sub_end,
                n_api_calls: api.len() as i32,
                n_tool_calls: tools.len() as i32,
                n_tool_errors: tools.iter().filter(|t| t.is_error).count() as i32,
                tokens_input: api.iter().map(|a| a.input_tokens).sum(),
                tokens_output: api.iter().map(|a| a.output_tokens).sum(),
                tokens_cache_read: api.iter().map(|a| a.cache_read_tokens).sum(),
                tokens_cache_write: api.iter().map(|a| a.cache_write_tokens).sum(),
                tokens_thinking: api.iter().map(|a| a.thinking_tokens).sum(),
                description: if include_text {
                    meta.and_then(|m| m.description.clone())
                } else {
                    None
                },
                source_path: sub_path.to_string(),
                meta_path: subagents[i].meta.map(|m| m.path.to_string()),
            },
        ));
    }
    // report subagents in input order, whatever order they were processed in
    sub_rows.sort_by_key(|(i, _)| *i);
    sub_stats.sort_by_key(|(i, _)| *i);
    out.subagents = sub_rows.into_iter().map(|(_, r)| r).collect();
    out.sub_stats = sub_stats.into_iter().map(|(_, r)| r).collect();
    out.file_reads = reads.rows(&out.tool_calls, include_text);

    finish(
        &mut out,
        &cycles,
        &touch_entry_idx,
        Envelope {
            session_id,
            project,
            agent: AGENT_CLAUDE_CODE,
            parent_session_id: None,
            cwd,
            git_branch,
            entrypoint,
            cli_version,
            models,
            start_ts,
            end_ts,
            declared: {
                let mut declared = cost_runs.iter().map(|(_, run)| run).fold(
                    DeclaredCost::default(),
                    |sum, run| {
                        let mut sum = sum.combine(run, Combine::Sum);
                        sum.declared_process_runs =
                            Some(sum.declared_process_runs.unwrap_or(0) + 1);
                        sum
                    },
                );
                declared.declared_cost_final = cost_final(&cost_marks, &responses);
                declared
            },
        },
    );
    out
}

/// The texts and tool inputs of one `assistant` entry (`include_text`):
/// text and thinking blocks, and each `tool_use` block's input as the line
/// holds it. `prefix` is `sidechain_` in subagent transcripts.
fn assistant_content(
    out: &mut SessionOutput,
    at: &At<'_>,
    entry: &RawEntry,
    msg: model::AssistantMessage<'_>,
    line: &[u8],
    prefix: &str,
) {
    let role = model::message_role(entry.message.as_ref(), "assistant");
    for (kind, block, text) in msg.texts {
        let role = (kind == "assistant_text").then_some(role);
        at.text(
            &mut out.texts,
            &format!("{prefix}{kind}"),
            role,
            Some(block),
            text,
        );
    }
    if msg.tool_uses.is_empty() {
        return;
    }
    let blocks = model::raw_message_content(line);
    for tu in &msg.tool_uses {
        let mut row = at.tool_input(tu.id.to_string(), "tool_use");
        row.tool_name = Some(tu.name.to_string());
        row.wire_name = Some(tu.name.to_string());
        row.block = Some(tu.block as i32);
        if tu.name == "Bash" {
            row.command = tu
                .input
                .and_then(|i| i.get("command"))
                .and_then(Value::as_str)
                .map(String::from);
        }
        row.input = model::input_text(tu.input, || {
            model::raw_field(blocks.as_ref()?.get(tu.block)?, "input")
        });
        out.tool_inputs.push(row);
    }
}

/// The request an `assistant` entry belongs to, the `request_id` of its
/// `api_calls` row: its `requestId`, else its `message.id`, else its own
/// `uuid`, else `fallback` (its line). The streamed entries of one response
/// all repeat `requestId` and `message.id`, which correspond one to one
/// wherever both are present. Entries without a `requestId` (CLI
/// 2.1.245–2.1.322) are the ones Claude Code writes itself ([`SYNTHETIC_MODEL`],
/// one entry each) and, in an Agent SDK session (`entrypoint` `sdk-cli`, CLI
/// 2.1.319), the first entries, which carry no `version` either and stream a
/// response over two entries. Another reader that deduplicates usage by the
/// same key, with the line offset as its last resort, compares request by
/// request.
fn request_key(
    entry: &RawEntry,
    message_id: Option<&str>,
    fallback: impl FnOnce() -> String,
) -> String {
    entry
        .request_id
        .clone()
        .or_else(|| message_id.map(String::from))
        .or_else(|| entry.uuid.clone())
        .unwrap_or_else(fallback)
}

/// Fold one streamed entry of a request into its row: token counts keep
/// their maximum, labels fill gaps.
fn merge_entry(
    row: &mut ApiCallRow,
    u: Option<&Value>,
    message_id: Option<&str>,
    model_name: Option<&str>,
    effort: Option<&str>,
) {
    let fields = [
        (&mut row.input_tokens, model::usage_i64(u, "input_tokens")),
        (&mut row.output_tokens, model::usage_i64(u, "output_tokens")),
        (
            &mut row.cache_read_tokens,
            model::usage_i64(u, "cache_read_input_tokens"),
        ),
        (
            &mut row.cache_write_tokens,
            model::usage_i64(u, "cache_creation_input_tokens"),
        ),
        (
            &mut row.cache_write_1h_tokens,
            model::usage_nested_i64(u, "cache_creation", "ephemeral_1h_input_tokens"),
        ),
        (
            &mut row.cache_write_5m_tokens,
            model::usage_nested_i64(u, "cache_creation", "ephemeral_5m_input_tokens"),
        ),
        (
            &mut row.thinking_tokens,
            model::usage_nested_i64(u, "output_tokens_details", "thinking_tokens"),
        ),
    ];
    for (slot, v) in fields {
        *slot = (*slot).max(v);
    }
    if row.message_id.is_none() {
        row.message_id = message_id.map(String::from);
    }
    if row.model == "unknown" {
        if let Some(m) = model_name {
            row.model = m.to_string();
        }
    }
    if row.effort.is_none() {
        row.effort = effort.map(String::from);
    }
    if row.service_tier.is_none() {
        row.service_tier = model::usage_str(u, "service_tier").map(String::from);
    }
    if row.speed.is_none() {
        row.speed = model::usage_str(u, "speed").map(String::from);
    }
}

/// How two declarations combine: within one process run its entries are
/// running totals (keep the maximum); runs count from zero (add them up).
#[derive(Clone, Copy)]
enum Combine {
    Max,
    Sum,
}

fn combine<T: Copy + PartialOrd + std::ops::Add<Output = T>>(
    a: Option<T>,
    b: Option<T>,
    how: Combine,
) -> Option<T> {
    match (a, b, how) {
        (Some(a), Some(b), Combine::Sum) => Some(a + b),
        (Some(a), Some(b), Combine::Max) => Some(if b > a { b } else { a }),
        (a, b, _) => a.or(b),
    }
}

/// Whether every response is followed by a `cost-state` of its run
/// (`DeclaredCost::declared_cost_final`): runs by `startTime`, responses
/// placed in the run with the latest start at or before their timestamp.
fn cost_final(marks: &[(Option<i64>, usize)], responses: &[(Option<i64>, usize)]) -> Option<bool> {
    if marks.is_empty() {
        return None;
    }
    for &(ts, idx) in responses {
        let run = marks
            .iter()
            .filter(|(start, _)| matches!((start, ts), (Some(s), Some(t)) if *s <= t))
            .max_by_key(|(start, _)| *start);
        match run {
            Some(&(_, last_cost)) if last_cost > idx => {}
            // after its run's last cost-state, or in no run
            _ => return Some(false),
        }
    }
    Some(true)
}

impl DeclaredCost {
    /// Field by field; the unknown-model flag is ORed and
    /// `declared_process_runs` is kept from `self`.
    fn combine(&self, other: &DeclaredCost, how: Combine) -> DeclaredCost {
        DeclaredCost {
            declared_process_runs: self.declared_process_runs,
            declared_cost_usd: combine(self.declared_cost_usd, other.declared_cost_usd, how),
            declared_cost_has_unknown_model: match (
                self.declared_cost_has_unknown_model,
                other.declared_cost_has_unknown_model,
            ) {
                (Some(a), Some(b)) => Some(a || b),
                (a, b) => a.or(b),
            },
            declared_api_ms: combine(self.declared_api_ms, other.declared_api_ms, how),
            declared_api_ms_without_retries: combine(
                self.declared_api_ms_without_retries,
                other.declared_api_ms_without_retries,
                how,
            ),
            declared_tool_ms: combine(self.declared_tool_ms, other.declared_tool_ms, how),
            declared_duration_ms: combine(
                self.declared_duration_ms,
                other.declared_duration_ms,
                how,
            ),
            declared_lines_added: combine(
                self.declared_lines_added,
                other.declared_lines_added,
                how,
            ),
            declared_lines_removed: combine(
                self.declared_lines_removed,
                other.declared_lines_removed,
                how,
            ),
            declared_cost_final: None,
        }
    }
}

fn declared_cost(entry: &RawEntry) -> DeclaredCost {
    let int = |v: &Option<Value>| v.as_ref().and_then(Value::as_i64);
    DeclaredCost {
        declared_process_runs: None,
        declared_cost_usd: entry.total_cost_usd.as_ref().and_then(Value::as_f64),
        declared_cost_has_unknown_model: entry
            .has_unknown_model_cost
            .as_ref()
            .and_then(Value::as_bool),
        declared_api_ms: int(&entry.total_api_duration),
        declared_api_ms_without_retries: int(&entry.total_api_duration_without_retries),
        declared_tool_ms: int(&entry.total_tool_duration),
        declared_duration_ms: int(&entry.total_duration),
        declared_lines_added: int(&entry.total_lines_added),
        declared_lines_removed: int(&entry.total_lines_removed),
        declared_cost_final: None,
    }
}

/// `<run>` for a transcript under `.../subagents/workflows/<run>/...`.
fn workflow_of(path: &str) -> Option<String> {
    let rest = path.split("/subagents/workflows/").nth(1)?;
    let run = rest.split('/').next()?;
    (rest.contains('/') && !run.is_empty()).then(|| run.to_string())
}

/// The format this adapter reads, as seen on real transcripts of Claude Code
/// 2.1.245–2.1.322 (2026-09-19 to 2026-11-11). Extend `verified_max` and the
/// lists after checking a newer CLI's transcripts; a change in meaning needs a
/// new adapter instead (see `crate::adapters`).
pub static FORMAT: FormatSpec = FormatSpec {
    id: "claude-code/2.1",
    agent: AGENT_CLAUDE_CODE,
    verified_min: "2.1.245",
    verified_max: "2.1.322",
    modeled: &[
        "assistant",
        "attachment",
        "cost-state",
        "file-history-delta",
        "file-history-snapshot",
        "permission-mode",
        "queue-operation",
        "system",
        "user",
    ],
    known: &[
        "agent-name",
        "ai-title",
        "api-request",
        "api-request-blob",
        "api-request-shape",
        "artifact-autoreact-ledger",
        "artifact-comment-monitor",
        "atis-latch",
        "bridge-session",
        "custom-title",
        "fork-context-ref",
        "frame-link",
        "last-prompt",
        "mode",
        "pr-link",
        "session-owner",
        "tools-used",
    ],
    objects: OBJECTS,
    variants: VARIANTS,
};

static OBJECTS: &[ObjectShape] = &[
    ObjectShape {
        path: "assistant",
        known: &[
            "advisorModel",
            "agentId",
            "apiBlockIndex",
            "apiError",
            "apiErrorCode",
            "apiErrorParams",
            "apiErrorStatus",
            "attributionAgent",
            "attributionMcpServer",
            "attributionMcpTool",
            "attributionSkill",
            "cwd",
            "effort",
            "entrypoint",
            "error",
            "errorDetails",
            "failedResponseHadNoToolCall",
            "gitBranch",
            "isApiErrorMessage",
            "isSidechain",
            "message",
            "parentUuid",
            "perTurnEffort",
            "promptCacheRequested",
            "requestId",
            "requestRef",
            "requestedModel",
            "serverClassifierRequest",
            "sessionId",
            "session_id",
            "slug",
            "streamCutCause",
            "thinkingDisplay",
            "thinkingDurationMs",
            "timestamp",
            "toolInputStreamMs",
            "type",
            "userType",
            "uuid",
            "version",
            "wireIngestContext",
            "wireToolInputs",
        ],
        required: &["message"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "assistant.message",
        known: &[
            "container",
            "content",
            "context_management",
            "diagnostics",
            "id",
            "input_transformations",
            "model",
            "role",
            "stop_details",
            "stop_reason",
            "stop_sequence",
            "type",
            "usage",
        ],
        required: &["content", "model", "usage"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "assistant.message.content.tool_use",
        known: &["caller", "id", "input", "name", "type"],
        required: &["id", "input", "name"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "assistant.message.usage",
        known: &[
            "cache_creation",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
            "fallback_credit",
            "inference_geo",
            "input_tokens",
            "iterations",
            "output_tokens",
            "output_tokens_details",
            "server_tool_use",
            "service_tier",
            "speed",
        ],
        required: &["input_tokens", "output_tokens"],
        counts: &[
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
            "input_tokens",
            "output_tokens",
        ],
        unknown: Severity::Warning,
    },
    ObjectShape {
        path: "assistant.message.usage.cache_creation",
        known: &["ephemeral_1h_input_tokens", "ephemeral_5m_input_tokens"],
        required: &[],
        counts: &["ephemeral_1h_input_tokens", "ephemeral_5m_input_tokens"],
        unknown: Severity::Warning,
    },
    ObjectShape {
        path: "assistant.message.usage.output_tokens_details",
        known: &["thinking_tokens"],
        required: &[],
        counts: &["thinking_tokens"],
        unknown: Severity::Warning,
    },
    ObjectShape {
        path: "attachment",
        known: &[
            "agentId",
            "attachment",
            "cwd",
            "entrypoint",
            "gitBranch",
            "isSidechain",
            "parentUuid",
            "rendered",
            "renderedBesideToolResult",
            "renderedInHumanTurn",
            "renderedRole",
            "sessionId",
            "session_id",
            "slug",
            "timestamp",
            "type",
            "userType",
            "uuid",
            "version",
        ],
        required: &[],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "cost-state",
        known: &[
            "hasUnknownModelCost",
            "modelUsage",
            "sessionId",
            "startTime",
            "totalAPIDuration",
            "totalAPIDurationWithoutRetries",
            "totalCostUSD",
            "totalDuration",
            "totalLinesAdded",
            "totalLinesRemoved",
            "totalToolDuration",
            "type",
        ],
        required: &["startTime"],
        counts: &[
            "totalAPIDuration",
            "totalAPIDurationWithoutRetries",
            "totalDuration",
            "totalLinesAdded",
            "totalLinesRemoved",
            "totalToolDuration",
        ],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "file-history-delta",
        known: &[
            "backup",
            "messageId",
            "snapshotMessageId",
            "timestamp",
            "trackingPath",
            "type",
        ],
        required: &["trackingPath"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "file-history-snapshot",
        known: &["isSnapshotUpdate", "messageId", "snapshot", "type"],
        required: &["snapshot"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "file-history-snapshot.snapshot",
        known: &["messageId", "timestamp", "trackedFileBackups"],
        required: &["trackedFileBackups"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "meta.json",
        known: &[
            "agentType",
            "description",
            "finished",
            "isBuiltIn",
            "isFork",
            "launchedWithDefaults",
            "model",
            "parentAgentId",
            "pickedEffortModel",
            "requestNonInteractive",
            "requestShape",
            "spawnDepth",
            "spawnMode",
            "spawnedWithWorktree",
            "toolUseId",
            "workflowPhase",
            "worktreeBranch",
            "worktreePath",
        ],
        required: &[],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "permission-mode",
        known: &["permissionMode", "sessionId", "type"],
        required: &[],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "queue-operation",
        known: &[
            "commandUuid",
            "content",
            "deliveryId",
            "operation",
            "reason",
            "sessionId",
            "timestamp",
            "type",
        ],
        required: &["operation"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "system",
        known: &[
            "commandRun",
            "compactMetadata",
            "content",
            "cwd",
            "durationMs",
            "entrypoint",
            "error",
            "gitBranch",
            "hasOutput",
            "hookAdditionalContext",
            "hookCount",
            "hookErrors",
            "hookInfos",
            "isMeta",
            "isSidechain",
            "level",
            "logicalParentUuid",
            "maxRetries",
            "messageCount",
            "parentUuid",
            "preventContinuation",
            "preventedContinuation",
            "promptSubmitEnding",
            "retryAttempt",
            "retryInMs",
            "sessionId",
            "session_id",
            "slug",
            "source",
            "stopReason",
            "subtype",
            "timestamp",
            "toolUseID",
            "type",
            "userType",
            "uuid",
            "version",
        ],
        required: &[],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "user",
        known: &[
            "agentId",
            "classifierMetaLines",
            "clientPlatform",
            "cwd",
            "entrypoint",
            "gitBranch",
            "imagePasteIds",
            "interruptedByShutdown",
            "isCompactSummary",
            "isMeta",
            "isSidechain",
            "isVisibleInTranscriptOnly",
            "joinedNoticeLengths",
            "joinedNoticeOwn",
            "joinedNoticeRunIds",
            "mcpMeta",
            "message",
            "origin",
            "parentUuid",
            "permissionDecision",
            "permissionMode",
            "promptId",
            "promptSource",
            "queueSkipAttachments",
            "queueSkipSlashCommands",
            "queueTranscriptOnly",
            "refusedMessageId",
            "retractedMessageUuids",
            "sandboxed",
            "serverClassifierContext",
            "sessionId",
            "session_id",
            "slug",
            "sourceToolAssistantUUID",
            "sourceToolUseID",
            "summarizedTurnPromptUuids",
            "timestamp",
            "toolDenialKind",
            "toolEndsTurn",
            "toolUseResult",
            "turnAttributionKey",
            "turnCompanion",
            "turnOrigin",
            "turnPosition",
            "type",
            "userType",
            "uuid",
            "version",
        ],
        required: &["message"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "user.message",
        known: &["content", "role"],
        required: &["content"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "user.message.content.tool_result",
        known: &["content", "is_error", "tool_use_id", "type"],
        required: &["tool_use_id"],
        counts: &[],
        unknown: Severity::Info,
    },
];

static VARIANTS: &[Variants] = &[
    Variants {
        path: "assistant.message.content",
        known: &["text", "thinking", "tool_use"],
        unknown: Severity::Warning,
    },
    Variants {
        path: "queue-operation.operation",
        known: &["dequeue", "enqueue", "remove"],
        unknown: Severity::Info,
    },
    Variants {
        path: "user.message.content",
        known: &["image", "text", "tool_result"],
        unknown: Severity::Info,
    },
    Variants {
        path: "user.message.content.tool_result.content",
        known: &["image", "text", "tool_reference"],
        unknown: Severity::Info,
    },
];

/// Compare one modeled entry with [`FORMAT`]: its fields, the objects the
/// parser reads inside it and the tags it dispatches on.
fn observe(check: &mut FormatCheck, kind: &str, entry: &RawEntry, line: &[u8], at: &Provenance) {
    if let Some(keys) = object_keys(line) {
        check.keys(kind, keys.iter().map(|k| k.as_ref()), at);
    }
    let tag = |v: &Value| v.get("type").and_then(Value::as_str).map(str::to_owned);
    match kind {
        "assistant" => {
            let Some(m) = entry.message.as_ref() else {
                return;
            };
            check.object("assistant.message", m, at);
            // without both, `request_key` keys every entry by itself; one
            // written by Claude Code itself is a request of its own anyway
            let synthetic = m.get("model").and_then(Value::as_str) == Some(SYNTHETIC_MODEL);
            check.require(
                entry.request_id.is_some()
                    || m.get("id").is_some_and(Value::is_string)
                    || synthetic,
                "assistant.requestId",
                at,
            );
            if let Some(u) = m.get("usage").filter(|u| !u.is_null()) {
                check.object("assistant.message.usage", u, at);
                for (field, path) in [
                    ("cache_creation", "assistant.message.usage.cache_creation"),
                    (
                        "output_tokens_details",
                        "assistant.message.usage.output_tokens_details",
                    ),
                ] {
                    if let Some(o) = u.get(field).filter(|o| !o.is_null()) {
                        check.object(path, o, at);
                    }
                }
            }
            for b in m
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let t = tag(b);
                check.variant("assistant.message.content", t.as_deref(), at);
                if t.as_deref() == Some("tool_use") {
                    check.object("assistant.message.content.tool_use", b, at);
                }
            }
        }
        "user" => {
            let Some(m) = entry.message.as_ref() else {
                return;
            };
            check.object("user.message", m, at);
            for b in m
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let t = tag(b);
                check.variant("user.message.content", t.as_deref(), at);
                if t.as_deref() == Some("tool_result") {
                    check.object("user.message.content.tool_result", b, at);
                    for c in b
                        .get("content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        let ct = tag(c);
                        check.variant(
                            "user.message.content.tool_result.content",
                            ct.as_deref(),
                            at,
                        );
                    }
                }
            }
        }
        "cost-state" => check.counts(
            "cost-state",
            |field| match field {
                "totalAPIDuration" => entry.total_api_duration.as_ref(),
                "totalAPIDurationWithoutRetries" => {
                    entry.total_api_duration_without_retries.as_ref()
                }
                "totalDuration" => entry.total_duration.as_ref(),
                "totalLinesAdded" => entry.total_lines_added.as_ref(),
                "totalLinesRemoved" => entry.total_lines_removed.as_ref(),
                "totalToolDuration" => entry.total_tool_duration.as_ref(),
                _ => None,
            },
            at,
        ),
        "file-history-snapshot" => {
            if let Some(snapshot) = &entry.snapshot {
                check.object("file-history-snapshot.snapshot", snapshot, at);
            }
        }
        "queue-operation" => {
            check.variant("queue-operation.operation", entry.operation.as_deref(), at)
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::stated_exit_code;

    #[test]
    fn exit_code_only_where_an_error_result_states_it() {
        assert_eq!(
            stated_exit_code(true, "Exit code 1\nerror: test failed"),
            Some(1)
        );
        assert_eq!(stated_exit_code(true, "Exit code 127"), Some(127));
        assert_eq!(stated_exit_code(true, "Exit code -1\r\n"), Some(-1));
        // no error, no status: success is not stated, and not always 0
        assert_eq!(stated_exit_code(false, "Exit code 1\n"), None);
        assert_eq!(
            stated_exit_code(true, "Permission to use Bash has been denied."),
            None
        );
        assert_eq!(stated_exit_code(true, "Exit code one\n"), None);
        assert_eq!(stated_exit_code(true, "output\nExit code 2"), None);
    }
}
