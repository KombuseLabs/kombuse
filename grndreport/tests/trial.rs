//! The `trial` preset on a trial directory made of grindstone's synthetic
//! fixtures: the agent's root, a nested run, a nested root that is not
//! there, and a trial directory that is not there.
#![cfg(feature = "fs")]

use std::path::Path;

use grindstone::Agent;
use grndreport::derived::{from_roots, Root};
use grndreport::trial::{self, Options, AGENT_ROOT, TIME_METRICS};

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            copy(&p, &to.join(e.file_name()));
        } else {
            std::fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}

const MAIN_B: &str = "3f1c0a52-0000-4000-8000-00000000000b.jsonl";

/// `agent/sessions/projects` holds every Claude Code fixture; the nested run
/// at `agent/cast/claude` holds session b alone.
fn trial_dir(dir: &Path) {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../grindstone/tests/fixtures/projects");
    copy(&fixtures, &dir.join(AGENT_ROOT));
    let nested = dir.join("agent/cast/claude/projects/-home-dev-synthetic");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::copy(
        fixtures.join("-home-dev-synthetic").join(MAIN_B),
        nested.join(MAIN_B),
    )
    .unwrap();
}

fn sum(xs: impl Iterator<Item = Option<f64>>) -> f64 {
    xs.map(|v| v.unwrap()).sum()
}

#[test]
fn a_trial_directory_as_one_document() {
    let tmp = tempfile::tempdir().unwrap();
    trial_dir(tmp.path());
    let t = trial::read(
        tmp.path(),
        &Options {
            nested: vec!["agent/cast/claude".into(), "agent/missing".into()],
            pricing: None,
        },
    )
    .unwrap();
    assert_eq!(t.trial_version, "grndreport-trial/1");
    assert_eq!(
        t.grindstone.crate_version,
        grindstone::tables::GENERATOR_VERSION
    );

    let a = &t.agent;
    assert!(a.present && a.problems.is_empty());
    assert_eq!(a.root, AGENT_ROOT);
    let ds = from_roots(&[Root {
        path: tmp.path().join(AGENT_ROOT),
        agent: Agent::ClaudeCode,
    }])
    .unwrap();
    assert_eq!(a.sessions, ds.sessions.len());
    assert!(a.units.iter().any(|u| u.kind == "subagent"));
    assert_eq!(a.units.len(), ds.sessions.len() + ds.subagents.len());

    // Per model and per tool add up to the totals.
    let total = |id: &str| a.totals[id].unwrap().value().unwrap();
    assert_eq!(
        sum(a
            .models
            .iter()
            .map(|m| m.metrics["requests"].unwrap().value())),
        total("requests")
    );
    assert_eq!(
        sum(a
            .models
            .iter()
            .map(|m| m.metrics["output"].unwrap().value())),
        total("output")
    );
    assert_eq!(
        sum(a
            .tools
            .iter()
            .map(|r| r.metrics["tool_calls"].unwrap().value())),
        total("tool_calls")
    );
    assert!(a.models.iter().all(|m| m.metrics["cost_priced"].is_none()));

    // Time: the catalog's metrics, the same as the totals hold.
    let keys: Vec<&str> = a.time.keys().copied().collect();
    let mut want = TIME_METRICS.to_vec();
    want.sort();
    assert_eq!(keys, want);
    for id in TIME_METRICS {
        assert_eq!(a.time[id], a.totals[id], "{id}");
    }

    // The final declared cost is the declared one only where every session's
    // total is final and priced; a session without one leaves it partial.
    let finals: Vec<Option<f64>> = ds
        .sessions
        .iter()
        .map(|s| {
            (s.declared_cost_final == Some(true) && s.declared_cost_has_unknown_model != Some(true))
                .then_some(s.declared_cost_usd)
                .flatten()
        })
        .collect();
    let f = a.totals["cost_declared_final"].unwrap();
    assert_eq!(f.n as usize, finals.iter().flatten().count());
    assert_eq!(f.of as usize, ds.sessions.len());

    // The nested run holds session b alone; a missing root holds nulls.
    let n = &t.nested[0];
    assert_eq!((n.present, n.sessions), (true, 1));
    assert_eq!(n.root, "agent/cast/claude/projects");
    let m = &t.nested[1];
    assert!(!m.present);
    assert!(m.totals.values().all(Option::is_none));
    assert!(m.time.values().all(Option::is_none));
    assert!(m.units.is_empty() && m.models.is_empty() && m.tools.is_empty());

    let json: serde_json::Value = serde_json::from_str(&trial::render_json(&t)).unwrap();
    assert_eq!(json["metrics_version"], "1.3");
    assert_eq!(
        json["grindstone"]["schema"],
        grindstone::tables::SCHEMA_VERSION
    );
    assert!(json["agent"]["models"][0]["requests"]["value"].is_number());
    assert!(json["nested"][1]["totals"]["requests"].is_null());
    assert!(json["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["id"] == "api_ms_declared" && d["mark"] == "declared"));
    let md = trial::render_markdown(&t);
    assert!(md.contains("## agent: `agent/sessions/projects`"));
    assert!(md.contains("## nested: `agent/missing/projects`\n\nNot present"));

    let err = trial::read(&tmp.path().join("nope"), &Options::default()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}
