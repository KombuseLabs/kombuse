use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use chrono::{NaiveDate, TimeZone, Utc};
use clap::{Args, Parser, Subcommand, ValueEnum};
use grndreport::compare::{self, Source};
use grndreport::{
    analyze, cohorts, load_all, load_manifest, merge_manifests, metrics, schema, sessions, Filter,
    Format, Options, Pricing,
};

#[derive(Parser)]
#[command(
    name = "grndreport",
    version,
    about = "Render grindstone datasets as a usage report, check them against grindstone's schema, \
             or compare their values with another analytics",
    after_help = "Exit 0 rendered, 1 error, 2 no dataset or unsupported schema.\n\
                  Time windows are measured against the dataset's coverage end, not the clock,\n\
                  so the same command on the same dataset always gives the same report.",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    #[command(flatten)]
    report: ReportArgs,
}

#[derive(Subcommand)]
enum Cmd {
    /// One row per session with every metric of the catalog, each value with
    /// how many of the items it should cover it holds (see grndreport's
    /// README and --list-metrics)
    Sessions {
        #[command(flatten)]
        table: TableArgs,
        /// Order rows by this metric, highest first
        #[arg(long)]
        sort: Option<String>,
        /// Keep only the first N rows; the totals still cover every session
        #[arg(long)]
        top: Option<usize>,
        /// Output format
        #[arg(long, short = 'f', value_enum, default_value_t = SessionsFmt::Md)]
        format: SessionsFmt,
        /// Write to this file instead of stdout
        #[arg(long, short = 'o')]
        to: Option<PathBuf>,
        /// Print the metric catalog and exit
        #[arg(long)]
        list_metrics: bool,
    },
    /// What an agent did in one Harbor trial directory, from its own
    /// transcripts (`agent/sessions/projects`, and nested runs): totals, per
    /// model, per tool, time, per transcript (contract `grndreport-trial/1`)
    #[cfg(feature = "fs")]
    Trial {
        /// The trial (attempt) directory
        dir: PathBuf,
        /// A Claude Code config directory of nested runs, relative to the
        /// trial directory (e.g. agent/cast/claude); repeatable
        #[arg(long)]
        nested: Vec<PathBuf>,
        /// Price table (TOML or JSON, per million tokens by model); adds cost_priced
        #[arg(long)]
        pricing: Option<PathBuf>,
        /// Output format
        #[arg(long, short = 'f', value_enum, default_value_t = CohortsFmt::Md)]
        format: CohortsFmt,
        /// Write to this file instead of stdout
        #[arg(long, short = 'o')]
        to: Option<PathBuf>,
    },
    /// One row per tool name: calls, errors, denials, retries, repeated
    /// calls, non-zero exits, result bytes, and how durations and result
    /// sizes spread
    Tools {
        #[command(flatten)]
        table: TableArgs,
        /// Split shell (`exec`) tool calls into `<tool>:<subcommand_class>` rows
        /// (e.g. `bash:joern_query`, `bash:cvc5`, `bash:cargo_test`) using
        /// `tool_inputs` commands from `--include-text` scans
        #[arg(long)]
        split_bash: bool,
        /// Keep only the N tools with the most calls
        #[arg(long)]
        top: Option<usize>,
        /// Output format
        #[arg(long, short = 'f', value_enum, default_value_t = CohortsFmt::Md)]
        format: CohortsFmt,
        /// Write to this file instead of stdout
        #[arg(long, short = 'o')]
        to: Option<PathBuf>,
    },
    /// The sessions table's rows grouped (by provider, kind, project, day, a
    /// label, ...): per group each metric's total and how the rows' values
    /// spread (p50, p90, p99)
    Cohorts {
        #[command(flatten)]
        table: TableArgs,
        /// Group by this dimension (repeatable): provider, kind, project,
        /// git_branch, entrypoint, cli_version, agent_type, day, label:<key>
        #[arg(long = "by")]
        by: Vec<String>,
        /// Output format
        #[arg(long, short = 'f', value_enum, default_value_t = CohortsFmt::Md)]
        format: CohortsFmt,
        /// Write to this file instead of stdout
        #[arg(long, short = 'o')]
        to: Option<PathBuf>,
    },
    /// Check every table's Parquet files against grindstone's schema contract
    /// (exit 1 when a column is missing, unexpected, of another type or
    /// nullable where the contract says it is not)
    Schema {
        /// grindstone output directory (repeatable: datasets read as one)
        #[arg(long, default_value = "./out")]
        out: Vec<PathBuf>,
        /// Output format
        #[arg(long, short = 'f', value_enum, default_value_t = CheckFmt::Text)]
        format: CheckFmt,
    },
    /// Scan archived multi-arm session directories or JSONL event transcripts for friction
    /// counters, bounded redacted evidence snippets, and per-arm trajectories
    /// (contract `grndreport-friction/1`)
    Friction {
        /// Archived session directory containing `manifest.json` (repeatable)
        #[arg(long = "session-dir")]
        session_dirs: Vec<PathBuf>,
        /// Standalone `events.jsonl` transcript path (repeatable)
        #[arg(long = "events")]
        events: Vec<PathBuf>,
        /// Optional base directory for relative snippet `source_path` rendering
        #[arg(long = "base-dir")]
        base_dir: Option<PathBuf>,
        /// Output format
        #[arg(long, short = 'f', value_enum, default_value_t = CohortsFmt::Json)]
        format: CohortsFmt,
        /// Write to this file instead of stdout
        #[arg(long, short = 'o')]
        to: Option<PathBuf>,
    },
    /// Compare values unit by unit (transcript file or thread) between two
    /// sources: grindstone dataset directories or SQL files that leave a
    /// `units` view (see grndreport's README)
    Compare {
        /// Left side: a grindstone dataset directory (repeatable) or a .sql file
        #[arg(long, required = true)]
        left: Vec<PathBuf>,
        /// Right side: a grindstone dataset directory (repeatable) or a .sql file
        #[arg(long, required = true)]
        right: Vec<PathBuf>,
        /// Name of the left side in the output
        #[arg(long, default_value = "left")]
        left_label: String,
        /// Name of the right side in the output
        #[arg(long, default_value = "right")]
        right_label: String,
        /// Value for ${NAME} in a SQL source, as NAME=VALUE (repeatable)
        #[arg(long = "var")]
        vars: Vec<String>,
        /// Compare per parent: subagents and child threads count towards it
        #[arg(long)]
        rollup: bool,
        /// Largest differences listed per metric
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Output format
        #[arg(long, short = 'f', value_enum, default_value_t = CompareFmt::Md)]
        format: CompareFmt,
        /// Write to this file instead of stdout
        #[arg(long, short = 'o')]
        to: Option<PathBuf>,
    },
}

