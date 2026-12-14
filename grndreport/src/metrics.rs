//! The metric catalog: per-session quantities over grindstone facts, each
//! with a stable id, a unit, the item it adds up, a mark that says how its
//! value comes about, and a definition.
//!
//! Ids are snake_case so they serve as column names, and a definition never
//! changes under the same id: a changed definition is a new id or a major
//! step of [`METRICS_VERSION`], a new metric a minor one.
//!
//! A value is computed over the items of a set of sessions or parts of
//! sessions ([`Members`], [`Span`]), never by adding up rows, so distinct
//! counts (`user_days`, `files_touched`) stay right when sessions are
//! grouped. Everything here
//! reads only [`Dataset`] rows; nothing needs DuckDB.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{TimeZone, Utc};
use serde::Serialize;

use crate::measure::Measure;
use crate::model::*;
use crate::pricing::Pricing;

pub const METRICS_VERSION: &str = "1.3";

/// What a metric adds up; `n` and `of` of its [`Measure`] count these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Item {
    Request,
    ToolCall,
    Cycle,
    FileTouch,
    FileRead,
    Session,
}

impl Item {
    /// The name the JSON output gives the item.
    pub fn as_str(self) -> &'static str {
        match self {
            Item::Request => "request",
            Item::ToolCall => "tool_call",
            Item::Cycle => "cycle",
            Item::FileTouch => "file_touch",
            Item::FileRead => "file_read",
            Item::Session => "session",
        }
    }
}

/// How a metric's value comes about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    /// Counted or read from transcript entries.
    Measured,
    /// A rule with a threshold, or an approximation.
    Derived,
    /// The CLI's own statement, not recomputed.
    Declared,
    /// Counts times the user's price table.
    Priced,
}

