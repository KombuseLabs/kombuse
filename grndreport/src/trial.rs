//! The `trial` preset: what an agent did in one Harbor trial (attempt)
//! directory, read from its own transcripts, as one document
//! (`grndreport-trial/1`) for a study's report and for observers that add
//! their own rules on top. The contract is grndreport's README, section
//! "Trials".
//!
//! Read: `agent/sessions/projects/` below the trial directory (the Claude
//! Code projects root of the agent's own config directory) and, for each
//! nested root given, `<nested>/projects/` (a Claude Code config directory
//! of runs the agent started itself). `agent/trajectory.json` is not read.
//! Codex trials are not read yet.
//!
//! Each root becomes a [`Block`]: the catalog's totals over its sessions,
//! per model and per tool, the time metrics, and the `sessions` table at
//! grain `unit`. A root that does not exist is a block with `present:
//! false` and nulls; a file that cannot be read is a problem of its block.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use grindstone::Agent;
use serde::Serialize;

use crate::derived::{read_roots, Problem, Root};
use crate::measure::Measure;
use crate::metrics::{self, Context, Index, Members, MetricDef, CATALOG, METRICS_VERSION};
use crate::pricing::Pricing;
use crate::sessions::{self, cell, md, Grain, PricingInfo, Row};
use crate::tools::{self, ToolRow};
use crate::util::fmt_ms;

pub const TRIAL_VERSION: &str = "grndreport-trial/1";

/// The agent's own Claude Code projects root, relative to a trial directory.
pub const AGENT_ROOT: &str = "agent/sessions/projects";

/// The metrics of a model row, in this order.
pub const MODEL_METRICS: &[&str] = &[
    "requests",
    "input_uncached",
    "cache_read",
    "cache_write",
    "output",
    "reasoning",
    "cost_priced",
];

