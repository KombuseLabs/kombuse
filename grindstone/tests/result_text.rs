//! Synthetic regression for the documented newline-joined tool-result hash.

use grindstone::util::sha256_hex;
use grindstone::{derive_session, SessionInput, TranscriptFile};
use serde_json::json;

#[test]
fn tool_result_hash_preserves_empty_text_block_separators() {
    let cases = [
        (vec!["", "answer"], "\nanswer"),
        (vec!["", ""], "\n"),
        (vec!["", "", "answer"], "\n\nanswer"),
        (vec!["answer", ""], "answer\n"),
        (vec!["answer"], "answer"),
        (vec![], ""),
    ];
    for (parts, expected) in cases {
        let blocks: Vec<_> = parts
            .iter()
            .map(|text| json!({"type": "text", "text": text}))
            .collect();
        let entries = [
            json!({
                "type": "assistant", "uuid": "assistant-1",
                "timestamp": "2026-08-10T11:00:00Z", "version": "2.1.322",
                "requestId": "request-1",
                "message": {
                    "id": "message-1", "role": "assistant", "model": "synthetic",
                    "content": [{"type": "tool_use", "id": "tool-1",
                        "name": "Read", "input": {"file_path": "/tmp/invented"}}]
                }
            }),
            json!({
                "type": "user", "uuid": "result-1",
                "timestamp": "2026-08-10T11:00:01Z", "version": "2.1.322",
                "message": {"role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": "tool-1", "content": blocks
                }]}
            }),
        ];
        let bytes = entries
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for include_text in [false, true] {
            let out = derive_session(&SessionInput {
                session_id: "synthetic-session",
                project: "synthetic-project",
                transcript: TranscriptFile {
                    path: "synthetic-project/synthetic-session.jsonl",
                    bytes: bytes.as_bytes(),
                },
                subagents: &[],
                tool_results: &[],
                include_text,
            });
            assert_eq!(out.tool_calls.len(), 1);
            assert_eq!(
                out.tool_calls[0].result_sha256,
                Some(sha256_hex(expected.as_bytes())),
                "parts={parts:?}, include_text={include_text}"
            );
            if include_text {
                let result = out.texts.iter().find(|t| t.kind == "tool_result").unwrap();
                assert_eq!(result.text, expected, "parts={parts:?}");
            }
        }
    }
}
