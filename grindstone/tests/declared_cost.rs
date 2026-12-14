//! `sessions.declared_cost_final`: whether the declared totals cover every
//! response, on invented transcripts.

use grindstone::{derive_session, SessionInput, TranscriptFile};
use serde_json::{json, Value};

fn assistant(uuid: &str, ts: &str) -> Value {
    json!({
        "type": "assistant", "uuid": uuid, "timestamp": ts, "version": "2.1.322",
        "requestId": format!("req-{uuid}"),
        "message": {"id": format!("msg-{uuid}"), "role": "assistant", "model": "synthetic",
                    "content": [{"type": "text", "text": "ok"}]}
    })
}

fn cost(start: i64, usd: f64) -> Value {
    json!({"type": "cost-state", "startTime": start, "totalCostUSD": usd,
           "hasUnknownModelCost": false})
}

fn final_of(entries: &[Value]) -> Option<bool> {
    let bytes = entries
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let out = derive_session(&SessionInput {
        session_id: "s",
        project: "p",
        transcript: TranscriptFile {
            path: "p/s.jsonl",
            bytes: bytes.as_bytes(),
        },
        subagents: &[],
        tool_results: &[],
        include_text: false,
    });
    out.session
        .expect("a session row")
        .declared
        .declared_cost_final
}

// 2026-08-10T10:00:00Z
const RUN1: i64 = 1_786_356_000_000;
// 2026-08-10T10:15:00Z
const RUN2: i64 = 1_786_356_900_000;

#[test]
fn final_only_when_each_run_ends_with_its_totals() {
    let a1 = assistant("a1", "2026-08-10T10:00:05Z");
    let a2 = assistant("a2", "2026-08-10T10:15:05Z");
    assert_eq!(final_of(std::slice::from_ref(&a1)), None, "no cost-state");
    assert_eq!(final_of(&[a1.clone(), cost(RUN1, 0.5)]), Some(true));
    assert_eq!(
        final_of(&[cost(RUN1, 0.5), a1.clone()]),
        Some(false),
        "a response after the last totals"
    );
    // Two runs, each closed by its own totals.
    assert_eq!(
        final_of(&[a1.clone(), cost(RUN1, 0.5), a2.clone(), cost(RUN2, 0.2)]),
        Some(true)
    );
    // The first run's last response comes after its last totals; the second
    // run's totals do not cover it.
    let late = assistant("a3", "2026-08-10T10:00:09Z");
    assert_eq!(
        final_of(&[
            a1.clone(),
            cost(RUN1, 0.5),
            late,
            a2.clone(),
            cost(RUN2, 0.2)
        ]),
        Some(false)
    );
    // A response before every run's start is in no run.
    let early = assistant("a0", "2026-08-10T09:59:00Z");
    assert_eq!(final_of(&[early, a1, cost(RUN1, 0.5)]), Some(false));
}