impl Mark {
    pub fn as_str(self) -> &'static str {
        match self {
            Mark::Measured => "measured",
            Mark::Derived => "derived",
            Mark::Declared => "declared",
            Mark::Priced => "priced",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    Requests,
    InputTotal,
    InputUncached,
    CacheRead,
    CacheWrite,
    Output,
    Reasoning,
    ToolCalls,
    ToolErrors,
    ToolDenials,
    ToolRetries,
    RepeatedToolCalls,
    ToolNonzeroExits,
    ToolResultBytes,
    ToolMs,
    Prompts,
    UserPrompts,
    UserDays,
    InterruptedCycles,
    WallMs,
    ActiveMs,
    ActiveMsGap300Drop,
    ActiveMsGap300Cap,
    HumanDwellMs,
    FilesTouched,
    FileReads,
    FilesRead,
    WholeFileReads,
    LinesRead,
    LinesReread,
    ApiMsDeclared,
    ToolMsDeclared,
    DurationMsDeclared,
    CostDeclared,
    CostDeclaredFinal,
    CostPriced,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct MetricDef {
    pub id: &'static str,
    #[serde(skip)]
    pub metric: Metric,
    /// `count`, `tokens`, `ms`, `days`, `files`, `lines`, `bytes`, `usd`, or
    /// `currency` (the price table's).
    pub unit: &'static str,
    pub item: Item,
    pub mark: Mark,
    pub definition: &'static str,
}

/// The gap limit of the two event-gap estimates of active time.
pub const GAP_LIMIT_MS: i64 = 300_000;

const fn def(
    id: &'static str,
    metric: Metric,
    unit: &'static str,
    item: Item,
    mark: Mark,
    definition: &'static str,
) -> MetricDef {
    MetricDef {
        id,
        metric,
        unit,
        item,
        mark,
        definition,
    }
}

/// Every metric, in report order.
pub const CATALOG: &[MetricDef] = catalog::CATALOG;

mod catalog {
    use super::Item::*;
    use super::Mark::*;
    use super::{def, Metric, MetricDef};

    #[rustfmt::skip]
    pub const CATALOG: &[MetricDef] = &[
        def("requests", Metric::Requests, "count", Request, Measured,
            "API requests, one per model response as grindstone deduplicates them"),
        def("input_total", Metric::InputTotal, "tokens", Request, Measured,
            "input tokens including cache reads and writes"),
        def("input_uncached", Metric::InputUncached, "tokens", Request, Measured,
            "input tokens neither read from nor written to the cache"),
        def("cache_read", Metric::CacheRead, "tokens", Request, Measured,
            "input tokens read from the cache"),
        def("cache_write", Metric::CacheWrite, "tokens", Request, Measured,
            "input tokens written to the cache (5 minute and 1 hour)"),
        def("output", Metric::Output, "tokens", Request, Measured,
            "output tokens, reasoning included"),
        def("reasoning", Metric::Reasoning, "tokens", Request, Measured,
            "the reasoning (thinking) share of output; not additive to output"),
        def("tool_calls", Metric::ToolCalls, "count", ToolCall, Measured,
            "tool calls, those of subagents (sidechains) included"),
        def("tool_errors", Metric::ToolErrors, "count", ToolCall, Measured,
            "tool calls whose result is an error"),
        def("tool_denials", Metric::ToolDenials, "count", ToolCall, Measured,
            "tool calls the user or a hook denied"),
        def("tool_retries", Metric::ToolRetries, "count", ToolCall, Measured,
            "tool calls that retry an earlier call"),
        def("repeated_tool_calls", Metric::RepeatedToolCalls, "count", ToolCall, Measured,
            "tool calls of the same tool, input and result as an earlier call of the same \
             transcript (by grindstone's input_sha256 and result_sha256); over the calls \
             holding both hashes (schema 1.7; a moved output without its file has none)"),
        def("tool_nonzero_exits", Metric::ToolNonzeroExits, "count", ToolCall, Measured,
            "tool calls whose transcript states a non-zero exit status; Claude Code states \
             it only for a Bash error result, so a non-zero exit it does not call an error \
             (grep finding nothing) is not counted; Codex states it for every command \
             (schema 1.7)"),
        def("tool_result_bytes", Metric::ToolResultBytes, "bytes", ToolCall, Measured,
            "size of the tool results as the transcript holds them (the JSON of the result \
             content; a moved output counts as its preview)"),
        def("tool_ms", Metric::ToolMs, "ms", ToolCall, Measured,
            "call to result, summed over the tool calls with a result; parallel calls \
             overlap, so it can exceed the wall time"),
        def("prompts", Metric::Prompts, "count", Cycle, Measured,
            "cycles of any kind: a person's prompts, automatic and agent turns"),
        def("user_prompts", Metric::UserPrompts, "count", Cycle, Measured,
            "cycles a person started: prompt_kind chat, slash_command or queued"),
        def("user_days", Metric::UserDays, "days", Cycle, Measured,
            "distinct UTC dates with a user prompt"),
        def("interrupted_cycles", Metric::InterruptedCycles, "count", Cycle, Measured,
            "cycles the user interrupted"),
        def("wall_ms", Metric::WallMs, "ms", Session, Measured,
            "first to last event of each session; parallel sessions add up"),
        def("active_ms", Metric::ActiveMs, "ms", Cycle, Derived,
            "grindstone's agent active time: from a cycle's prompt to its last event, \
             summed over cycles"),
        def("active_ms_gap300_drop", Metric::ActiveMsGap300Drop, "ms", Session, Derived,
            "gaps of at most 300 s between consecutive event times, longer gaps left out; \
             event times are the session's start and end, \
             prompts, requests, tool calls and their ends, file touches; null for a session \
             with fewer than two"),
        def("active_ms_gap300_cap", Metric::ActiveMsGap300Cap, "ms", Session, Derived,
            "every gap between consecutive event times, capped at 300 s; \
             event times as for active_ms_gap300_drop"),
        def("human_dwell_ms", Metric::HumanDwellMs, "ms", Cycle, Derived,
            "from a cycle's end to the next prompt, over the cycles where grindstone has one \
             (a gap below the dataset's idle threshold)"),
        def("api_ms_declared", Metric::ApiMsDeclared, "ms", Session, Declared,
            "the CLI's own API time (Claude Code cost-state, the model's time), never \
             recomputed; null for a session without one and for a subagent's transcript"),
        def("tool_ms_declared", Metric::ToolMsDeclared, "ms", Session, Declared,
            "the CLI's own tool time (Claude Code cost-state); null as for api_ms_declared"),
        def("duration_ms_declared", Metric::DurationMsDeclared, "ms", Session, Declared,
            "the CLI's own run duration (Claude Code cost-state); null as for api_ms_declared"),
        def("files_touched", Metric::FilesTouched, "files", FileTouch, Measured,
            "distinct files written or edited"),
        def("file_reads", Metric::FileReads, "count", FileRead, Measured,
            "files shown to the agent: one per file and line range that a Read or a shell \
             command (cat, sed -n, head, tail, nl) printed, in a call that returned without \
             error; null for a dataset written before grindstone's schema 1.8"),
        def("files_read", Metric::FilesRead, "files", FileRead, Measured,
            "distinct files among file_reads, by path"),
        def("whole_file_reads", Metric::WholeFileReads, "count", FileRead, Measured,
            "file reads returning text whose call asks for the whole file (a Read without \
             offset and limit, cat, nl) instead of a part of it"),
        def("lines_read", Metric::LinesRead, "lines", FileRead, Derived,
            "lines of the file reads returning text, over those with a first and a last line; \
             a shell command counts the lines it asks for, which the file may not have"),
        def("lines_reread", Metric::LinesReread, "lines", FileRead, Derived,
            "of lines_read, the lines an earlier read of the same file had shown the same \
             transcript (the session's own or one subagent's); an edit or a compaction in \
             between is not seen"),
        def("cost_declared", Metric::CostDeclared, "usd", Session, Declared,
            "the CLI's own cost total (Claude Code cost-state), never recomputed; null for a \
             session without one"),
        def("cost_declared_final", Metric::CostDeclaredFinal, "usd", Session, Declared,
            "cost_declared where it is final: every run's last cost-state comes after its \
             last answer and every model had a price; null otherwise, never a stale total \
             (schema 1.9)"),
        def("cost_priced", Metric::CostPriced, "currency", Request, Priced,
            "requests priced with the price table; a request whose model has no price is not \
             in the sum; only with a price table"),
    ];
}

pub fn lookup(id: &str) -> Option<&'static MetricDef> {
    CATALOG.iter().find(|d| d.id == id)
}

/// Which of a session's transcripts a [`Span`] covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope<'a> {
    /// The session with all its transcripts.
    Session,
    /// Its own transcript, without its subagents'.
    Own,
    /// One subagent transcript, by its unit.
    Subagent(&'a str),
}

impl Scope<'_> {
    /// Whether a row of the session with this unit belongs to the scope.
    pub fn holds(&self, unit: Option<&str>) -> bool {
        match self {
            Scope::Session => true,
            Scope::Own => unit.is_none(),
            Scope::Subagent(u) => unit == Some(*u),
        }
    }
}

