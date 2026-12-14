//! Codex rollouts from Codex 0.158 on (`codex/0.158`): OpenAI Codex CLI and
//! app, `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl[.zst]`, into the same
//! rows as Claude Code sessions. [`FORMAT`] lists what this parser reads and
//! what it has seen on real rollouts of the verified CLI versions. Format
//! notes, from Codex 0.158–0.166 (2026-11):
//!
//! - Every line is `{type, timestamp, ordinal, payload}`. The first line is
//!   the thread's own `session_meta`; its `payload.id` is the session id.
//! - A forked thread (`forked_from_id`) first copies its parent's history: a
//!   second `session_meta` with the parent's id and records with an ordinal
//!   below `subagent_history_start_ordinal`. Those are skipped. Threads that
//!   are not forks (guardian reviews) also carry that ordinal, but every
//!   record before it is their own and counts.
//! - A turn opens with `event_msg/task_started{turn_id}` and closes with
//!   `task_complete` (duration, time to first token) or `turn_aborted`;
//!   `turn_context` names its model and effort. Each turn is one cycle, and
//!   `task_started.turn_attribution.turn_trigger` says what started it.
//! - The human prompt is an `event_msg/item_completed` with item type
//!   `UserMessage` (older rollouts: `event_msg/user_message`).
//! - Usage: one `token_usage_record` per model response, keyed by
//!   `response_id`. Codex counts cached tokens inside `input_tokens` and
//!   reasoning inside `output_tokens`; `input_tokens` here excludes the cached
//!   part, which is `cache_read_tokens`, as for Claude. `token_count` events
//!   are running totals of the same usage and the usage copy inside
//!   `compacted` repeats an earlier record; neither is counted.
//! - Tool calls: `response_item` `function_call` / `custom_tool_call`,
//!   paired with their `*_output` by `call_id`. An `item_completed` whose item
//!   id equals the call id reports how it ended (failed command, MCP error,
//!   declined patch); a `CommandExecution` item also names the command's
//!   `exit_code` and `cwd`, the latter as a percent-encoded `file://` URI
//!   (read as its path). Without such an item a call ran in the turn's
//!   `turn_context.cwd`. Tool calls and assistant messages before a usage
//!   record belong to that response.
//! - Code mode (0.166): commands run inside a `custom_tool_call` `exec`
//!   script and are reported as `CommandExecution` items with ids of their
//!   own (argv `command`, `cwd`, `exit_code`, `duration`). They are not
//!   calls, so no `tool_calls` row carries them; the script is one call.
//! - File edits: `item_completed` items of type `FileChange`, keyed by path.
//! - Usage is only counted from `token_usage_record`. A rollout whose
//!   `token_count` running totals grow without any such record (the older
//!   way Codex reported usage) gets a `usage_not_recorded` warning.
//! - Texts (`include_text`): every message is written twice, as the model's
//!   history (`response_item/message`, with `developer` instructions and the
//!   context the app adds) and as an event (`item_completed`); the history
//!   copies are marked `is_copy`. `response_item/agent_message` carries
//!   messages between agents, `realtime_item/transcript_segment` voice
//!   transcripts; both are read for texts only, outside every metric.
//! - Tool inputs (`include_text`): a call's `arguments` / `input` strings,
//!   and the `item_completed` tool items: `CommandExecution` (argv, `cwd`,
//!   output, exit code, `{secs, nanos}` duration), `McpToolCall`
//!   (`server`, `tool`, `arguments`) and `FileChange` (`changes`: path ->
//!   change). A call always precedes its item; an item without one (id
//!   `exec-<uuid>`) is a tool a code-mode `exec` script ran.

use std::collections::{HashMap, HashSet, VecDeque};

use serde::Deserialize;
use serde_json::Value;

use crate::adapters::CodexInput;
use crate::diagnostics::{
    Severity, MALFORMED_LINE, MISSING_SESSION_META, MISSING_TIMESTAMP, ORPHAN_TOOL_RESULT,
    UNKNOWN_TRIGGER, USAGE_NOT_RECORDED,
};
use crate::format::{EntryClass, FormatCheck, FormatSpec, ObjectShape, Variants};
use crate::model;
use crate::reads::ReadAt;
use crate::session::{
    error_class, finish, lines, make_touch, normalized_target, provenance, tool_category,
    trim_ascii, ApiCallRow, At, CycleAcc, DeclaredCost, Envelope, Provenance, SessionOutput,
    TextRow, ToolCallRow, AGENT_CODEX,
};
use crate::util::{canonical_json, file_uri_path, sha256_hex};

#[derive(Deserialize)]
struct Rec {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    ordinal: Option<i64>,
    #[serde(default)]
    payload: Value,
}

struct Turn {
    acc: CycleAcc,
    trigger: Option<String>,
    has_prompt: bool,
    duration_ms: Option<i64>,
    ttft_ms: Option<i64>,
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr).and_then(Value::as_str)
}

fn int_at(v: &Value, ptr: &str) -> i64 {
    v.pointer(ptr).and_then(Value::as_i64).unwrap_or(0)
}

/// Text of `{type: <kind>, text}` parts, joined by newlines.
fn parts_text(parts: Option<&Value>, kind: &str) -> String {
    let mut s = String::new();
    for p in parts.and_then(Value::as_array).into_iter().flatten() {
        if p.get("type").and_then(Value::as_str) == Some(kind) {
            if let Some(t) = p.get("text").and_then(Value::as_str) {
                if !s.is_empty() {
                    s.push('\n');
                }
                s.push_str(t);
            }
        }
    }
    s
}

/// Claude Code's project directory name for a working directory: every
/// character other than an ASCII letter or digit becomes `-`.
pub fn project_slug(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn prompt_kind(trigger: Option<&str>, has_prompt: bool, thread: ThreadKind) -> &'static str {
    match trigger {
        Some("composer" | "remote_android" | "realtime" | "send_user_message_async_question") => {
            "chat"
        }
        Some(
            "automation_heartbeat_scheduled"
            | "goal"
            | "capacity_retry_automatic"
            | "capacity_retry_manual"
            | "resume_interrupted_task",
        ) => "automatic",
        Some("app_tool_send_message" | "app_tool_create_thread") => "agent",
        Some("guardian_review") => "review",
        Some(_) => "other",
        None => match thread {
            ThreadKind::Review => "review",
            ThreadKind::Spawned => "agent",
            ThreadKind::Root if has_prompt => "chat",
            ThreadKind::Root => "unknown",
        },
    }
}

