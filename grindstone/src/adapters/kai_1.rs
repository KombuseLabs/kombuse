//! Kai microVM agent session transcripts (`kai/1`): `events.jsonl` in
//! `kai-agent-session/1` format (written by `kai`'s Claude SDK and `dsh`
//! wrappers), enriched with optional sibling metadata (`agent.json`,
//! `result.json`, `burst.json`, `manifest.json`).
//!
//! Supported layouts (discovered automatically or via `--glob`):
//! - Archived `bang` sessions:
//!   `<work>/sessions/<session_key>/runs/<run_id>/arms/<arm>/events.jsonl[.zst]`
//! - Raw `kai burst` storage:
//!   `<burst_id>/runs/<run_id>/result/<arm>/run/events.jsonl[.zst]`
//! - Standalone `kai agent run` / `redep`:
//!   `<run_dir>/events.jsonl[.zst]`
//!
//! `events.jsonl` records currently carry monotonically increasing `seq` numbers
//! without per-line wall timestamps; session start/end timestamps are read from
//! the companion run entry in `burst.json` / `manifest.json` together with
//! `agent.json`'s `vm.wall_ms` (or `ts_ms` on events when present). Missing
//! per-event timestamps are never fabricated; one `info`-level
//! `missing_timestamp` diagnostic records that run-level bounds were used.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::diagnostics::{self as diag, Severity};
use crate::format::{FormatCheck, FormatSpec};
use crate::reads::{Lines, ReadAt};
use crate::session::{
    error_class, finish, lines, make_touch, normalized_target, provenance, tool_category,
    trim_ascii, whole_file, ApiCallRow, At, CycleAcc, DeclaredCost, Envelope, Provenance,
    SessionOutput, ToolCallRow, TranscriptFile, AGENT_KAI, DENIAL_PATTERNS,
};
use crate::util::{canonical_json, parse_ts_ms, sha256_hex};

/// One Kai microVM agent run (`events.jsonl`) plus optional companion metadata.
#[derive(Clone, Copy, Debug)]
pub struct KaiInput<'a> {
    /// Fallback session id when neither `events.jsonl` nor `agent.json` names one.
    pub session_id_hint: &'a str,
    /// Project / audit work directory label (e.g. `anthropics-sandbox-runtime-council-assay`).
    pub project_hint: &'a str,
    /// Run directory id inside a burst (e.g. `"1"`), used to match `burst.json`'s `runs[]`.
    pub run_id_hint: Option<&'a str>,
    /// Main `kai-agent-session/1` JSONL stream (`events.jsonl[.zst]`).
    pub transcript: TranscriptFile<'a>,
    /// Sibling `agent.json` (`kai-agent-run/1`), if present.
    pub agent_meta: Option<TranscriptFile<'a>>,
    /// Sibling `result.json` (`kai-vm-run/1`), if present.
    pub vm_result: Option<TranscriptFile<'a>>,
    /// Burst-level `burst.json` (`kai-burst-result/1`), if present.
    pub burst_meta: Option<TranscriptFile<'a>>,
    /// Archive-level `manifest.json` (`bang-burst-session/1`), if present.
    pub manifest_meta: Option<TranscriptFile<'a>>,
    /// Also produce `texts` and `tool_inputs` rows and raw file paths.
    pub include_text: bool,
}

#[derive(Default)]
struct MetaContext {
    session_id: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    cli_version: Option<String>,
    git_branch: Option<String>,
    spend_scope: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    vm_wall_ms: Option<i64>,
    vm_outcome: Option<String>,
    agent_outcome: Option<String>,
    agent_reason: Option<String>,
    declared: DeclaredCost,
}

struct PendingCall {
    cycle_idx: Option<usize>,
    row_idx: usize,
    tool_call_id: String,
    tool_name: String,
    args: Option<Value>,
    target: String,
    source: Provenance,
    entry_idx: usize,
}

struct PendingApi {
    row_idx: usize,
}

