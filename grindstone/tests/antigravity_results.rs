//! Invented asynchronous transcripts; no real session data is stored here.
use grindstone::adapters::{derive_antigravity_session, AntigravityInput};
use grindstone::{SessionOutput, TranscriptFile};
use serde_json::{json, Value};

fn at(second: u8) -> String {
    format!("2026-01-01T00:00:{second:02}Z")
}
fn prompt(step: i64, second: u8) -> Value {
    json!({"type":"USER_INPUT", "source":"USER", "status":"DONE",
        "step_index":step, "created_at":at(second), "content":"Read the files"})
}
fn planner(step: i64, second: u8, paths: &[&str]) -> Value {
    json!({"type":"PLANNER_RESPONSE", "source":"MODEL", "status":"DONE",
        "step_index":step, "created_at":at(second), "model":"test-model",
        "input_tokens":10, "cache_read_tokens":0, "output_tokens":2,
        "tool_calls":paths.iter().map(|path| json!({"name":"read_file", "args":{"Path":path}})).collect::<Vec<_>>()})
}
fn result(step: i64, second: u8, completed: u8, total: u8) -> Value {
    json!({"type":"GENERIC", "source":"MODEL", "status":"DONE",
        "step_index":step, "created_at":at(second),
        "content":format!("Created At: {}\nCompleted At: {}\nShowing lines 1-{total} of {total}",at(second),at(completed))})
}
fn derive(entries: &[Value], include_text: bool) -> SessionOutput {
    let bytes = entries
        .iter()
        .map(|v| v.to_string() + "\n")
        .collect::<String>();
    derive_antigravity_session(&AntigravityInput {
        session_id: "invented-session",
        parent_session_id: None,
        cwd: Some("/test"),
        transcript: TranscriptFile {
            path: "transcript_full.jsonl",
            bytes: bytes.as_bytes(),
        },
        subagent_meta: None,
        step_outputs: &[],
        include_text,
    })
}
fn orphans(out: &SessionOutput) -> i64 {
    out.diagnostics
        .iter()
        .filter(|d| d.kind == "orphan_tool_result")
        .map(|d| d.count)
        .sum()
}

#[test]
fn interleaved_planners_keep_each_result_and_its_source() {
    let out = derive(
        &[
            prompt(0, 0),
            planner(10, 1, &["/test/a", "/test/b"]),
            result(11, 2, 3, 4),
            planner(20, 4, &["/test/c"]),
            result(21, 5, 6, 8),
            result(12, 2, 7, 12),
        ],
        true,
    );
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.tool_calls.len(), 3);
    assert_eq!(out.file_reads.len(), 3);
    assert_eq!(out.tool_calls[1].duration_ms, Some(5000));
    assert_eq!(out.tool_calls[2].duration_ms, Some(1000));
    let text = out
        .texts
        .iter()
        .find(|t| t.tool_call_id.as_deref() == Some("line-2-1"))
        .unwrap();
    assert_eq!(text.source.source_line, 6);
    assert!(text.text.contains("1-12 of 12"));
}

#[test]
fn result_before_planner_is_resolved_without_moving_prompts_or_api_calls() {
    let entries = [
        prompt(0, 0),
        result(11, 3, 4, 7),
        planner(10, 1, &["/test/a"]),
    ];
    let out = derive(&entries, true);
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.tool_calls[0].duration_ms, Some(1000));
    assert_eq!(out.tool_calls[0].source.source_line, 3);
    assert_eq!(
        out.texts
            .iter()
            .find(|t| t.kind == "tool_result")
            .unwrap()
            .source
            .source_line,
        2
    );
    assert_eq!(out.file_reads.len(), 1);
}

#[test]
fn reused_steps_follow_creation_time_not_file_order() {
    let out = derive(
        &[
            prompt(0, 0),
            planner(10, 1, &["/test/old"]),
            planner(10, 4, &["/test/new"]),
            result(11, 5, 6, 20),
            result(11, 2, 7, 10),
        ],
        true,
    );
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.api_calls.len(), 2);
    assert_eq!(
        out.api_calls.iter().map(|a| a.input_tokens).sum::<i64>(),
        20
    );
    assert_eq!(out.tool_calls[0].duration_ms, Some(5000));
    assert_eq!(out.tool_calls[1].duration_ms, Some(1000));
    assert_eq!(out.file_reads.len(), 2);
}

#[test]
fn running_and_revised_results_emit_final_facts_once() {
    let mut running = result(11, 2, 3, 1);
    running["status"] = json!("RUNNING");
    running["content"] = json!(format!("Created At: {}\nStep is still running", at(2)));
    let out = derive(
        &[
            prompt(0, 0),
            planner(10, 1, &["/test/a"]),
            running,
            planner(20, 3, &["/test/b"]),
            result(21, 4, 5, 9),
            result(11, 2, 6, 7),
            result(11, 2, 8, 8),
        ],
        true,
    );
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.tool_calls.len(), 2);
    assert_eq!(out.file_reads.len(), 2);
    assert_eq!(out.tool_calls[0].duration_ms, Some(6000));
    assert_eq!(
        out.texts.iter().filter(|t| t.kind == "tool_result").count(),
        2
    );
    assert_eq!(
        out.texts
            .iter()
            .find(|t| t.tool_call_id.as_deref() == Some("line-2-0"))
            .unwrap()
            .source
            .source_line,
        7
    );
}

