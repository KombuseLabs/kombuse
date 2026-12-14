//! Conformance: a small synthetic dataset written with the real grindstone
//! column layout, read back and rendered in every format.
#![cfg(feature = "duckdb")]

mod common;

use std::path::Path;

use common::*;
use grndreport::{analyze, load, Filter, Format, Options, Pricing};

fn opts(dir: &Path) -> Options {
    Options {
        dataset_dir: dir.display().to_string(),
        top: 12,
        pricing: None,
        filter_from: None,
        filter_to: None,
        filter_projects: vec![],
        sessions_in_dataset: 3,
    }
}

#[test]
fn totals_and_rankings() {
    let tmp = tempfile::tempdir().unwrap();
    dataset(tmp.path(), Some("1.0.0"));
    let ds = load(tmp.path(), &Filter::default()).unwrap();
    assert!(ds.warnings.is_empty(), "{:?}", ds.warnings);
    let r = analyze(&ds, &opts(tmp.path()));
    let t = &r.totals;
    assert_eq!(
        (t.sessions, t.incomplete_sessions, t.cycles, t.api_calls),
        (3, 1, 4, 5)
    );
    // Tool counts come from the tool_calls table, sidechain call included.
    assert_eq!(
        (
            t.tool_calls,
            t.sidechain_tool_calls,
            t.tool_errors,
            t.denials,
            t.retries
        ),
        (5, 1, 1, 1, 1)
    );
    assert_eq!(t.tokens.output, 1600);
    assert_eq!(t.files_touched, 3);
    assert_eq!(t.file_touches, 4);
    assert_eq!(t.active_days, 2);
    assert_eq!(t.agent_active_ms, 110 * 60_000);

    // Projects ranked by active time; label from cwd, slug when none.
    assert_eq!(r.projects[0].label, "beta");
    assert_eq!(r.projects[1].label, "~/src/alpha");
    assert_eq!(r.projects[1].sessions, 2);
    assert_eq!(r.projects[1].files_touched, 3);
    assert_eq!(r.projects[1].tool_calls, 5);

    assert_eq!(r.models[0].model, "claude-opus-5");
    assert_eq!(r.models[0].tokens.output, 1000);
    assert_eq!(r.models.len(), 3);

    assert_eq!(r.tools[0].tool, "Bash");
    assert_eq!(r.tools[0].calls, 3);
    assert_eq!(r.tools[0].duration.n, 2);
    assert_eq!(r.tools[0].duration.p50, 100);
    assert_eq!(r.tools[0].duration.max, 900);
    assert_eq!(r.categories[0].category, "exec");

    let c = &r.cycles;
    assert_eq!(c.cycles, 4);
    assert_eq!(c.prompt_kinds["chat"], 3);
    assert_eq!(c.ended_by["session_end"], 2);
    assert_eq!(
        (
            c.with_edits,
            c.with_rework,
            c.with_sidechains,
            c.interrupted
        ),
        (3, 1, 1, 1)
    );
    assert_eq!(c.first_response_ms.n, 3);
    assert_eq!(c.human_dwell_ms.n, 1);
    assert_eq!(c.dwell_idle, 3);

    // Days are contiguous in local time (Lisbon = UTC+1 in August).
    let dates: Vec<&str> = r.days.iter().map(|d| d.date.as_str()).collect();
    assert_eq!(dates, ["2025-08-12", "2025-08-13"]);
    assert_eq!(r.days[0].cycles, 3);
    assert_eq!(r.days[0].sessions, 2);
    // 12:00Z on a Tuesday is 13:00 local.
    assert_eq!(r.week_hours[1][13], 2); // A:1 and A:2, 20 minutes apart

    assert_eq!(r.friction.error_tools[0].tool, "Bash");
    assert_eq!(r.friction.sessions[0].session_id, "A");
    assert_eq!(r.friction.entrypoints["cli"], 2);
    assert_eq!(r.friction.file_exts[0], ("rs".to_string(), 3));
    assert_eq!(r.sessions[0].session_id, "C");
    assert!(!r.sessions[0].is_complete);
    assert!(r.notes.iter().any(|n| n.contains("2 transcript line")));
    assert!(r.notes.iter().any(|n| n.contains("frame-link")));
    assert!(r.cost.is_none());
}

