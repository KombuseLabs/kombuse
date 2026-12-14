//! The `cohorts` preset: the rows of the `sessions` table grouped by
//! dimensions (provider, kind, project, day, a label from a label file, ...),
//! and per group and metric two things:
//!
//! - `total`: the metric over the items of all the group's rows, computed as
//!   for one row (distinct counts stay distinct), with its coverage;
//! - `per_row`: how the rows' values spread, nearest-rank percentiles over
//!   the rows that hold a value (`n` of `of` rows), null where none does.
//!
//! Groups are ordered by their number of rows, then by key.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::str::FromStr;

use serde::Serialize;

use crate::measure::{Distribution, Measure};
use crate::metrics::{self, Context, Index, MetricDef, METRICS_VERSION};
use crate::model::Dataset;
use crate::sessions::{
    self, cell, glossary, md, DatasetInfo, FilterInfo, Grain, Part, PricingInfo, Row,
};
use crate::util::{fmt_int, fmt_ms};

pub const COHORTS_VERSION: &str = "1";

/// What rows are grouped by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dim {
    Provider,
    Kind,
    Project,
    GitBranch,
    Entrypoint,
    CliVersion,
    AgentType,
    /// The UTC date the row starts on.
    Day,
    /// A label from the label files.
    Label(String),
}

pub const DIMS: &str =
    "provider, kind, project, git_branch, entrypoint, cli_version, agent_type, day, label:<key>";

impl FromStr for Dim {
    type Err = String;
    fn from_str(s: &str) -> Result<Dim, String> {
        Ok(match s {
            "provider" => Dim::Provider,
            "kind" => Dim::Kind,
            "project" => Dim::Project,
            "git_branch" => Dim::GitBranch,
            "entrypoint" => Dim::Entrypoint,
            "cli_version" => Dim::CliVersion,
            "agent_type" => Dim::AgentType,
            "day" => Dim::Day,
            _ => match s.strip_prefix("label:") {
                Some(k) if !k.is_empty() => Dim::Label(k.to_string()),
                _ => return Err(format!("group by {s:?}: want one of {DIMS}")),
            },
        })
    }
}

impl Dim {
    pub fn name(&self) -> String {
        match self {
            Dim::Provider => "provider".into(),
            Dim::Kind => "kind".into(),
            Dim::Project => "project".into(),
            Dim::GitBranch => "git_branch".into(),
            Dim::Entrypoint => "entrypoint".into(),
            Dim::CliVersion => "cli_version".into(),
            Dim::AgentType => "agent_type".into(),
            Dim::Day => "day".into(),
            Dim::Label(k) => format!("label:{k}"),
        }
    }