const KNOWN_TRIGGERS: &[&str] = &[
    "composer",
    "remote_android",
    "realtime",
    "send_user_message_async_question",
    "automation_heartbeat_scheduled",
    "goal",
    "capacity_retry_automatic",
    "capacity_retry_manual",
    "resume_interrupted_task",
    "app_tool_send_message",
    "app_tool_create_thread",
    "guardian_review",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum ThreadKind {
    Root,
    Spawned,
    Review,
}

/// Tool name as grindstone reports it: MCP tools as `mcp__<server>__<tool>`
/// (as in Claude Code), other namespaced tools as `<namespace>.<name>`.
fn tool_name(name: &str, namespace: Option<&str>) -> String {
    match namespace {
        Some(ns) if ns.starts_with("mcp__") => format!("{ns}{name}"),
        Some(ns) if !ns.is_empty() => format!("{ns}.{name}"),
        _ => name.to_string(),
    }
}

/// Output text of a `*_call_output`: the string, or its text parts.
fn output_text(output: Option<&Value>) -> String {
    match output {
        Some(Value::String(s)) => s.clone(),
        Some(v @ Value::Array(_)) => {
            let mut s = parts_text(Some(v), "input_text");
            if s.is_empty() {
                s = parts_text(Some(v), "text");
            }
            s
        }
        _ => String::new(),
    }
}

/// sha256 of a call's input: `arguments` that parse as JSON in canonical
/// form, any other string (a custom tool's `input`, free text) as it is.
fn input_sha256(call: &Value) -> Option<String> {
    let form = match (call.get("arguments"), call.get("input")) {
        (Some(Value::String(s)), _) => match serde_json::from_str::<Value>(s) {
            Ok(v) => canonical_json(&v),
            Err(_) => s.clone(),
        },
        (Some(v), _) => canonical_json(v),
        (None, Some(Value::String(s))) => s.clone(),
        (None, Some(v)) => canonical_json(v),
        (None, None) => return None,
    };
    Some(sha256_hex(form.as_bytes()))
}

/// Derive one rollout. What it holds beyond [`FORMAT`] goes to `check`.
pub fn derive(input: &CodexInput<'_>, check: &mut FormatCheck) -> SessionOutput {
    let CodexInput {
        transcript,
        session_id_hint,
        include_text,
    } = *input;
    let mut out = SessionOutput::default();

    // first pass over the first line: the thread's own session_meta
    let mut meta: Option<Value> = None;
    for line in lines(transcript.bytes) {
        let trimmed = trim_ascii(line.bytes);
        if trimmed.is_empty() {
            continue;
        }
        let here = provenance(transcript.path, &line);
        if let Ok(rec) = serde_json::from_slice::<Rec>(trimmed) {
            if rec.kind.as_deref() == Some("session_meta") {
                check.object("session_meta", &rec.payload, &here);
                if let Some(v) = str_at(&rec.payload, "/cli_version") {
                    check.version(v, &here);
                }
                meta = Some(rec.payload);
            }
        }
        if meta.is_none() {
            check.note(MISSING_SESSION_META, "", &here);
        }
        break;
    }
    let meta = meta.unwrap_or(Value::Null);
    let own_id = str_at(&meta, "/id")
        .or_else(|| str_at(&meta, "/session_id"))
        .unwrap_or(session_id_hint)
        .to_string();
    let session_id = own_id.as_str();
    // a fork's copied parent history comes before this ordinal
    let skip_before = meta
        .get("forked_from_id")
        .and_then(|_| meta.get("subagent_history_start_ordinal"))
        .and_then(Value::as_i64);
    let thread = if meta.pointer("/source/subagent/thread_spawn").is_some() {
        ThreadKind::Spawned
    } else if str_at(&meta, "/thread_source") == Some("guardian_review")
        || meta.pointer("/source/subagent").is_some()
    {
        ThreadKind::Review
    } else {
        ThreadKind::Root
    };
    let parent_session_id = str_at(&meta, "/parent_thread_id")
        .or_else(|| str_at(&meta, "/source/subagent/thread_spawn/parent_thread_id"))
        .or_else(|| str_at(&meta, "/forked_from_id"))
        .map(String::from);
    let cwd = str_at(&meta, "/cwd").map(String::from);
    let project = cwd.as_deref().map_or("unknown".to_string(), project_slug);

    let mut models: Vec<String> = Vec::new();
    let (mut start_ts, mut end_ts): (Option<i64>, Option<i64>) = (None, None);
    let mut turns: Vec<Turn> = Vec::new();
    let mut turn_index: HashMap<String, usize> = HashMap::new();
    let mut turn_model: Vec<(Option<String>, Option<String>)> = Vec::new(); // per turn: model, effort
    let mut turn_cwd: HashMap<usize, String> = HashMap::new(); // per turn: turn_context.cwd
    let mut current: Option<usize> = None;
    let mut tool_index: HashMap<String, usize> = HashMap::new();
    let mut tool_target: Vec<(String, String)> = Vec::new();
    let mut touch_entry_idx: Vec<usize> = Vec::new();
    // tool calls and assistant messages since the last usage record
    let (mut window_tools, mut window_texts) = (0i32, 0i32);
    let mut record_idx = 0usize;
    // running usage totals of `token_count` events: the first one and where
    // they first grew (usage reported without a token_usage_record)
    let mut first_total: Option<i64> = None;
    let mut total_grew: Option<Provenance> = None;
    // call ids so far, for the tool items without a call of their own
    let mut calls: HashSet<String> = HashSet::new();

    for line in lines(transcript.bytes) {
        let trimmed = trim_ascii(line.bytes);
        if trimmed.is_empty() {
            continue;
        }
        let here = provenance(transcript.path, &line);
        let rec: Rec = match serde_json::from_slice(trimmed) {
            Ok(r) => r,
            Err(e) => {
                out.skipped_lines += 1;
                check.note(MALFORMED_LINE, error_class(&e), &here);
                continue;
            }
        };
        record_idx += 1;
        let kind = rec.kind.as_deref().unwrap_or("<none>");
        if kind == "session_meta" {
            continue; // the own one was read above; others are a fork's parent
        }
        let p = &rec.payload;
        let full = record_type(kind, p);
        if skip_before.is_some_and(|s| rec.ordinal.is_some_and(|o| o < s)) {
            // a fork's copy of its parent's history: no metrics, but its
            // texts and tool inputs, marked as inherited
            if include_text {
                let ts = rec.timestamp.as_deref().and_then(crate::util::parse_ts_ms);
                let at = (session_id, None, ts.unwrap_or(0), true, &here);
                content(&mut out, &mut calls, at, &full, p, trimmed, line.no);
            }
            continue;
        }
        match check.entry_type(&full, &here) {
            EntryClass::Modeled => {}
            EntryClass::Known => {
                if full == "event_msg/token_count" {
                    let total = p
                        .pointer("/info/total_token_usage/total_tokens")
                        .and_then(Value::as_i64);
                    if let Some(total) = total {
                        let first = *first_total.get_or_insert(total);
                        if total > first && total_grew.is_none() {
                            total_grew = Some(here.clone());
                        }
                    }
                }
                continue;
            }
            EntryClass::Unknown => continue,
        }
        observe(check, &full, p, &here);
        let ts = rec.timestamp.as_deref().and_then(crate::util::parse_ts_ms);
        if TEXT_ONLY.contains(&full.as_str()) {
            // read for its texts only: no metric, not even the session's
            // span, sees it
            if include_text {
                let cycle_id = current.map(|i| turns[i].acc.cycle_id.clone());
                let at = (session_id, cycle_id, ts.unwrap_or(0), false, &here);
                content(&mut out, &mut calls, at, &full, p, trimmed, line.no);
            }
            continue;
        }
        let Some(t) = ts else {
            check.note(MISSING_TIMESTAMP, &full, &here);
            continue;
        };
        start_ts = Some(start_ts.map_or(t, |s: i64| s.min(t)));
        end_ts = Some(end_ts.map_or(t, |e: i64| e.max(t)));
        let turn_of = |id: Option<&str>, current: Option<usize>| {
            id.and_then(|id| turn_index.get(id).copied()).or(current)
        };

        // opens a turn for a prompt that arrives outside one (older rollouts)
        let mut open_turn = |turns: &mut Vec<Turn>,
                             turn_model: &mut Vec<(Option<String>, Option<String>)>,
                             turn_index: &mut HashMap<String, usize>,
                             id: String,
                             trigger: Option<String>|
         -> usize {
            if let Some(&i) = turn_index.get(&id) {
                return i;
            }
            let mut cycle_id = format!("{session_id}:{id}");
            if turns.iter().any(|t| t.acc.cycle_id == cycle_id) {
                cycle_id = format!("{cycle_id}#{}", turns.len());
            }
            if let Some(tr) = trigger.as_deref() {
                if !KNOWN_TRIGGERS.contains(&tr) {
                    check.note(UNKNOWN_TRIGGER, tr, &here);
                }
            }
            turns.push(Turn {
                acc: CycleAcc {
                    prompt_id: id.clone(),
                    cycle_id,
                    prompt_ts: t,
                    prompt_kind: "unknown",
                    prompt_chars: 0,
                    prompt_sha256: String::new(),
                    first_response_ts: None,
                    last_ts: t,
                    interrupted: false,
                    n_sidechains: 0,
                    sidechain_tool_calls: 0,
                    last_error_by_target: HashMap::new(),
                    source: here.clone(),
                },
                trigger,
                has_prompt: false,
                duration_ms: None,
                ttft_ms: None,
            });
            turn_model.push((None, None));
            turn_index.insert(id, turns.len() - 1);
            turns.len() - 1
        };

        match full.as_str() {
            "event_msg/task_started" => {
                let id = str_at(p, "/turn_id")
                    .map(String::from)
                    .unwrap_or_else(|| format!("line-{}", line.no));
                let trigger = str_at(p, "/turn_attribution/turn_trigger").map(String::from);
                current = Some(open_turn(
                    &mut turns,
                    &mut turn_model,
                    &mut turn_index,
                    id,
                    trigger,
                ));
            }
            "turn_context" => {
                if let Some(i) = turn_of(str_at(p, "/turn_id"), current) {
                    let model = str_at(p, "/model").map(String::from);
                    if let Some(m) = &model {
                        if !models.contains(m) {
                            models.push(m.clone());
                        }
                    }
                    turn_model[i] = (model, str_at(p, "/effort").map(String::from));
                    if let Some(c) = str_at(p, "/cwd") {
                        turn_cwd.insert(i, c.to_string());
                    }
                }
            }
            "event_msg/task_complete" | "event_msg/turn_aborted" => {
                if let Some(i) = turn_of(str_at(p, "/turn_id"), current) {
                    let turn = &mut turns[i];
                    turn.acc.last_ts = turn.acc.last_ts.max(t);
                    if full == "event_msg/turn_aborted" {
                        turn.acc.interrupted = true;
                    }
                    turn.duration_ms = p.get("duration_ms").and_then(Value::as_i64);
                    turn.ttft_ms = p.get("time_to_first_token_ms").and_then(Value::as_i64);
                }
            }
            "event_msg/item_completed" | "event_msg/user_message" | "event_msg/agent_message" => {
                let item = if full == "event_msg/item_completed" {
                    p.get("item").unwrap_or(&Value::Null)
                } else {
                    p
                };
                let item_type = match full.as_str() {
                    "event_msg/user_message" => "UserMessage",
                    "event_msg/agent_message" => "AgentMessage",
                    _ => item.get("type").and_then(Value::as_str).unwrap_or(""),
                };
                let mut ti = turn_of(str_at(p, "/turn_id"), current);
                if item_type == "UserMessage" && ti.is_none() {
                    let id = format!("line-{}", line.no);
                    ti = Some(open_turn(
                        &mut turns,
                        &mut turn_model,
                        &mut turn_index,
                        id,
                        None,
                    ));
                    current = ti;
                }
                if let Some(i) = ti {
                    turns[i].acc.last_ts = turns[i].acc.last_ts.max(t);
                }
                let cycle_id = ti.map(|i| turns[i].acc.cycle_id.clone());
                let event_uuid = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                match item_type {
                    "UserMessage" => {
                        let text = match item.get("content") {
                            Some(c) => parts_text(Some(c), "text"),
                            None => str_at(item, "/message").unwrap_or_default().to_string(),
                        };
                        if let Some(i) = ti {
                            let turn = &mut turns[i];
                            if !turn.has_prompt {
                                turn.has_prompt = true;
                                turn.acc.prompt_chars = text.chars().count() as i64;
                                turn.acc.prompt_sha256 = sha256_hex(text.as_bytes());
                            }
                        }
                    }
                    "AgentMessage" => {
                        if let Some(i) = ti {
                            let acc = &mut turns[i].acc;
                            acc.first_response_ts.get_or_insert(t);
                        }
                    }
                    "FileChange" => {
                        if let Some(Value::Object(changes)) = item.get("changes") {
                            for (path, change) in changes {
                                let op = match change.get("type").and_then(Value::as_str) {
                                    Some("add") => "add",
                                    Some("delete") => "delete",
                                    Some("update") => "update",
                                    _ => "change",
                                };
                                touch_entry_idx.push(record_idx);
                                out.file_touches.push(make_touch(
                                    session_id,
                                    cycle_id.clone(),
                                    t,
                                    path,
                                    op,
                                    include_text,
                                    &here,
                                ));
                            }
                        }
                        if let Some(&k) = tool_index.get(&event_uuid) {
                            match item.get("status").and_then(Value::as_str) {
                                Some("declined") => out.tool_calls[k].is_denied = true,
                                Some("failed") => out.tool_calls[k].is_error = true,
                                _ => {}
                            }
                        }
                    }
                    _ => {
                        // a command that ended well and printed files: the
                        // reads are the item's, whether it reports on a call
                        // or ran inside a code-mode script
                        let script = shell_script(item.get("command"))
                            .filter(|_| item_type == "CommandExecution" && ended_well(item));
                        if let Some(script) = script {
                            let call = tool_index.get(&event_uuid).map(|&k| &out.tool_calls[k]);
                            let ran_in = str_at(item, "/cwd")
                                .map(file_uri_path)
                                .or_else(|| call.and_then(|tc| tc.cwd.clone()))
                                .or_else(|| ti.and_then(|i| turn_cwd.get(&i).cloned()))
                                .or_else(|| cwd.clone());
                            let id = match event_uuid.as_str() {
                                "" => format!("line-{}", line.no),
                                id => id.to_string(),
                            };
                            let at = ReadAt {
                                tool_call_id: &id,
                                session_id,
                                cycle_id: call
                                    .map_or(cycle_id.as_deref(), |tc| tc.cycle_id.as_deref()),
                                ts: call.map_or(t, |tc| tc.ts),
                                is_sidechain: false,
                                source: &here,
                                include_text,
                            };
                            at.command(&mut out.file_reads, &script, ran_in.as_deref());
                        }
                        // the item reporting how a tool call ended
                        if let Some(&k) = tool_index.get(&event_uuid) {
                            let failed = item.get("status").and_then(Value::as_str)
                                == Some("failed")
                                || item.get("error").is_some_and(|e| !e.is_null())
                                || item.pointer("/result/isError").and_then(Value::as_bool)
                                    == Some(true);
                            let tc = &mut out.tool_calls[k];
                            if failed {
                                tc.is_error = true;
                            }
                            // a command item states its status and where it ran
                            if let Some(code) = item.get("exit_code").and_then(Value::as_i64) {
                                tc.exit_code = i32::try_from(code).ok();
                            }
                            if let Some(c) = str_at(item, "/cwd") {
                                tc.cwd = Some(file_uri_path(c));
                            }
                        }
                    }
                }
            }
            "response_item/function_call" | "response_item/custom_tool_call" => {
                let ti = current;
                let name = tool_name(
                    str_at(p, "/name").unwrap_or_default(),
                    str_at(p, "/namespace"),
                );
                let call_id = str_at(p, "/call_id")
                    .map(String::from)
                    .unwrap_or_else(|| format!("line-{}", line.no));
                let raw_input = str_at(p, "/arguments")
                    .or_else(|| str_at(p, "/input"))
                    .unwrap_or_default();
                let parsed: Option<Value> = serde_json::from_str(raw_input).ok();
                let target = normalized_target(&name, parsed.as_ref(), raw_input);
                let key = (name.clone(), target);
                let retry_of = ti
                    .and_then(|i| turns[i].acc.last_error_by_target.get(&key))
                    .map(|&k| out.tool_calls[k].tool_call_id.clone());
                if let Some(i) = ti {
                    turns[i].acc.last_ts = turns[i].acc.last_ts.max(t);
                    if name == "collaboration.spawn_agent" {
                        turns[i].acc.n_sidechains += 1;
                    }
                }
                window_tools += 1;
                tool_index.insert(call_id.clone(), out.tool_calls.len());
                tool_target.push(key);
                out.tool_calls.push(ToolCallRow {
                    tool_call_id: call_id,
                    session_id: session_id.to_string(),
                    cycle_id: ti.map(|i| turns[i].acc.cycle_id.clone()),
                    event_uuid: str_at(p, "/id").unwrap_or_default().to_string(),
                    ts: t,
                    tool_category: tool_category(&name),
                    tool_name: name,
                    is_sidechain: false,
                    duration_ms: None,
                    input_bytes: raw_input.len() as i64,
                    result_bytes: 0,
                    is_error: false,
                    is_denied: false,
                    is_interrupted: false,
                    retry_of,
                    source: here.clone(),
                    cwd: ti
                        .and_then(|i| turn_cwd.get(&i).cloned())
                        .or_else(|| cwd.clone()),
                    exit_code: None,
                    input_sha256: input_sha256(p),
                    result_sha256: None,
                    result_source: None,
                });
            }
            "response_item/function_call_output" | "response_item/custom_tool_call_output" => {
                // outputs without a call id are app-injected context, not results
                let Some(call_id) = str_at(p, "/call_id") else {
                    continue; // no texts or tool inputs either
                };
                let Some(&k) = tool_index.get(call_id) else {
                    check.note(ORPHAN_TOOL_RESULT, "", &here);
                    continue;
                };
                let output = p.get("output");
                let tc = &mut out.tool_calls[k];
                tc.result_sha256 = Some(sha256_hex(output_text(output).as_bytes()));
                tc.result_source = Some("transcript");
                tc.duration_ms = Some((t - tc.ts).max(0));
                tc.result_bytes = output
                    .map(|o| serde_json::to_string(o).map(|s| s.len()).unwrap_or(0))
                    .unwrap_or(0) as i64;
                // code-mode scripts report failure only in their output
                if tc.tool_name == "exec" && output_text(output).contains("Script failed") {
                    tc.is_error = true;
                }
                let (is_bad, ci) = (tc.is_error || tc.is_denied, tc.cycle_id.clone());
                if let Some(i) = ci.and_then(|c| turns.iter().position(|t| t.acc.cycle_id == c)) {
                    let key = tool_target[k].clone();
                    if is_bad {
                        turns[i].acc.last_error_by_target.insert(key, k);
                    } else {
                        turns[i].acc.last_error_by_target.remove(&key);
                    }
                    turns[i].acc.last_ts = turns[i].acc.last_ts.max(t);
                }
            }
            "response_item/message" => {
                if str_at(p, "/role") == Some("assistant") {
                    window_texts += 1;
                    if let Some(i) = current {
                        turns[i].acc.first_response_ts.get_or_insert(t);
                    }
                }
            }
            "response_item/reasoning" => {} // texts only (below)
            "token_usage_record" => {
                let ti = turn_of(str_at(p, "/turn_id"), current);
                if let Some(i) = ti {
                    turns[i].acc.last_ts = turns[i].acc.last_ts.max(t);
                }
                let u = p.get("usage").unwrap_or(&Value::Null);
                let cached = int_at(u, "/cached_input_tokens");
                let (model_name, effort) = ti.map_or((None, None), |i| turn_model[i].clone());
                out.api_calls.push(ApiCallRow {
                    request_id: str_at(p, "/response_id")
                        .map(String::from)
                        .unwrap_or_else(|| format!("line-{}", line.no)),
                    session_id: session_id.to_string(),
                    cycle_id: ti.map(|i| turns[i].acc.cycle_id.clone()),
                    ts: t,
                    model: model_name.unwrap_or_else(|| "unknown".into()),
                    effort,
                    service_tier: None,
                    speed: None,
                    stop_reason: "unknown".into(),
                    input_tokens: (int_at(u, "/input_tokens") - cached).max(0),
                    output_tokens: int_at(u, "/output_tokens"),
                    cache_read_tokens: cached,
                    cache_write_tokens: int_at(u, "/cache_write_input_tokens"),
                    cache_write_1h_tokens: 0,
                    cache_write_5m_tokens: 0,
                    thinking_tokens: int_at(u, "/reasoning_output_tokens"),
                    n_tool_uses: window_tools,
                    n_text_blocks: window_texts,
                    n_entries: 1,
                    source: here.clone(),
                    message_id: None,
                });
                (window_tools, window_texts) = (0, 0);
            }
            _ => unreachable!("{full} is modeled"),
        }
        if include_text {
            // the cycle a text joins: its turn, else the current one (a
            // prompt arriving outside a turn has just opened one)
            let ti = str_at(p, "/turn_id")
                .and_then(|id| turn_index.get(id).copied())
                .or(current);
            let cycle_id = ti.map(|i| turns[i].acc.cycle_id.clone());
            let at = (session_id, cycle_id, t, false, &here);
            content(&mut out, &mut calls, at, &full, p, trimmed, line.no);
        }
    }
    if include_text {
        mark_copies(&mut out.texts);
    }

    // per-turn facts that are only known once the turn is complete
    let mut cycles = Vec::with_capacity(turns.len());
    for turn in turns {
        let mut acc = turn.acc;
        acc.prompt_kind = prompt_kind(turn.trigger.as_deref(), turn.has_prompt, thread);
        if let Some(d) = turn.duration_ms {
            acc.last_ts = acc.prompt_ts + d.max(0);
        }
        if let Some(ttft) = turn.ttft_ms {
            acc.first_response_ts = Some(acc.prompt_ts + ttft.max(0));
        }
        if !turn.has_prompt {
            acc.prompt_sha256 = sha256_hex(b"");
        }
        cycles.push(acc);
    }

    if let (Some(at), true) = (&total_grew, out.api_calls.is_empty()) {
        check.note(USAGE_NOT_RECORDED, "event_msg/token_count", at);
    }
    finish(
        &mut out,
        &cycles,
        &touch_entry_idx,
        Envelope {
            session_id,
            project: &project,
            agent: AGENT_CODEX,
            parent_session_id,
            cwd,
            git_branch: str_at(&meta, "/git/branch").map(String::from),
            entrypoint: str_at(&meta, "/originator").map(String::from),
            cli_version: str_at(&meta, "/cli_version").map(String::from),
            models,
            start_ts,
            end_ts,
            declared: DeclaredCost::default(),
        },
    );
    out
}

/// Record types read only for their texts. The metrics skipped them before
/// the texts were read (they were `known`), so they stay outside the
/// metrics, the session's time span included.
const TEXT_ONLY: &[&str] = &[
    "realtime_item/transcript_segment",
    "response_item/agent_message",
];

/// The record type as [`FORMAT`] lists it: `<type>/<payload type>` for the
/// record types that wrap typed payloads, else the record type.
fn record_type(kind: &str, payload: &Value) -> String {
    match payload.get("type").and_then(Value::as_str) {
        Some(t) if matches!(kind, "event_msg" | "response_item" | "realtime_item") => {
            format!("{kind}/{t}")
        }
        _ => kind.to_string(),
    }
}

/// The text of a message's `content` parts of the given types, joined by
/// newlines; None when it has none or only empty ones.
fn message_text(content: Option<&Value>, kinds: &[&str]) -> Option<String> {
    let texts: Vec<&str> = content
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| {
            p.get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| kinds.contains(&t))
        })
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect();
    (!texts.iter().all(|t| t.is_empty())).then(|| texts.join("\n"))
}

