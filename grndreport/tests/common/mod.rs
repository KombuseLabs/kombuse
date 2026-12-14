//! A small synthetic dataset written with the real grindstone column
//! layout, shared by the integration tests.
#![allow(dead_code)]

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BooleanArray, Float64Array, Int32Array, Int64Array, ListBuilder, StringArray,
    StringDictionaryBuilder, TimestampMillisecondArray,
};
use arrow::datatypes::Int32Type;
use arrow::record_batch::RecordBatch;
use parquet::arrow::ArrowWriter;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

pub const H: i64 = 3_600_000;
pub const T0: i64 = 1_755_000_000_000; // 2025-08-12T12:00:00Z

pub fn ts(v: &[i64]) -> ArrayRef {
    Arc::new(TimestampMillisecondArray::from(v.to_vec()).with_timezone("UTC"))
}
pub fn i32s(v: &[i32]) -> ArrayRef {
    Arc::new(Int32Array::from(v.to_vec()))
}
pub fn i64s(v: &[i64]) -> ArrayRef {
    Arc::new(Int64Array::from(v.to_vec()))
}
pub fn i64o(v: &[Option<i64>]) -> ArrayRef {
    Arc::new(Int64Array::from(v.to_vec()))
}
pub fn f64o(v: &[Option<f64>]) -> ArrayRef {
    Arc::new(Float64Array::from(v.to_vec()))
}
pub fn strs(v: &[&str]) -> ArrayRef {
    Arc::new(StringArray::from(v.to_vec()))
}
pub fn stro(v: &[Option<&str>]) -> ArrayRef {
    Arc::new(StringArray::from(v.to_vec()))
}
pub fn dict(v: &[&str]) -> ArrayRef {
    let mut b = StringDictionaryBuilder::<Int32Type>::new();
    for s in v {
        b.append_value(s);
    }
    Arc::new(b.finish())
}
pub fn bools(v: &[bool]) -> ArrayRef {
    Arc::new(BooleanArray::from(v.to_vec()))
}

pub fn write(path: &Path, cols: Vec<(&str, ArrayRef)>, stamp: Option<&str>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let batch = RecordBatch::try_from_iter(cols).unwrap();
    let mut props = WriterProperties::builder();
    if let Some(v) = stamp {
        props = props.set_key_value_metadata(Some(vec![KeyValue::new(
            "grindstone.schema_version".into(),
            v.to_string(),
        )]));
    }
    let mut w = ArrowWriter::try_new(
        File::create(path).unwrap(),
        batch.schema(),
        Some(props.build()),
    )
    .unwrap();
    w.write(&batch).unwrap();
    w.close().unwrap();
}