/// Which dataset and which of its sessions.
#[derive(Args)]
struct DataArgs {
    /// grindstone output directory (holds manifest.json and facts/);
    /// repeatable, e.g. a Claude Code and a Codex dataset read as one
    #[arg(long, default_value = "./out")]
    out: Vec<PathBuf>,
    /// Only the last N days/weeks/hours before the dataset's coverage end, e.g. 30d, 2w, 12h
    #[arg(long)]
    since: Option<String>,
    /// Sessions ending on or after this date (YYYY-MM-DD, UTC)
    #[arg(long)]
    from: Option<NaiveDate>,
    /// Sessions starting before this date (YYYY-MM-DD, UTC, exclusive)
    #[arg(long)]
    to_date: Option<NaiveDate>,
    /// Keep sessions whose project slug or working directory contains this text (repeatable)
    #[arg(long = "project")]
    projects: Vec<String>,
}

/// The rows of a sessions table: dataset, grain, metrics, prices, labels.
#[derive(Args)]
struct TableArgs {
    #[command(flatten)]
    data: DataArgs,
    /// Rows: one per grindstone session, per root thread (Codex child
    /// threads summed in), or per transcript file (subagents on their own)
    #[arg(long, value_enum, default_value_t = GrainArg::Session)]
    grain: GrainArg,
    /// Compute only this metric (repeatable; default: the whole catalog)
    #[arg(long = "metric")]
    metrics: Vec<String>,
    /// Price table (TOML or JSON, per million tokens by model); adds cost_priced
    #[arg(long)]
    pricing: Option<PathBuf>,
    /// Label file (CSV or JSON, repeatable): labels for sessions, transcripts,
    /// projects or working directories (see grndreport's README)
    #[arg(long = "labels")]
    labels: Vec<PathBuf>,
}