/// A text written as a plain string field; None when absent or empty.
fn string_text(v: &Value, ptr: &str) -> Option<String> {
    str_at(v, ptr).filter(|s| !s.is_empty()).map(String::from)
}

/// The JSON text at `path` in a record line, as written.
fn raw_at<'l>(line: &'l [u8], path: &[&str]) -> Option<&'l str> {
    let mut cur = std::str::from_utf8(line).ok()?;
    for key in path {
        cur = model::raw_field(cur, key)?;
    }
    Some(cur)
}

/// The texts and tool inputs one record holds (`include_text`); `at` is
/// (session, cycle, timestamp, inherited, line), `calls` the call ids so
/// far. Message texts join a record's text parts by newlines, as one text.
fn content(
    out: &mut SessionOutput,
    calls: &mut HashSet<String>,
    at: (&str, Option<String>, i64, bool, &Provenance),
    full: &str,
    p: &Value,
    line: &[u8],
    line_no: i64,
) {
    let (session_id, cycle_id, ts, inherited, source) = at;
    let item = p.get("item").unwrap_or(&Value::Null);
    let record = if full == "event_msg/item_completed" {
        item
    } else {
        p
    };
    let at = At {
        session_id,
        cycle_id,
        event_uuid: str_at(record, "/id").unwrap_or_default().to_string(),
        ts,
        inherited,
        source,
    };
    let texts = &mut out.texts;
    let (kind, role, text) = match full {
        "event_msg/item_completed" => match item.get("type").and_then(Value::as_str) {
            Some("UserMessage") => ("prompt", Some("user"), item_text(item, "text")),
            Some("AgentMessage") => ("assistant_text", Some("assistant"), item_text(item, "Text")),
            Some(t @ ("CommandExecution" | "McpToolCall" | "FileChange")) => {
                let id = str_at(item, "/id")
                    .map(String::from)
                    .unwrap_or_else(|| format!("line-{line_no}"));
                let mut row = tool_item(&at, t, id, item, line);
                // Codex writes a call before the item reporting on it
                row.nested = !calls.contains(&row.tool_call_id);
                if row.nested && t == "CommandExecution" {
                    // no call output carries its result
                    if let Some(output) = str_at(item, "/aggregated_output") {
                        let (id, text) = (&row.tool_call_id, output.to_string());
                        at.tool_result(texts, "tool_result", None, id, text);
                    }
                }
                out.tool_inputs.push(row);
                return;
            }
            _ => return,
        },
        "event_msg/user_message" => ("prompt", Some("user"), string_text(p, "/message")),
        "event_msg/agent_message" => (
            "assistant_text",
            Some("assistant"),
            string_text(p, "/message"),
        ),
        "response_item/message" => (
            "message",
            str_at(p, "/role"),
            message_text(p.get("content"), &["text", "input_text", "output_text"]),
        ),
        "response_item/agent_message" => (
            "agent_message",
            Some("agent"),
            message_text(p.get("content"), &["input_text"]),
        ),
        "realtime_item/transcript_segment" => (
            "transcript_segment",
            str_at(p, "/role"),
            string_text(p, "/text"),
        ),
        "response_item/reasoning" => {
            let text = parts_text(p.get("summary"), "summary_text");
            ("thinking", None, (!text.is_empty()).then_some(text))
        }
        "response_item/function_call" | "response_item/custom_tool_call" => {
            let (wire, field) = match full {
                "response_item/function_call" => ("function_call", "arguments"),
                _ => ("custom_tool_call", "input"),
            };
            let call_id = str_at(p, "/call_id")
                .map(String::from)
                .unwrap_or_else(|| format!("line-{line_no}"));
            let name = str_at(p, "/name").unwrap_or_default();
            calls.insert(call_id.clone());
            let mut row = at.tool_input(call_id, wire);
            row.tool_name = Some(tool_name(name, str_at(p, "/namespace")));
            row.wire_name = str_at(p, "/name").map(String::from);
            row.input = model::input_text(p.get(field), || raw_at(line, &["payload", field]));
            if full == "response_item/function_call" && name == "exec_command" {
                let args: Option<Value> = row
                    .input
                    .as_deref()
                    .and_then(|a| serde_json::from_str(a).ok());
                if let Some(args) = args {
                    row.command = string_text(&args, "/cmd");
                    row.workdir = string_text(&args, "/workdir");
                }
            }
            out.tool_inputs.push(row);
            return;
        }
        "response_item/function_call_output" | "response_item/custom_tool_call_output" => {
            if let Some(call_id) = str_at(p, "/call_id") {
                let text = output_text(p.get("output"));
                at.tool_result(texts, "tool_result", None, call_id, text);
            }
            return;
        }
        _ => return,
    };
    if let Some(text) = text {
        at.text(texts, kind, role, None, text);
    }
}

