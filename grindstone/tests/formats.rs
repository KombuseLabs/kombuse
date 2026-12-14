//! Format versions: transcripts of verified, older and newer CLI versions,
//! with and without schema changes, and what the format check reports.
//! The transcripts are built inline; every entry carries the fields the
//! adapters require, so a verified transcript raises nothing.

mod common;

use grindstone::{
    derive_codex_session, derive_session, CodexInput, SessionInput, SessionOutput, TranscriptFile,
};
use serde_json::{json, Value};

fn jsonl(entries: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        out.extend(serde_json::to_vec(e).unwrap());
        out.push(b'\n');
    }
    out
}

fn prompt(version: &str) -> Value {
    json!({"type": "user", "uuid": "u1", "timestamp": "2026-11-01T10:00:00.000Z",
           "sessionId": "s1", "version": version, "promptId": "p1",
           "message": {"role": "user", "content": "Add a test"}})
}

fn response(version: &str) -> Value {
    json!({"type": "assistant", "uuid": "a1", "timestamp": "2026-11-01T10:00:02.000Z",
           "sessionId": "s1", "version": version, "requestId": "req_1",
           "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m",
                       "content": [{"type": "text", "text": "Done."}], "stop_reason": "end_turn",
                       "usage": {"input_tokens": 3, "output_tokens": 5,
                                 "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}})
}

fn claude(entries: &[Value]) -> SessionOutput {
    let bytes = jsonl(entries);
    derive_session(&SessionInput {
        session_id: "s1",
        project: "-p",
        transcript: TranscriptFile {
            path: "-p/s1.jsonl",
            bytes: &bytes,
        },
        subagents: &[],
        tool_results: &[],
        include_text: false,
    })
}

/// (severity, kind, detail) of every diagnostic, sorted.
fn findings(out: &SessionOutput) -> Vec<(String, String, String)> {
    let mut f: Vec<_> = out
        .diagnostics
        .iter()
        .map(|d| (d.severity.to_string(), d.kind.to_string(), d.detail.clone()))
        .collect();
    f.sort();
    f
}

fn f(severity: &str, kind: &str, detail: &str) -> (String, String, String) {
    (severity.into(), kind.into(), detail.into())
}

#[test]
fn a_verified_claude_code_version_raises_nothing() {
    let out = claude(&[prompt("2.1.300"), response("2.1.300")]);
    assert_eq!(findings(&out), []);
    assert_eq!(out.format.adapter, "claude-code/2.1");
    assert_eq!(out.format.fit, "verified");
    assert_eq!(out.format.cli_versions, ["2.1.300"]);
    let s = out.session.as_ref().unwrap();
    assert_eq!(
        (s.format_adapter, s.format_fit),
        ("claude-code/2.1", "verified")
    );
    assert_eq!(out.api_calls.len(), 1);
}

#[test]
fn a_newer_version_without_changes_is_only_noted() {
    let out = claude(&[prompt("2.1.400"), response("2.1.400")]);
    assert_eq!(findings(&out), [f("info", "version_newer", "2.1.400")]);
    assert_eq!(out.format.fit, "newer");
}

#[test]
fn an_older_version_is_a_warning() {
    let out = claude(&[prompt("2.0.50"), response("2.0.50")]);
    assert_eq!(findings(&out), [f("warning", "version_older", "2.0.50")]);
    assert_eq!(out.format.fit, "older");
    assert_eq!(out.format.adapter, "claude-code/2.1");
}

#[test]
fn a_session_resumed_by_a_newer_cli_reports_that_version() {
    let out = claude(&[prompt("2.1.300"), response("2.1.400")]);
    assert_eq!(findings(&out), [f("info", "version_newer", "2.1.400")]);
    assert_eq!(out.format.cli_versions, ["2.1.300", "2.1.400"]);
    assert_eq!(out.format.fit, "newer");
}

#[test]
fn schema_changes_in_a_newer_version_are_reported() {
    let mut p = prompt("2.1.400");
    p["teleportMode"] = json!("on"); // a new top-level field
    let mut r = response("2.1.400");
    r.as_object_mut().unwrap().remove("requestId");
    let m = &mut r["message"];
    m.as_object_mut().unwrap().remove("id"); // nothing keys the request now
    m["usage"]["quantum_tokens"] = json!(7); // usage the parser does not count
    m["usage"]["input_tokens"] = json!("3"); // a count that is no longer a number
    m["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "server_tool_use", "id": "srv_1", "name": "web_search"}));
    let novel = json!({"type": "hologram", "timestamp": "2026-11-01T10:00:03.000Z",
                       "version": "2.1.400"});
    let out = claude(&[p, r, novel]);
    assert_eq!(
        findings(&out),
        [
            f("info", "unknown_field", "user.teleportMode"),
            f("info", "version_newer", "2.1.400"),
            f("warning", "missing_field", "assistant.requestId"),
            f(
                "warning",
                "unexpected_value",
                "assistant.message.usage.input_tokens"
            ),
            f(
                "warning",
                "unknown_field",
                "assistant.message.usage.quantum_tokens"
            ),
            f("warning", "unknown_type", "hologram"),
            f(
                "warning",
                "unknown_variant",
                "assistant.message.content=server_tool_use"
            ),
        ]
    );
    // the rows are still derived
    assert_eq!(out.api_calls.len(), 1);
    assert_eq!(out.cycles.len(), 1);
}

#[test]
fn entries_without_a_request_id_group_by_message_id() {
    // a response streamed as two entries without requestId, then an entry
    // with neither requestId nor message.id
    let streamed = |uuid: &str, out_tokens: i64| {
        let mut r = response("2.1.300");
        r.as_object_mut().unwrap().remove("requestId");
        r["uuid"] = json!(uuid);
        r["message"]["usage"]["output_tokens"] = json!(out_tokens);
        r
    };
    let mut bare = streamed("a3", 4);
    bare["message"].as_object_mut().unwrap().remove("id");
    let out = claude(&[
        prompt("2.1.300"),
        streamed("a1", 5),
        streamed("a2", 6),
        bare,
    ]);
    let rows: Vec<_> = out
        .api_calls
        .iter()
        .map(|a| {
            let id = (a.request_id.as_str(), a.message_id.as_deref());
            (id, a.n_entries, a.output_tokens)
        })
        .collect();
    assert_eq!(
        rows,
        [(("msg_1", Some("msg_1")), 2, 6), (("a3", None), 1, 4)]
    );
    // only the entry nothing keys is reported
    assert_eq!(
        findings(&out),
        [f("warning", "missing_field", "assistant.requestId")]
    );
    assert_eq!(out.diagnostics[0].first.source_line, 4);
}

#[test]
fn a_transcript_without_any_version_is_a_warning() {
    let mut p = prompt("x");
    p.as_object_mut().unwrap().remove("version");
    let mut r = response("x");
    r.as_object_mut().unwrap().remove("version");
    let out = claude(&[p, r]);
    assert_eq!(findings(&out), [f("warning", "version_missing", "")]);
    assert_eq!(out.format.fit, "unknown");
    let d = &out.diagnostics[0];
    assert_eq!((d.first.source_line, d.first.byte_start), (1, 0));
}

fn rollout(cli_version: &str, records: &[Value]) -> SessionOutput {
    let mut all = vec![
        json!({"timestamp": "2026-11-01T10:00:00.000Z", "type": "session_meta",
        "ordinal": 0, "payload": {"id": "t1", "timestamp": "2026-11-01T10:00:00.000Z",
        "cwd": "/w", "originator": "codex_cli_rs", "cli_version": cli_version}}),
    ];
    all.extend_from_slice(records);
    let bytes = jsonl(&all);
    derive_codex_session(&CodexInput {
        transcript: TranscriptFile {
            path: "sessions/rollout-t1.jsonl",
            bytes: &bytes,
        },
        session_id_hint: "t1",
        include_text: false,
    })
}

fn rec(clock: &str, kind: &str, payload: Value) -> Value {
    json!({"timestamp": format!("2026-11-01T10:00:{clock}.000Z"), "type": kind, "payload": payload})
}

fn turn() -> Vec<Value> {
    vec![
        rec(
            "01",
            "event_msg",
            json!({"type": "task_started", "turn_id": "x1",
                   "turn_attribution": {"turn_trigger": "composer"}}),
        ),
        rec(
            "01",
            "turn_context",
            json!({"turn_id": "x1", "model": "gpt-test"}),
        ),
        rec(
            "02",
            "token_usage_record",
            json!({"response_id": "r1", "turn_id": "x1",
                   "usage": {"input_tokens": 10, "cached_input_tokens": 4, "output_tokens": 2,
                             "reasoning_output_tokens": 1, "total_tokens": 12}}),
        ),
        rec(
            "03",
            "event_msg",
            json!({"type": "task_complete", "turn_id": "x1", "duration_ms": 2000}),
        ),
    ]
}

#[test]
fn a_verified_codex_version_raises_nothing() {
    let out = rollout("0.163.0-alpha.10.2", &turn());
    assert_eq!(findings(&out), []);
    assert_eq!(
        (out.format.adapter, out.format.fit),
        ("codex/0.158", "verified")
    );
    assert_eq!(out.api_calls.len(), 1);
}

#[test]
fn codex_schema_changes_in_a_newer_version_are_reported() {
    let mut records = turn();
    records[2]["payload"]["usage"]["image_tokens"] = json!(5);
    records[2]["payload"]["billing_tier"] = json!("flex");
    records.push(rec(
        "04",
        "event_msg",
        json!({"type": "item_completed", "turn_id": "x1", "item": {"type": "Hologram", "id": "h1"}}),
    ));
    let out = rollout("0.170.0", &records);
    assert_eq!(
        findings(&out),
        [
            f("info", "unknown_field", "token_usage_record.billing_tier"),
            f(
                "info",
                "unknown_variant",
                "event_msg/item_completed.item=Hologram"
            ),
            f("info", "version_newer", "0.170.0"),
            f(
                "warning",
                "unknown_field",
                "token_usage_record.usage.image_tokens"
            ),
        ]
    );
}

#[test]
fn usage_reported_only_as_running_totals_is_a_warning() {
    // the older way: no token_usage_record, only token_count running totals
    let count = |clock: &str, total: i64| {
        rec(
            clock,
            "event_msg",
            json!({"type": "token_count", "info": {"total_token_usage": {"total_tokens": total}}}),
        )
    };
    let mut records = turn();
    records.remove(2);
    records.insert(1, count("01", 100));
    records.insert(3, count("02", 160));
    let out = rollout("0.150.0", &records);
    assert_eq!(
        findings(&out),
        [
            f("warning", "usage_not_recorded", "event_msg/token_count"),
            f("warning", "version_older", "0.150.0"),
        ]
    );
    assert_eq!(out.api_calls.len(), 0);
    // totals that never grow (a turn without a response) are fine
    let mut records = turn();
    records.remove(2);
    records.insert(1, count("01", 100));
    records.insert(3, count("02", 100));
    assert_eq!(findings(&rollout("0.163.0-alpha.10.2", &records)), []);
}