/// The metrics of a block's `time`, for time inside the agent's run.
pub const TIME_METRICS: &[&str] = &[
    "wall_ms",
    "active_ms",
    "tool_ms",
    "api_ms_declared",
    "tool_ms_declared",
    "duration_ms_declared",
];

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Claude Code config directories of nested runs, relative to the trial
    /// directory (e.g. `agent/cast/claude`).
    pub nested: Vec<PathBuf>,
    pub pricing: Option<Pricing>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Trial {
    pub trial_version: &'static str,
    pub metrics_version: &'static str,
    pub generator: String,
    pub grindstone: GrindstoneInfo,
    /// The trial directory as given.
    pub trial: String,
    pub pricing: Option<PricingInfo>,
    /// The catalog entries of every metric in the document: unit, item,
    /// mark (`measured`, `derived`, `declared`, `priced`) and definition.
    pub metrics: Vec<MetricDef>,
    pub agent: Block,
    pub nested: Vec<Block>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GrindstoneInfo {
    #[serde(rename = "crate")]
    pub crate_version: &'static str,
    pub schema: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Block {
    /// The root read, relative to the trial directory.
    pub root: String,
    pub present: bool,
    pub problems: Vec<Problem>,
    /// Sessions read (main transcripts).
    pub sessions: usize,
    /// Every catalog metric over every session and subagent of the root;
    /// null where the transcripts cannot say it.
    pub totals: BTreeMap<&'static str, Option<Measure>>,
    pub models: Vec<ModelRow>,
    pub tools: Vec<ToolRow>,
    pub time: BTreeMap<&'static str, Option<Measure>>,
    /// The `sessions` table at grain `unit`: the main transcripts and each
    /// subagent's.
    pub units: Vec<Row>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelRow {
    pub model: String,
    #[serde(flatten)]
    pub metrics: BTreeMap<&'static str, Option<Measure>>,
}

fn defs(ids: &[&str]) -> Vec<&'static MetricDef> {
    ids.iter()
        .map(|id| metrics::lookup(id).expect("a catalog metric"))
        .collect()
}

fn nulls(ids: impl IntoIterator<Item = &'static str>) -> BTreeMap<&'static str, Option<Measure>> {
    ids.into_iter().map(|id| (id, None)).collect()
}

fn invalid(e: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e)
}

fn block(
    trial: &Path,
    rel: &Path,
    pricing: Option<&Pricing>,
) -> std::io::Result<(Block, Vec<String>)> {
    let shown = rel.display().to_string();
    let path = trial.join(rel);
    if !path.is_dir() {
        return Ok((
            Block {
                root: shown,
                present: false,
                problems: vec![],
                sessions: 0,
                totals: nulls(CATALOG.iter().map(|d| d.id)),
                models: vec![],
                tools: vec![],
                time: nulls(TIME_METRICS.iter().copied()),
                units: vec![],
            },
            vec![],
        ));
    }
    let (ds, mut problems) = read_roots(&[Root {
        path,
        agent: Agent::ClaudeCode,
    }])?;
    let opts = |grain| sessions::Options {
        dataset_dir: shown.clone(),
        grain,
        metrics: CATALOG.iter().map(|d| d.id.to_string()).collect(),
        pricing: pricing.cloned(),
        sort: None,
        top: None,
        filter_from: None,
        filter_to: None,
        filter_projects: vec![],
        labels: Default::default(),
    };
    let totals = sessions::table(&ds, &opts(Grain::Session)).map_err(invalid)?;
    let units = sessions::table(&ds, &opts(Grain::Unit)).map_err(invalid)?;
    let idx = Index::new(&ds);
    let cx = Context {
        pricing,
        columns: &ds.columns,
    };
    let all = idx.members(ds.sessions.iter().map(|s| s.session_id.as_str()));

    let mut by_model: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    for a in &all.api_calls {
        by_model.entry(a.model.as_str()).or_default().push(*a);
    }
    let model_defs = defs(MODEL_METRICS);
    let mut models: Vec<ModelRow> = by_model
        .into_iter()
        .map(|(model, calls)| {
            let only = Members {
                api_calls: calls,
                ..Default::default()
            };
            ModelRow {
                model: model.to_string(),
                metrics: model_defs
                    .iter()
                    .map(|d| (d.id, metrics::compute(d, &only, &cx)))
                    .collect(),
            }
        })
        .collect();
    let requests = |m: &ModelRow| m.metrics["requests"].and_then(|v| v.value()).unwrap_or(0.0);
    models.sort_by(|a, b| {
        requests(b)
            .total_cmp(&requests(a))
            .then_with(|| a.model.cmp(&b.model))
    });

    let time = defs(TIME_METRICS)
        .into_iter()
        .map(|d| (d.id, metrics::compute(d, &all, &cx)))
        .collect();
    let notes = totals
        .notes
        .iter()
        .map(|n| format!("{shown}: {n}"))
        .collect();
    Ok((
        Block {
            root: shown,
            present: true,
            problems: problems.pop().unwrap_or_default(),
            sessions: ds.sessions.len(),
            totals: totals.totals,
            models,
            tools: tools::rows(&all, &cx),
            time,
            units: units.rows,
        },
        notes,
    ))
}

/// Reads one trial directory. An error only when the directory does not
/// exist or a root cannot be listed.
pub fn read(dir: &Path, opts: &Options) -> std::io::Result<Trial> {
    if !dir.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} is not a directory", dir.display()),
        ));
    }
    let pricing = opts.pricing.as_ref();
    let (agent, mut notes) = block(dir, Path::new(AGENT_ROOT), pricing)?;
    let mut nested = Vec::new();
    for n in &opts.nested {
        let (b, more) = block(dir, &n.join("projects"), pricing)?;
        nested.push(b);
        notes.extend(more);
    }
    Ok(Trial {
        trial_version: TRIAL_VERSION,
        metrics_version: METRICS_VERSION,
        generator: format!("grndreport {}", env!("CARGO_PKG_VERSION")),
        grindstone: GrindstoneInfo {
            crate_version: grindstone::tables::GENERATOR_VERSION,
            schema: grindstone::tables::SCHEMA_VERSION,
        },
        trial: dir.display().to_string(),
        pricing: opts.pricing.as_ref().map(|p| PricingInfo {
            version: p.version.clone(),
            currency: p.currency.clone(),
        }),
        metrics: CATALOG.to_vec(),
        agent,
        nested,
        notes,
    })
}

pub fn render_json(t: &Trial) -> String {
    serde_json::to_string_pretty(t).expect("trial serializes") + "\n"
}