/// An `item_completed` message's text: its `content` parts of `part` type,
/// else its `message` string (older items).
fn item_text(item: &Value, part: &str) -> Option<String> {
    match item.get("content") {
        Some(c) => message_text(Some(c), &[part]),
        None => string_text(item, "/message"),
    }
}

/// The input of an `item_completed` tool item: a command's argv, an MCP
/// call's arguments, a file change's paths (never its diffs or contents);
/// and how it ended.
fn tool_item(
    at: &At<'_>,
    item_type: &str,
    id: String,
    item: &Value,
    line: &[u8],
) -> crate::session::ToolInputRow {
    let mut row = item_input(at, item_type, id, item, line);
    row.exit_code = item
        .get("exit_code")
        .and_then(Value::as_i64)
        .and_then(|c| i32::try_from(c).ok());
    // `{secs, nanos}`
    row.duration_ms = item.get("duration").and_then(|d| {
        let secs = d.get("secs")?.as_i64()?;
        let nanos = d.get("nanos").and_then(Value::as_i64).unwrap_or(0);
        Some(secs * 1000 + nanos / 1_000_000)
    });
    row
}

fn item_input(
    at: &At<'_>,
    item_type: &str,
    id: String,
    item: &Value,
    line: &[u8],
) -> crate::session::ToolInputRow {
    let raw = |field: &str| raw_at(line, &["payload", "item", field]);
    match item_type {
        "CommandExecution" => {
            let mut row = at.tool_input(id, "command_execution");
            row.input = model::input_text(item.get("command"), || raw("command"));
            row.command = shell_script(item.get("command"));
            row.workdir = string_text(item, "/cwd").map(|c| file_uri_path(&c));
            row
        }
        "McpToolCall" => {
            let mut row = at.tool_input(id, "mcp_tool_call");
            let tool = str_at(item, "/tool").unwrap_or_default();
            row.tool_name = Some(match str_at(item, "/server") {
                Some(server) => format!("mcp__{server}__{tool}"),
                None => tool.to_string(),
            });
            row.wire_name = str_at(item, "/tool").map(String::from);
            row.input = model::input_text(item.get("arguments"), || raw("arguments"));
            row
        }
        _ => {
            let mut row = at.tool_input(id, "file_change");
            if let Some(Value::Object(changes)) = item.get("changes") {
                row.paths = changes.keys().cloned().collect();
            }
            row
        }
    }
}