/// What metrics of item `session` add up: a session or a part of one.
#[derive(Debug, Clone)]
pub struct Span<'a> {
    pub session_id: &'a str,
    pub scope: Scope<'a>,
    pub start_ts: Option<i64>,
    pub end_ts: Option<i64>,
    pub wall_ms: Option<i64>,
    /// The CLI's own total, which covers its session (never a subagent).
    pub declared_cost_usd: Option<f64>,
    /// The session whose own transcript the span covers, for what the CLI
    /// declares about it; None for a subagent's transcript.
    pub session: Option<&'a Session>,
}

/// The rows a value is computed over: the spans and every item they hold.
#[derive(Debug, Default)]
pub struct Members<'a> {
    pub spans: Vec<Span<'a>>,
    pub cycles: Vec<&'a Cycle>,
    pub api_calls: Vec<&'a ApiCall>,
    pub tool_calls: Vec<&'a ToolCall>,
    pub file_touches: Vec<&'a FileTouch>,
    /// None when the dataset has no file reads on record (written before
    /// grindstone's schema 1.8): not known, which is not none.
    pub file_reads: Option<Vec<&'a FileRead>>,
}

/// A dataset's rows by session, to gather [`Members`].
pub struct Index<'a> {
    ds: &'a Dataset,
    has_wall: bool,
    sessions: HashMap<&'a str, usize>,
    subagents: HashMap<(&'a str, &'a str), usize>,
    cycles: HashMap<&'a str, Vec<usize>>,
    api_calls: HashMap<&'a str, Vec<usize>>,
    tool_calls: HashMap<&'a str, Vec<usize>>,
    file_touches: HashMap<&'a str, Vec<usize>>,
    file_reads: HashMap<&'a str, Vec<usize>>,
}