#[test]
fn late_results_keep_their_original_cycle() {
    let out = derive(
        &[
            prompt(0, 0),
            planner(10, 1, &["/test/a"]),
            prompt(20, 3),
            planner(21, 4, &["/test/b"]),
            result(11, 2, 7, 6),
            result(22, 5, 8, 8),
        ],
        true,
    );
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.cycles.len(), 2);
    assert_eq!(
        out.tool_calls[0].cycle_id.as_ref(),
        Some(&out.cycles[0].cycle_id)
    );
    assert_eq!(
        out.file_reads[0].cycle_id.as_ref(),
        Some(&out.cycles[0].cycle_id)
    );
    assert_eq!(
        out.tool_calls[1].cycle_id.as_ref(),
        Some(&out.cycles[1].cycle_id)
    );
}

#[test]
fn unrelated_indexed_result_remains_a_diagnostic() {
    let out = derive(
        &[
            prompt(0, 0),
            planner(10, 1, &["/test/a"]),
            result(99, 2, 3, 4),
            result(11, 2, 4, 7),
        ],
        true,
    );
    assert_eq!(orphans(&out), 1);
    assert_eq!(out.file_reads.len(), 1);
    assert_eq!(out.tool_calls[0].duration_ms, Some(2000));
}

#[test]
fn unfinished_read_does_not_claim_a_successful_file_read() {
    let mut running = result(11, 2, 3, 4);
    running["status"] = json!("RUNNING");
    let out = derive(
        &[prompt(0, 0), planner(10, 1, &["/test/a"]), running],
        false,
    );
    assert_eq!(orphans(&out), 0);
    assert!(out.file_reads.is_empty());
}

#[test]
fn missing_indices_use_only_the_current_window() {
    let mut call = planner(10, 1, &["/test/a", "/test/b"]);
    call.as_object_mut().unwrap().remove("step_index");
    let out = derive(
        &[prompt(0, 0), call, result(11, 2, 3, 4), result(12, 2, 4, 5)],
        false,
    );
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.file_reads.len(), 2);
    let mut r = result(11, 2, 3, 4);
    r.as_object_mut().unwrap().remove("step_index");
    let out = derive(&[prompt(0, 0), planner(10, 1, &["/test/a"]), r], false);
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.file_reads.len(), 1);
}

#[test]
fn superseded_result_keeps_its_format_diagnostics() {
    let mut first = result(11, 2, 3, 4);
    first["status"] = json!("FUTURE_STATUS");
    let out = derive(
        &[
            prompt(0, 0),
            planner(10, 1, &["/test/a"]),
            first,
            result(11, 2, 4, 5),
        ],
        false,
    );
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.file_reads.len(), 1);
    assert!(out.diagnostics.iter().any(|d| d.kind == "unknown_variant"));
}

#[test]
fn earlier_unrelated_result_cannot_steal_a_later_planners_own_result() {
    let out = derive(
        &[
            prompt(0, 0),
            result(11, 2, 3, 9),
            planner(10, 1, &["/test/a"]),
            result(11, 4, 5, 7),
        ],
        true,
    );
    assert_eq!(orphans(&out), 1);
    assert_eq!(out.tool_calls[0].duration_ms, Some(1000));
    assert_eq!(
        out.texts
            .iter()
            .find(|t| t.kind == "tool_result")
            .unwrap()
            .source
            .source_line,
        4
    );
}

#[test]
fn an_early_status_revision_cannot_replace_a_later_completion() {
    let mut early = result(11, 2, 3, 4);
    early["status"] = json!("RUNNING");
    let out = derive(
        &[
            prompt(0, 0),
            early,
            planner(10, 1, &["/test/a"]),
            result(11, 2, 6, 8),
        ],
        true,
    );
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.tool_calls[0].duration_ms, Some(4000));
    assert_eq!(out.file_reads.len(), 1);
    assert_eq!(
        out.texts.iter().filter(|t| t.kind == "tool_result").count(),
        1
    );
}

#[test]
fn distinct_planners_with_equal_timestamps_still_keep_their_results() {
    let out = derive(
        &[
            prompt(0, 0),
            planner(10, 1, &["/test/a"]),
            result(11, 2, 3, 4),
            planner(10, 1, &["/test/b"]),
            result(11, 2, 4, 5),
        ],
        true,
    );
    assert_eq!(orphans(&out), 0);
    assert_eq!(out.tool_calls.len(), 2);
    assert_eq!(out.file_reads.len(), 2);
    assert_eq!(out.tool_calls[0].duration_ms, Some(1000));
    assert_eq!(out.tool_calls[1].duration_ms, Some(2000));
}