/// Two projects, three sessions. Session C is live and in project beta.
pub fn dataset(dir: &Path, stamp: Option<&str>) {
    std::fs::write(
        dir.join("manifest.json"),
        r#"{
  "dataset": "grindstone", "schema_version": "1.0.0",
  "generator": {"name": "grindstone", "version": "0.1.0"},
  "generated_at": "2025-08-14T00:00:00Z", "local_tz": "Europe/Lisbon",
  "config": {"idle_threshold_ms": 1800000, "queue_wait_threshold_ms": 2000, "include_text": false,
             "tool_category_map_version": "1", "denial_patterns_version": "1"},
  "coverage": {"start": "2025-08-12T12:00:00Z", "end": "2025-08-13T18:00:00Z", "projects": ["alpha", "beta"]},
  "sources": [{"path": "alpha/A.jsonl", "sha256": "0", "bytes": 1, "rows_emitted": 1, "skipped_lines": 2, "complete": true}],
  "tables": {"sessions": {"rows": 3, "files": 3}},
  "unknown_types": {"frame-link": 3},
  "incomplete_sessions": ["C"]
}"#,
    )
    .unwrap();
    let f = dir.join("facts");
    let mut models = ListBuilder::new(arrow::array::StringBuilder::new());
    for m in [
        vec!["claude-opus-5"],
        vec!["claude-opus-5", "claude-sonnet-5"],
        vec![],
    ] {
        for x in m {
            models.values().append_value(x);
        }
        models.append(true);
    }
    write(
        &f.join("sessions/project=alpha/date=2025-08-12/A.parquet"),
        vec![
            ("session_id", strs(&["A", "B", "C"])),
            ("project", strs(&["alpha", "alpha", "beta"])),
            (
                "cwd",
                stro(&[
                    Some("/Users/me/src/alpha"),
                    Some("/Users/me/src/alpha"),
                    None,
                ]),
            ),
            ("git_branch", stro(&[Some("main"), None, None])),
            ("entrypoint", dict(&["cli", "claude-vscode", "cli"])),
            ("cli_version", dict(&["2.1.0", "2.1.0", "2.1.1"])),
            ("start_ts", ts(&[T0, T0 + 2 * H, T0 + 26 * H])),
            ("end_ts", ts(&[T0 + H, T0 + 3 * H, T0 + 30 * H])),
            ("is_complete", bools(&[true, true, false])),
            ("models", Arc::new(models.finish())),
            ("n_cycles", i32s(&[2, 1, 1])),
            ("n_api_calls", i32s(&[3, 1, 1])),
            ("n_tool_calls", i32s(&[3, 1, 0])),
            ("n_tool_errors", i32s(&[1, 0, 0])),
            ("n_denials", i32s(&[1, 0, 0])),
            ("n_retries", i32s(&[0, 0, 0])),
            ("n_sidechains", i32s(&[1, 0, 0])),
            ("n_interrupted_cycles", i32s(&[1, 0, 0])),
            ("tokens_input", i64s(&[100, 50, 10])),
            ("tokens_output", i64s(&[1000, 500, 100])),
            ("tokens_cache_read", i64s(&[10_000, 5_000, 0])),
            ("tokens_cache_write", i64s(&[300, 200, 0])),
            ("tokens_thinking", i64s(&[400, 0, 0])),
            ("files_touched", i32s(&[2, 1, 0])),
            ("wall_ms", i64s(&[H, H, 4 * H])),
            (
                "sum_agent_active_ms",
                i64s(&[30 * 60_000, 20 * 60_000, 60 * 60_000]),
            ),
            ("overlap_sessions", i32s(&[0, 0, 0])),
        ],
        stamp,
    );
    write(
        &f.join("cycles/project=alpha/date=2025-08-12/A.parquet"),
        vec![
            ("cycle_id", strs(&["A:1", "A:2", "B:1", "C:1"])),
            ("session_id", strs(&["A", "A", "B", "C"])),
            ("prompt_id", strs(&["1", "2", "1", "1"])),
            (
                "prompt_ts",
                ts(&[T0, T0 + 20 * 60_000, T0 + 2 * H, T0 + 26 * H]),
            ),
            (
                "prompt_kind",
                dict(&["chat", "slash_command", "chat", "chat"]),
            ),
            ("prompt_chars", i64s(&[40, 10, 80, 20])),
            ("prompt_sha256", strs(&["a", "b", "c", "d"])),
            (
                "first_response_ms",
                i64o(&[Some(2000), Some(4000), None, Some(1000)]),
            ),
            (
                "agent_active_ms",
                i64s(&[10 * 60_000, 20 * 60_000, 20 * 60_000, 60 * 60_000]),
            ),
            ("human_dwell_ms", i64o(&[Some(60_000), None, None, None])),
            ("n_api_calls", i32s(&[2, 1, 1, 1])),
            ("n_tool_calls", i32s(&[2, 1, 1, 0])),
            ("n_tool_errors", i32s(&[1, 0, 0, 0])),
            ("n_denials", i32s(&[1, 0, 0, 0])),
            ("n_retries", i32s(&[0, 0, 0, 0])),
            ("n_sidechains", i32s(&[1, 0, 0, 0])),
            ("sidechain_tool_calls", i32s(&[1, 0, 0, 0])),
            ("interrupted", bools(&[false, true, false, false])),
            ("tokens_input", i64s(&[60, 40, 50, 10])),
            ("tokens_output", i64s(&[600, 400, 500, 100])),
            ("tokens_cache_read", i64s(&[6000, 4000, 5000, 0])),
            ("tokens_cache_write", i64s(&[200, 100, 200, 0])),
            ("tokens_thinking", i64s(&[400, 0, 0, 0])),
            ("files_touched", i32s(&[2, 1, 1, 0])),
            ("files_retouched", i32s(&[0, 1, 0, 0])),
            (
                "ended_by",
                dict(&["next_prompt", "interrupt", "session_end", "session_end"]),
            ),
        ],
        stamp,
    );
    write(
        &f.join("api_calls/project=alpha/date=2025-08-12/A.parquet"),
        vec![
            ("request_id", strs(&["r1", "r2", "r3", "r4", "r5"])),
            ("session_id", strs(&["A", "A", "A", "B", "C"])),
            (
                "cycle_id",
                stro(&[
                    Some("A:1"),
                    Some("A:1"),
                    Some("A:2"),
                    Some("B:1"),
                    Some("C:1"),
                ]),
            ),
            (
                "ts",
                ts(&[
                    T0 + 1000,
                    T0 + 5000,
                    T0 + 21 * 60_000,
                    T0 + 2 * H + 1000,
                    T0 + 26 * H + 1000,
                ]),
            ),
            (
                "model",
                dict(&[
                    "claude-opus-5",
                    "claude-opus-5",
                    "claude-opus-5",
                    "claude-sonnet-5",
                    "mystery-model",
                ]),
            ),
            ("effort", dict(&["high", "high", "high", "low", "high"])),
            (
                "service_tier",
                dict(&["standard", "standard", "standard", "standard", "standard"]),
            ),
            (
                "speed",
                dict(&["standard", "standard", "standard", "standard", "standard"]),
            ),
            (
                "stop_reason",
                dict(&["tool_use", "end_turn", "end_turn", "end_turn", "end_turn"]),
            ),
            ("input_tokens", i64s(&[30, 30, 40, 50, 10])),
            ("output_tokens", i64s(&[300, 300, 400, 500, 100])),
            ("cache_read_tokens", i64s(&[3000, 3000, 4000, 5000, 0])),
            ("cache_write_tokens", i64s(&[100, 100, 100, 200, 0])),
            ("cache_write_1h_tokens", i64s(&[0, 0, 0, 200, 0])),
            ("cache_write_5m_tokens", i64s(&[100, 100, 100, 0, 0])),
            ("thinking_tokens", i64s(&[400, 0, 0, 0, 0])),
            ("n_tool_uses", i32s(&[2, 0, 1, 1, 0])),
            ("n_text_blocks", i32s(&[0, 1, 1, 1, 1])),
        ],
        stamp,
    );
    write(
        &f.join("tool_calls/project=alpha/date=2025-08-12/A.parquet"),
        vec![
            ("tool_call_id", strs(&["t1", "t2", "t3", "t4", "t5"])),
            ("session_id", strs(&["A", "A", "A", "A", "B"])),
            (
                "cycle_id",
                stro(&[
                    Some("A:1"),
                    Some("A:1"),
                    Some("A:1"),
                    Some("A:2"),
                    Some("B:1"),
                ]),
            ),
            ("event_uuid", strs(&["u1", "u2", "u3", "u4", "u5"])),
            (
                "ts",
                ts(&[
                    T0 + 2000,
                    T0 + 3000,
                    T0 + 4000,
                    T0 + 22 * 60_000,
                    T0 + 2 * H + 2000,
                ]),
            ),
            ("tool_name", strs(&["Bash", "Edit", "Read", "Bash", "Bash"])),
            (
                "tool_category",
                dict(&["exec", "edit", "read", "exec", "exec"]),
            ),
            ("is_sidechain", bools(&[false, false, true, false, false])),
            (
                "duration_ms",
                i64o(&[Some(100), Some(50), Some(10), Some(900), None]),
            ),
            ("input_bytes", i64s(&[10, 20, 30, 40, 50])),
            ("result_bytes", i64s(&[100, 200, 300, 400, 500])),
            ("is_error", bools(&[true, false, false, false, false])),
            ("is_denied", bools(&[false, false, false, true, false])),
            (
                "is_interrupted",
                bools(&[false, false, false, false, false]),
            ),
            ("retry_of", stro(&[None, None, None, Some("t1"), None])),
        ],
        stamp,
    );
    write(
        &f.join("file_touches/project=alpha/date=2025-08-12/A.parquet"),
        vec![
            ("session_id", strs(&["A", "A", "A", "B"])),
            (
                "cycle_id",
                stro(&[Some("A:1"), Some("A:1"), Some("A:2"), Some("B:1")]),
            ),
            (
                "ts",
                ts(&[T0 + 3000, T0 + 3500, T0 + 22 * 60_000, T0 + 2 * H + 3000]),
            ),
            ("path_sha256", strs(&["p1", "p2", "p1", "p3"])),
            ("path", stro(&[None, None, None, None])),
            (
                "ext",
                stro(&[Some("rs"), Some("md"), Some("rs"), Some("rs")]),
            ),
            ("op", dict(&["delta", "delta", "delta", "snapshot"])),
        ],
        stamp,
    );
}