fn by_session<'a, T>(
    rows: &'a [T],
    sid: impl Fn(&'a T) -> &'a str,
) -> HashMap<&'a str, Vec<usize>> {
    let mut m: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        m.entry(sid(r)).or_default().push(i);
    }
    m
}

fn pick<'a, T>(
    rows: &'a [T],
    map: &HashMap<&str, Vec<usize>>,
    id: &str,
    keep: impl Fn(&T) -> bool,
    out: &mut Vec<&'a T>,
) {
    if let Some(v) = map.get(id) {
        out.extend(v.iter().map(|&i| &rows[i]).filter(|r| keep(r)));
    }
}

impl<'a> Index<'a> {
    pub fn new(ds: &'a Dataset) -> Index<'a> {
        Index {
            ds,
            has_wall: !ds
                .columns
                .get("sessions")
                .is_some_and(|c| !c.is_empty() && !c.contains("wall_ms")),
            sessions: ds
                .sessions
                .iter()
                .enumerate()
                .map(|(i, s)| (s.session_id.as_str(), i))
                .collect(),
            subagents: ds
                .subagents
                .iter()
                .enumerate()
                .map(|(i, s)| ((s.session_id.as_str(), s.unit.as_str()), i))
                .collect(),
            cycles: by_session(&ds.cycles, |r| &r.session_id),
            api_calls: by_session(&ds.api_calls, |r| &r.session_id),
            tool_calls: by_session(&ds.tool_calls, |r| &r.session_id),
            file_touches: by_session(&ds.file_touches, |r| &r.session_id),
            file_reads: by_session(&ds.file_reads, |r| &r.session_id),
        }
    }

    pub fn session(&self, id: &str) -> Option<&'a Session> {
        self.sessions.get(id).map(|&i| &self.ds.sessions[i])
    }