/// Whether a command item ran to its end without an error: exit status 0,
/// or no status and `status` `completed`.
fn ended_well(item: &Value) -> bool {
    match item.get("exit_code").and_then(Value::as_i64) {
        Some(code) => code == 0,
        None => item.get("status").and_then(Value::as_str) == Some("completed"),
    }
}

/// The script of a `<shell> -c|-lc <script>` argv, the shape every command
/// item of Codex 0.158–0.166 has; None for any other.
fn shell_script(argv: Option<&Value>) -> Option<String> {
    match argv?.as_array()?.as_slice() {
        [Value::String(_), Value::String(flag), Value::String(script)]
            if matches!(flag.as_str(), "-c" | "-lc") =>
        {
            Some(script.clone())
        }
        _ => None,
    }
}

/// Flags each `message` text that repeats an `item_completed` message (a
/// `prompt` or `assistant_text` row) of the same rollout: same role, same
/// text, both inherited or neither, paired in file order whichever comes
/// first. Codex writes a message both as the model's history
/// (`response_item`) and as an event; history-only texts (context the app
/// adds, a fork's inherited replies) stay unflagged.
fn mark_copies(texts: &mut [TextRow]) {
    type Key<'t> = (bool, &'t str, &'t str);
    let mut originals: HashMap<Key, usize> = HashMap::new();
    let mut waiting: HashMap<Key, VecDeque<usize>> = HashMap::new();
    let mut copies = Vec::new();
    for (i, t) in texts.iter().enumerate() {
        let Some(role) = t.role.as_deref() else {
            continue;
        };
        let key = (t.is_inherited, role, t.text.as_str());
        match t.kind.as_str() {
            "prompt" | "assistant_text" => {
                match waiting.get_mut(&key).and_then(VecDeque::pop_front) {
                    Some(copy) => copies.push(copy),
                    None => *originals.entry(key).or_default() += 1,
                }
            }
            "message" if matches!(role, "user" | "assistant") => match originals.get_mut(&key) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    copies.push(i);
                }
                _ => waiting.entry(key).or_default().push_back(i),
            },
            _ => {}
        }
    }
    for i in copies {
        texts[i].is_copy = true;
    }
}