/// A Markdown digest for a person or an agent; programs read the JSON.
pub fn render_markdown(t: &Trial) -> String {
    let currency = t
        .pricing
        .as_ref()
        .map(|p| p.currency.as_str())
        .unwrap_or("");
    let def = |id: &str| metrics::lookup(id).expect("a catalog metric");
    let mut o = String::new();
    let _ = writeln!(o, "# grndreport trial\n");
    let _ = writeln!(
        o,
        "Trial `{}`; {}, metrics {}, {}, grindstone {} (schema {}).\n",
        t.trial,
        t.trial_version,
        t.metrics_version,
        t.generator,
        t.grindstone.crate_version,
        t.grindstone.schema
    );
    for (name, b) in
        std::iter::once(("agent", &t.agent)).chain(t.nested.iter().map(|b| ("nested", b)))
    {
        let _ = writeln!(o, "## {name}: `{}`\n", b.root);
        if !b.present {
            let _ = writeln!(o, "Not present: nothing recorded.\n");
            continue;
        }
        let _ = writeln!(o, "{} session(s), {} unit(s).\n", b.sessions, b.units.len());
        for p in &b.problems {
            let _ = writeln!(o, "- unreadable: `{}`: {}", md(&p.path), md(&p.error));
        }
        let _ = writeln!(o, "| metric | value |\n| --- | --- |");
        for id in [
            "requests",
            "input_total",
            "output",
            "tool_calls",
            "tool_errors",
            "repeated_tool_calls",
            "user_prompts",
            "cost_declared",
            "cost_declared_final",
            "cost_priced",
        ] {
            let _ = writeln!(
                o,
                "| `{id}` | {} |",
                cell(def(id), b.totals.get(id).copied().flatten(), currency)
            );
        }
        let _ = writeln!(o, "\n### Time\n\n| metric | value |\n| --- | --- |");
        for id in TIME_METRICS {
            let _ = writeln!(
                o,
                "| `{id}` | {} |",
                cell(def(id), b.time.get(id).copied().flatten(), currency)
            );
        }
        let _ = writeln!(o, "\n### Models\n");
        let _ = writeln!(o, "| model | {} |", MODEL_METRICS.join(" | "));
        let _ = writeln!(o, "|{}", " --- |".repeat(MODEL_METRICS.len() + 1));
        for m in &b.models {
            let cells: Vec<String> = MODEL_METRICS
                .iter()
                .map(|id| cell(def(id), m.metrics.get(id).copied().flatten(), currency))
                .collect();
            let _ = writeln!(o, "| {} | {} |", md(&m.model), cells.join(" | "));
        }
        let _ = writeln!(o, "\n### Tools\n");
        let _ = writeln!(
            o,
            "| tool | calls | errors | repeated | p50 | p90 | total |"
        );
        let _ = writeln!(o, "|{}", " --- |".repeat(7));
        for r in &b.tools {
            let m = |id: &str| cell(def(id), r.metrics.get(id).copied().flatten(), currency);
            let d = &r.duration_ms;
            let ms = |v: Option<f64>| {
                v.map(|v| fmt_ms(v as i64))
                    .unwrap_or_else(|| "no data".into())
            };
            let _ = writeln!(
                o,
                "| {} | {} | {} | {} | {} | {} | {} |",
                md(&r.tool),
                m("tool_calls"),
                m("tool_errors"),
                m("repeated_tool_calls"),
                ms(d.p50),
                ms(d.p90),
                m("tool_ms")
            );
        }
        let _ = writeln!(o, "\n### Units\n");
        let _ = writeln!(
            o,
            "| unit | kind | parent | requests | tool_calls | wall_ms |"
        );
        let _ = writeln!(o, "|{}", " --- |".repeat(6));
        for r in &b.units {
            let m = |id: &str| cell(def(id), r.metrics.get(id).copied().flatten(), currency);
            let _ = writeln!(
                o,
                "| `{}` | {} | {} | {} | {} | {} |",
                r.unit,
                r.kind,
                r.parent.as_deref().unwrap_or(""),
                m("requests"),
                m("tool_calls"),
                m("wall_ms")
            );
        }
        let _ = writeln!(o);
    }
    if !t.notes.is_empty() {
        let _ = writeln!(o, "## Notes\n");
        for n in &t.notes {
            let _ = writeln!(o, "- {}", md(n));
        }
    }
    o
}