    pub fn subagent(&self, session_id: &str, unit: &str) -> Option<&'a Subagent> {
        self.subagents
            .get(&(session_id, unit))
            .map(|&i| &self.ds.subagents[i])
    }

    /// A unit's name as the dataset holds it (from the subagents table or
    /// a row of the session), so that a [`Scope::Subagent`] can borrow it.
    pub fn unit_ref(&self, session_id: &str, unit: &str) -> Option<&'a str> {
        if let Some(a) = self.subagent(session_id, unit) {
            return Some(a.unit.as_str());
        }
        let ds = self.ds;
        let find = |map: &HashMap<&str, Vec<usize>>, f: &dyn Fn(usize) -> Option<&'a str>| {
            map.get(session_id)?
                .iter()
                .find_map(|&i| f(i).filter(|u| *u == unit))
        };
        find(&self.api_calls, &|i| ds.api_calls[i].unit.as_deref())
            .or_else(|| find(&self.tool_calls, &|i| ds.tool_calls[i].unit.as_deref()))
            .or_else(|| find(&self.file_touches, &|i| ds.file_touches[i].unit.as_deref()))
    }

    /// Whole sessions by id (unknown ids are skipped) and their items.
    pub fn members<'s>(&self, ids: impl IntoIterator<Item = &'s str>) -> Members<'a> {
        let parts: Vec<(&str, Scope<'a>)> =
            ids.into_iter().map(|id| (id, Scope::Session)).collect();
        self.parts(&parts)
    }

    /// Parts of sessions, each a session id and a scope, and their items.
    pub fn parts(&self, parts: &[(&str, Scope<'a>)]) -> Members<'a> {
        let mut m = Members::default();
        if !self.ds.absent_tables.contains("file_reads") {
            m.file_reads = Some(Vec::new());
        }
        for &(id, scope) in parts {
            let Some(&i) = self.sessions.get(id) else {
                continue;
            };
            let s = &self.ds.sessions[i];
            let id = s.session_id.as_str();
            let (mut cycles, mut api, mut tools, mut files) = (vec![], vec![], vec![], vec![]);
            // Cycles start at prompts, which only a session's own transcript holds.
            let own = !matches!(scope, Scope::Subagent(_));
            pick(&self.ds.cycles, &self.cycles, id, |_| own, &mut cycles);
            pick(
                &self.ds.api_calls,
                &self.api_calls,
                id,
                |r| scope.holds(r.unit.as_deref()),
                &mut api,
            );
            pick(
                &self.ds.tool_calls,
                &self.tool_calls,
                id,
                |r| scope.holds(r.unit.as_deref()),
                &mut tools,
            );
            pick(
                &self.ds.file_touches,
                &self.file_touches,
                id,
                |r| scope.holds(r.unit.as_deref()),
                &mut files,
            );
            let span = match scope {
                Scope::Subagent(u) => {
                    let a = self.subagent(id, u);
                    let times = api
                        .iter()
                        .map(|r| r.ts)
                        .chain(tools.iter().map(|r| r.ts))
                        .chain(files.iter().map(|r| r.ts));
                    let (lo, hi) =
                        times.fold((None, None), |(lo, hi): (Option<i64>, Option<i64>), t| {
                            (
                                Some(lo.map_or(t, |x| x.min(t))),
                                Some(hi.map_or(t, |x| x.max(t))),
                            )
                        });
                    let start = a.and_then(|a| a.start_ts).or(lo);
                    let end = a.and_then(|a| a.end_ts).or(hi);
                    Span {
                        session_id: id,
                        scope,
                        start_ts: start,
                        end_ts: end,
                        wall_ms: start.zip(end).map(|(s, e)| (e - s).max(0)),
                        declared_cost_usd: None,
                        session: None,
                    }
                }
                _ => Span {
                    session_id: id,
                    scope,
                    start_ts: Some(s.start_ts),
                    end_ts: Some(s.end_ts),
                    wall_ms: Some(if self.has_wall {
                        s.wall_ms
                    } else {
                        (s.end_ts - s.start_ts).max(0)
                    }),
                    declared_cost_usd: s.declared_cost_usd,
                    session: Some(s),
                },
            };
            m.spans.push(span);
            m.cycles.extend(cycles);
            m.api_calls.extend(api);
            m.tool_calls.extend(tools);
            m.file_touches.extend(files);
            if let Some(reads) = &mut m.file_reads {
                let held = |r: &FileRead| scope.holds(r.unit.as_deref());
                pick(&self.ds.file_reads, &self.file_reads, id, held, reads);
            }
        }
        m
    }
}

/// What a value may draw on beyond the rows.
pub struct Context<'a> {
    pub pricing: Option<&'a Pricing>,
    /// [`Dataset::columns`].
    pub columns: &'a BTreeMap<String, BTreeSet<String>>,
}

impl Context<'_> {
    /// The table has files and none of them holds the column: the dataset
    /// cannot know the value. A table without files has no rows (grindstone
    /// writes none for an empty table), so its items are simply none.
    fn lacks(&self, table: &str, column: &str) -> bool {
        self.columns
            .get(table)
            .is_some_and(|c| !c.is_empty() && !c.contains(column))
    }
}

fn flags<T>(rows: &[&T], f: impl Fn(&T) -> bool) -> Measure {
    Measure::sum(rows.iter().map(|r| Some(f(r) as u8 as f64)))
}

fn tokens(m: &Members, f: impl Fn(&ApiCall) -> i64) -> Measure {
    Measure::sum(m.api_calls.iter().map(|a| Some(f(a) as f64)))
}

