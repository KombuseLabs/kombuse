//! Versioned SDK event envelopes. Untimed facts never enter timestamp-required
//! native transcript rows. Verified producer: Claude 2.1.323 / SDK 0.3.323.
use crate::util::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Exact source location, shared by facts and diagnostics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub source_line: u64,
    pub byte_start: u64,
    pub byte_end: u64,
}
/// An observed tool call. An absent result is not a successful result.
#[derive(Clone, Debug, Serialize)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub input: Value,
    pub error: Option<bool>,
    pub source: Source,
    pub result_source: Option<Source>,
}
/// One complete assistant message, deduplicated by message identity.
#[derive(Clone, Debug, Serialize)]
pub struct Request {
    pub id: String,
    pub usage: BTreeMap<String, Option<u64>>,
    pub sources: Vec<Source>,
    pub source: Source,
}
/// Coverage describes capture separately from successfully parsed records.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub state: String,
    pub records_seen: u64,
    pub records_parsed: u64,
    pub expected_sequence: u64,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Diagnostic {
    pub code: String,
    pub source: Source,
}
/// Facts retain their source contributors without requiring invented times.
#[derive(Clone, Debug, Serialize)]
pub struct Trace {
    pub session_id: Option<String>,
    pub source_sha256: String,
    pub coverage: Coverage,
    pub tools: Vec<Tool>,
    pub requests: Vec<Request>,
    pub diagnostics: Vec<Diagnostic>,
}
impl Trace {
    fn diagnostic(&mut self, code: &str, source: &Source) {
        self.diagnostics.push(Diagnostic {
            code: code.into(),
            source: source.clone(),
        });
    }
}