pub fn derive(input: &KaiInput<'_>, check: &mut FormatCheck) -> SessionOutput {
    let mut out = SessionOutput::default();
    let meta = load_meta_context(input);

    let mut session_id = meta
        .session_id
        .clone()
        .unwrap_or_else(|| input.session_id_hint.to_string());
    let project = if !input.project_hint.is_empty() {
        input.project_hint.to_string()
    } else if let Some(scope) = meta.spend_scope.as_deref() {
        scope.split('/').nth(1).unwrap_or(scope).to_string()
    } else {
        "kai".to_string()
    };

    let mut harness = meta.harness.clone();
    let mut cli_version = meta.cli_version.clone();
    let mut cwd: Option<String> = None;
    let mut models: Vec<String> = Vec::new();
    if let Some(m) = meta.model.as_deref() {
        push_unique_model(&mut models, m);
    }

    // Track timestamps: prefer explicit per-event `ts_ms`, else run-level bounds from metadata.
    let mut event_start_ts: Option<i64> = None;
    let mut event_end_ts: Option<i64> = None;
    let mut any_event_ts = false;
    let mut saw_kai_format = false;
    let mut saw_terminal_close_or_result = false;

    let base_ts = meta.start_ms.unwrap_or(0);
    let mut cycles: Vec<CycleAcc> = Vec::new();
    let mut active_turn: Option<u64> = None;
    let mut touch_entry_idx: Vec<usize> = Vec::new();
    let mut pending_calls: HashMap<String, PendingCall> = HashMap::new();
    let mut api_by_msg_id: HashMap<String, PendingApi> = HashMap::new();
    let mut active_stream_msg: HashMap<String, String> = HashMap::new();
    let mut stream_final_usage: BTreeMap<String, Value> = BTreeMap::new();
    let mut entry_idx: usize = 0;
    // Per-step accumulators for DSH (`step_start` .. `step_end` -> ApiCallRow).
    let mut dsh_step_tool_uses: i32 = 0;
    let mut dsh_step_text_blocks: i32 = 0;
    let mut dsh_step_entries: i32 = 0;

    let ensure_cycle = |cycles: &mut Vec<CycleAcc>,
                        session_id: &str,
                        turn_no: u64,
                        ts: i64,
                        prompt_text: Option<&str>,
                        src: &Provenance| {
        if let Some(last) = cycles.last_mut() {
            if last.prompt_id == format!("turn-{turn_no}") {
                if let Some(txt) = prompt_text {
                    if last.prompt_chars == 0 && !txt.is_empty() {
                        last.prompt_chars = txt.chars().count() as i64;
                        last.prompt_sha256 = sha256_hex(txt.as_bytes());
                    }
                }
                return;
            }
        }
        let p_txt = prompt_text.unwrap_or("");
        let prompt_id = format!("turn-{turn_no}");
        let cycle_id = format!("{session_id}:t{turn_no}");
        cycles.push(CycleAcc {
            prompt_id,
            cycle_id,
            prompt_ts: ts,
            prompt_kind: "chat",
            prompt_chars: p_txt.chars().count() as i64,
            prompt_sha256: sha256_hex(p_txt.as_bytes()),
            first_response_ts: None,
            last_ts: ts,
            interrupted: false,
            n_sidechains: 0,
            sidechain_tool_calls: 0,
            last_error_by_target: HashMap::new(),
            source: src.clone(),
        });
    };

    for line in lines(input.transcript.bytes) {
        let trimmed = trim_ascii(line.bytes);
        if trimmed.is_empty() {
            continue;
        }
        let src = provenance(input.transcript.path, &line);
        let ev: Value = match serde_json::from_slice(trimmed) {
            Ok(Value::Object(map)) => Value::Object(map),
            Ok(_) => {
                out.skipped_lines += 1;
                check.note(diag::MALFORMED_LINE, "data", &src);
                continue;
            }
            Err(e) => {
                out.skipped_lines += 1;
                check.note(diag::MALFORMED_LINE, error_class(&e), &src);
                continue;
            }
        };

        if let Some(fmt) = ev.get("format").and_then(Value::as_str) {
            if let Some(ver) = fmt.strip_prefix("kai-agent-session/") {
                if !saw_kai_format && !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) {
                    saw_kai_format = true;
                    check.version(&format!("{ver}.0.0"), &src);
                }
            }
        }

        if let Some(sid) = ev
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if session_id == input.session_id_hint {
                session_id = sid.to_string();
            }
        }

        let ev_ts = ev
            .get("ts_ms")
            .and_then(Value::as_i64)
            .or_else(|| ev.get("ts").and_then(Value::as_str).and_then(parse_ts_ms));
        let ts = if let Some(t) = ev_ts {
            any_event_ts = true;
            event_start_ts = Some(event_start_ts.map_or(t, |cur| cur.min(t)));
            event_end_ts = Some(event_end_ts.map_or(t, |cur| cur.max(t)));
            t
        } else {
            base_ts
        };

        let turn_no = ev
            .get("turn")
            .and_then(Value::as_u64)
            .or(active_turn)
            .unwrap_or(1);
        if let Some(t) = ev.get("turn").and_then(Value::as_u64) {
            active_turn = Some(t);
        }

        let top_kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
        let payload = ev.get("payload").and_then(Value::as_object);
        let seq = ev
            .get("seq")
            .and_then(Value::as_u64)
            .unwrap_or(line.no as u64);

        match top_kind {
            "ready" => {
                if let Some(p) = payload {
                    if let Some(ag) = p.get("agent").and_then(Value::as_str) {
                        if harness.is_none() {
                            harness = Some(normalize_harness(ag));
                        }
                        if cli_version.is_none() {
                            if let Some(v) = p
                                .get(ag)
                                .or_else(|| p.get("version"))
                                .and_then(Value::as_str)
                            {
                                cli_version = Some(v.to_string());
                            }
                        }
                    }
                }
            }
            "closed" => {
                saw_terminal_close_or_result = true;
            }
            "interrupted" => {
                if let Some(c) = cycles.last_mut() {
                    c.interrupted = true;
                }
            }
            "artifact_outbox" => {
                ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                if ev_ts.is_some() {
                    if let Some(c) = cycles.last_mut() {
                        c.last_ts = c.last_ts.max(ts);
                    }
                }
                if let Some(p) = payload {
                    let slug = p
                        .get("slug")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown");
                    let status = p.get("status").and_then(Value::as_str).unwrap_or("unknown");
                    let rev = p.get("rev").and_then(Value::as_u64);
                    let file_count = p.get("file_count").and_then(Value::as_u64);
                    let total_bytes = p.get("total_bytes").and_then(Value::as_u64);
                    if !status.eq_ignore_ascii_case("accepted")
                        && !status.eq_ignore_ascii_case("ok")
                        && !status.eq_ignore_ascii_case("unknown")
                    {
                        let reason = p
                            .get("reason")
                            .or_else(|| p.get("error"))
                            .and_then(Value::as_str)
                            .unwrap_or(status);
                        check.note_as(
                            "kai_artifact_outbox_error",
                            &format!("{slug}: {reason}"),
                            Severity::Warning,
                            &src,
                        );
                    }
                    if input.include_text {
                        let mut summary = format!("slug={slug} status={status}");
                        if let Some(r) = rev {
                            summary.push_str(&format!(" rev={r}"));
                        }
                        if let Some(fc) = file_count {
                            summary.push_str(&format!(" files={fc}"));
                        }
                        if let Some(tb) = total_bytes {
                            summary.push_str(&format!(" bytes={tb}"));
                        }
                        let at = At {
                            session_id: &session_id,
                            cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                            event_uuid: format!("seq-{seq}"),
                            ts,
                            inherited: false,
                            source: &src,
                        };
                        at.text(
                            &mut out.texts,
                            "artifact_outbox",
                            Some("system"),
                            None,
                            summary,
                        );
                    }
                }
            }
            "outbox_skipped" | "outbox_rejected" => {
                ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                if ev_ts.is_some() {
                    if let Some(c) = cycles.last_mut() {
                        c.last_ts = c.last_ts.max(ts);
                    }
                }
                if top_kind == "outbox_rejected" {
                    let reason = payload
                        .and_then(|p| p.get("reason").and_then(Value::as_str))
                        .unwrap_or("rejected");
                    check.note_as("kai_artifact_outbox_error", reason, Severity::Warning, &src);
                }
            }
            "scratchpad_sync" | "scratchpad_rejected" => {
                ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                if ev_ts.is_some() {
                    if let Some(c) = cycles.last_mut() {
                        c.last_ts = c.last_ts.max(ts);
                    }
                }
                if top_kind == "scratchpad_rejected" {
                    let reason = payload
                        .and_then(|p| p.get("reason").and_then(Value::as_str))
                        .unwrap_or("rejected");
                    check.note_as("kai_scratchpad_rejected", reason, Severity::Warning, &src);
                } else if input.include_text {
                    if let Some(p) = payload {
                        let accepted = p.get("accepted_count").and_then(Value::as_u64).unwrap_or(0);
                        let skipped = p.get("skipped_count").and_then(Value::as_u64).unwrap_or(0);
                        let total_files = p
                            .get("total_files")
                            .and_then(Value::as_u64)
                            .unwrap_or(accepted);
                        let paths: Vec<&str> = p
                            .get("files")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|item| item.get("path").and_then(Value::as_str))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let summary = format!(
                            "accepted={accepted} skipped={skipped} total_files={total_files} paths={}",
                            paths.join(",")
                        );
                        let at = At {
                            session_id: &session_id,
                            cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                            event_uuid: format!("seq-{seq}"),
                            ts,
                            inherited: false,
                            source: &src,
                        };
                        at.text(
                            &mut out.texts,
                            "scratchpad_sync",
                            Some("system"),
                            None,
                            summary,
                        );
                    }
                }
            }
            "error" => {
                let detail = payload
                    .and_then(|p| {
                        p.get("message")
                            .or_else(|| p.get("error"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("producer_error");
                check.note_as("kai_producer_error", detail, Severity::Warning, &src);
            }
            "result" => {
                saw_terminal_close_or_result = true;
                ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                if let Some(p) = payload {
                    if p.get("is_error").and_then(Value::as_bool) == Some(true)
                        || p.get("subtype").and_then(Value::as_str) == Some("error")
                    {
                        if let Some(c) = cycles.last_mut() {
                            c.interrupted = true;
                        }
                        let detail = p
                            .get("terminal_reason")
                            .and_then(Value::as_str)
                            .or_else(|| p.get("subtype").and_then(Value::as_str))
                            .unwrap_or("error");
                        check.note_as("kai_turn_error", detail, Severity::Warning, &src);
                    }
                    if input.include_text {
                        if let Some(res_txt) = p.get("result").and_then(Value::as_str) {
                            if !res_txt.trim().is_empty() {
                                let at = At {
                                    session_id: &session_id,
                                    cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                                    event_uuid: format!("seq-{seq}"),
                                    ts,
                                    inherited: false,
                                    source: &src,
                                };
                                at.text(
                                    &mut out.texts,
                                    "result",
                                    Some("assistant"),
                                    None,
                                    res_txt.to_string(),
                                );
                            }
                        }
                    }
                }
            }
            "event" => {
                let Some(p) = payload else {
                    continue;
                };
                let ptype = p.get("type").and_then(Value::as_str).unwrap_or("");
                match ptype {
                    "stream_event" => {
                        // Capture final output_tokens from message_delta for Claude SDK streams
                        if let Some(wire) = p.get("event").and_then(Value::as_object) {
                            let lane = p
                                .get("parent_tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let api_msg_id = p
                                .get("api_message_id")
                                .and_then(Value::as_str)
                                .map(String::from);
                            match wire.get("type").and_then(Value::as_str) {
                                Some("message_start") => {
                                    if let Some(id) = api_msg_id.or_else(|| {
                                        wire.get("message")
                                            .and_then(|m| m.get("id"))
                                            .and_then(Value::as_str)
                                            .map(String::from)
                                    }) {
                                        active_stream_msg.insert(lane, id);
                                    }
                                }
                                Some("message_delta") => {
                                    let msg_id = api_msg_id
                                        .or_else(|| active_stream_msg.get(&lane).cloned());
                                    if let (Some(id), Some(usage)) = (msg_id, wire.get("usage")) {
                                        if usage.is_object() {
                                            stream_final_usage.insert(id, usage.clone());
                                        }
                                    }
                                }
                                Some("message_stop") => {
                                    active_stream_msg.remove(&lane);
                                }
                                _ => {}
                            }
                        }
                    }
                    "system" => {
                        if p.get("subtype").and_then(Value::as_str) == Some("init") {
                            if cwd.is_none() {
                                if let Some(c) = p.get("cwd").and_then(Value::as_str) {
                                    if !c.is_empty() {
                                        cwd = Some(c.to_string());
                                    }
                                }
                            }
                            if cli_version.is_none() {
                                if let Some(v) =
                                    p.get("claude_code_version").and_then(Value::as_str)
                                {
                                    if !v.is_empty() {
                                        cli_version = Some(v.to_string());
                                    }
                                }
                            }
                            if let Some(m) = p.get("model").and_then(Value::as_str) {
                                push_unique_model(&mut models, m);
                            }
                        }
                    }
                    "session" => {
                        if let Some(c) = p.get("cwd").and_then(Value::as_str) {
                            if !c.is_empty() {
                                cwd = Some(c.to_string());
                            }
                        }
                        ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                    }
                    "status" => {
                        let phase = p.get("phase").and_then(Value::as_str).unwrap_or("");
                        if phase == "turn_start" {
                            let t = p.get("turn").and_then(Value::as_u64).unwrap_or(turn_no);
                            active_turn = Some(t);
                            ensure_cycle(&mut cycles, &session_id, t, ts, None, &src);
                        } else if phase == "step_start" {
                            ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                            dsh_step_tool_uses = 0;
                            dsh_step_text_blocks = 0;
                            dsh_step_entries = 0;
                        } else if phase == "step_end" {
                            ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                            if let Some(u) = p.get("usage").and_then(Value::as_object) {
                                let step_no = p.get("step").and_then(Value::as_u64).unwrap_or(seq);
                                let model_name = models
                                    .first()
                                    .cloned()
                                    .unwrap_or_else(|| "unknown".to_string());
                                let in_tok = u64_field(Some(u), "inputTokens");
                                let out_tok = u64_field(Some(u), "outputTokens");
                                let cr_tok = u64_field(Some(u), "cacheReadTokens");
                                let cw_tok = u64_field(Some(u), "cacheWriteTokens");
                                let think_tok = u64_field(Some(u), "thinkingTokens")
                                    .max(u64_field(Some(u), "reasoningTokens"));
                                let stop_reason = if dsh_step_tool_uses > 0 {
                                    "tool_use"
                                } else {
                                    "end_turn"
                                };
                                out.api_calls.push(ApiCallRow {
                                    request_id: format!("dsh-t{turn_no}-s{step_no}-seq{seq}"),
                                    session_id: session_id.clone(),
                                    cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                                    ts,
                                    model: model_name,
                                    effort: meta.effort.clone(),
                                    service_tier: None,
                                    speed: None,
                                    stop_reason: stop_reason.to_string(),
                                    input_tokens: in_tok as i64,
                                    output_tokens: out_tok as i64,
                                    cache_read_tokens: cr_tok as i64,
                                    cache_write_tokens: cw_tok as i64,
                                    cache_write_1h_tokens: 0,
                                    cache_write_5m_tokens: 0,
                                    thinking_tokens: think_tok as i64,
                                    n_tool_uses: dsh_step_tool_uses,
                                    n_text_blocks: dsh_step_text_blocks,
                                    n_entries: dsh_step_entries.max(1),
                                    source: src,
                                    message_id: None,
                                });
                            }
                            dsh_step_tool_uses = 0;
                            dsh_step_text_blocks = 0;
                            dsh_step_entries = 0;
                        } else if phase == "turn_end" {
                            if let Some(reason_kind) = p
                                .get("reason")
                                .and_then(|r| r.get("kind"))
                                .and_then(Value::as_str)
                            {
                                if reason_kind == "completed" {
                                    saw_terminal_close_or_result = true;
                                } else if reason_kind == "error" || reason_kind == "aborted" {
                                    if let Some(c) = cycles.last_mut() {
                                        c.interrupted = true;
                                    }
                                    check.note_as(
                                        "kai_turn_error",
                                        reason_kind,
                                        Severity::Warning,
                                        &src,
                                    );
                                }
                            }
                        } else if phase == "error" || phase == "failed" || p.get("error").is_some()
                        {
                            let detail = p
                                .get("reason")
                                .and_then(|r| r.get("error"))
                                .and_then(|e| e.get("message"))
                                .and_then(Value::as_str)
                                .or_else(|| p.get("error").and_then(Value::as_str))
                                .unwrap_or("status_error");
                            check.note_as("kai_status_error", detail, Severity::Warning, &src);
                        }
                    }
                    "final" => {
                        ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                        if let Some(reason_kind) = p
                            .get("reason")
                            .and_then(|r| r.get("kind"))
                            .and_then(Value::as_str)
                        {
                            if reason_kind == "completed" {
                                saw_terminal_close_or_result = true;
                            } else if reason_kind == "error" || reason_kind == "aborted" {
                                if let Some(c) = cycles.last_mut() {
                                    c.interrupted = true;
                                }
                            }
                        } else {
                            saw_terminal_close_or_result = true;
                        }
                    }
                    // ---- Claude SDK: user prompt & tool_result blocks ----
                    "user" => {
                        let msg = p.get("message").and_then(Value::as_object);
                        let content = msg.and_then(|m| m.get("content"));
                        if let Some(prompt_str) = content.and_then(Value::as_str) {
                            ensure_cycle(
                                &mut cycles,
                                &session_id,
                                turn_no,
                                ts,
                                Some(prompt_str),
                                &src,
                            );
                            if input.include_text && !prompt_str.is_empty() {
                                let at = At {
                                    session_id: &session_id,
                                    cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                                    event_uuid: format!("seq-{seq}"),
                                    ts,
                                    inherited: false,
                                    source: &src,
                                };
                                at.text(
                                    &mut out.texts,
                                    "prompt",
                                    Some("user"),
                                    None,
                                    prompt_str.to_string(),
                                );
                            }
                        } else if let Some(blocks) = content.and_then(Value::as_array) {
                            ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                            for (bidx, block) in blocks.iter().enumerate() {
                                if block.get("type").and_then(Value::as_str) != Some("tool_result")
                                {
                                    continue;
                                }
                                let call_id = block
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let result_text = extract_content_text(block.get("content"));
                                let is_err = block
                                    .get("is_error")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let exit_code = if is_err {
                                    parse_claude_exit_code(&result_text)
                                } else {
                                    None
                                };
                                apply_tool_result(
                                    &mut out,
                                    &mut cycles,
                                    &mut pending_calls,
                                    &mut touch_entry_idx,
                                    &session_id,
                                    call_id,
                                    &result_text,
                                    is_err,
                                    exit_code,
                                    ts,
                                    ev_ts.is_some(),
                                    cwd.as_deref(),
                                    input.include_text,
                                    &src,
                                    format!("seq-{seq}"),
                                    Some(bidx),
                                    check,
                                );
                            }
                        }
                        entry_idx += 1;
                    }
                    // ---- Claude SDK: assistant message (deduplicated by message.id) ----
                    "assistant" => {
                        ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                        if let Some(c) = cycles.last_mut() {
                            if c.first_response_ts.is_none() {
                                c.first_response_ts = Some(ts);
                            }
                            c.last_ts = c.last_ts.max(ts);
                        }
                        let cycle_idx = cycles.len().checked_sub(1);
                        let cycle_id = cycles.last().map(|c| c.cycle_id.clone());

                        if let Some(msg) = p.get("message").and_then(Value::as_object) {
                            let model_name = msg
                                .get("model")
                                .and_then(Value::as_str)
                                .map(String::from)
                                .unwrap_or_else(|| {
                                    models
                                        .first()
                                        .cloned()
                                        .unwrap_or_else(|| "unknown".to_string())
                                });
                            if model_name != "unknown" {
                                push_unique_model(&mut models, &model_name);
                            }
                            let msg_id = msg
                                .get("id")
                                .and_then(Value::as_str)
                                .map(String::from)
                                .unwrap_or_else(|| format!("seq-{seq}"));
                            let stop_reason = msg
                                .get("stop_reason")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let usage = msg.get("usage").and_then(Value::as_object);
                            let in_tok = u64_field(usage, "input_tokens");
                            let out_tok = u64_field(usage, "output_tokens");
                            let cr_tok = u64_field(usage, "cache_read_input_tokens");
                            let cw_tok = u64_field(usage, "cache_creation_input_tokens");
                            let cw_5m = usage
                                .and_then(|u| u.get("cache_creation"))
                                .and_then(Value::as_object)
                                .map_or(0, |c| u64_field(Some(c), "ephemeral_5m_input_tokens"));
                            let cw_1h = usage
                                .and_then(|u| u.get("cache_creation"))
                                .and_then(Value::as_object)
                                .map_or(0, |c| u64_field(Some(c), "ephemeral_1h_input_tokens"));
                            let think_tok = usage
                                .and_then(|u| u.get("output_tokens_details"))
                                .and_then(Value::as_object)
                                .map_or(0, |d| u64_field(Some(d), "thinking_tokens"));

                            let mut n_tool_uses = 0i32;
                            let mut n_text_blocks = 0i32;

                            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                                for (bidx, block) in blocks.iter().enumerate() {
                                    match block.get("type").and_then(Value::as_str) {
                                        Some("text") => {
                                            n_text_blocks += 1;
                                            if input.include_text {
                                                if let Some(t) =
                                                    block.get("text").and_then(Value::as_str)
                                                {
                                                    if !t.is_empty() {
                                                        let at = At {
                                                            session_id: &session_id,
                                                            cycle_id: cycle_id.clone(),
                                                            event_uuid: format!("seq-{seq}"),
                                                            ts,
                                                            inherited: false,
                                                            source: &src,
                                                        };
                                                        at.text(
                                                            &mut out.texts,
                                                            "assistant",
                                                            Some("assistant"),
                                                            Some(bidx),
                                                            t.to_string(),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                        Some("thinking") => {
                                            if input.include_text {
                                                if let Some(t) =
                                                    block.get("thinking").and_then(Value::as_str)
                                                {
                                                    if !t.is_empty() {
                                                        let at = At {
                                                            session_id: &session_id,
                                                            cycle_id: cycle_id.clone(),
                                                            event_uuid: format!("seq-{seq}"),
                                                            ts,
                                                            inherited: false,
                                                            source: &src,
                                                        };
                                                        at.text(
                                                            &mut out.texts,
                                                            "thinking",
                                                            Some("assistant"),
                                                            Some(bidx),
                                                            t.to_string(),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                        Some("tool_use") => {
                                            n_tool_uses += 1;
                                            let call_id = block
                                                .get("id")
                                                .and_then(Value::as_str)
                                                .map(String::from)
                                                .unwrap_or_else(|| format!("seq-{seq}-b{bidx}"));
                                            let tool_name = block
                                                .get("name")
                                                .and_then(Value::as_str)
                                                .unwrap_or("unknown")
                                                .to_string();
                                            let args = block.get("input").cloned();
                                            record_tool_call(
                                                &mut out,
                                                &mut cycles,
                                                &mut pending_calls,
                                                &session_id,
                                                cycle_idx,
                                                cycle_id.clone(),
                                                call_id,
                                                tool_name,
                                                args,
                                                ts,
                                                cwd.clone(),
                                                entry_idx,
                                                input.include_text,
                                                &src,
                                                format!("seq-{seq}"),
                                                "tool_use",
                                                Some(bidx as i32),
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            }

                            if let Some(existing) = api_by_msg_id.get(&msg_id) {
                                let row = &mut out.api_calls[existing.row_idx];
                                row.input_tokens = row.input_tokens.max(in_tok as i64);
                                row.output_tokens = row.output_tokens.max(out_tok as i64);
                                row.cache_read_tokens = row.cache_read_tokens.max(cr_tok as i64);
                                row.cache_write_tokens = row.cache_write_tokens.max(cw_tok as i64);
                                row.cache_write_5m_tokens =
                                    row.cache_write_5m_tokens.max(cw_5m as i64);
                                row.cache_write_1h_tokens =
                                    row.cache_write_1h_tokens.max(cw_1h as i64);
                                row.thinking_tokens = row.thinking_tokens.max(think_tok as i64);
                                row.n_tool_uses += n_tool_uses;
                                row.n_text_blocks += n_text_blocks;
                                row.n_entries += 1;
                                if !stop_reason.is_empty() {
                                    row.stop_reason = stop_reason;
                                }
                            } else {
                                let idx = out.api_calls.len();
                                api_by_msg_id.insert(msg_id.clone(), PendingApi { row_idx: idx });
                                out.api_calls.push(ApiCallRow {
                                    request_id: msg_id.clone(),
                                    session_id: session_id.clone(),
                                    cycle_id,
                                    ts,
                                    model: model_name,
                                    effort: meta.effort.clone(),
                                    service_tier: usage
                                        .and_then(|u| u.get("service_tier"))
                                        .and_then(Value::as_str)
                                        .map(String::from),
                                    speed: usage
                                        .and_then(|u| u.get("speed"))
                                        .and_then(Value::as_str)
                                        .map(String::from),
                                    stop_reason,
                                    input_tokens: in_tok as i64,
                                    output_tokens: out_tok as i64,
                                    cache_read_tokens: cr_tok as i64,
                                    cache_write_tokens: cw_tok as i64,
                                    cache_write_1h_tokens: cw_1h as i64,
                                    cache_write_5m_tokens: cw_5m as i64,
                                    thinking_tokens: think_tok as i64,
                                    n_tool_uses,
                                    n_text_blocks,
                                    n_entries: 1,
                                    source: src,
                                    message_id: Some(msg_id),
                                });
                            }
                        }
                        entry_idx += 1;
                    }
                    // ---- DSH structured events ----
                    "thinking" => {
                        ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                        dsh_step_entries += 1;
                        if let Some(c) = cycles.last_mut() {
                            if c.first_response_ts.is_none() {
                                c.first_response_ts = Some(ts);
                            }
                            c.last_ts = c.last_ts.max(ts);
                        }
                        if input.include_text {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                if !t.is_empty() {
                                    let at = At {
                                        session_id: &session_id,
                                        cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                                        event_uuid: format!("seq-{seq}"),
                                        ts,
                                        inherited: false,
                                        source: &src,
                                    };
                                    at.text(
                                        &mut out.texts,
                                        "thinking",
                                        Some("assistant"),
                                        None,
                                        t.to_string(),
                                    );
                                }
                            }
                        }
                        entry_idx += 1;
                    }
                    "text" => {
                        ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                        dsh_step_text_blocks += 1;
                        dsh_step_entries += 1;
                        if let Some(c) = cycles.last_mut() {
                            if c.first_response_ts.is_none() {
                                c.first_response_ts = Some(ts);
                            }
                            c.last_ts = c.last_ts.max(ts);
                        }
                        if input.include_text {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                if !t.is_empty() {
                                    let at = At {
                                        session_id: &session_id,
                                        cycle_id: cycles.last().map(|c| c.cycle_id.clone()),
                                        event_uuid: format!("seq-{seq}"),
                                        ts,
                                        inherited: false,
                                        source: &src,
                                    };
                                    at.text(
                                        &mut out.texts,
                                        "assistant",
                                        Some("assistant"),
                                        None,
                                        t.to_string(),
                                    );
                                }
                            }
                        }
                        entry_idx += 1;
                    }
                    "tool_call" => {
                        ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                        dsh_step_tool_uses += 1;
                        dsh_step_entries += 1;
                        if let Some(c) = cycles.last_mut() {
                            if c.first_response_ts.is_none() {
                                c.first_response_ts = Some(ts);
                            }
                            c.last_ts = c.last_ts.max(ts);
                        }
                        let cycle_idx = cycles.len().checked_sub(1);
                        let cycle_id = cycles.last().map(|c| c.cycle_id.clone());
                        let call_id = p
                            .get("callId")
                            .or_else(|| p.get("id"))
                            .and_then(Value::as_str)
                            .map(String::from)
                            .unwrap_or_else(|| format!("seq-{seq}"));
                        let tool_name = p
                            .get("tool")
                            .or_else(|| p.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_string();
                        let args = p.get("input").cloned();
                        record_tool_call(
                            &mut out,
                            &mut cycles,
                            &mut pending_calls,
                            &session_id,
                            cycle_idx,
                            cycle_id,
                            call_id,
                            tool_name,
                            args,
                            ts,
                            cwd.clone(),
                            entry_idx,
                            input.include_text,
                            &src,
                            format!("seq-{seq}"),
                            "tool_call",
                            None,
                        );
                        entry_idx += 1;
                    }
                    "tool_result" => {
                        ensure_cycle(&mut cycles, &session_id, turn_no, ts, None, &src);
                        let call_id = p
                            .get("callId")
                            .or_else(|| p.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let result_text = p
                            .get("result")
                            .map(|v| extract_content_text(Some(v)))
                            .or_else(|| p.get("error").map(|v| extract_content_text(Some(v))))
                            .unwrap_or_default();
                        let is_err = p
                            .get("isError")
                            .or_else(|| p.get("is_error"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            || p.get("error").is_some_and(|v| !v.is_null());
                        let exit_code = parse_dsh_exit_code(&result_text);
                        apply_tool_result(
                            &mut out,
                            &mut cycles,
                            &mut pending_calls,
                            &mut touch_entry_idx,
                            &session_id,
                            call_id,
                            &result_text,
                            is_err,
                            exit_code,
                            ts,
                            ev_ts.is_some(),
                            cwd.as_deref(),
                            input.include_text,
                            &src,
                            format!("seq-{seq}"),
                            None,
                            check,
                        );
                        entry_idx += 1;
                    }
                    "error" => {
                        let detail = p
                            .get("message")
                            .or_else(|| p.get("error"))
                            .and_then(Value::as_str)
                            .unwrap_or("event_error");
                        check.note_as("kai_event_error", detail, Severity::Warning, &src);
                    }
                    other => {
                        if !other.is_empty() {
                            *out.unknown_types.entry(other.to_string()).or_default() += 1;
                            check.note(diag::UNKNOWN_TYPE, other, &src);
                        }
                    }
                }
            }
            other => {
                if !other.is_empty() {
                    *out.unknown_types.entry(other.to_string()).or_default() += 1;
                    check.note(diag::UNKNOWN_TYPE, other, &src);
                }
            }
        }
    }

    // Apply final message_delta usage from stream_event onto deduplicated Claude API calls.
    for (msg_id, usage_val) in stream_final_usage {
        if let (Some(api), Some(u)) = (api_by_msg_id.get(&msg_id), usage_val.as_object()) {
            let row = &mut out.api_calls[api.row_idx];
            row.input_tokens = row
                .input_tokens
                .max(u64_field(Some(u), "input_tokens") as i64);
            row.output_tokens = row
                .output_tokens
                .max(u64_field(Some(u), "output_tokens") as i64);
            row.cache_read_tokens = row
                .cache_read_tokens
                .max(u64_field(Some(u), "cache_read_input_tokens") as i64);
            row.cache_write_tokens = row
                .cache_write_tokens
                .max(u64_field(Some(u), "cache_creation_input_tokens") as i64);
            let think_tok = u
                .get("output_tokens_details")
                .and_then(Value::as_object)
                .map_or(0, |d| u64_field(Some(d), "thinking_tokens"));
            row.thinking_tokens = row.thinking_tokens.max(think_tok as i64);
        }
    }

    // Resolve session start/end timestamps cleanly (never inventing an epoch).
    let start_ts = event_start_ts.or(meta.start_ms);
    let end_ts = if any_event_ts {
        event_end_ts.or(start_ts)
    } else if let (Some(s), Some(wall)) = (start_ts, meta.vm_wall_ms) {
        Some(s.saturating_add(wall.max(0)))
    } else {
        meta.end_ms.or(start_ts)
    };

    let whole = whole_file(input.transcript.path, input.transcript.bytes);
    if !any_event_ts && start_ts.is_some() {
        check.note_as(
            diag::MISSING_TIMESTAMP,
            "kai-agent-session/1 (timestamps derived from burst/vm metadata)",
            Severity::Info,
            &whole,
        );
    }

    // Surface VM timeouts & arm failures cleanly in cycles + diagnostics so
    // `grndreport sessions` / `grndreport cohorts` expose them natively.
    let is_timeout = meta
        .vm_outcome
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("timeout"));
    let is_failed = meta
        .agent_outcome
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("failed") || v.eq_ignore_ascii_case("error"));

    if is_timeout || is_failed {
        if cycles.is_empty() {
            if let Some(s) = start_ts {
                ensure_cycle(&mut cycles, &session_id, 1, s, None, &whole);
            }
        }
        if let Some(last) = cycles.last_mut() {
            last.interrupted = true;
        }
        let reason = meta.agent_reason.as_deref().unwrap_or(if is_timeout {
            "vm_timeout"
        } else {
            "arm_failed"
        });
        check.note_as(
            if is_timeout {
                "kai_vm_timeout"
            } else {
                "kai_arm_failed"
            },
            reason,
            Severity::Warning,
            &whole,
        );
    } else if !saw_terminal_close_or_result && !pending_calls.is_empty() {
        if let Some(last) = cycles.last_mut() {
            last.interrupted = true;
        }
    }

    // Stamp real run end timestamp onto the final cycle so `agent_active_ms` matches `wall_ms`.
    if let (Some(e), Some(last)) = (end_ts, cycles.last_mut()) {
        last.last_ts = last.last_ts.max(e);
    }

    finish(
        &mut out,
        &cycles,
        &touch_entry_idx,
        Envelope {
            session_id: &session_id,
            project: &project,
            agent: AGENT_KAI,
            parent_session_id: None,
            cwd,
            git_branch: meta.git_branch,
            entrypoint: harness,
            cli_version,
            models,
            start_ts,
            end_ts,
            declared: meta.declared,
        },
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn record_tool_call(
    out: &mut SessionOutput,
    cycles: &mut [CycleAcc],
    pending_calls: &mut HashMap<String, PendingCall>,
    session_id: &str,
    cycle_idx: Option<usize>,
    cycle_id: Option<String>,
    call_id: String,
    tool_name: String,
    args: Option<Value>,
    ts: i64,
    cwd: Option<String>,
    entry_idx: usize,
    include_text: bool,
    src: &Provenance,
    event_uuid: String,
    wire: &'static str,
    block: Option<i32>,
) {
    let input_json = args.as_ref().map(canonical_json);
    let input_bytes = input_json.as_ref().map_or(0, |s| s.len() as i64);
    let input_sha256 = input_json.as_deref().map(|s| sha256_hex(s.as_bytes()));
    let target = normalized_target(
        &tool_name,
        args.as_ref(),
        input_json.as_deref().unwrap_or(""),
    );

    let retry_of = cycle_idx.and_then(|ci| {
        let key = (tool_name.clone(), target.clone());
        cycles
            .get(ci)
            .and_then(|c| c.last_error_by_target.get(&key).copied())
            .and_then(|prev_idx| out.tool_calls.get(prev_idx))
            .map(|prev| prev.tool_call_id.clone())
    });

    if include_text {
        let at = At {
            session_id,
            cycle_id: cycle_id.clone(),
            event_uuid: event_uuid.clone(),
            ts,
            inherited: false,
            source: src,
        };
        let mut ti = at.tool_input(call_id.clone(), wire);
        ti.tool_name = Some(tool_name.clone());
        ti.block = block;
        ti.workdir = cwd.clone();
        if let Some(obj) = args.as_ref().and_then(Value::as_object) {
            if let Some(cmd) = obj.get("command").and_then(Value::as_str) {
                ti.command = Some(cmd.to_string());
            }
            for k in ["file_path", "path"] {
                if let Some(p) = obj.get(k).and_then(Value::as_str) {
                    ti.paths.push(p.to_string());
                }
            }
        }
        ti.input = input_json;
        out.tool_inputs.push(ti);
    }

    let row_idx = out.tool_calls.len();
    out.tool_calls.push(ToolCallRow {
        tool_call_id: call_id.clone(),
        session_id: session_id.to_string(),
        cycle_id,
        event_uuid,
        ts,
        tool_name: tool_name.clone(),
        tool_category: tool_category(&tool_name),
        is_sidechain: false,
        duration_ms: None,
        input_bytes,
        result_bytes: 0,
        is_error: false,
        is_denied: false,
        is_interrupted: false,
        retry_of,
        source: src.clone(),
        cwd,
        exit_code: None,
        input_sha256,
        result_sha256: None,
        result_source: None,
    });

    pending_calls.insert(
        call_id.clone(),
        PendingCall {
            cycle_idx,
            row_idx,
            tool_call_id: call_id,
            tool_name,
            args,
            target,
            source: src.clone(),
            entry_idx,
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn apply_tool_result(
    out: &mut SessionOutput,
    cycles: &mut [CycleAcc],
    pending_calls: &mut HashMap<String, PendingCall>,
    touch_entry_idx: &mut Vec<usize>,
    session_id: &str,
    call_id: &str,
    result_text: &str,
    is_error: bool,
    exit_code: Option<i32>,
    ts: i64,
    has_event_ts: bool,
    cwd: Option<&str>,
    include_text: bool,
    src: &Provenance,
    event_uuid: String,
    block: Option<usize>,
    check: &mut FormatCheck,
) {
    let Some(call) = pending_calls.remove(call_id) else {
        if !call_id.is_empty() {
            check.note(diag::ORPHAN_TOOL_RESULT, call_id, src);
        }
        return;
    };

    let is_denied = is_error && DENIAL_PATTERNS.iter().any(|pat| result_text.contains(pat));
    let res_bytes = result_text.len() as i64;
    let res_sha = sha256_hex(result_text.as_bytes());

    let (call_ts, cycle_id_owned) = {
        let row = &mut out.tool_calls[call.row_idx];
        row.result_bytes = res_bytes;
        row.result_sha256 = Some(res_sha);
        row.result_source = Some("transcript");
        row.is_error = is_error;
        row.is_denied = is_denied;
        row.exit_code = exit_code;
        // Preserve None when per-event timestamps are absent (unknown is not 0ms).
        row.duration_ms = has_event_ts.then(|| (ts - row.ts).max(0));
        (row.ts, row.cycle_id.clone())
    };

    if is_error || exit_code.is_some_and(|c| c != 0) {
        if let Some(ci) = call.cycle_idx {
            if let Some(c) = cycles.get_mut(ci) {
                c.last_error_by_target
                    .insert((call.tool_name.clone(), call.target.clone()), call.row_idx);
            }
        }
    }

    if include_text && !result_text.is_empty() {
        let at = At {
            session_id,
            cycle_id: cycle_id_owned.clone(),
            event_uuid,
            ts,
            inherited: false,
            source: src,
        };
        at.tool_result(
            &mut out.texts,
            "tool_result",
            block,
            &call.tool_call_id,
            result_text.to_string(),
        );
    }

    // File touches & file reads on non-error calls
    if !is_error {
        let arg_path = call.args.as_ref().and_then(|a| {
            a.get("file_path")
                .or_else(|| a.get("path"))
                .and_then(Value::as_str)
        });
        match call.tool_name.as_str() {
            "Write" | "write" => {
                if let Some(path) = arg_path {
                    out.file_touches.push(make_touch(
                        session_id,
                        cycle_id_owned.clone(),
                        call_ts,
                        path,
                        "snapshot",
                        include_text,
                        &call.source,
                    ));
                    touch_entry_idx.push(call.entry_idx);
                }
            }
            "Edit" | "MultiEdit" | "NotebookEdit" | "edit" => {
                if let Some(path) = arg_path {
                    out.file_touches.push(make_touch(
                        session_id,
                        cycle_id_owned.clone(),
                        call_ts,
                        path,
                        "delta",
                        include_text,
                        &call.source,
                    ));
                    touch_entry_idx.push(call.entry_idx);
                }
            }
            "Read" | "read" => {
                if let Some(path) = arg_path {
                    let start = call
                        .args
                        .as_ref()
                        .and_then(|a| a.get("offset").or_else(|| a.get("start_line")))
                        .and_then(Value::as_i64)
                        .unwrap_or(1)
                        .max(1);
                    let limit = call
                        .args
                        .as_ref()
                        .and_then(|a| a.get("limit"))
                        .and_then(Value::as_i64)
                        .filter(|&l| l > 0);
                    let end = limit.map(|l| start.saturating_add(l).saturating_sub(1));
                    let whole = start == 1 && end.is_none();
                    let rat = ReadAt {
                        tool_call_id: &call.tool_call_id,
                        session_id,
                        cycle_id: cycle_id_owned.as_deref(),
                        ts: call_ts,
                        is_sidechain: false,
                        source: &call.source,
                        include_text,
                    };
                    rat.explicit(
                        &mut out.file_reads,
                        if call.tool_name == "Read" {
                            "Read"
                        } else {
                            "read"
                        },
                        path,
                        "text",
                        Some(Lines { start, end }),
                        None,
                        Some("input"),
                        whole,
                    );
                }
            }
            "Bash" | "bash" if exit_code.is_none_or(|c| c == 0) => {
                if let Some(cmd) = call
                    .args
                    .as_ref()
                    .and_then(|a| a.get("command"))
                    .and_then(Value::as_str)
                {
                    let rat = ReadAt {
                        tool_call_id: &call.tool_call_id,
                        session_id,
                        cycle_id: cycle_id_owned.as_deref(),
                        ts: call_ts,
                        is_sidechain: false,
                        source: &call.source,
                        include_text,
                    };
                    rat.command(&mut out.file_reads, cmd, cwd);
                }
            }
            _ => {}
        }
    }
}

fn load_meta_context(input: &KaiInput<'_>) -> MetaContext {
    let mut ctx = MetaContext::default();

    // 1. manifest.json (bang-burst-session/1)
    if let Some(mf) = input.manifest_meta {
        if let Ok(doc) = serde_json::from_slice::<Value>(mf.bytes) {
            ctx.spend_scope = str_opt(doc.get("spend_scope"));
            ctx.start_ms = doc.get("started_ms").and_then(Value::as_i64);
            ctx.end_ms = doc.get("ended_ms").and_then(Value::as_i64);
            if ctx.start_ms.is_none() {
                ctx.start_ms = doc
                    .get("archived_at")
                    .and_then(Value::as_str)
                    .and_then(parse_ts_ms);
            }
        }
    }

    // 2. burst.json (kai-burst-result/1)
    if let Some(bf) = input.burst_meta {
        if let Ok(doc) = serde_json::from_slice::<Value>(bf.bytes) {
            if ctx.spend_scope.is_none() {
                ctx.spend_scope = str_opt(doc.get("spend_scope"));
            }
            if let Some(s) = doc.get("started_ms").and_then(Value::as_i64) {
                ctx.start_ms = Some(s);
            }
            if let Some(e) = doc.get("ended_ms").and_then(Value::as_i64) {
                ctx.end_ms = Some(e);
            }
            if let (Some(run_hint), Some(runs)) =
                (input.run_id_hint, doc.get("runs").and_then(Value::as_array))
            {
                for r in runs {
                    let matches = r
                        .get("n")
                        .map(|v| {
                            v.as_i64()
                                .map(|n| n.to_string())
                                .or_else(|| v.as_str().map(String::from))
                                .as_deref()
                                == Some(run_hint)
                        })
                        .unwrap_or(false);
                    if !matches {
                        continue;
                    }
                    if let Some(s) = r.get("submitted_ms").and_then(Value::as_i64) {
                        ctx.start_ms = Some(s);
                    }
                    if let Some(e) = r.get("ended_ms").and_then(Value::as_i64) {
                        ctx.end_ms = Some(e);
                    }
                    ctx.git_branch = str_opt(r.get("branch")).or_else(|| str_opt(r.get("task")));
                    if ctx.model.is_none() {
                        ctx.model = str_opt(r.get("model"));
                    }
                    break;
                }
            }
        }
    }

    // 3. result.json (kai-vm-run/1)
    if let Some(rf) = input.vm_result {
        if let Ok(doc) = serde_json::from_slice::<Value>(rf.bytes) {
            ctx.vm_outcome = str_opt(doc.get("outcome"));
            ctx.vm_wall_ms = doc
                .get("wall_ms")
                .or_else(|| doc.get("command_ms"))
                .and_then(Value::as_i64);
        }
    }

    // 4. agent.json (kai-agent-run/1) — authoritative for harness, model, session_id, vm, turns
    if let Some(af) = input.agent_meta {
        if let Ok(doc) = serde_json::from_slice::<Value>(af.bytes) {
            ctx.session_id = str_opt(doc.get("session_id"));
            ctx.harness = str_opt(doc.get("agent")).map(|a| normalize_harness(&a));
            if let Some(m) = str_opt(doc.get("model")) {
                ctx.model = Some(m);
            }
            ctx.effort = str_opt(doc.get("effort"));
            ctx.cli_version = str_opt(doc.get("version"));
            ctx.agent_outcome = str_opt(doc.get("outcome"));
            ctx.agent_reason = str_opt(doc.get("reason"));
            if let Some(vm) = doc.get("vm").and_then(Value::as_object) {
                if let Some(vo) = str_opt(vm.get("outcome")) {
                    ctx.vm_outcome = Some(vo);
                }
                if let Some(w) = vm
                    .get("wall_ms")
                    .or_else(|| vm.get("command_ms"))
                    .and_then(Value::as_i64)
                {
                    ctx.vm_wall_ms = Some(w);
                }
            }

            let mut cost_sum = 0.0_f64;
            let mut has_cost = false;
            let mut api_ms_sum = 0_i64;
            let mut has_api_ms = false;
            if let Some(turns) = doc.get("turns").and_then(Value::as_array) {
                for t in turns {
                    if let Some(res) = t.get("result").and_then(Value::as_object) {
                        if let Some(c) = res.get("total_cost_usd").and_then(Value::as_f64) {
                            if c.is_finite() {
                                cost_sum += c;
                                has_cost = true;
                            }
                        }
                        if let Some(ms) = res.get("duration_api_ms").and_then(Value::as_i64) {
                            api_ms_sum = api_ms_sum.saturating_add(ms);
                            has_api_ms = true;
                        }
                    }
                }
            }
            ctx.declared = DeclaredCost {
                declared_process_runs: Some(1),
                declared_cost_usd: has_cost.then_some(cost_sum),
                declared_api_ms: has_api_ms.then_some(api_ms_sum),
                declared_duration_ms: ctx.vm_wall_ms,
                ..DeclaredCost::default()
            };
        }
    }

    ctx
}

fn normalize_harness(raw: &str) -> String {
    match raw.trim() {
        "claude" | "claude-code" => "claude-code".to_string(),
        other => other.to_string(),
    }
}

fn str_opt(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn u64_field(obj: Option<&serde_json::Map<String, Value>>, key: &str) -> u64 {
    obj.and_then(|m| m.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn push_unique_model(models: &mut Vec<String>, m: &str) {
    if !m.is_empty() && !models.iter().any(|x| x == m) {
        models.push(m.to_string());
    }
}

fn extract_content_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .or_else(|| item.get("text").and_then(Value::as_str))
                    .or_else(|| item.get("content").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

/// Claude Code error results open with `Exit code N`.
fn parse_claude_exit_code(text: &str) -> Option<i32> {
    let rest = text.trim_start().strip_prefix("Exit code ")?;
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse().ok()
}

/// DSH bash tool results append `[exit code: N]` at the end of stdout/stderr.
fn parse_dsh_exit_code(text: &str) -> Option<i32> {
    let trimmed = text.trim_end();
    let idx = trimmed.rfind("[exit code:")?;
    let rest = trimmed[idx + "[exit code:".len()..].trim();
    let num = rest.strip_suffix(']')?.trim();
    num.parse().ok()
}

// ---------------------------------------------------------------------------
// Format spec (`kai/1`), verified on `kai-agent-session/1` (2026-12)
// ---------------------------------------------------------------------------

pub static FORMAT: FormatSpec = FormatSpec {
    id: "kai/1",
    agent: AGENT_KAI,
    verified_min: "1.0.0",
    verified_max: "1.0.0",
    modeled: &[
        "artifact_outbox",
        "closed",
        "error",
        "event",
        "interrupted",
        "outbox_rejected",
        "outbox_skipped",
        "ready",
        "result",
        "scratchpad_rejected",
        "scratchpad_sync",
    ],
    known: &[],
    objects: &[],
    variants: &[],
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::derive_kai_session;

    #[test]
    fn parses_dsh_and_claude_exit_codes() {
        assert_eq!(parse_claude_exit_code("Exit code 127\nfoo"), Some(127));
        assert_eq!(parse_claude_exit_code("ok"), None);
        assert_eq!(
            parse_dsh_exit_code("bash: cargo: command not found\n[exit code: 127]\n"),
            Some(127)
        );
        assert_eq!(parse_dsh_exit_code("no status here"), None);
    }

    #[test]
    fn derives_dsh_timeout_session_with_interrupted_cycle_and_tool_exit_codes() {
        let events = [
            r#"{"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"dsh","dsh":"0.2.2-rc.5"}}"#,
            r#"{"format":"kai-agent-session/1","seq":2,"kind":"event","turn":1,"session_id":"sid-dsh-1","payload":{"type":"session","cwd":"/job/tree"}}"#,
            r#"{"format":"kai-agent-session/1","seq":3,"kind":"event","turn":1,"session_id":"sid-dsh-1","payload":{"type":"status","phase":"turn_start","turn":1}}"#,
            r#"{"format":"kai-agent-session/1","seq":4,"kind":"event","turn":1,"session_id":"sid-dsh-1","payload":{"type":"status","phase":"step_start","step":1,"turn":1}}"#,
            r#"{"format":"kai-agent-session/1","seq":5,"kind":"event","turn":1,"session_id":"sid-dsh-1","payload":{"type":"tool_call","tool":"bash","callId":"c1","input":{"command":"git status"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":6,"kind":"event","turn":1,"session_id":"sid-dsh-1","payload":{"type":"status","phase":"step_end","step":1,"turn":1,"usage":{"inputTokens":712,"cacheReadTokens":11648,"outputTokens":278,"totalTokens":12638}}}"#,
            r#"{"format":"kai-agent-session/1","seq":7,"kind":"event","turn":1,"session_id":"sid-dsh-1","payload":{"type":"tool_result","callId":"c1","result":"fatal: detected dubious ownership\n[exit code: 128]"}}"#,
            r#"{"format":"kai-agent-session/1","seq":8,"kind":"event","turn":1,"session_id":"sid-dsh-1","payload":{"type":"tool_call","tool":"wait_agent","callId":"c2","input":{}}}"#,
        ]
        .join("\n");
        let agent_json = r#"{"agent":"dsh","model":"deepseek/deepseek-v4.1-flash","effort":"high","version":"0.2.2-rc.5","session_id":"sid-dsh-1","outcome":"failed","reason":"session protocol failed: unexpected EOF","vm":{"outcome":"timeout","wall_ms":1500835}}"#;
        let burst_json = r#"{"format":"kai-burst-result/1","id":"4d3c32e9","state":"done","started_ms":1796245000000,"ended_ms":1796246500835,"runs":[{"n":1,"branch":"atlas-dsh-s1","submitted_ms":1796245000000,"ended_ms":1796246500835}]}"#;

        let out = derive_kai_session(&KaiInput {
            session_id_hint: "hint",
            project_hint: "audit-Netflix-atlas",
            run_id_hint: Some("1"),
            transcript: TranscriptFile {
                path: "audit-Netflix-atlas/sessions/hunt-4d3c32e9/runs/1/arms/agent/events.jsonl",
                bytes: events.as_bytes(),
            },
            agent_meta: Some(TranscriptFile {
                path: "audit-Netflix-atlas/sessions/hunt-4d3c32e9/runs/1/arms/agent/agent.json",
                bytes: agent_json.as_bytes(),
            }),
            vm_result: None,
            burst_meta: Some(TranscriptFile {
                path: "audit-Netflix-atlas/sessions/hunt-4d3c32e9/burst.json",
                bytes: burst_json.as_bytes(),
            }),
            manifest_meta: None,
            include_text: false,
        });

        let sess = out.session.expect("session row");
        assert_eq!(sess.session_id, "sid-dsh-1");
        assert_eq!(sess.agent, AGENT_KAI);
        assert_eq!(sess.entrypoint.as_deref(), Some("dsh"));
        assert_eq!(sess.project, "audit-Netflix-atlas");
        assert_eq!(sess.wall_ms, 1_500_835);
        assert_eq!(sess.n_api_calls, 1);
        assert_eq!(sess.tokens_input, 712);
        assert_eq!(sess.tokens_cache_read, 11_648);
        assert_eq!(sess.tokens_output, 278);
        assert_eq!(sess.n_tool_calls, 2);
        assert_eq!(sess.n_interrupted_cycles, 1);
        assert_eq!(out.api_calls[0].effort.as_deref(), Some("high"));
        assert_eq!(out.api_calls[0].stop_reason, "tool_use");
        assert_eq!(out.tool_calls[0].tool_category, "exec");
        assert_eq!(out.tool_calls[0].exit_code, Some(128));
        assert_eq!(out.tool_calls[1].tool_name, "wait_agent");
        assert_eq!(out.tool_calls[1].tool_category, "agent");
        assert!(out.tool_calls[1].is_interrupted);
        assert!(out.unknown_types.is_empty());
        assert!(out.diagnostics.iter().any(|d| d.kind == "kai_vm_timeout"));
    }

    #[test]
    fn derives_claude_sdk_kai_session_with_stream_usage_and_file_reads() {
        let events = [
            r#"{"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"claude","claude":"2.1.323"}}"#,
            r#"{"format":"kai-agent-session/1","seq":2,"kind":"event","turn":1,"session_id":"sid-cl-1","payload":{"type":"system","subtype":"init","cwd":"/job/tree","model":"claude-sonnet-5-5","claude_code_version":"2.1.323"}}"#,
            r#"{"format":"kai-agent-session/1","seq":3,"kind":"event","turn":1,"session_id":"sid-cl-1","payload":{"type":"user","message":{"role":"user","content":"Audit this repo"}}}"#,
            r#"{"format":"kai-agent-session/1","seq":4,"kind":"event","turn":1,"session_id":"sid-cl-1","payload":{"type":"stream_event","api_message_id":"msg_1","event":{"type":"message_delta","usage":{"input_tokens":10,"cache_read_input_tokens":500,"output_tokens":120,"output_tokens_details":{"thinking_tokens":45}}}}}"#,
            r#"{"format":"kai-agent-session/1","seq":5,"kind":"event","turn":1,"session_id":"sid-cl-1","payload":{"type":"assistant","message":{"id":"msg_1","model":"claude-sonnet-5-5","stop_reason":"tool_use","usage":{"input_tokens":10,"cache_read_input_tokens":500,"output_tokens":12},"content":[{"type":"tool_use","id":"tu_1","name":"Bash","input":{"command":"sed -n '1,20p' src/lib.rs"}}]}}}"#,
            r#"{"format":"kai-agent-session/1","seq":6,"kind":"event","turn":1,"session_id":"sid-cl-1","payload":{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","content":"pub fn ok() {}","is_error":false}]}}}"#,
            r#"{"format":"kai-agent-session/1","seq":7,"kind":"result","turn":1,"session_id":"sid-cl-1","payload":{"type":"result","is_error":false,"result":"Done"}}"#,
            r#"{"format":"kai-agent-session/1","seq":8,"kind":"closed","payload":{}}"#,
        ]
        .join("\n");
        let agent_json = r#"{"agent":"claude-code","model":"claude-sonnet-5-5","effort":"high","session_id":"sid-cl-1","outcome":"closed","vm":{"outcome":"exited","exit_code":0,"wall_ms":42000}}"#;
        let burst_json = r#"{"format":"kai-burst-result/1","id":"9e23c2aa","state":"done","started_ms":1796185786454,"ended_ms":1796185828454,"runs":[{"n":1,"branch":"assay-s1","submitted_ms":1796185786454,"ended_ms":1796185828454}]}"#;

        let out = derive_kai_session(&KaiInput {
            session_id_hint: "hint",
            project_hint: "demo-repo",
            run_id_hint: Some("1"),
            transcript: TranscriptFile {
                path: "demo-repo/sessions/assay-9e23/runs/1/arms/agent/events.jsonl",
                bytes: events.as_bytes(),
            },
            agent_meta: Some(TranscriptFile {
                path: "demo-repo/sessions/assay-9e23/runs/1/arms/agent/agent.json",
                bytes: agent_json.as_bytes(),
            }),
            vm_result: None,
            burst_meta: Some(TranscriptFile {
                path: "demo-repo/sessions/assay-9e23/burst.json",
                bytes: burst_json.as_bytes(),
            }),
            manifest_meta: None,
            include_text: true,
        });

        let sess = out.session.expect("session row");
        assert_eq!(sess.session_id, "sid-cl-1");
        assert_eq!(sess.entrypoint.as_deref(), Some("claude-code"));
        assert_eq!(sess.cli_version.as_deref(), Some("2.1.323"));
        assert_eq!(sess.cwd.as_deref(), Some("/job/tree"));
        assert_eq!(sess.wall_ms, 42_000);
        assert_eq!(sess.n_api_calls, 1);
        assert_eq!(sess.tokens_input, 10);
        assert_eq!(sess.tokens_cache_read, 500);
        assert_eq!(sess.tokens_output, 120); // upgraded from message_delta
        assert_eq!(sess.tokens_thinking, 45);
        assert_eq!(sess.n_tool_calls, 1);
        assert_eq!(out.tool_calls[0].duration_ms, None); // untimed stays None, not 0ms
        assert!(!out.tool_calls[0].is_interrupted);
        assert_eq!(sess.n_interrupted_cycles, 0);
        assert_eq!(out.file_reads.len(), 1);
        assert_eq!(out.file_reads[0].reader, "sed");
        assert_eq!(
            out.file_reads[0].path.as_deref(),
            Some("/job/tree/src/lib.rs")
        );
        assert!(out.unknown_types.is_empty());
        assert_eq!(out.format.adapter, "kai/1");
        assert_eq!(out.format.fit, "verified");
    }

    #[test]
    fn parses_artifact_outbox_accepted_and_rejected_without_unknown_type() {
        let events = [
            r#"{"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"dsh","dsh":"0.2.2-rc.5"}}"#,
            r#"{"format":"kai-agent-session/1","seq":2,"kind":"event","turn":1,"session_id":"sid-outbox-1","payload":{"type":"session","cwd":"/job/tree"}}"#,
            r#"{"format":"kai-agent-session/1","seq":10,"kind":"artifact_outbox","turn":1,"session_id":"sid-outbox-1","payload":{"format":"kai-outbox-item/1","outbox_seq":1,"slug":"auth-bypass","rev":1,"status":"accepted","file_count":7,"total_bytes":12345}}"#,
            r#"{"format":"kai-agent-session/1","seq":11,"kind":"artifact_outbox","turn":1,"session_id":"sid-outbox-1","payload":{"format":"kai-outbox-item/1","outbox_seq":2,"slug":"bad-link","rev":1,"status":"rejected","reason":"symlinks are not permitted"}}"#,
            r#"{"format":"kai-agent-session/1","seq":12,"kind":"closed","payload":{}}"#,
        ]
        .join("\n");

        let out = derive_kai_session(&KaiInput {
            session_id_hint: "hint",
            project_hint: "demo-outbox",
            run_id_hint: Some("1"),
            transcript: TranscriptFile {
                path: "demo-outbox/sessions/hunt-1/runs/1/arms/agent/events.jsonl",
                bytes: events.as_bytes(),
            },
            agent_meta: None,
            vm_result: None,
            burst_meta: None,
            manifest_meta: None,
            include_text: true,
        });

        assert!(out.unknown_types.is_empty());
        assert_eq!(out.format.fit, "verified");
        assert!(out
            .diagnostics
            .iter()
            .any(|d| d.kind == "kai_artifact_outbox_error" && d.detail.contains("bad-link")));
        let outbox_texts: Vec<&str> = out
            .texts
            .iter()
            .filter(|t| t.kind == "artifact_outbox")
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(outbox_texts.len(), 2);
        assert!(
            outbox_texts[0].contains("slug=auth-bypass status=accepted rev=1 files=7 bytes=12345")
        );
        assert!(outbox_texts[1].contains("slug=bad-link status=rejected"));
    }

    #[test]
    fn parses_scratchpad_sync_and_rejected_without_unknown_type() {
        let events = [
            r#"{"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"agent":"dsh","dsh":"0.2.2-rc.5"}}"#,
            r#"{"format":"kai-agent-session/1","seq":2,"kind":"scratchpad_sync","turn":1,"session_id":"sid-sp-1","ts_ms":1700000001000,"payload":{"format":"kai-scratchpad-batch/1","status":"accepted","accepted_count":1,"skipped_count":0,"total_files":1,"files":[{"path":"poc.py","sha256":"aaaa","bytes":42,"rev":1}]}}"#,
            r#"{"format":"kai-agent-session/1","seq":3,"kind":"scratchpad_rejected","turn":1,"session_id":"sid-sp-1","ts_ms":1700000002000,"payload":{"format":"kai-scratchpad-batch/1","status":"rejected","reason":"invalid_path_segment"}}"#,
            r#"{"format":"kai-agent-session/1","seq":4,"kind":"result","turn":1,"session_id":"sid-sp-1","ts_ms":1700000003000,"payload":{"type":"result","status":"completed","result":"done"}}"#,
        ]
        .join("\n");
        let out = derive_kai_session(&KaiInput {
            project_hint: "demo-scratchpad",
            run_id_hint: Some("1"),
            session_id_hint: "sid-sp-1",
            transcript: TranscriptFile {
                path: "demo-scratchpad/sessions/hunt-1/runs/1/arms/agent/events.jsonl",
                bytes: events.as_bytes(),
            },
            agent_meta: None,
            vm_result: None,
            burst_meta: None,
            manifest_meta: None,
            include_text: true,
        });
        assert!(out.unknown_types.is_empty());
        assert_eq!(out.format.fit, "verified");
        assert!(out
            .diagnostics
            .iter()
            .any(|d| d.kind == "kai_scratchpad_rejected"
                && d.detail.contains("invalid_path_segment")));
        let sp_texts: Vec<&str> = out
            .texts
            .iter()
            .filter(|t| t.kind == "scratchpad_sync")
            .map(|t| t.text.as_str())
            .collect();
        assert_eq!(sp_texts.len(), 1);
        assert!(sp_texts[0].contains("paths=poc.py"));
    }
}