/// A declared value of each span's session; a subagent's span has none.
fn declared(m: &Members, f: impl Fn(&Session) -> Option<i64>) -> Measure {
    Measure::sum(
        m.spans
            .iter()
            .map(|p| p.session.and_then(&f).map(|v| v as f64)),
    )
}

/// Calls that repeat an earlier call of the same transcript (session and
/// unit) with the same tool name, input hash and result hash, in time
/// order; a call without both hashes holds no value (`n` counts those that
/// have them).
pub fn repeats(calls: &[&ToolCall]) -> Measure {
    let mut sorted: Vec<&ToolCall> = calls.to_vec();
    sorted.sort_by_key(|t| t.ts);
    let mut seen: HashSet<(&str, Option<&str>, &str, &str, &str)> = HashSet::new();
    Measure::sum(sorted.iter().map(|t| {
        let (i, r) = (t.input_sha256.as_deref()?, t.result_sha256.as_deref()?);
        let first = seen.insert((&t.session_id, t.unit.as_deref(), &t.tool_name, i, r));
        Some(if first { 0.0 } else { 1.0 })
    }))
}

/// Cycles a person started (Claude Code: chat, slash command, queued
/// prompt; Codex: chat).
pub fn is_user_prompt(kind: &str) -> bool {
    matches!(kind, "chat" | "slash_command" | "queued")
}

/// The distinct event times grindstone keeps, per span, sorted: the span's
/// start and end, prompts, requests, tool calls and their ends, file
/// touches.
fn event_times(m: &Members) -> Vec<Vec<i64>> {
    let mut by: Vec<Vec<i64>> = m
        .spans
        .iter()
        .map(|s| s.start_ts.into_iter().chain(s.end_ts).collect())
        .collect();
    let mut at: HashMap<(&str, Option<&str>), usize> = HashMap::new();
    for (i, s) in m.spans.iter().enumerate() {
        let unit = match s.scope {
            Scope::Subagent(u) => Some(u),
            _ => None,
        };
        at.insert((s.session_id, unit), i);
    }
    // A row belongs to its session's whole-session span, or to the span of
    // its transcript.
    let span = |sid: &str, unit: Option<&str>| -> Option<usize> {
        let i = *at.get(&(sid, unit)).or_else(|| at.get(&(sid, None)))?;
        m.spans[i].scope.holds(unit).then_some(i)
    };
    let mut add = |sid: &str, unit: Option<&str>, t: i64| {
        if let Some(i) = span(sid, unit) {
            by[i].push(t);
        }
    };
    for c in &m.cycles {
        add(&c.session_id, None, c.prompt_ts);
    }
    for a in &m.api_calls {
        add(&a.session_id, a.unit.as_deref(), a.ts);
    }
    for t in &m.tool_calls {
        add(&t.session_id, t.unit.as_deref(), t.ts);
        if let Some(d) = t.duration_ms.filter(|d| *d > 0) {
            add(&t.session_id, t.unit.as_deref(), t.ts + d);
        }
    }
    for f in &m.file_touches {
        add(&f.session_id, f.unit.as_deref(), f.ts);
    }
    for v in &mut by {
        v.retain(|t| *t > 0);
        v.sort_unstable();
        v.dedup();
    }
    by
}

/// Sum of the gaps between consecutive times: gaps over the limit left out
/// (`cap == false`) or counted as the limit (`cap == true`). None with
/// fewer than two times.
pub fn gap_sum(times: &[i64], limit: i64, cap: bool) -> Option<i64> {
    if times.len() < 2 {
        return None;
    }
    Some(
        times
            .windows(2)
            .map(|w| w[1] - w[0])
            .map(|g| match (g <= limit, cap) {
                (true, _) => g,
                (false, true) => limit,
                (false, false) => 0,
            })
            .sum(),
    )
}

fn utc_date(ms: i64) -> Option<chrono::NaiveDate> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|d| d.date_naive())
}

