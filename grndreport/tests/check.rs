//! `schema` against grindstone's contract and `compare` between sources, on
//! small datasets written here.
#![cfg(feature = "duckdb")]

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{ArrayRef, BooleanArray, Int64Array, StringArray};
use arrow::record_batch::RecordBatch;
use grindstone::tables::{Table, SCHEMA_VERSION};
use grndreport::compare::{compare, Options, Source};
use grndreport::schema;
use parquet::arrow::ArrowWriter;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

fn write(path: &Path, batch: &RecordBatch) {
    write_stamped(path, batch, SCHEMA_VERSION);
}

fn write_stamped(path: &Path, batch: &RecordBatch, stamp: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let props = WriterProperties::builder()
        .set_key_value_metadata(Some(vec![KeyValue::new(
            "grindstone.schema_version".into(),
            stamp.to_string(),
        )]))
        .build();
    let mut w =
        ArrowWriter::try_new(File::create(path).unwrap(), batch.schema(), Some(props)).unwrap();
    w.write(batch).unwrap();
    w.close().unwrap();
}

fn manifest(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        format!(r#"{{"dataset": "grindstone", "schema_version": "{SCHEMA_VERSION}"}}"#),
    )
    .unwrap();
}

/// Every table as one empty file with exactly the contract's schema.
fn contract_dataset(dir: &Path) {
    manifest(dir);
    for t in Table::ALL {
        let sub = match t {
            Table::Texts => PathBuf::from("texts"),
            _ => Path::new("facts").join(t.name()),
        };
        write(
            &dir.join(sub).join("project=p/s.parquet"),
            &RecordBatch::new_empty(t.schema()),
        );
    }
}

#[test]
fn contract_schema_conforms_and_drift_is_named() {
    let tmp = tempfile::tempdir().unwrap();
    contract_dataset(tmp.path());
    let r = schema::check(&[tmp.path().to_path_buf()]).unwrap();
    assert!(r.ok, "{}", schema::render_text(&r));
    assert!(r.tables.iter().all(|t| t.files == 1 && t.shapes.len() == 1));

    // A sessions file of another shape: a column missing, one extra, one
    // nullable that the contract requires.
    let s = |v: &[&str]| -> ArrayRef { Arc::new(StringArray::from(v.to_vec())) };
    let batch = RecordBatch::try_from_iter_with_nullable(vec![
        ("session_id", s(&["a"]), true),
        ("bonus", s(&["x"]), false),
    ])
    .unwrap();
    write(
        &tmp.path().join("facts/sessions/project=p/old.parquet"),
        &batch,
    );
    let r = schema::check(&[tmp.path().to_path_buf()]).unwrap();
    assert!(!r.ok);
    let sessions = r.tables.iter().find(|t| t.table == "sessions").unwrap();
    assert_eq!(sessions.shapes.len(), 2);
    let issues: Vec<(&str, &str)> = sessions
        .shapes
        .iter()
        .flat_map(|sh| {
            sh.issues
                .iter()
                .map(|i| (i.kind.as_str(), i.column.as_str()))
        })
        .collect();
    assert!(issues.contains(&("missing", "project")));
    assert!(issues.contains(&("unexpected", "bonus")));
    assert!(issues.contains(&("nullable", "session_id")));
}

/// A list's outer nullability is part of the contract, just like a scalar's
/// (a regression test).
#[test]
fn schema_rejects_nullable_models_list() {
    let tmp = tempfile::tempdir().unwrap();
    contract_dataset(tmp.path());
    let contract = Table::Sessions.schema();
    let models = contract.field_with_name("models").unwrap();
    assert!(!models.is_nullable());
    let fields: Vec<_> = contract
        .fields()
        .iter()
        .map(|field| {
            if field.name() == "models" {
                Arc::new(field.as_ref().clone().with_nullable(true))
            } else {
                field.clone()
            }
        })
        .collect();
    let nullable = Arc::new(arrow::datatypes::Schema::new(fields));
    write(
        &tmp.path().join("facts/sessions/project=p/s.parquet"),
        &RecordBatch::new_empty(nullable),
    );

    let report = schema::check(&[tmp.path().to_path_buf()]).unwrap();
    let sessions = report
        .tables
        .iter()
        .find(|t| t.table == "sessions")
        .unwrap();
    let issues = &sessions.shapes[0].issues;
    assert!(
        issues
            .iter()
            .any(|i| i.column == "models" && i.kind == "nullable"),
        "nullable models must be rejected: {}",
        schema::render_text(&report)
    );
    assert!(!report.ok);
    assert_eq!(issues.len(), 1, "only models nullability changed");
}