#[test]
fn filters_by_time_and_project() {
    let tmp = tempfile::tempdir().unwrap();
    dataset(tmp.path(), Some("1.0.0"));
    let ds = load(
        tmp.path(),
        &Filter {
            from_ms: Some(T0 + 24 * H),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(ds.sessions.len(), 1);
    assert_eq!(ds.sessions[0].session_id, "C");
    assert_eq!(ds.cycles.len(), 1);
    assert_eq!(ds.api_calls.len(), 1);
    assert!(ds.tool_calls.is_empty());

    let ds = load(
        tmp.path(),
        &Filter {
            projects: vec!["ALPHA".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(ds.sessions.len(), 2);
    let r = analyze(&ds, &opts(tmp.path()));
    // With the session rollups only for session C gone, tool counts still
    // come from the table.
    assert_eq!(r.totals.tool_calls, 5);

    let ds = load(
        tmp.path(),
        &Filter {
            to_ms: Some(T0 - 1),
            ..Default::default()
        },
    )
    .unwrap();
    let r = analyze(&ds, &opts(tmp.path()));
    assert_eq!(r.totals.sessions, 0);
    for f in [Format::Text, Format::Markdown, Format::Html, Format::Json] {
        assert!(!f.render(&r).is_empty());
    }
}

#[test]
fn cost_with_pricing_table() {
    let tmp = tempfile::tempdir().unwrap();
    dataset(tmp.path(), Some("1.0.0"));
    let toml = tmp.path().join("pricing.toml");
    std::fs::write(
        &toml,
        r#"version = "test"
[models."claude-opus"]
input = 15.0
output = 75.0
cache_read = 1.5
cache_write_5m = 18.75
cache_write_1h = 30.0
[models."claude-sonnet-5"]
input = 3.0
output = 15.0
cache_read = 0.3
cache_write_5m = 3.75
cache_write_1h = 6.0
"#,
    )
    .unwrap();
    let ds = load(tmp.path(), &Filter::default()).unwrap();
    let mut o = opts(tmp.path());
    o.pricing = Some(Pricing::load(&toml).unwrap());
    let r = analyze(&ds, &o);
    let c = r.cost.unwrap();
    assert_eq!(c.currency, "USD");
    assert_eq!((c.priced_calls, c.unpriced_calls), (4, 1));
    assert_eq!(c.unpriced_models, vec!["mystery-model".to_string()]);
    // opus (prefix match): 100 in, 1000 out, 10000 cache read, 300 5m writes.
    let opus = 100.0 * 15.0 + 1000.0 * 75.0 + 10_000.0 * 1.5 + 300.0 * 18.75;
    let sonnet = 50.0 * 3.0 + 500.0 * 15.0 + 5000.0 * 0.3 + 200.0 * 6.0;
    let want = (opus + sonnet) * 1e-6;
    assert!((c.total - want).abs() < 1e-9, "{} vs {want}", c.total);
    assert_eq!(c.by_model[0].name, "claude-opus-5");
    assert_eq!(c.by_project[0].name, "~/src/alpha");
    assert!(r.notes.iter().any(|n| n.contains("mystery-model")));
}

#[test]
fn renders_every_format_deterministically() {
    let tmp = tempfile::tempdir().unwrap();
    dataset(tmp.path(), Some("1.0.0"));
    let ds = load(tmp.path(), &Filter::default()).unwrap();
    let r = analyze(&ds, &opts(tmp.path()));
    let text = Format::Text.render(&r);
    assert!(text.contains("PROJECTS"));
    assert!(text.contains("~/src/alpha"));
    assert!(text.contains("3 (1 live)"));
    let md = Format::Markdown.render(&r);
    assert!(md.starts_with("# grindstone usage report"));
    assert!(md.contains("## How to read this"));
    assert!(md.contains("| tool calls in sidechains | 1 |"));
    let html = Format::Html.render(&r);
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains("<svg"));
    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "html must be self-contained"
    );
    let json = Format::Json.render(&r);
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["report_version"], "1");
    assert_eq!(v["totals"]["tool_calls"], 5);
    assert_eq!(v["week_hours"].as_array().unwrap().len(), 7);
    // Same input, same bytes.
    let ds2 = load(tmp.path(), &Filter::default()).unwrap();
    assert_eq!(Format::Json.render(&analyze(&ds2, &opts(tmp.path()))), json);
}

#[test]
fn html_escapes_dataset_strings() {
    let tmp = tempfile::tempdir().unwrap();
    dataset(tmp.path(), Some("1.0.0"));
    let mut ds = load(tmp.path(), &Filter::default()).unwrap();
    ds.sessions[0].git_branch = Some("<script>alert(1)</script>".into());
    let r = analyze(&ds, &opts(tmp.path()));
    let html = Format::Html.render(&r);
    assert!(!html.contains("<script>alert"));
    assert!(html.contains("&lt;script&gt;alert(1)"));
}

#[test]
fn schema_major_is_enforced_and_missing_stamp_is_a_note() {
    let tmp = tempfile::tempdir().unwrap();
    dataset(tmp.path(), Some("2.0.0"));
    let err = load(tmp.path(), &Filter::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("schema_version 2.0.0"), "{err}");

    let tmp = tempfile::tempdir().unwrap();
    dataset(tmp.path(), None);
    let ds = load(tmp.path(), &Filter::default()).unwrap();
    assert_eq!(ds.sessions.len(), 3);
    assert!(ds
        .warnings
        .iter()
        .any(|w| w.contains("no grindstone.schema_version")));
    let r = analyze(&ds, &opts(tmp.path()));
    assert!(r
        .notes
        .iter()
        .any(|w| w.contains("no grindstone.schema_version")));
}

#[test]
fn missing_manifest_and_missing_columns() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(load(tmp.path(), &Filter::default()).is_err());

    dataset(tmp.path(), Some("1.0.0"));
    // A sessions table with only the required columns still loads.
    let p = tmp
        .path()
        .join("facts/sessions/project=alpha/date=2025-08-12/A.parquet");
    write(
        &p,
        vec![
            ("session_id", strs(&["A"])),
            ("project", strs(&["alpha"])),
            ("start_ts", ts(&[T0])),
            ("end_ts", ts(&[T0 + H])),
        ],
        Some("1.0.0"),
    );
    let ds = load(tmp.path(), &Filter::default()).unwrap();
    assert_eq!(ds.sessions.len(), 1);
    assert!(ds.sessions[0].is_complete);
    let r = analyze(&ds, &opts(tmp.path()));
    assert_eq!(r.totals.tool_calls, 4); // from the tool_calls table, session A only
    assert_eq!(r.projects[0].label, "alpha");
}