/// The metric's value over the members, or None when the dataset cannot
/// know it at all (a column its files lack, no price table).
pub fn compute(d: &MetricDef, m: &Members, cx: &Context) -> Option<Measure> {
    let need = |table: &str, cols: &[&str]| cols.iter().all(|c| !cx.lacks(table, c));
    let api = |cols: &[&str]| need("api_calls", cols);
    Some(match d.metric {
        Metric::Requests => Measure::exact(m.api_calls.len() as f64, m.api_calls.len() as u64),
        Metric::InputTotal if api(&["input_tokens", "cache_read_tokens", "cache_write_tokens"]) => {
            tokens(m, |a| {
                a.input_tokens + a.cache_read_tokens + a.cache_write_tokens
            })
        }
        Metric::InputUncached if api(&["input_tokens"]) => tokens(m, |a| a.input_tokens),
        Metric::CacheRead if api(&["cache_read_tokens"]) => tokens(m, |a| a.cache_read_tokens),
        Metric::CacheWrite if api(&["cache_write_tokens"]) => tokens(m, |a| a.cache_write_tokens),
        Metric::Output if api(&["output_tokens"]) => tokens(m, |a| a.output_tokens),
        Metric::Reasoning if api(&["thinking_tokens"]) => tokens(m, |a| a.thinking_tokens),
        Metric::ToolCalls => Measure::exact(m.tool_calls.len() as f64, m.tool_calls.len() as u64),
        Metric::ToolErrors if need("tool_calls", &["is_error"]) => {
            flags(&m.tool_calls, |t| t.is_error)
        }
        Metric::ToolDenials if need("tool_calls", &["is_denied"]) => {
            flags(&m.tool_calls, |t| t.is_denied)
        }
        Metric::ToolRetries if need("tool_calls", &["retry_of"]) => {
            flags(&m.tool_calls, |t| t.is_retry)
        }
        Metric::RepeatedToolCalls if need("tool_calls", &["input_sha256", "result_sha256"]) => {
            repeats(&m.tool_calls)
        }
        Metric::ToolNonzeroExits if need("tool_calls", &["exit_code"]) => {
            flags(&m.tool_calls, |t| t.exit_code.is_some_and(|c| c != 0))
        }
        Metric::ToolResultBytes if need("tool_calls", &["result_bytes"]) => {
            Measure::sum(m.tool_calls.iter().map(|t| Some(t.result_bytes as f64)))
        }
        Metric::Prompts => Measure::exact(m.cycles.len() as f64, m.cycles.len() as u64),
        Metric::UserPrompts if need("cycles", &["prompt_kind"]) => {
            flags(&m.cycles, |c| is_user_prompt(&c.prompt_kind))
        }
        Metric::UserDays if need("cycles", &["prompt_kind", "prompt_ts"]) => {
            let days: BTreeSet<_> = m
                .cycles
                .iter()
                .filter(|c| is_user_prompt(&c.prompt_kind))
                .filter_map(|c| utc_date(c.prompt_ts))
                .collect();
            Measure::exact(days.len() as f64, m.cycles.len() as u64)
        }
        Metric::InterruptedCycles if need("cycles", &["interrupted"]) => {
            flags(&m.cycles, |c| c.interrupted)
        }
        Metric::WallMs => Measure::sum(m.spans.iter().map(|s| s.wall_ms.map(|w| w as f64))),
        Metric::ActiveMs if need("cycles", &["agent_active_ms"]) => {
            Measure::sum(m.cycles.iter().map(|c| Some(c.agent_active_ms as f64)))
        }
        Metric::ActiveMsGap300Drop | Metric::ActiveMsGap300Cap => {
            let cap = d.metric == Metric::ActiveMsGap300Cap;
            Measure::sum(
                event_times(m)
                    .iter()
                    .map(|t| gap_sum(t, GAP_LIMIT_MS, cap).map(|v| v as f64)),
            )
        }
        Metric::HumanDwellMs if need("cycles", &["human_dwell_ms"]) => {
            let v: Vec<i64> = m.cycles.iter().filter_map(|c| c.human_dwell_ms).collect();
            Measure::exact(v.iter().sum::<i64>() as f64, v.len() as u64)
        }
        Metric::FilesTouched if need("file_touches", &["path_sha256"]) => {
            let files: BTreeSet<&str> = m
                .file_touches
                .iter()
                .map(|f| f.path_sha256.as_str())
                .collect();
            Measure::exact(files.len() as f64, m.file_touches.len() as u64)
        }
        Metric::FileReads => {
            let reads = m.file_reads.as_ref()?;
            Measure::exact(reads.len() as f64, reads.len() as u64)
        }
        Metric::FilesRead => {
            let reads = m.file_reads.as_ref()?;
            let files: BTreeSet<&str> = reads.iter().map(|r| r.path_sha256.as_str()).collect();
            Measure::exact(files.len() as f64, reads.len() as u64)
        }
        Metric::WholeFileReads => {
            let reads = m.file_reads.as_ref()?;
            let text: Vec<&FileRead> = reads.iter().copied().filter(|r| r.kind == "text").collect();
            flags(&text, |r| r.whole_file)
        }
        Metric::LinesRead | Metric::LinesReread => {
            let reads = m.file_reads.as_ref()?;
            let again = d.metric == Metric::LinesReread;
            Measure::sum(
                crate::reads::read_lines(reads.iter().copied())
                    .iter()
                    .map(|l| if again { l.again } else { l.lines })
                    .map(|v| v.map(|n| n as f64)),
            )
        }
        Metric::CostDeclared if need("sessions", &["declared_cost_usd"]) => {
            Measure::sum(m.spans.iter().map(|s| s.declared_cost_usd))
        }
        Metric::CostDeclaredFinal
            if need(
                "sessions",
                &[
                    "declared_cost_usd",
                    "declared_cost_final",
                    "declared_cost_has_unknown_model",
                ],
            ) =>
        {
            Measure::sum(m.spans.iter().map(|p| {
                let s = p.session?;
                let priced = s.declared_cost_has_unknown_model != Some(true);
                (s.declared_cost_final == Some(true) && priced)
                    .then_some(s.declared_cost_usd)
                    .flatten()
            }))
        }
        Metric::ApiMsDeclared if need("sessions", &["declared_api_ms"]) => {
            declared(m, |s| s.declared_api_ms)
        }
        Metric::ToolMsDeclared if need("sessions", &["declared_tool_ms"]) => {
            declared(m, |s| s.declared_tool_ms)
        }
        Metric::DurationMsDeclared if need("sessions", &["declared_duration_ms"]) => {
            declared(m, |s| s.declared_duration_ms)
        }
        Metric::ToolMs if need("tool_calls", &["duration_ms"]) => {
            Measure::sum(m.tool_calls.iter().map(|t| t.duration_ms.map(|d| d as f64)))
        }
        Metric::CostPriced if api(&["input_tokens", "output_tokens"]) => {
            let p = cx.pricing?;
            Measure::sum(m.api_calls.iter().map(|a| p.cost_of(a)))
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_names_are_the_json_names() {
        for item in [
            Item::Request,
            Item::ToolCall,
            Item::Cycle,
            Item::FileTouch,
            Item::FileRead,
            Item::Session,
        ] {
            assert_eq!(serde_json::to_value(item).unwrap(), item.as_str());
        }
    }

    #[test]
    fn catalog_ids_are_unique_snake_case() {
        let mut seen = BTreeSet::new();
        for d in CATALOG {
            assert!(seen.insert(d.id), "{} twice", d.id);
            assert!(d
                .id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'));
            assert_eq!(
                serde_json::to_value(d.metric).unwrap(),
                serde_json::Value::String(d.id.into())
            );
        }
    }

    #[test]
    fn gaps_drop_or_cap() {
        let t = [0, 100_000, 1_000_000, 1_200_000];
        assert_eq!(gap_sum(&t, GAP_LIMIT_MS, false), Some(300_000));
        assert_eq!(gap_sum(&t, GAP_LIMIT_MS, true), Some(600_000));
        assert_eq!(gap_sum(&[5], GAP_LIMIT_MS, true), None);
    }
}