#[test]
fn older_and_newer_minors_are_notes() {
    let tmp = tempfile::tempdir().unwrap();
    contract_dataset(tmp.path());
    let (major, minor) = {
        let mut v = SCHEMA_VERSION.split('.').map(|x| x.parse::<u64>().unwrap());
        (v.next().unwrap(), v.next().unwrap())
    };
    let contract = Table::ToolCalls.schema();
    let all: Vec<usize> = (0..contract.fields().len()).collect();
    // A file of an older minor lacks the contract's last column.
    let older = contract.project(&all[..all.len() - 1]).unwrap();
    write_stamped(
        &tmp.path().join("facts/tool_calls/project=p/older.parquet"),
        &RecordBatch::new_empty(Arc::new(older.clone())),
        "1.0.0",
    );
    // A file of a newer minor has a column this contract does not know.
    let mut fields: Vec<_> = contract.fields().iter().cloned().collect();
    fields.push(Arc::new(arrow::datatypes::Field::new(
        "added_later",
        arrow::datatypes::DataType::Utf8,
        true,
    )));
    write_stamped(
        &tmp.path().join("facts/tool_calls/project=p/newer.parquet"),
        &RecordBatch::new_empty(Arc::new(arrow::datatypes::Schema::new(fields))),
        &format!("{major}.{}.0", minor + 1),
    );
    let r = schema::check(&[tmp.path().to_path_buf()]).unwrap();
    assert!(r.ok, "{}", schema::render_text(&r));
    let tools = r.tables.iter().find(|t| t.table == "tool_calls").unwrap();
    let kinds: Vec<&str> = tools
        .shapes
        .iter()
        .flat_map(|sh| sh.issues.iter().map(|i| i.kind.as_str()))
        .collect();
    assert!(
        kinds.contains(&"absent") && kinds.contains(&"newer"),
        "{kinds:?}"
    );

    // The same older layout without a stamp, or stamped as the contract,
    // is held to the contract.
    write_stamped(
        &tmp.path()
            .join("facts/tool_calls/project=p/claims-current.parquet"),
        &RecordBatch::new_empty(Arc::new(older)),
        SCHEMA_VERSION,
    );
    let r = schema::check(&[tmp.path().to_path_buf()]).unwrap();
    assert!(!r.ok);
}

fn strs(v: &[&str]) -> ArrayRef {
    Arc::new(StringArray::from(v.to_vec()))
}
fn opt(v: &[Option<&str>]) -> ArrayRef {
    Arc::new(StringArray::from(v.to_vec()))
}
fn ints(v: &[i64]) -> ArrayRef {
    Arc::new(Int64Array::from(v.to_vec()))
}

/// A Claude Code session with one subagent, and a Codex thread with a child.
fn usage_dataset(dir: &Path) {
    manifest(dir);
    let f = dir.join("facts");
    write(
        &f.join("sessions/p/all.parquet"),
        &RecordBatch::try_from_iter(vec![
            ("session_id", strs(&["S", "T", "U"])),
            ("agent", strs(&["claude-code", "codex", "codex"])),
            ("parent_session_id", opt(&[None, None, Some("T")])),
        ])
        .unwrap(),
    );
    write(
        &f.join("api_calls/p/all.parquet"),
        &RecordBatch::try_from_iter(vec![
            ("session_id", strs(&["S", "S", "S", "T", "U"])),
            (
                "source_path",
                strs(&[
                    "p/S.jsonl",
                    "p/S.jsonl",
                    "p/S/subagents/agent-a1.jsonl",
                    "sessions/rollout-x-T.jsonl.zst",
                    "sessions/rollout-x-U.jsonl",
                ]),
            ),
            ("input_tokens", ints(&[1, 2, 3, 4, 5])),
            ("cache_read_tokens", ints(&[10, 20, 30, 40, 50])),
            ("cache_write_tokens", ints(&[100, 0, 0, 0, 0])),
            ("output_tokens", ints(&[7, 8, 9, 10, 11])),
            ("thinking_tokens", ints(&[0, 1, 0, 2, 0])),
        ])
        .unwrap(),
    );
    write(
        &f.join("tool_calls/p/all.parquet"),
        &RecordBatch::try_from_iter(vec![
            ("session_id", strs(&["S", "S", "U"])),
            (
                "source_path",
                strs(&[
                    "p/S.jsonl",
                    "p/S/subagents/agent-a1.jsonl",
                    "sessions/rollout-x-U.jsonl",
                ]),
            ),
            (
                "is_error",
                Arc::new(BooleanArray::from(vec![true, false, false])) as ArrayRef,
            ),
        ])
        .unwrap(),
    );
}