/// Derive facts only from complete SDK messages, not streaming deltas. Terminal
/// usage is deliberately excluded: it is a rollup, not another API request.
/// A caller supplies the independently bound session id when available.
pub fn derive(bytes: &[u8], expected_session: Option<&str>) -> Trace {
    let mut out = Trace {
        session_id: expected_session.map(str::to_owned),
        source_sha256: format!("sha256:{}", sha256_hex(bytes)),
        coverage: Coverage {
            state: "unknown".into(),
            records_seen: 0,
            records_parsed: 0,
            expected_sequence: 0,
        },
        tools: vec![],
        requests: vec![],
        diagnostics: vec![],
    };
    let mut offset = 0;
    let mut ready = false;
    let mut closed = false;
    let mut last_seq = 0;
    let mut tool_ids = BTreeMap::<String, usize>::new();
    let mut requests = BTreeMap::<String, usize>::new();
    let mut streamed = BTreeSet::<String>::new();
    let mut active_messages = BTreeMap::<String, String>::new();
    let mut final_usage = BTreeMap::<String, (Value, Source)>::new();
    let mut terminal_turns = BTreeSet::new();
    let mut active_turns = BTreeSet::new();
    for (line, raw) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        let source = Source {
            source_line: line as u64 + 1,
            byte_start: offset,
            byte_end: offset + raw.len() as u64,
        };
        offset = source.byte_end;
        out.coverage.records_seen += 1;
        let event: Value = match serde_json::from_slice(raw) {
            Ok(Value::Object(v)) if raw.len() <= 2 * 1024 * 1024 => Value::Object(v),
            _ => {
                out.diagnostic("malformed-event", &source);
                continue;
            }
        };
        if event["format"] != "kai-agent-session/1" {
            out.diagnostic("unsupported-format", &source);
            continue;
        }
        let Some(seq) = event["seq"].as_u64().filter(|n| *n > 0) else {
            out.diagnostic("invalid-sequence", &source);
            continue;
        };
        out.coverage.expected_sequence = out.coverage.expected_sequence.max(seq);
        if seq != last_seq + 1 {
            out.diagnostic("sequence-gap-or-duplicate", &source);
        }
        if seq <= last_seq {
            continue;
        }
        last_seq = seq;
        if closed {
            out.diagnostic("event-after-close", &source);
            continue;
        }
        let payload = &event["payload"];
        if !payload.is_object() {
            out.diagnostic("invalid-payload", &source);
            continue;
        }
        let sid = event["session_id"]
            .as_str()
            .or_else(|| payload["session_id"].as_str());
        if let Some(sid) = sid {
            if out.session_id.as_deref().is_some_and(|s| s != sid)
                || payload["session_id"].as_str().is_some_and(|s| s != sid)
            {
                out.diagnostic("session-mismatch", &source);
                continue;
            }
            out.session_id = Some(sid.into());
        }
        match event["kind"].as_str() {
            Some("ready") => {
                if ready || seq != 1 {
                    out.diagnostic("unexpected-ready", &source);
                }
                ready = true;
                // Earlier contract fixtures used `version` for the CLI pin.
                if payload["claude"]
                    .as_str()
                    .or_else(|| payload["version"].as_str())
                    != Some("2.1.323")
                    || payload["sdk"] != "0.3.323"
                {
                    out.diagnostic("unsupported-producer-version", &source);
                }
            }
            Some("closed") => closed = true,
            Some("error") => out.diagnostic("producer-error", &source),
            Some(
                "interrupted"
                | "artifact_outbox"
                | "outbox_skipped"
                | "outbox_rejected"
                | "scratchpad_sync"
                | "scratchpad_rejected",
            ) => {}
            Some("result") => {
                if let Some(turn) = event["turn"].as_u64() {
                    terminal_turns.insert(turn);
                } else {
                    out.diagnostic("missing-turn", &source);
                }
            }
            Some("event") => {
                if let Some(turn) = event["turn"].as_u64() {
                    active_turns.insert(turn);
                } else {
                    out.diagnostic("missing-turn", &source);
                }
                match payload["type"].as_str() {
                    Some("stream_event") => {
                        let wire = &payload["event"];
                        let lane = payload["parent_tool_use_id"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned();
                        match wire["type"].as_str() {
                            Some("message_start") => {
                                if let Some(id) = wire["message"]["id"].as_str() {
                                    streamed.insert(id.into());
                                    if active_messages.insert(lane, id.into()).is_some() {
                                        out.diagnostic("overlapping-message-stream", &source);
                                    }
                                } else {
                                    out.diagnostic("missing-stream-identity", &source);
                                }
                            }
                            Some("message_delta") => {
                                if let Some(id) = active_messages.get(&lane) {
                                    if wire["usage"].is_object() {
                                        final_usage.insert(
                                            id.clone(),
                                            (wire["usage"].clone(), source.clone()),
                                        );
                                    }
                                } else {
                                    out.diagnostic("orphan-message-delta", &source);
                                }
                            }
                            Some("message_stop") => {
                                if active_messages.remove(&lane).is_none() {
                                    out.diagnostic("orphan-message-stop", &source);
                                }
                            }
                            Some(
                                "content_block_start"
                                | "content_block_delta"
                                | "content_block_stop"
                                | "ping",
                            ) => {}
                            _ => out.diagnostic("unsupported-stream-event", &source),
                        }
                    }
                    Some("system") => {}
                    Some("assistant") => {
                        let message = &payload["message"];
                        if let Some(id) = message["id"].as_str() {
                            let usage: BTreeMap<String, Option<u64>> = [
                                "input_tokens",
                                "output_tokens",
                                "cache_read_input_tokens",
                                "cache_creation_input_tokens",
                            ]
                            .into_iter()
                            .map(|k| (k.into(), message["usage"][k].as_u64()))
                            .collect();
                            if let Some(index) = requests.get(id) {
                                // SDK emits one assistant fragment per content block with
                                // the same message id; usage is cumulative within that id.
                                let request = &mut out.requests[*index];
                                for (key, value) in usage {
                                    let old = request.usage.entry(key).or_default();
                                    *old = (*old).max(value);
                                }
                                request.sources.push(source.clone());
                            } else {
                                requests.insert(id.into(), out.requests.len());
                                out.requests.push(Request {
                                    id: id.into(),
                                    usage,
                                    source: source.clone(),
                                    sources: vec![source.clone()],
                                });
                            }
                        } else {
                            out.diagnostic("missing-message-identity", &source);
                        }
                        if let Some(content) = message["content"].as_array() {
                            for block in content {
                                if block["type"] != "tool_use" {
                                    continue;
                                }
                                match (
                                    block["id"].as_str(),
                                    block["name"].as_str(),
                                    block.get("input"),
                                ) {
                                    (Some(id), Some(name), Some(input)) if input.is_object() => {
                                        if let Some(index) = tool_ids.get(id) {
                                            let old = &out.tools[*index];
                                            if old.name != name || old.input != *input {
                                                out.diagnostic("conflicting-tool", &source);
                                            }
                                            continue;
                                        }
                                        tool_ids.insert(id.into(), out.tools.len());
                                        out.tools.push(Tool {
                                            id: id.into(),
                                            name: name.into(),
                                            input: input.clone(),
                                            error: None,
                                            source: source.clone(),
                                            result_source: None,
                                        });
                                    }
                                    _ => out.diagnostic("malformed-tool", &source),
                                }
                            }
                        } else {
                            out.diagnostic("missing-message-content", &source);
                        }
                    }
                    Some("user") => {
                        if let Some(content) = payload["message"]["content"].as_array() {
                            for block in content {
                                if block["type"] != "tool_result" {
                                    continue;
                                }
                                if let Some(index) = block["tool_use_id"]
                                    .as_str()
                                    .and_then(|id| tool_ids.get(id))
                                {
                                    let tool = &mut out.tools[*index];
                                    if tool.result_source.is_some() {
                                        out.diagnostic("duplicate-tool-result", &source);
                                        continue;
                                    }
                                    tool.error = Some(block["is_error"].as_bool().unwrap_or(false));
                                    tool.result_source = Some(source.clone());
                                } else {
                                    out.diagnostic("orphan-tool-result", &source);
                                }
                            }
                        }
                    }
                    _ => out.diagnostic("unsupported-event", &source),
                }
            }
            _ => {
                out.diagnostic("unsupported-kind", &source);
                continue;
            }
        }
        out.coverage.records_parsed += 1;
    }
    let eof = Source {
        source_line: out.coverage.records_seen,
        byte_start: offset,
        byte_end: offset,
    };
    // Assistant snapshots can precede the final streamed usage by thousands
    // of tokens. message_delta carries the final request counters, keyed by
    // its message_start id; it is not another request or the turn rollup.
    for request in &mut out.requests {
        if let Some((usage, source)) = final_usage.get(&request.id) {
            for (key, value) in &mut request.usage {
                if let Some(n) = usage[key].as_u64() {
                    *value = Some(n);
                }
            }
            request.sources.push(source.clone());
        } else if streamed.contains(&request.id) {
            request.usage.insert("output_tokens".into(), None);
        }
    }
    if !active_messages.is_empty() {
        out.diagnostic("missing-message-stop", &eof);
    }
    if streamed.iter().any(|id| !final_usage.contains_key(id)) {
        out.diagnostic("missing-final-usage", &eof);
    }
    if !ready {
        out.diagnostic("missing-ready", &eof);
    }
    if !closed {
        out.diagnostic("missing-close", &eof);
    }
    if !active_turns.is_subset(&terminal_turns) {
        out.diagnostic("missing-result", &eof);
    }
    if streamed.iter().any(|id| !requests.contains_key(id)) {
        out.diagnostic("incomplete-message-stream", &eof);
    }
    if out.tools.iter().any(|t| t.result_source.is_none()) {
        out.diagnostic("missing-tool-result", &eof);
    }
    out.coverage.state = if out.coverage.records_parsed == 0 {
        "unknown"
    } else if out.diagnostics.is_empty() {
        "complete"
    } else {
        "partial"
    }
    .into();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn fixture() -> Vec<Value> {
        vec![
            json!({"format":"kai-agent-session/1","seq":1,"kind":"ready","payload":{"claude":"2.1.323","sdk":"0.3.323"}}),
            json!({"format":"kai-agent-session/1","seq":2,"kind":"event","turn":1,"session_id":"fixture","payload":{"type":"assistant","message":{"id":"msg-1","content":[{"type":"thinking","thinking":"invented"}],"usage":{"input_tokens":2,"output_tokens":1,"cache_read_input_tokens":0}}}}),
            json!({"format":"kai-agent-session/1","seq":3,"kind":"event","turn":1,"session_id":"fixture","payload":{"type":"assistant","message":{"id":"msg-1","content":[{"type":"tool_use","id":"tool-1","name":"Read","input":{"file_path":"/fixture/a.rs"}}],"usage":{"input_tokens":2,"output_tokens":3,"cache_read_input_tokens":0}}}}),
            json!({"format":"kai-agent-session/1","seq":4,"kind":"event","turn":1,"session_id":"fixture","payload":{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tool-1","content":"invented"}]}}}),
            json!({"format":"kai-agent-session/1","seq":5,"kind":"result","turn":1,"session_id":"fixture","payload":{"usage":{"input_tokens":900}}}),
            json!({"format":"kai-agent-session/1","seq":6,"kind":"closed","payload":{}}),
        ]
    }
    fn bytes(rows: &[Value]) -> Vec<u8> {
        rows.iter()
            .map(|v| format!("{v}\n"))
            .collect::<String>()
            .into_bytes()
    }
    #[test]
    fn fragments_are_one_request_and_terminal_rollup_is_not_added() {
        let raw = bytes(&fixture());
        let t = derive(&raw, Some("fixture"));
        assert_eq!(t.coverage.state, "complete");
        assert_eq!(t.requests.len(), 1);
        assert_eq!(t.requests[0].usage["input_tokens"], Some(2));
        assert_eq!(t.requests[0].usage["output_tokens"], Some(3));
        assert_eq!(t.requests[0].usage["cache_read_input_tokens"], Some(0));
        assert_eq!(t.requests[0].usage["cache_creation_input_tokens"], None);
        assert_eq!(t.tools.len(), 1);
        assert_eq!(t.tools[0].error, Some(false));
        let s = &t.tools[0].source;
        let row: Value =
            serde_json::from_slice(&raw[s.byte_start as usize..s.byte_end as usize]).unwrap();
        assert_eq!(row["seq"], 3);
    }
    #[test]
    fn final_stream_usage_replaces_early_assistant_snapshot() {
        let mut rows = fixture();
        rows.insert(1, json!({"format":"kai-agent-session/1","kind":"event","turn":1,"session_id":"fixture","payload":{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg-1"}}}}));
        rows.insert(5, json!({"format":"kai-agent-session/1","kind":"event","turn":1,"session_id":"fixture","payload":{"type":"stream_event","event":{"type":"message_delta","usage":{"input_tokens":2,"output_tokens":1200}}}}));
        rows.insert(6, json!({"format":"kai-agent-session/1","kind":"event","turn":1,"session_id":"fixture","payload":{"type":"stream_event","event":{"type":"message_stop"}}}));
        for (i, row) in rows.iter_mut().enumerate() {
            row["seq"] = json!(i + 1);
        }
        let t = derive(&bytes(&rows), None);
        assert_eq!(t.coverage.state, "complete");
        assert_eq!(t.requests.len(), 1);
        assert_eq!(t.requests[0].usage["output_tokens"], Some(1200));
        rows.remove(5);
        let t = derive(&bytes(&rows), None);
        assert_eq!(t.coverage.state, "partial");
        assert_eq!(t.requests[0].usage["output_tokens"], None);
    }
    #[test]
    fn partial_malformed_versions_and_wrong_sessions_are_visible() {
        let mut rows = fixture();
        rows.remove(3);
        let t = derive(&bytes(&rows), Some("fixture"));
        assert_eq!(t.coverage.state, "partial");
        assert_eq!(t.tools[0].error, None);
        assert_eq!(t.coverage.expected_sequence, 6);
        assert_eq!(t.coverage.records_seen, 5);
        assert!(t
            .diagnostics
            .iter()
            .any(|d| d.code == "sequence-gap-or-duplicate"));
        assert!(derive(&bytes(&fixture()), Some("other"))
            .diagnostics
            .iter()
            .any(|d| d.code == "session-mismatch"));
        let mut rows = fixture();
        rows[0]["payload"]["sdk"] = json!("future");
        rows.pop();
        let mut raw = bytes(&rows);
        raw.extend_from_slice(b"not JSON\n");
        let t = derive(&raw, None);
        for code in [
            "unsupported-producer-version",
            "missing-close",
            "malformed-event",
        ] {
            assert!(t.diagnostics.iter().any(|d| d.code == code));
        }
    }
}