#[derive(Args)]
struct ReportArgs {
    #[command(flatten)]
    data: DataArgs,
    /// Output format
    #[arg(long, short = 'f', value_enum, default_value_t = Fmt::Text)]
    format: Fmt,
    /// Write to this file instead of stdout
    #[arg(long, short = 'o')]
    to: Option<PathBuf>,
    /// Rows to keep in ranked tables before folding the rest into "other"
    #[arg(long, default_value_t = 12)]
    top: usize,
    /// Price table (TOML or JSON, USD per million tokens by model); adds a cost section
    #[arg(long)]
    pricing: Option<PathBuf>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Fmt {
    /// Aligned terminal text
    Text,
    /// Markdown digest with a glossary, for agents
    Md,
    /// Self-contained HTML page with charts
    Html,
    /// The report struct as JSON
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
enum SessionsFmt {
    /// A Markdown table with the metric glossary, for agents
    Md,
    /// The table as JSON
    Json,
    /// CSV, one line per row and metric; `compare` reads it as a side
    Long,
    /// The long form as Parquet (needs --to)
    Parquet,
}

#[derive(Clone, Copy, ValueEnum)]
enum CohortsFmt {
    /// Markdown tables with the metric glossary, for agents
    Md,
    /// The groups as JSON
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
enum GrainArg {
    /// One row per grindstone session
    Session,
    /// Codex child threads summed into the thread that spawned them
    Root,
    /// One row per transcript file: Claude Code subagents on their own
    Unit,
}

#[derive(Clone, Copy, ValueEnum)]
enum CheckFmt {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
enum CompareFmt {
    Md,
    Json,
}

fn parse_since(s: &str) -> Result<i64, String> {
    let (num, unit) = s.split_at(s.trim_end_matches(|c: char| c.is_ascii_alphabetic()).len());
    let n: i64 = num
        .parse()
        .map_err(|_| format!("--since {s:?}: want a number followed by h, d or w"))?;
    let ms = match unit {
        "h" => 3_600_000,
        "d" | "" => 86_400_000,
        "w" => 7 * 86_400_000,
        _ => return Err(format!("--since {s:?}: unit must be h, d or w")),
    };
    Ok(n * ms)
}

fn emit(to: &Option<PathBuf>, body: &str) -> Result<(), (u8, String)> {
    match to {
        Some(path) => {
            std::fs::write(path, body)
                .map_err(|e| (1, format!("writing {}: {e}", path.display())))?;
            eprintln!("wrote {}", path.display());
        }
        None => print!("{body}"),
    }
    Ok(())
}

/// The datasets' merged manifest and the session filter the arguments ask for.
fn selection(d: &DataArgs) -> Result<(grndreport::Manifest, Filter), (u8, String)> {
    let manifests = d
        .out
        .iter()
        .map(|d| load_manifest(d))
        .collect::<anyhow::Result<Vec<_>>>()
        .map_err(|e| (2, format!("{e:#}")))?;
    let manifest = merge_manifests(manifests);
    let mut filter = Filter {
        projects: d.projects.clone(),
        ..Default::default()
    };
    if let Some(day) = d.from {
        filter.from_ms = Some(
            Utc.from_utc_datetime(&day.and_hms_opt(0, 0, 0).unwrap())
                .timestamp_millis(),
        );
    }
    if let Some(day) = d.to_date {
        filter.to_ms = Some(
            Utc.from_utc_datetime(&day.and_hms_opt(0, 0, 0).unwrap())
                .timestamp_millis(),
        );
    }
    if let Some(s) = &d.since {
        let span = parse_since(s).map_err(|e| (1, e))?;
        let end = manifest
            .coverage
            .end
            .as_deref()
            .and_then(|e| chrono::DateTime::parse_from_rfc3339(e).ok())
            .map(|d| d.timestamp_millis())
            .ok_or_else(|| {
                (
                    2,
                    "manifest has no coverage.end to anchor --since on".to_string(),
                )
            })?;
        filter.from_ms = Some(filter.from_ms.map_or(end - span, |f| f.max(end - span)));
    }
    Ok((manifest, filter))
}

fn load_pricing(p: &Option<PathBuf>) -> Result<Option<Pricing>, (u8, String)> {
    p.as_ref()
        .map(|p| Pricing::load(p).map_err(|e| (1, format!("{e:#}"))))
        .transpose()
}

fn dirs(d: &DataArgs) -> String {
    d.out
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn report(cli: ReportArgs) -> Result<ExitCode, (u8, String)> {
    let (manifest, filter) = selection(&cli.data)?;
    let pricing = load_pricing(&cli.pricing)?;
    let sessions_in_dataset = manifest
        .tables
        .get("sessions")
        .map(|t| t.rows as usize)
        .unwrap_or(0);
    let ds = load_all(&cli.data.out, &filter).map_err(|e| (2, format!("{e:#}")))?;
    let opts = Options {
        dataset_dir: dirs(&cli.data),
        top: cli.top.max(1),
        pricing,
        filter_from: filter.from_ms,
        filter_to: filter.to_ms,
        filter_projects: filter.projects.clone(),
        sessions_in_dataset: sessions_in_dataset.max(ds.sessions.len()),
    };
    let report = analyze(&ds, &opts);
    let format = match cli.format {
        Fmt::Text => Format::Text,
        Fmt::Md => Format::Markdown,
        Fmt::Html => Format::Html,
        Fmt::Json => Format::Json,
    };
    emit(&cli.to, &format.render(&report))?;
    Ok(ExitCode::SUCCESS)
}

fn source(paths: Vec<PathBuf>) -> Result<Source, (u8, String)> {
    let ext = |p: &PathBuf, e: &[&str]| {
        p.extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| e.contains(&x))
    };
    match paths.as_slice() {
        [p] if ext(p, &["sql"]) => Ok(Source::Sql(p.clone())),
        [p] if ext(p, &["csv", "parquet"]) => Ok(Source::Long(p.clone())),
        _ if paths.iter().any(|p| ext(p, &["sql", "csv", "parquet"])) => Err((
            1,
            "a side is one .sql file, one long-form .csv or .parquet file, \
             or grindstone dataset directories"
                .into(),
        )),
        _ => Ok(Source::Grindstone(paths)),
    }
}

fn list_metrics() -> String {
    let mut o = String::new();
    for d in metrics::CATALOG {
        o.push_str(&format!(
            "{:<22} {:<8} {:<10} {:<9} {}\n",
            d.id,
            d.unit,
            d.item.as_str(),
            d.mark.as_str(),
            d.definition
        ));
    }
    o
}

/// The dataset and the sessions options the arguments ask for.
fn table_options(
    a: TableArgs,
) -> Result<(grndreport::model::Dataset, sessions::Options), (u8, String)> {
    let (_, filter) = selection(&a.data)?;
    let pricing = load_pricing(&a.pricing)?;
    let mut labels = grndreport::labels::Labels::default();
    for p in &a.labels {
        labels.load(p).map_err(|e| (1, format!("{e:#}")))?;
    }
    let ds = load_all(&a.data.out, &filter).map_err(|e| (2, format!("{e:#}")))?;
    let opts = sessions::Options {
        dataset_dir: dirs(&a.data),
        grain: match a.grain {
            GrainArg::Session => sessions::Grain::Session,
            GrainArg::Root => sessions::Grain::Root,
            GrainArg::Unit => sessions::Grain::Unit,
        },
        metrics: a.metrics,
        pricing,
        sort: None,
        top: None,
        filter_from: filter.from_ms,
        filter_to: filter.to_ms,
        filter_projects: filter.projects.clone(),
        labels,
    };
    Ok((ds, opts))
}

fn sessions_cmd(
    table: TableArgs,
    sort: Option<String>,
    top: Option<usize>,
    format: SessionsFmt,
    to: Option<PathBuf>,
) -> Result<ExitCode, (u8, String)> {
    let (ds, mut opts) = table_options(table)?;
    opts.sort = sort;
    opts.top = top;
    let t = sessions::table(&ds, &opts).map_err(|e| (1, e))?;
    let body = match format {
        SessionsFmt::Md => sessions::render_markdown(&t),
        SessionsFmt::Json => sessions::render_json(&t),
        SessionsFmt::Long => sessions::render_long(&t),
        SessionsFmt::Parquet => {
            let path = to.ok_or((1, "--format parquet needs --to FILE".to_string()))?;
            sessions::write_parquet(&t, &path)
                .map_err(|e| (1, format!("writing {}: {e:#}", path.display())))?;
            eprintln!("wrote {}", path.display());
            return Ok(ExitCode::SUCCESS);
        }
    };
    emit(&to, &body)?;
    Ok(ExitCode::SUCCESS)
}

fn run(cli: Cli) -> Result<ExitCode, (u8, String)> {
    match cli.cmd {
        None => report(cli.report),
        Some(Cmd::Sessions {
            list_metrics: true, ..
        }) => {
            print!("{}", list_metrics());
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Sessions {
            table,
            sort,
            top,
            format,
            to,
            list_metrics: false,
        }) => sessions_cmd(table, sort, top, format, to),
        #[cfg(feature = "fs")]
        Some(Cmd::Trial {
            dir,
            nested,
            pricing,
            format,
            to,
        }) => {
            let opts = grndreport::trial::Options {
                nested,
                pricing: load_pricing(&pricing)?,
            };
            let t = grndreport::trial::read(&dir, &opts).map_err(|e| {
                let code = if e.kind() == std::io::ErrorKind::NotFound {
                    2
                } else {
                    1
                };
                (code, format!("{}: {e}", dir.display()))
            })?;
            let body = match format {
                CohortsFmt::Md => grndreport::trial::render_markdown(&t),
                CohortsFmt::Json => grndreport::trial::render_json(&t),
            };
            emit(&to, &body)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Tools {
            table,
            split_bash,
            top,
            format,
            to,
        }) => {
            let out_dirs = table.data.out.clone();
            let (mut ds, mut opts) = table_options(table)?;
            if split_bash {
                grndreport::read::load_tool_commands(&out_dirs, &mut ds)
                    .map_err(|e| (2, format!("{e:#}")))?;
            }
            opts.top = top;
            let t =
                grndreport::tools::table_with_split(&ds, &opts, split_bash).map_err(|e| (1, e))?;
            let body = match format {
                CohortsFmt::Md => grndreport::tools::render_markdown(&t),
                CohortsFmt::Json => grndreport::tools::render_json(&t),
            };
            emit(&to, &body)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Cohorts {
            table,
            by,
            format,
            to,
        }) => {
            let by = by
                .iter()
                .map(|b| b.parse::<cohorts::Dim>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| (1, e))?;
            let (ds, opts) = table_options(table)?;
            let c = cohorts::table(&ds, &cohorts::Options { sessions: opts, by })
                .map_err(|e| (1, e))?;
            let body = match format {
                CohortsFmt::Md => cohorts::render_markdown(&c),
                CohortsFmt::Json => cohorts::render_json(&c),
            };
            emit(&to, &body)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Schema { out, format }) => {
            let r = schema::check(&out).map_err(|e| (2, format!("{e:#}")))?;
            let body = match format {
                CheckFmt::Text => schema::render_text(&r),
                CheckFmt::Json => serde_json::to_string_pretty(&r).expect("serializes") + "\n",
            };
            print!("{body}");
            Ok(if r.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        Some(Cmd::Friction {
            session_dirs,
            events,
            base_dir,
            format,
            to,
        }) => {
            let digest =
                grndreport::friction::scan_sessions(&session_dirs, &events, base_dir.as_deref());
            let body = match format {
                CohortsFmt::Md => grndreport::friction::render_markdown(&digest),
                CohortsFmt::Json => grndreport::friction::render_json(&digest),
            };
            emit(&to, &body)?;
            Ok(ExitCode::SUCCESS)
        }
        Some(Cmd::Compare {
            left,
            right,
            left_label,
            right_label,
            vars,
            rollup,
            top,
            format,
            to,
        }) => {
            let mut v = BTreeMap::new();
            for kv in vars {
                let (k, val) = kv
                    .split_once('=')
                    .ok_or_else(|| (1, format!("--var {kv:?}: want NAME=VALUE")))?;
                v.insert(k.to_string(), val.to_string());
            }
            let opts = compare::Options {
                left: source(left)?,
                right: source(right)?,
                left_label,
                right_label,
                vars: v,
                rollup,
                top,
            };
            let r = compare::compare(&opts).map_err(|e| (1, format!("{e:#}")))?;
            let body = match format {
                CompareFmt::Md => compare::render_markdown(&r),
                CompareFmt::Json => serde_json::to_string_pretty(&r).expect("serializes") + "\n",
            };
            emit(&to, &body)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn main() -> ExitCode {
    match run(describe::parse()) {
        Ok(c) => c,
        Err((code, msg)) => {
            eprintln!("grndreport: {msg}");
            ExitCode::from(code)
        }
    }
}