/// The same units as SQL, with two differences: agent-a1 has one request
/// fewer than grindstone counts, and a unit grindstone does not have.
const OTHER: &str = "
CREATE OR REPLACE TEMP VIEW units AS
SELECT * FROM (VALUES
  ('claude-code', 'S', 'main', NULL, NULL, 'requests', 2.0),
  ('claude-code', 'S', 'main', NULL, NULL, 'input_total', 133.0),
  ('claude-code', 'S', 'main', NULL, NULL, 'tool_errors', 1.0),
  ('claude-code', 'agent-a1', 'subagent', 'S', NULL, 'requests', 0.0),
  ('claude-code', 'agent-a1', 'subagent', 'S', NULL, 'input_total', 33.0),
  ('claude-code', 'gone', 'main', NULL, 'source-gone', 'requests', 5.0),
  ('codex', 'T', 'thread', NULL, NULL, 'requests', 1.0),
  ('codex', 'T', 'thread', NULL, NULL, 'input_total', NULL),
  ('codex', 'U', 'thread', NULL, NULL, 'requests', 1.0)
) v(provider, unit, kind, parent, tag, metric, value);
";

#[test]
fn compare_counts_units_values_and_rollups() {
    let tmp = tempfile::tempdir().unwrap();
    let ds = tmp.path().join("ds");
    usage_dataset(&ds);
    let sql = tmp.path().join("other.sql");
    std::fs::write(&sql, OTHER).unwrap();
    let opts = |rollup| Options {
        left: Source::Sql(sql.clone()),
        right: Source::Grindstone(vec![ds.clone()]),
        left_label: "other".into(),
        right_label: "grindstone".into(),
        vars: BTreeMap::new(),
        rollup,
        top: 5,
    };
    let r = compare(&opts(false)).unwrap();
    let claude = &r.providers[0];
    assert_eq!(claude.provider, "claude-code");
    assert_eq!(
        (
            claude.units_both,
            claude.units_left_only,
            claude.units_right_only
        ),
        (2, 1, 0)
    );
    assert_eq!(claude.left_only[0].tag.as_deref(), Some("source-gone"));
    let m = |p: &grndreport::compare::ProviderSummary, name: &str| {
        p.metrics.iter().find(|m| m.metric == name).unwrap().clone()
    };
    let req = m(claude, "requests");
    assert_eq!((req.compared, req.equal, req.right_higher), (2, 1, 1));
    assert_eq!(req.top[0].unit, "agent-a1");
    assert_eq!(req.top[0].kind, "subagent");
    // grindstone's input_total adds cache reads and writes: S = 1+2+10+20+100.
    let input = m(claude, "input_total");
    assert_eq!((input.equal, input.left, input.right), (2, 166.0, 166.0));
    assert_eq!(m(claude, "tool_errors").equal, 1);
    // output is known only to grindstone: no unit to compare.
    assert_eq!(m(claude, "output").compared, 0);
    assert_eq!(m(claude, "output").right_all, 24.0);

    let codex = &r.providers[1];
    assert_eq!(codex.units_both, 2);
    let input = m(codex, "input_total");
    assert_eq!((input.compared, input.value_right_only), (0, 2));

    // At the parent level the subagent counts towards S.
    let r = compare(&opts(true)).unwrap();
    let claude = &r.providers[0];
    assert_eq!(claude.units_both, 1);
    let req = m(claude, "requests");
    assert_eq!((req.left, req.right), (2.0, 3.0));
    // Codex U is a child of T on the grindstone side only, so it rolls up there.
    let codex = &r.providers[1];
    assert_eq!((codex.units_both, codex.units_left_only), (1, 1));

    let md = grndreport::compare::render_markdown(&r);
    assert!(md.contains("## claude-code") && md.contains("| requests |"));
}

#[test]
fn sql_sources_name_missing_variables() {
    let tmp = tempfile::tempdir().unwrap();
    let sql = tmp.path().join("v.sql");
    std::fs::write(&sql, "ATTACH '${index}' AS x;").unwrap();
    let err = compare(&Options {
        left: Source::Sql(sql.clone()),
        right: Source::Sql(sql),
        left_label: "a".into(),
        right_label: "b".into(),
        vars: BTreeMap::new(),
        rollup: false,
        top: 1,
    })
    .unwrap_err();
    assert!(format!("{err:#}").contains("--var index="), "{err:#}");
}