/// The format this adapter reads, as seen on real rollouts of Codex
/// 0.158.0-alpha.2–0.166.0-alpha.6 (2026-09-25 to 2026-11-08). Extend
/// `verified_max` and the lists after checking a newer CLI's rollouts; a
/// change in meaning needs a new adapter instead (see `crate::adapters`).
pub static FORMAT: FormatSpec = FormatSpec {
    id: "codex/0.158",
    agent: AGENT_CODEX,
    verified_min: "0.158.0-alpha.2",
    verified_max: "0.166.0-alpha.6",
    modeled: &[
        "event_msg/agent_message",
        "event_msg/item_completed",
        "event_msg/task_complete",
        "event_msg/task_started",
        "event_msg/turn_aborted",
        "event_msg/user_message",
        "realtime_item/transcript_segment",
        "response_item/agent_message",
        "response_item/custom_tool_call",
        "response_item/custom_tool_call_output",
        "response_item/function_call",
        "response_item/function_call_output",
        "response_item/message",
        "response_item/reasoning",
        "token_usage_record",
        "turn_context",
    ],
    known: &[
        "compacted",
        "event_msg/thread_settings_applied",
        "event_msg/token_count",
        "inter_agent_communication_metadata",
        "realtime_item/bem_item_promoted",
        "realtime_item/realtime_session_closed",
        "realtime_item/realtime_session_started",
        "response_item/additional_tools",
        "response_item/compaction",
        "response_item/configuration_update",
        "world_state",
    ],
    objects: OBJECTS,
    variants: VARIANTS,
};