    /// The row's value, None where it has none.
    pub fn value(&self, r: &Row) -> Option<String> {
        match self {
            Dim::Provider => Some(r.provider.clone()),
            Dim::Kind => Some(r.kind.to_string()),
            Dim::Project => Some(r.project_label.clone()),
            Dim::GitBranch => r.git_branch.clone(),
            Dim::Entrypoint => r.entrypoint.clone(),
            Dim::CliVersion => r.cli_version.clone(),
            Dim::AgentType => r.agent_type.clone(),
            Dim::Day => r.start.get(..10).map(String::from),
            Dim::Label(k) => r.labels.get(k).cloned(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    /// The rows: grain, metrics, pricing, labels, filter. `sort` and `top`
    /// are ignored; every row counts.
    pub sessions: sessions::Options,
    pub by: Vec<Dim>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Cohorts {
    pub cohorts_version: &'static str,
    pub metrics_version: &'static str,
    pub grain: Grain,
    pub by: Vec<String>,
    pub dataset: DatasetInfo,
    pub filter: FilterInfo,
    pub pricing: Option<PricingInfo>,
    pub metrics: Vec<MetricDef>,
    pub rows: usize,
    pub groups: Vec<Group>,
    /// Over every selected session, as in `sessions`.
    pub totals: BTreeMap<&'static str, Option<Measure>>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Group {
    /// Dimension name to the group's value; null for rows without one.
    pub key: BTreeMap<String, Option<String>>,
    pub rows: usize,
    pub metrics: BTreeMap<&'static str, GroupMetric>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GroupMetric {
    /// Over the items of all the group's rows; null where the dataset cannot
    /// know the metric.
    pub total: Option<Measure>,
    pub per_row: Distribution,
}

pub fn table(ds: &Dataset, opts: &Options) -> Result<Cohorts, String> {
    let mut so = opts.sessions.clone();
    so.sort = None;
    so.top = None;
    let t = sessions::table(ds, &so)?;

    let mut groups: BTreeMap<Vec<Option<String>>, Vec<&Row>> = BTreeMap::new();
    for r in &t.rows {
        let key = opts.by.iter().map(|d| d.value(r)).collect();
        groups.entry(key).or_default().push(r);
    }
    let idx = Index::new(ds);
    let cx = Context {
        pricing: so.pricing.as_ref(),
        columns: &ds.columns,
    };
    let mut out: Vec<Group> = groups
        .into_iter()
        .map(|(key, rows)| {
            let parts: Vec<Part> = rows.iter().flat_map(|r| r.parts.iter().cloned()).collect();
            let m = sessions::members(&idx, &parts);
            let metrics = t
                .metrics
                .iter()
                .map(|d| {
                    let per_row = Distribution::of(rows.iter().map(|r| {
                        r.metrics
                            .get(d.id)
                            .copied()
                            .flatten()
                            .and_then(|m| m.value())
                    }));
                    let total = metrics::compute(d, &m, &cx);
                    (d.id, GroupMetric { total, per_row })
                })
                .collect();
            Group {
                key: opts.by.iter().map(|d| d.name()).zip(key).collect(),
                rows: rows.len(),
                metrics,
            }
        })
        .collect();
    out.sort_by(|a, b| b.rows.cmp(&a.rows).then_with(|| a.key.cmp(&b.key)));

    let mut notes = t.notes.clone();
    for d in &opts.by {
        let none = t.rows.iter().filter(|r| d.value(r).is_none()).count();
        if none > 0 {
            notes.push(format!(
                "{none} of {} row(s) have no {}; they form the group where it is null",
                t.rows.len(),
                d.name()
            ));
        }
    }
    Ok(Cohorts {
        cohorts_version: COHORTS_VERSION,
        metrics_version: METRICS_VERSION,
        grain: t.grain,
        by: opts.by.iter().map(Dim::name).collect(),
        dataset: t.dataset,
        filter: t.filter,
        pricing: t.pricing,
        metrics: t.metrics,
        rows: t.rows.len(),
        groups: out,
        totals: t.totals,
        notes,
    })
}

pub fn render_json(c: &Cohorts) -> String {
    serde_json::to_string_pretty(c).expect("cohorts serialize") + "\n"
}

fn stat(d: &MetricDef, v: Option<f64>) -> String {
    match v {
        None => "no data".into(),
        Some(v) => match d.unit {
            "ms" => fmt_ms(v as i64),
            "usd" | "currency" => format!("{v:.2}"),
            _ if v.fract() == 0.0 => fmt_int(v as i64),
            _ => format!("{v:.1}"),
        },
    }
}

/// The group's key in the order the dimensions were given.
fn key_cells(by: &[String], g: &Group) -> Vec<String> {
    by.iter()
        .map(|b| {
            g.key
                .get(b)
                .cloned()
                .flatten()
                .map(|v| md(&v))
                .unwrap_or_else(|| "(none)".into())
        })
        .collect()
}

/// A Markdown digest for an agent: the groups with each metric's total,
/// then per metric how the rows' values spread within each group.
pub fn render_markdown(c: &Cohorts) -> String {
    let currency = c
        .pricing
        .as_ref()
        .map(|p| p.currency.as_str())
        .unwrap_or("");
    let grain = serde_json::to_value(c.grain).unwrap();
    let mut o = String::new();
    let _ = writeln!(o, "# grindstone cohorts\n");
    let _ = writeln!(
        o,
        "Dataset `{}` ({}, schema {}), grain `{}`, {} row(s) in {} group(s) by {}; \
         cohorts {}, metrics {}.\n",
        c.dataset.dir,
        c.dataset.generator,
        c.dataset.schema_version,
        grain.as_str().unwrap_or(""),
        c.rows,
        c.groups.len(),
        if c.by.is_empty() {
            "nothing (one group)".to_string()
        } else {
            c.by.iter()
                .map(|b| format!("`{b}`"))
                .collect::<Vec<_>>()
                .join(", ")
        },
        c.cohorts_version,
        c.metrics_version
    );
    o.push_str(&glossary(&c.metrics, currency));
    let _ = writeln!(
        o,
        "A group's total is computed over the items of all its rows, like one row; \
         `p50`, `p90`, `p99` are nearest-rank percentiles over the rows that hold a value.\n"
    );

    let _ = writeln!(o, "## Groups\n");
    let mut head: Vec<String> = c.by.clone();
    head.push("rows".into());
    head.extend(c.metrics.iter().map(|d| d.id.to_string()));
    let _ = writeln!(o, "| {} |", head.join(" | "));
    let _ = writeln!(o, "|{}", " --- |".repeat(head.len()));
    for g in &c.groups {
        let mut cells = key_cells(&c.by, g);
        cells.push(g.rows.to_string());
        cells.extend(
            c.metrics
                .iter()
                .map(|d| cell(d, g.metrics[d.id].total, currency)),
        );
        let _ = writeln!(o, "| {} |", cells.join(" | "));
    }

    let _ = writeln!(o, "\n## Per row\n");
    for d in &c.metrics {
        let _ = writeln!(o, "### `{}`\n", d.id);
        let mut head: Vec<String> = c.by.clone();
        head.extend(
            ["rows with a value", "p50", "p90", "p99", "max", "mean"]
                .iter()
                .map(|s| s.to_string()),
        );
        let _ = writeln!(o, "| {} |", head.join(" | "));
        let _ = writeln!(o, "|{}", " --- |".repeat(head.len()));
        for g in &c.groups {
            let r = &g.metrics[d.id].per_row;
            let mut cells = key_cells(&c.by, g);
            cells.push(format!("{} of {}", r.n, r.of));
            cells.extend(
                [r.p50, r.p90, r.p99, r.max, r.mean]
                    .iter()
                    .map(|v| stat(d, *v)),
            );
            let _ = writeln!(o, "| {} |", cells.join(" | "));
        }
        let _ = writeln!(o);
    }
    if !c.notes.is_empty() {
        let _ = writeln!(o, "## Notes\n");
        for n in &c.notes {
            let _ = writeln!(o, "- {}", md(n));
        }
    }
    o
}