static OBJECTS: &[ObjectShape] = &[
    ObjectShape {
        path: "event_msg/item_completed",
        known: &[
            "completed_at_ms",
            "item",
            "started_at_ms",
            "thread_id",
            "turn_id",
            "type",
        ],
        required: &["item"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "event_msg/item_completed.item.CommandExecution",
        known: &[
            "aggregated_output",
            "command",
            "cwd",
            "duration",
            "exit_code",
            "formatted_output",
            "id",
            "parsed_cmd",
            "plugin_id",
            "process_id",
            "script_path",
            "source",
            "status",
            "stderr",
            "stdout",
            "type",
        ],
        required: &["command"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "event_msg/item_completed.item.FileChange",
        known: &["changes", "id", "status", "stderr", "stdout", "type"],
        required: &["changes"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "event_msg/item_completed.item.McpToolCall",
        known: &[
            "actionName",
            "appName",
            "arguments",
            "connectorId",
            "duration",
            "error",
            "id",
            "linkId",
            "mcpAppResourceUri",
            "mcpAppUi",
            "pluginId",
            "readOnlyHint",
            "result",
            "server",
            "status",
            "tool",
            "type",
        ],
        required: &["arguments", "server", "tool"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "event_msg/task_complete",
        known: &[
            "completed_at",
            "duration_ms",
            "error",
            "last_agent_message",
            "root_turn_id",
            "started_at",
            "time_to_first_token_ms",
            "turn_id",
            "type",
        ],
        required: &[],
        counts: &["duration_ms", "time_to_first_token_ms"],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "event_msg/task_started",
        known: &[
            "collaboration_mode_kind",
            "model_context_window",
            "root_turn_id",
            "started_at",
            "turn_attribution",
            "turn_id",
            "type",
        ],
        required: &["turn_id"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "event_msg/turn_aborted",
        known: &[
            "completed_at",
            "duration_ms",
            "reason",
            "root_turn_id",
            "started_at",
            "turn_id",
            "type",
        ],
        required: &[],
        counts: &["duration_ms"],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "realtime_item/transcript_segment",
        known: &["id", "realtime_session_id", "role", "text", "type"],
        required: &["role", "text"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "response_item/agent_message",
        known: &[
            "author",
            "content",
            "id",
            "internal_chat_message_metadata_passthrough",
            "recipient",
            "type",
        ],
        required: &["content"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "response_item/custom_tool_call",
        known: &[
            "call_id",
            "encrypted_content",
            "id",
            "input",
            "internal_chat_message_metadata_passthrough",
            "name",
            "status",
            "type",
        ],
        required: &["call_id", "name"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "response_item/function_call",
        known: &[
            "arguments",
            "call_id",
            "encrypted_content",
            "id",
            "internal_chat_message_metadata_passthrough",
            "name",
            "namespace",
            "status",
            "type",
        ],
        required: &["call_id", "name"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "response_item/custom_tool_call_output",
        known: &[
            "call_id",
            "id",
            "internal_chat_message_metadata_passthrough",
            "name",
            "output",
            "type",
        ],
        required: &[],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "response_item/function_call_output",
        known: &[
            "call_id",
            "id",
            "internal_chat_message_metadata_passthrough",
            "name",
            "namespace",
            "output",
            "type",
        ],
        required: &[],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "response_item/reasoning",
        known: &[
            "content",
            "encrypted_content",
            "id",
            "internal_chat_message_metadata_passthrough",
            "summary",
            "type",
        ],
        required: &[],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "response_item/message",
        known: &[
            "content",
            "encrypted_content",
            "id",
            "internal_chat_message_metadata_passthrough",
            "phase",
            "role",
            "status",
            "type",
        ],
        required: &["role"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "session_meta",
        known: &[
            "agent_nickname",
            "agent_path",
            "base_instructions",
            "cli_version",
            "context_window",
            "creator_account_id",
            "creator_user_id",
            "cwd",
            "forked_from_id",
            "forked_from_ordinal_exclusive",
            "git",
            "history_base",
            "history_mode",
            "id",
            "model_provider",
            "multi_agent_version",
            "originator",
            "parent_thread_id",
            "runtime_workspace_roots",
            "session_id",
            "source",
            "subagent_history_start_ordinal",
            "thread_source",
            "timestamp",
        ],
        required: &["id"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "token_usage_record",
        known: &[
            "response_id",
            "root_turn_id",
            "session_id",
            "thread_id",
            "thread_token_usage",
            "turn_id",
            "turn_token_usage",
            "usage",
        ],
        required: &["response_id", "usage"],
        counts: &[],
        unknown: Severity::Info,
    },
    ObjectShape {
        path: "token_usage_record.usage",
        known: &[
            "cache_write_input_tokens",
            "cached_input_tokens",
            "input_tokens",
            "output_tokens",
            "reasoning_output_tokens",
            "total_tokens",
        ],
        required: &["input_tokens", "output_tokens"],
        counts: &[
            "cache_write_input_tokens",
            "cached_input_tokens",
            "input_tokens",
            "output_tokens",
            "reasoning_output_tokens",
            "total_tokens",
        ],
        unknown: Severity::Warning,
    },
    ObjectShape {
        path: "turn_context",
        known: &[
            "active_permission_profile",
            "approval_policy",
            "approvals_reviewer",
            "collaboration_mode",
            "comp_hash",
            "current_date",
            "cwd",
            "cyber_access_program",
            "disabled_plugin_ids",
            "effort",
            "file_system_sandbox_policy",
            "model",
            "multi_agent_version",
            "permission_profile",
            "personality",
            "realtime_active",
            "root_turn_id",
            "sandbox_policy",
            "summary",
            "timezone",
            "turn_id",
            "workspace_roots",
        ],
        required: &["model"],
        counts: &[],
        unknown: Severity::Info,
    },
];

static VARIANTS: &[Variants] = &[Variants {
    path: "event_msg/item_completed.item",
    known: &[
        "AgentMessage",
        "CollabAgentToolCall",
        "CommandExecution",
        "ContextCompaction",
        "Extension",
        "FileChange",
        "FunctionCallOutput",
        "ImageView",
        "McpToolCall",
        "Reasoning",
        "SubAgentActivity",
        "UserMessage",
        "WebSearch",
    ],
    unknown: Severity::Info,
}];

/// Compare one modeled record's payload with [`FORMAT`].
fn observe(check: &mut FormatCheck, full: &str, payload: &Value, at: &Provenance) {
    check.object(full, payload, at);
    match full {
        "token_usage_record" => {
            if let Some(u) = payload.get("usage").filter(|u| !u.is_null()) {
                check.object("token_usage_record.usage", u, at);
            }
        }
        "event_msg/item_completed" => {
            let tag = payload.pointer("/item/type").and_then(Value::as_str);
            check.variant("event_msg/item_completed.item", tag, at);
            // the tool items whose inputs `tool_inputs` holds
            if let (Some(t @ ("CommandExecution" | "FileChange" | "McpToolCall")), Some(item)) =
                (tag, payload.get("item"))
            {
                check.object(&format!("event_msg/item_completed.item.{t}"), item, at);
            }
        }
        _ => {}
    }
}
