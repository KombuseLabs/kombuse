//! Structured session-log friction and trajectory digest (`grndreport-friction/1`).
//!
//! Scans archived multi-arm agent session directories (`manifest.json` +
//! `runs/<run>/arms/<arm>/events.jsonl`) or standalone JSONL event transcripts
//! in a single pass, extracting friction counters, bounded redacted evidence
//! snippets, and per-arm trajectory metadata without requiring DuckDB.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::exec_classify::{
    is_emit_helper_path, parse_shell_command, ExecClass, ParsedShellCommand,
};

pub const FRICTION_SCHEMA: &str = "grndreport-friction/1";
pub const MAX_SNIPPETS: usize = 28;
pub const MAX_SNIPPETS_PER_KIND: usize = 2;
pub const MAX_SNIPPET_EXCERPT_CHARS: usize = 360;
pub const CARGO_MULTI_TARGET_DIR_THRESHOLD: usize = 3;
const MAX_EVENTS_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EVENT_BODY_CHARS: usize = 8 * 1024;

fn permission_denied_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:Permission denied|Read-only file system)\b").unwrap())
}

fn dubious_ownership_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)detected dubious ownership").unwrap())
}

fn go_localhost_dns_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)lookup localhost\b.*(?:connection refused|:53\b|no such host)").unwrap()
    })
}

fn command_not_found_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?im)(?:^|\[stderr\]\s*)(?:[^"'\r\n`]{0,160}:\s*command not found\b|(?:(?:/[\w./-]+/)?(?:ba|da|a|k)?sh|[^\r\n:"`]{1,120}):\s*(?:line\s+)?\d+:\s*[^\s:"'`]{1,80}:\s*(?:command\s+)?not found\b|(?:/[\w./-]+/)?zsh:(?:\s*\d+:)?\s*command not found:\s*\S+)|executable file not found in \$PATH"#,
        )
        .unwrap()
    })
}

fn command_not_found_snippet_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?im)(?::\s*command not found\b|:\s*(?:line\s+)?\d+:\s*[^\s:"'`]{1,80}:\s*(?:command\s+)?not found\b|zsh:(?:\s*\d+:)?\s*command not found:\s*\S+|executable file not found in \$PATH)"#,
        )
        .unwrap()
    })
}

fn subagent_tool_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:spawn_agent|wait_agent|subagent(?:_fork|_control)?|agent_team)\b")
            .unwrap()
    })
}

fn long_timeout_cmd_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\btimeout\s+(?:-[^\s]+\s+)*(?:600|900|1[0-9]{3})\b").unwrap())
}

fn lease_budget_402_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b402\b.*prxy:\s*lease-budget|prxy:\s*lease-budget").unwrap()
    })
}

fn looks_like_error_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\[stderr\]|fatal:|error:|exit code [1-9]|\[exit code:\s*[1-9]").unwrap()
    })
}

fn nonzero_exit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|\s)exit code\s+[1-9]|\[exit code:\s*[1-9]|\b(?:joern-audit|cvc5-audit|fuzz-audit):\s*error:",
        )
        .unwrap()
    })
}

fn fuzz_crash_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bFUZZ_STATUS=CRASH_OR_VIOLATION\b").unwrap())
}

fn fuzz_err_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bFUZZ_STATUS=(?:ERROR|TIMEOUT)\b").unwrap())
}

fn secret_redact_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b(?:sk-[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16}|Bearer\s+[A-Za-z0-9._-]{16,})\b")
            .unwrap()
    })
}

fn finding_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)findings/([a-z0-9][a-z0-9._-]{1,96})/(?:check\.sh|README\.md|fix\.patch)")
            .unwrap()
    })
}

fn joern_scala_compile_err_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:is not a member of (?:Iterator\[)?io\.shiftleft\.codepropertygraph|Errors encountered during compilation|replpp\.scripting\.ScriptRunner|SimpleDriver\.compile|Compilation Failed|not found:\s*(?:value|type)\b|value [A-Za-z0-9_]+ is not a member of (?:String|Iterator\[|io\.shiftleft))",
        )
        .unwrap()
    })
}

fn joern_cpg_build_err_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:OutOfMemoryError|StackOverflowError|Exception in thread|InetAddress\.getAddressesFromNameService|Could not load CPG|cannot parse|exit code [1-9]|\[exit code:\s*[1-9])",
        )
        .unwrap()
    })
}

fn joern_zero_hit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:FLOW_COUNT|HIT_COUNT|MATCH_COUNT|COUNT)=0\b|\b0 (?:flows|hits|matches)\b",
        )
        .unwrap()
    })
}

fn cvc5_parse_err_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:\(error\s+"?Parse Error:|Parse Error:|Expected SMT-LIBv2 command|expecting comparable bit-vector terms|Sort mismatch|Symbol [^\s]+ not declared|\bLINT_ERROR\b|\bCVC5_RESULT=error\b)"#,
        )
        .unwrap()
    })
}

fn cvc5_unknown_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?im)^\s*(?:unknown|timeout)\s*$|^CVC5_RESULT=unknown\b").unwrap()
    })
}

fn intentional_violation_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(?:VIOLATION|DIVERGENCE|VULN|EXPLOIT):").unwrap())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FrictionCounts {
    pub permission_denied: usize,
    pub dubious_ownership: usize,
    pub go_localhost_dns: usize,
    pub command_not_found: usize,
    pub subagent_calls: usize,
    pub subagent_timeout_arms: usize,
    pub late_long_timeout_cmds: usize,
    pub excessive_tool_call_arms: usize,
    pub dsh_null_num_turns_arms: usize,
    pub prxy_lease_budget_402: usize,
    pub claude_max_turns: usize,
    pub dsh_turn_error: usize,
    pub joern_scala_compile_err: usize,
    pub joern_cpg_build_err: usize,
    pub cvc5_parse_or_dialect_err: usize,
    pub cargo_multi_target_dir_arms: usize,
    pub emit_helper_source_reads: usize,
    pub sandbox_env_probes: usize,
    pub posthoc_tool_backfill_arms: usize,
    pub outbox_rejected: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SpecialistToolStats {
    pub calls: usize,
    pub errors: usize,
    pub zero_hit: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seq: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SpecialistToolSummary {
    pub arms: usize,
    pub calls: usize,
    pub errors: usize,
    pub zero_hit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvidenceSnippet {
    pub kind: String,
    pub source_path: String,
    pub line: Option<u64>,
    pub excerpt: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ArmTrajectory {
    pub events_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arm: Option<String>,
    pub max_seq: u64,
    pub duration_ms: Option<u64>,
    pub total_cost_usd: Option<f64>,
    pub model: Option<String>,
    pub slug_first_seq: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_finding_seq: Option<u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub slug_emit_seq: BTreeMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_emit_seq: Option<u64>,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub outbox_rejected: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub specialist_tools: BTreeMap<String, SpecialistToolStats>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cargo_target_dirs: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub posthoc_tool_backfill: bool,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrictionDigest {
    pub schema: String,
    pub arm_count: usize,
    pub clean_exit_count: usize,
    pub vm_timeout_count: usize,
    pub durations_ms: Vec<f64>,
    pub tool_calls_total: usize,
    pub tool_calls_max_per_arm: usize,
    pub friction: FrictionCounts,
    #[serde(default)]
    pub specialist_tools: BTreeMap<String, SpecialistToolSummary>,
    pub affected_by_signal: BTreeMap<String, Vec<String>>,
    pub evidence_snippets: Vec<EvidenceSnippet>,
    pub trajectories: Vec<ArmTrajectory>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct SessionManifest {
    #[serde(default)]
    runs: Vec<ManifestRun>,
}

#[derive(Debug, Deserialize)]
struct ManifestRun {
    #[serde(default)]
    run_id: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    arms: Vec<ManifestArm>,
}

#[derive(Debug, Deserialize)]
struct ManifestArm {
    #[serde(default)]
    arm: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    exit_code: Option<i64>,
    #[serde(default)]
    vm_outcome: Option<String>,
    #[serde(default)]
    duration_ms: Option<f64>,
    #[serde(default)]
    num_turns: Option<Value>,
}

pub fn sanitize_evidence_excerpt(raw: &str, max_chars: usize, focus_re: Option<&Regex>) -> String {
    let collapsed = raw
        .replace("\r\n", "\n")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let redacted = secret_redact_re()
        .replace_all(&collapsed, "[REDACTED]")
        .trim()
        .to_string();
    let chars: Vec<char> = redacted.chars().collect();
    if chars.len() <= max_chars {
        return redacted;
    }
    if let Some(re) = focus_re {
        if let Some(m) = re.find(&redacted) {
            let char_idx = redacted[..m.start()].chars().count();
            if char_idx > (max_chars * 45) / 100 {
                let lead = (max_chars * 35) / 100;
                let start = char_idx.saturating_sub(lead);
                let prefix = if start > 0 { "…" } else { "" };
                let prefix_len = prefix.chars().count();
                let avail = max_chars.saturating_sub(prefix_len);
                let has_suffix = start.saturating_add(avail) < chars.len();
                let suffix = if has_suffix { "…" } else { "" };
                let body_len = avail.saturating_sub(suffix.chars().count());
                let body: String = chars[start..chars.len().min(start.saturating_add(body_len))]
                    .iter()
                    .collect();
                return format!("{prefix}{body}{suffix}");
            }
        }
    }
    let take = max_chars.saturating_sub(1);
    let head: String = chars.into_iter().take(take).collect();
    format!("{head}…")
}

fn clip_body(raw: &str) -> String {
    if raw.len() <= MAX_EVENT_BODY_CHARS {
        return raw.to_string();
    }
    raw.chars().take(MAX_EVENT_BODY_CHARS).collect()
}

fn extract_text_from_content(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                Value::Object(map) => map
                    .get("text")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| map.get("content").and_then(Value::as_str).map(String::from)),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(map) => {
            if let Some(s) = map.get("text").and_then(Value::as_str) {
                return s.to_string();
            }
            if let Some(s) = map.get("stdout").and_then(Value::as_str) {
                let stderr = map.get("stderr").and_then(Value::as_str).unwrap_or("");
                if !stderr.is_empty() {
                    return format!("{s}\n[stderr]\n{stderr}");
                }
                return s.to_string();
            }
            if let Some(s) = map.get("output").and_then(Value::as_str) {
                return s.to_string();
            }
            serde_json::to_string_pretty(val).unwrap_or_default()
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn project_label_for_session_dir(session_dir: &Path) -> String {
    if let Some(parent) = session_dir.parent() {
        if parent.file_name().and_then(|n| n.to_str()) == Some("sessions") {
            if let Some(grand) = parent.parent().and_then(|p| p.file_name()) {
                return grand.to_string_lossy().into_owned();
            }
        }
    }
    session_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "session".to_string())
}

fn display_path(abs_path: &Path, base_dir: Option<&Path>) -> String {
    if let Some(base) = base_dir {
        if let Ok(rel) = abs_path.strip_prefix(base) {
            let s = rel.to_string_lossy();
            if !s.is_empty() {
                return s.into_owned();
            }
        }
    }
    abs_path.to_string_lossy().into_owned()
}

struct ScanState<'a> {
    base_dir: Option<&'a Path>,
    friction: FrictionCounts,
    specialist_totals: BTreeMap<String, SpecialistToolSummary>,
    affected_sets: BTreeMap<String, BTreeSet<String>>,
    snippets: Vec<EvidenceSnippet>,
    snippet_counts: BTreeMap<String, usize>,
    warnings: Vec<String>,
    trajectories: Vec<ArmTrajectory>,
}

#[derive(Default)]
struct ArmToolStats {
    tool_calls: usize,
    subagent_calls: usize,
    last_tool_summary: Option<(Option<u64>, String)>,
}

#[derive(Default)]
struct ArmSpecialistState {
    pending_calls: HashMap<String, (ExecClass, BTreeSet<ExecClass>)>,
    pending_tool_names: HashMap<String, String>,
    specialist_tools: BTreeMap<String, SpecialistToolStats>,
    cargo_target_dirs: BTreeSet<String>,
    first_specialist_query_seq: Option<u64>,
}

impl ArmSpecialistState {
    fn record_command(
        &mut self,
        parsed: &ParsedShellCommand,
        seq: Option<u64>,
        call_id: Option<&str>,
    ) {
        let primary = parsed.primary();
        let tracked: BTreeSet<ExecClass> = parsed
            .all_classes
            .iter()
            .copied()
            .filter(|cls| cls.is_tracked_specialist())
            .collect();
        if let Some(id) = call_id.filter(|s| !s.is_empty()) {
            self.pending_calls
                .insert(id.to_string(), (primary, tracked.clone()));
        }
        for cls in tracked {
            let entry = self
                .specialist_tools
                .entry(cls.as_str().to_string())
                .or_default();
            entry.calls = entry.calls.saturating_add(1);
            if let Some(s) = seq {
                entry.first_seq = Some(entry.first_seq.map_or(s, |cur| cur.min(s)));
                entry.last_seq = Some(entry.last_seq.map_or(s, |cur| cur.max(s)));
            }
            if cls.is_specialist_query() {
                if let Some(s) = seq {
                    self.first_specialist_query_seq =
                        Some(self.first_specialist_query_seq.map_or(s, |cur| cur.min(s)));
                }
            }
        }
    }
}

fn is_file_read_tool_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "read" | "read_file" | "view_file"
    )
}

fn is_non_exec_file_tool(name: &str) -> bool {
    is_file_read_tool_name(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "grep"
                | "glob"
                | "ls"
                | "list_dir"
                | "find"
                | "write"
                | "write_file"
                | "edit"
                | "edit_file"
                | "multi_edit"
                | "notebook_edit"
        )
}

impl<'a> ScanState<'a> {
    fn new(base_dir: Option<&'a Path>) -> Self {
        Self {
            base_dir,
            friction: FrictionCounts::default(),
            specialist_totals: BTreeMap::new(),
            affected_sets: BTreeMap::new(),
            snippets: Vec::new(),
            snippet_counts: BTreeMap::new(),
            warnings: Vec::new(),
            trajectories: Vec::new(),
        }
    }

    fn mark_affected(&mut self, signal: &str, project_label: &str) {
        self.affected_sets
            .entry(signal.to_string())
            .or_default()
            .insert(project_label.to_string());
    }

    fn push_snippet(
        &mut self,
        kind: &str,
        abs_path: &Path,
        line: Option<u64>,
        raw_text: &str,
        focus_re: Option<&Regex>,
    ) {
        if self.snippets.len() >= MAX_SNIPPETS {
            return;
        }
        let count = self.snippet_counts.get(kind).copied().unwrap_or(0);
        if count >= MAX_SNIPPETS_PER_KIND {
            return;
        }
        let excerpt = sanitize_evidence_excerpt(raw_text, MAX_SNIPPET_EXCERPT_CHARS, focus_re);
        if excerpt.is_empty() {
            return;
        }
        let source_path = display_path(abs_path, self.base_dir);
        self.snippets.push(EvidenceSnippet {
            kind: kind.to_string(),
            source_path,
            line,
            excerpt,
        });
        self.snippet_counts
            .insert(kind.to_string(), count.saturating_add(1));
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_tool_call(
        &mut self,
        tool_name: &str,
        call_id: Option<&str>,
        input_val: &Value,
        body: &str,
        seq: Option<u64>,
        events_path: &Path,
        project_label: &str,
        stats: &mut ArmToolStats,
        spec: &mut ArmSpecialistState,
    ) {
        stats.tool_calls = stats.tool_calls.saturating_add(1);
        let body_clip: String = body.chars().take(220).collect();
        stats.last_tool_summary = Some((seq, format!("{tool_name}: {body_clip}")));
        if subagent_tool_re().is_match(tool_name) {
            stats.subagent_calls = stats.subagent_calls.saturating_add(1);
            self.friction.subagent_calls = self.friction.subagent_calls.saturating_add(1);
        }
        if let Some(id) = call_id.filter(|s| !s.is_empty()) {
            spec.pending_tool_names
                .insert(id.to_string(), tool_name.to_string());
        }
        if !is_non_exec_file_tool(tool_name) {
            let name_and_body = format!("{tool_name} {body}");
            if long_timeout_cmd_re().is_match(&name_and_body) {
                self.friction.late_long_timeout_cmds =
                    self.friction.late_long_timeout_cmds.saturating_add(1);
                self.mark_affected("late_long_timeout_cmd", project_label);
                self.push_snippet(
                    "late_long_timeout_cmd",
                    events_path,
                    seq,
                    &name_and_body,
                    Some(long_timeout_cmd_re()),
                );
            }
        }

        if let Some(cmd) = input_val.get("command").and_then(Value::as_str) {
            let parsed = parse_shell_command(cmd);
            for dir in &parsed.cargo_target_dirs {
                spec.cargo_target_dirs.insert(dir.clone());
            }
            if parsed.reads_emit_helper {
                self.friction.emit_helper_source_reads =
                    self.friction.emit_helper_source_reads.saturating_add(1);
                self.mark_affected("emit_helper_source_read", project_label);
                self.push_snippet("emit_helper_source_read", events_path, seq, cmd, None);
            }
            if parsed.is_sandbox_probe {
                self.friction.sandbox_env_probes =
                    self.friction.sandbox_env_probes.saturating_add(1);
                self.mark_affected("sandbox_env_probe", project_label);
                self.push_snippet("sandbox_env_probe", events_path, seq, cmd, None);
            }
            spec.record_command(&parsed, seq, call_id);
        } else if is_file_read_tool_name(tool_name) {
            let read_path = input_val
                .get("file_path")
                .or_else(|| input_val.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if is_emit_helper_path(read_path) {
                self.friction.emit_helper_source_reads =
                    self.friction.emit_helper_source_reads.saturating_add(1);
                self.mark_affected("emit_helper_source_read", project_label);
                self.push_snippet(
                    "emit_helper_source_read",
                    events_path,
                    seq,
                    &format!("{tool_name}: {read_path}"),
                    None,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_tool_result_or_error(
        &mut self,
        is_error: bool,
        is_error_kind: bool,
        call_id: Option<&str>,
        raw_text: &str,
        body: &str,
        seq: Option<u64>,
        events_path: &Path,
        project_label: &str,
        spec: &mut ArmSpecialistState,
    ) {
        let matched = call_id
            .filter(|id| !id.is_empty())
            .and_then(|id| spec.pending_calls.remove(id));
        let matched_class = matched.as_ref().map(|(primary, _)| *primary);
        let matched_all = matched.as_ref().map(|(_, all)| all);
        let matched_tool_name = call_id
            .filter(|id| !id.is_empty())
            .and_then(|id| spec.pending_tool_names.remove(id));
        // Successful read/search/write/edit results hold target source code or confirmations,
        // never shell/runtime failures. Skip error regex scanning to avoid false positives on
        // docstrings, error constants, or embedded compiler messages inside audited files.
        if !is_error
            && !is_error_kind
            && matched_class.is_none()
            && matched_tool_name
                .as_deref()
                .is_some_and(is_non_exec_file_tool)
        {
            return;
        }
        let has_nonzero_exit =
            nonzero_exit_re().is_match(body) || nonzero_exit_re().is_match(raw_text);
        let looks_like_error = is_error
            || is_error_kind
            || looks_like_error_re().is_match(body)
            || looks_like_error_re().is_match(raw_text);

        match matched_class {
            Some(ExecClass::JoernQuery) => {
                if joern_scala_compile_err_re().is_match(raw_text) {
                    self.friction.joern_scala_compile_err =
                        self.friction.joern_scala_compile_err.saturating_add(1);
                    self.mark_affected("joern_scala_compile_err", project_label);
                    self.push_snippet(
                        "joern_scala_compile_err",
                        events_path,
                        seq,
                        raw_text,
                        Some(joern_scala_compile_err_re()),
                    );
                    if let Some(st) = spec.specialist_tools.get_mut("joern_query") {
                        st.errors = st.errors.saturating_add(1);
                    }
                } else if matched_all.is_some_and(|s| s.contains(&ExecClass::JoernCpgBuild))
                    && !raw_text.contains("CPG_OK ")
                    && (is_error
                        || is_error_kind
                        || has_nonzero_exit
                        || joern_cpg_build_err_re().is_match(raw_text))
                {
                    self.friction.joern_cpg_build_err =
                        self.friction.joern_cpg_build_err.saturating_add(1);
                    self.mark_affected("joern_cpg_build_err", project_label);
                    self.push_snippet(
                        "joern_cpg_build_err",
                        events_path,
                        seq,
                        raw_text,
                        Some(joern_cpg_build_err_re()),
                    );
                    if let Some(st) = spec.specialist_tools.get_mut("joern_cpg_build") {
                        st.errors = st.errors.saturating_add(1);
                    }
                } else if is_error
                    || is_error_kind
                    || has_nonzero_exit
                    || joern_cpg_build_err_re().is_match(raw_text)
                {
                    if let Some(st) = spec.specialist_tools.get_mut("joern_query") {
                        st.errors = st.errors.saturating_add(1);
                    }
                } else if joern_zero_hit_re().is_match(raw_text) {
                    if let Some(st) = spec.specialist_tools.get_mut("joern_query") {
                        st.zero_hit = st.zero_hit.saturating_add(1);
                    }
                }
            }
            Some(ExecClass::JoernCpgBuild) => {
                if is_error
                    || is_error_kind
                    || has_nonzero_exit
                    || joern_cpg_build_err_re().is_match(raw_text)
                {
                    self.friction.joern_cpg_build_err =
                        self.friction.joern_cpg_build_err.saturating_add(1);
                    self.mark_affected("joern_cpg_build_err", project_label);
                    self.push_snippet(
                        "joern_cpg_build_err",
                        events_path,
                        seq,
                        raw_text,
                        Some(joern_cpg_build_err_re()),
                    );
                    if let Some(st) = spec.specialist_tools.get_mut("joern_cpg_build") {
                        st.errors = st.errors.saturating_add(1);
                    }
                }
            }
            Some(ExecClass::Cvc5) => {
                if cvc5_parse_err_re().is_match(raw_text) {
                    self.friction.cvc5_parse_or_dialect_err =
                        self.friction.cvc5_parse_or_dialect_err.saturating_add(1);
                    self.mark_affected("cvc5_parse_or_dialect_err", project_label);
                    self.push_snippet(
                        "cvc5_parse_or_dialect_err",
                        events_path,
                        seq,
                        raw_text,
                        Some(cvc5_parse_err_re()),
                    );
                    if let Some(st) = spec.specialist_tools.get_mut("cvc5") {
                        st.errors = st.errors.saturating_add(1);
                    }
                } else if cvc5_unknown_re().is_match(raw_text) {
                    if let Some(st) = spec.specialist_tools.get_mut("cvc5") {
                        st.zero_hit = st.zero_hit.saturating_add(1);
                    }
                } else if is_error
                    || is_error_kind
                    || has_nonzero_exit
                    || (looks_like_error
                        && !raw_text.contains("CVC5_RESULT=sat")
                        && !raw_text.contains("CVC5_RESULT=unsat"))
                {
                    if let Some(st) = spec.specialist_tools.get_mut("cvc5") {
                        st.errors = st.errors.saturating_add(1);
                    }
                }
            }
            Some(ExecClass::FuzzAudit) => {
                if fuzz_err_re().is_match(raw_text)
                    || ((is_error || is_error_kind || has_nonzero_exit)
                        && !fuzz_crash_re().is_match(raw_text)
                        && !intentional_violation_re().is_match(raw_text))
                {
                    if let Some(st) = spec.specialist_tools.get_mut("fuzz_audit") {
                        st.errors = st.errors.saturating_add(1);
                    }
                }
            }
            Some(ExecClass::VerifyFinding) => {
                if is_error
                    || is_error_kind
                    || has_nonzero_exit
                    || raw_text.contains("\"ok\":false")
                    || (looks_like_error && !raw_text.contains("\"ok\":true"))
                {
                    if let Some(st) = spec.specialist_tools.get_mut("verify_finding") {
                        st.errors = st.errors.saturating_add(1);
                    }
                }
            }
            Some(ExecClass::EmitFinding) => {
                if is_error
                    || is_error_kind
                    || has_nonzero_exit
                    || (looks_like_error && !raw_text.contains("\"ok\":true"))
                {
                    if let Some(st) = spec.specialist_tools.get_mut("emit_finding") {
                        st.errors = st.errors.saturating_add(1);
                    }
                }
            }
            Some(ExecClass::CheckSh) => {
                if looks_like_error && !intentional_violation_re().is_match(raw_text) {
                    if let Some(st) = spec.specialist_tools.get_mut("check_sh") {
                        st.errors = st.errors.saturating_add(1);
                    }
                }
            }
            Some(cls) if cls.is_tracked_specialist() => {
                if looks_like_error {
                    if let Some(st) = spec.specialist_tools.get_mut(cls.as_str()) {
                        st.errors = st.errors.saturating_add(1);
                    }
                }
            }
            _ => {
                // Fallback for uncorrelated/truncated transcripts with unmistakable tool errors.
                if looks_like_error && joern_scala_compile_err_re().is_match(raw_text) {
                    self.friction.joern_scala_compile_err =
                        self.friction.joern_scala_compile_err.saturating_add(1);
                    self.mark_affected("joern_scala_compile_err", project_label);
                    self.push_snippet(
                        "joern_scala_compile_err",
                        events_path,
                        seq,
                        raw_text,
                        Some(joern_scala_compile_err_re()),
                    );
                }
                if looks_like_error && cvc5_parse_err_re().is_match(raw_text) {
                    self.friction.cvc5_parse_or_dialect_err =
                        self.friction.cvc5_parse_or_dialect_err.saturating_add(1);
                    self.mark_affected("cvc5_parse_or_dialect_err", project_label);
                    self.push_snippet(
                        "cvc5_parse_or_dialect_err",
                        events_path,
                        seq,
                        raw_text,
                        Some(cvc5_parse_err_re()),
                    );
                }
            }
        }

        if !looks_like_error {
            return;
        }
        if permission_denied_re().is_match(body) {
            self.friction.permission_denied = self.friction.permission_denied.saturating_add(1);
            self.mark_affected("permission_denied", project_label);
            self.push_snippet(
                "permission_denied",
                events_path,
                seq,
                body,
                Some(permission_denied_re()),
            );
        }
        if dubious_ownership_re().is_match(body) {
            self.friction.dubious_ownership = self.friction.dubious_ownership.saturating_add(1);
            self.mark_affected("dubious_ownership", project_label);
            self.push_snippet(
                "dubious_ownership",
                events_path,
                seq,
                body,
                Some(dubious_ownership_re()),
            );
        }
        if go_localhost_dns_re().is_match(body) {
            self.friction.go_localhost_dns = self.friction.go_localhost_dns.saturating_add(1);
            self.mark_affected("go_localhost_dns", project_label);
            self.push_snippet(
                "go_localhost_dns",
                events_path,
                seq,
                body,
                Some(go_localhost_dns_re()),
            );
        }
        // A failing non-exec file tool (`cannot read "...": not found`) is not a missing CLI binary.
        if !matched_tool_name
            .as_deref()
            .is_some_and(is_non_exec_file_tool)
            && command_not_found_re().is_match(body)
        {
            self.friction.command_not_found = self.friction.command_not_found.saturating_add(1);
            self.mark_affected("command_not_found", project_label);
            self.push_snippet(
                "command_not_found",
                events_path,
                seq,
                body,
                Some(command_not_found_snippet_re()),
            );
        }
    }

    fn scan_events_file(
        &mut self,
        events_path: &Path,
        project_label: &str,
        run_id: Option<String>,
        arm_name: Option<String>,
    ) -> ArmToolStats {
        let mut stats = ArmToolStats::default();

        let Ok(meta) = fs::metadata(events_path) else {
            return stats;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_EVENTS_FILE_BYTES {
            return stats;
        }
        let raw = match fs::read_to_string(events_path) {
            Ok(s) => s,
            Err(err) => {
                self.warnings.push(format!(
                    "Failed to parse events.jsonl at {}: {err}",
                    events_path.display()
                ));
                return stats;
            }
        };

        let mut saw_dsh_turn_error = false;
        let mut max_seq: u64 = 0;
        let mut traj_duration_ms: Option<u64> = None;
        let mut traj_cost_usd: Option<f64> = None;
        let mut traj_model: Option<String> = None;
        let mut slug_first_seq: BTreeMap<String, u64> = BTreeMap::new();
        let mut slug_emit_seq: BTreeMap<String, u64> = BTreeMap::new();
        let mut outbox_rejected: usize = 0;
        let mut spec = ArmSpecialistState::default();
        let fpath_re = finding_path_re();

        for (line_idx, raw_line) in raw.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let seq = obj.get("seq").and_then(Value::as_u64);
            if let Some(s) = seq {
                if s > max_seq {
                    max_seq = s;
                }
            }
            let seq_for_slug = seq.unwrap_or(0);
            if seq_for_slug > 10 && trimmed.contains("findings/") {
                for caps in fpath_re.captures_iter(trimmed) {
                    if let Some(m) = caps.get(1) {
                        let slug = m.as_str().trim();
                        if slug.is_empty()
                            || slug == "slug"
                            || slug == "example"
                            || slug.starts_with('<')
                        {
                            continue;
                        }
                        slug_first_seq
                            .entry(slug.to_string())
                            .or_insert(seq_for_slug);
                    }
                }
            }

            let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
            let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
                continue;
            };
            let line_no = Some((line_idx as u64).saturating_add(1));

            if kind == "artifact_outbox" {
                let slug = payload
                    .get("slug")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown");
                let status = payload
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if status.eq_ignore_ascii_case("accepted") || status.eq_ignore_ascii_case("ok") {
                    if let Some(s) = seq {
                        slug_emit_seq.entry(slug.to_string()).or_insert(s);
                    }
                } else if !status.eq_ignore_ascii_case("unknown") {
                    outbox_rejected = outbox_rejected.saturating_add(1);
                    self.friction.outbox_rejected = self.friction.outbox_rejected.saturating_add(1);
                    self.mark_affected("outbox_rejected", project_label);
                    let reason = payload
                        .get("reason")
                        .or_else(|| payload.get("error"))
                        .and_then(Value::as_str)
                        .unwrap_or(status);
                    self.push_snippet(
                        "outbox_rejected",
                        events_path,
                        seq.or(line_no),
                        &format!("artifact_outbox rejected ({slug}): {reason}"),
                        None,
                    );
                }
                continue;
            }

            if kind == "result" {
                if let Some(d) = payload.get("duration_ms").and_then(Value::as_f64) {
                    if d > 0.0 && d.is_finite() {
                        traj_duration_ms = Some(d.round() as u64);
                    }
                }
                if let Some(c) = payload.get("total_cost_usd").and_then(Value::as_f64) {
                    if c > 0.0 && c.is_finite() {
                        traj_cost_usd = Some(c);
                    }
                }
                if let Some(mu) = payload.get("modelUsage").and_then(Value::as_object) {
                    if let Some(first_key) = mu.keys().next() {
                        traj_model = Some(first_key.clone());
                    }
                }

                let is_err = payload.get("is_error").and_then(Value::as_bool) == Some(true)
                    || payload
                        .get("error")
                        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
                    || payload.get("subtype").and_then(Value::as_str) == Some("error");
                let subtype = payload.get("subtype").and_then(Value::as_str).unwrap_or("");
                let terminal = payload
                    .get("terminal_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let api_status = payload.get("api_error_status").and_then(Value::as_i64);
                let res_text = payload.get("result").and_then(Value::as_str).unwrap_or("");

                if is_err && (api_status == Some(402) || lease_budget_402_re().is_match(res_text)) {
                    self.friction.prxy_lease_budget_402 =
                        self.friction.prxy_lease_budget_402.saturating_add(1);
                    self.mark_affected("prxy_lease_budget_402", project_label);
                    let snippet_text = if res_text.is_empty() {
                        format!("HTTP 402 prxy lease-budget abort (terminal={terminal})")
                    } else {
                        res_text.to_string()
                    };
                    self.push_snippet(
                        "prxy_lease_budget_402",
                        events_path,
                        line_no,
                        &snippet_text,
                        Some(lease_budget_402_re()),
                    );
                } else if is_err && (subtype == "error_max_turns" || terminal == "max_turns") {
                    self.friction.claude_max_turns =
                        self.friction.claude_max_turns.saturating_add(1);
                    self.mark_affected("claude_max_turns", project_label);
                    let turns = payload
                        .get("num_turns")
                        .and_then(Value::as_u64)
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".to_string());
                    self.push_snippet(
                        "claude_max_turns",
                        events_path,
                        line_no,
                        &format!(
                            "Claude arm hit max_turns cutoff (subtype={subtype}, num_turns={turns})"
                        ),
                        None,
                    );
                }

                if is_err {
                    let raw_err = if !res_text.is_empty() {
                        res_text.to_string()
                    } else {
                        serde_json::to_string_pretty(&Value::Object(payload.clone()))
                            .unwrap_or_default()
                    };
                    let body = clip_body(&raw_err);
                    self.handle_tool_result_or_error(
                        true,
                        true,
                        None,
                        &raw_err,
                        &body,
                        seq,
                        events_path,
                        project_label,
                        &mut spec,
                    );
                }
                continue;
            }

            if kind == "error" {
                let msg = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("error").and_then(Value::as_str))
                    .map(String::from)
                    .unwrap_or_else(|| {
                        serde_json::to_string(&Value::Object(payload.clone())).unwrap_or_default()
                    });
                let body = clip_body(&msg);
                self.handle_tool_result_or_error(
                    true,
                    true,
                    None,
                    &msg,
                    &body,
                    seq,
                    events_path,
                    project_label,
                    &mut spec,
                );
                continue;
            }

            let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
            if ptype == "stream_event" || ptype == "system" {
                if ptype == "system"
                    && payload.get("subtype").and_then(Value::as_str) == Some("init")
                {
                    if let Some(m) = payload.get("model").and_then(Value::as_str) {
                        if !m.is_empty() && traj_model.is_none() {
                            traj_model = Some(m.to_string());
                        }
                    }
                }
                continue;
            }

            if kind == "event"
                && ((ptype == "status"
                    && payload.get("phase").and_then(Value::as_str) == Some("turn_end"))
                    || ptype == "final")
            {
                let reason_obj = payload.get("reason").and_then(Value::as_object);
                let rkind = reason_obj
                    .and_then(|r| r.get("kind"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if (rkind == "error" || rkind == "aborted") && !saw_dsh_turn_error {
                    saw_dsh_turn_error = true;
                    let err_msg = reason_obj
                        .and_then(|r| r.get("error"))
                        .and_then(Value::as_object)
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .map(String::from)
                        .unwrap_or_else(|| {
                            reason_obj
                                .map(|r| serde_json::to_string(r).unwrap_or_default())
                                .unwrap_or_else(|| {
                                    serde_json::to_string(payload).unwrap_or_default()
                                })
                        });
                    if lease_budget_402_re().is_match(&err_msg) {
                        self.friction.prxy_lease_budget_402 =
                            self.friction.prxy_lease_budget_402.saturating_add(1);
                        self.mark_affected("prxy_lease_budget_402", project_label);
                        self.push_snippet(
                            "prxy_lease_budget_402",
                            events_path,
                            line_no,
                            &format!("dsh {ptype} ({rkind}): {err_msg}"),
                            Some(lease_budget_402_re()),
                        );
                    } else {
                        self.friction.dsh_turn_error =
                            self.friction.dsh_turn_error.saturating_add(1);
                        self.mark_affected("dsh_turn_error", project_label);
                        self.push_snippet(
                            "dsh_turn_error",
                            events_path,
                            line_no,
                            &format!("dsh {ptype} ({rkind}): {err_msg}"),
                            None,
                        );
                    }
                }
            }

            if ptype == "assistant" {
                if let Some(content) = payload
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for blk in content {
                        let Some(b) = blk.as_object() else {
                            continue;
                        };
                        if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let call_id = b.get("id").and_then(Value::as_str);
                            let inp_val = b
                                .get("input")
                                .cloned()
                                .unwrap_or(Value::Object(Default::default()));
                            let body = clip_body(
                                &serde_json::to_string_pretty(&inp_val).unwrap_or_default(),
                            );
                            self.handle_tool_call(
                                name,
                                call_id,
                                &inp_val,
                                &body,
                                seq,
                                events_path,
                                project_label,
                                &mut stats,
                                &mut spec,
                            );
                        }
                    }
                }
                continue;
            }

            if ptype == "user" {
                if let Some(content) = payload
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for blk in content {
                        let Some(b) = blk.as_object() else {
                            continue;
                        };
                        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                            let call_id = b.get("tool_use_id").and_then(Value::as_str);
                            let text = b
                                .get("content")
                                .map(extract_text_from_content)
                                .unwrap_or_default();
                            let is_err = b.get("is_error").and_then(Value::as_bool) == Some(true);
                            let body = clip_body(&text);
                            self.handle_tool_result_or_error(
                                is_err,
                                false,
                                call_id,
                                &text,
                                &body,
                                seq,
                                events_path,
                                project_label,
                                &mut spec,
                            );
                        }
                    }
                }
                continue;
            }

            if ptype == "tool_call" {
                let tool_name = payload
                    .get("tool")
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("name").and_then(Value::as_str))
                    .unwrap_or("tool");
                let call_id = payload
                    .get("callId")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str);
                let inp_val = payload
                    .get("input")
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()));
                let body = clip_body(&serde_json::to_string_pretty(&inp_val).unwrap_or_default());
                self.handle_tool_call(
                    tool_name,
                    call_id,
                    &inp_val,
                    &body,
                    seq,
                    events_path,
                    project_label,
                    &mut stats,
                    &mut spec,
                );
                continue;
            }

            if ptype == "tool_result" {
                let call_id = payload
                    .get("callId")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str);
                let is_err = payload.get("isError").and_then(Value::as_bool) == Some(true)
                    || payload.get("is_error").and_then(Value::as_bool) == Some(true)
                    || payload
                        .get("error")
                        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
                let raw_result = if let Some(r) = payload.get("result") {
                    extract_text_from_content(r)
                } else if let Some(e) = payload.get("error") {
                    extract_text_from_content(e)
                } else {
                    String::new()
                };
                let body = clip_body(&raw_result);
                self.handle_tool_result_or_error(
                    is_err,
                    false,
                    call_id,
                    &raw_result,
                    &body,
                    seq,
                    events_path,
                    project_label,
                    &mut spec,
                );
                continue;
            }

            if ptype == "status" {
                let phase = payload.get("phase").and_then(Value::as_str).unwrap_or("");
                let err_obj = payload.get("error").and_then(Value::as_object).or_else(|| {
                    payload
                        .get("reason")
                        .and_then(Value::as_object)
                        .and_then(|r| r.get("error"))
                        .and_then(Value::as_object)
                });
                let has_err = err_obj.is_some() || phase == "error" || phase == "failed";
                if has_err {
                    let raw_status = serde_json::to_string_pretty(&Value::Object(payload.clone()))
                        .unwrap_or_default();
                    let body = clip_body(&raw_status);
                    self.handle_tool_result_or_error(
                        true,
                        true,
                        None,
                        &raw_status,
                        &body,
                        seq,
                        events_path,
                        project_label,
                        &mut spec,
                    );
                }
                continue;
            }

            if ptype == "error"
                || payload
                    .get("error")
                    .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
            {
                let msg = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("error").and_then(Value::as_str))
                    .map(String::from)
                    .unwrap_or_else(|| {
                        serde_json::to_string(&Value::Object(payload.clone())).unwrap_or_default()
                    });
                let body = clip_body(&msg);
                self.handle_tool_result_or_error(
                    true,
                    true,
                    None,
                    &msg,
                    &body,
                    seq,
                    events_path,
                    project_label,
                    &mut spec,
                );
            }
        }

        let first_finding_seq = slug_first_seq.values().copied().min();
        let first_emit_seq = slug_emit_seq.values().copied().min();
        let cargo_target_dirs: Vec<String> = spec.cargo_target_dirs.into_iter().collect();
        if cargo_target_dirs.len() >= CARGO_MULTI_TARGET_DIR_THRESHOLD {
            self.friction.cargo_multi_target_dir_arms =
                self.friction.cargo_multi_target_dir_arms.saturating_add(1);
            self.mark_affected("cargo_multi_target_dir", project_label);
            self.push_snippet(
                "cargo_multi_target_dir",
                events_path,
                Some(max_seq),
                &format!(
                    "Arm used {} distinct CARGO_TARGET_DIR paths (cold rebuild risk): {}",
                    cargo_target_dirs.len(),
                    cargo_target_dirs.join(", ")
                ),
                None,
            );
        }

        let has_cpg_build = spec
            .specialist_tools
            .get("joern_cpg_build")
            .is_some_and(|s| s.calls > 0);
        let has_joern_query = spec
            .specialist_tools
            .get("joern_query")
            .is_some_and(|s| s.calls > 0);
        let posthoc_tool_backfill = match (first_finding_seq, spec.first_specialist_query_seq) {
            (Some(fseq), Some(qseq)) => qseq > fseq,
            (Some(_), None) => has_cpg_build && !has_joern_query,
            _ => false,
        };
        if posthoc_tool_backfill {
            self.friction.posthoc_tool_backfill_arms =
                self.friction.posthoc_tool_backfill_arms.saturating_add(1);
            self.mark_affected("posthoc_tool_backfill", project_label);
            let q_desc = spec
                .first_specialist_query_seq
                .map(|q| format!("seq={q}"))
                .unwrap_or_else(|| "none (CPG built, 0 queries)".to_string());
            self.push_snippet(
                "posthoc_tool_backfill",
                events_path,
                spec.first_specialist_query_seq.or(first_finding_seq),
                &format!(
                    "First finding written at seq={} before first specialist query ({q_desc})",
                    first_finding_seq.unwrap_or(0)
                ),
                None,
            );
        }

        for (tool_key, st) in &spec.specialist_tools {
            let agg = self.specialist_totals.entry(tool_key.clone()).or_default();
            agg.arms = agg.arms.saturating_add(1);
            agg.calls = agg.calls.saturating_add(st.calls);
            agg.errors = agg.errors.saturating_add(st.errors);
            agg.zero_hit = agg.zero_hit.saturating_add(st.zero_hit);
        }

        self.trajectories.push(ArmTrajectory {
            events_path: events_path.to_string_lossy().into_owned(),
            run_id,
            arm: arm_name,
            max_seq,
            duration_ms: traj_duration_ms,
            total_cost_usd: traj_cost_usd,
            model: traj_model,
            slug_first_seq,
            first_finding_seq,
            slug_emit_seq,
            first_emit_seq,
            outbox_rejected,
            specialist_tools: spec.specialist_tools,
            cargo_target_dirs,
            posthoc_tool_backfill,
        });

        stats
    }
}

pub fn scan_sessions(
    session_dirs: &[PathBuf],
    events_files: &[PathBuf],
    base_dir: Option<&Path>,
) -> FrictionDigest {
    let mut state = ScanState::new(base_dir);
    let mut arm_count: usize = 0;
    let mut clean_exit_count: usize = 0;
    let mut vm_timeout_count: usize = 0;
    let mut durations_ms: Vec<f64> = Vec::new();
    let mut tool_calls_total: usize = 0;
    let mut tool_calls_max_per_arm: usize = 0;

    for session_dir in session_dirs {
        if !session_dir.exists() {
            continue;
        }
        let manifest_path = session_dir.join("manifest.json");
        let manifest: SessionManifest = match fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
        {
            Some(m) => m,
            None => {
                state.warnings.push(format!(
                    "Missing manifest.json in archived session dir: {}",
                    session_dir.display()
                ));
                continue;
            }
        };

        let project_label = project_label_for_session_dir(session_dir);
        for run in &manifest.runs {
            for arm in &run.arms {
                arm_count = arm_count.saturating_add(1);
                let is_timeout = arm.vm_outcome.as_deref() == Some("timeout")
                    || run.state.as_deref() == Some("timed_out");
                if is_timeout {
                    vm_timeout_count = vm_timeout_count.saturating_add(1);
                    state.mark_affected("vm_timeout", &project_label);
                }
                if arm.exit_code == Some(0) && !is_timeout {
                    clean_exit_count = clean_exit_count.saturating_add(1);
                }
                if let Some(dur) = arm.duration_ms {
                    if dur.is_finite() {
                        durations_ms.push(dur);
                    }
                }
                if arm.agent.as_deref() == Some("dsh")
                    && matches!(arm.num_turns, None | Some(Value::Null))
                {
                    state.friction.dsh_null_num_turns_arms =
                        state.friction.dsh_null_num_turns_arms.saturating_add(1);
                    state.mark_affected("dsh_null_num_turns", &project_label);
                }

                let events_path = session_dir
                    .join("runs")
                    .join(&run.run_id)
                    .join("arms")
                    .join(&arm.arm)
                    .join("events.jsonl");

                let stats = if events_path.exists() {
                    state.scan_events_file(
                        &events_path,
                        &project_label,
                        Some(run.run_id.clone()),
                        Some(arm.arm.clone()),
                    )
                } else {
                    ArmToolStats::default()
                };
                let arm_tool_calls = stats.tool_calls;
                let arm_subagent_calls = stats.subagent_calls;
                let last_tool_summary = stats.last_tool_summary;

                if is_timeout {
                    let dur_str = arm
                        .duration_ms
                        .map(|d| format!("{d}"))
                        .unwrap_or_else(|| "?".to_string());
                    let agent_str = arm.agent.as_deref().unwrap_or("unknown");
                    let (last_line, last_text) = match last_tool_summary {
                        Some((l, t)) => (l, t),
                        None => (None, "none".to_string()),
                    };
                    state.push_snippet(
                        "vm_timeout_tail",
                        &events_path,
                        last_line,
                        &format!(
                            "VM timeout ({agent_str}, {dur_str}ms, tools={arm_tool_calls}, subagents={arm_subagent_calls}); last tool: {last_text}"
                        ),
                        None,
                    );
                }

                tool_calls_total = tool_calls_total.saturating_add(arm_tool_calls);
                if arm_tool_calls > tool_calls_max_per_arm {
                    tool_calls_max_per_arm = arm_tool_calls;
                }
                if arm_tool_calls > 150 {
                    state.friction.excessive_tool_call_arms =
                        state.friction.excessive_tool_call_arms.saturating_add(1);
                    state.mark_affected("excessive_tool_calls", &project_label);
                }
                if is_timeout && arm_subagent_calls > 0 {
                    state.friction.subagent_timeout_arms =
                        state.friction.subagent_timeout_arms.saturating_add(1);
                    state.mark_affected("subagent_timeout", &project_label);
                }
            }
        }
    }

    for ev_path in events_files {
        if !ev_path.exists() {
            continue;
        }
        let project_label = ev_path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "events".to_string());
        let stats = state.scan_events_file(ev_path, &project_label, None, None);
        let arm_tool_calls = stats.tool_calls;
        arm_count = arm_count.saturating_add(1);
        tool_calls_total = tool_calls_total.saturating_add(arm_tool_calls);
        if arm_tool_calls > tool_calls_max_per_arm {
            tool_calls_max_per_arm = arm_tool_calls;
        }
    }

    let affected_by_signal: BTreeMap<String, Vec<String>> = state
        .affected_sets
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect();

    FrictionDigest {
        schema: FRICTION_SCHEMA.to_string(),
        arm_count,
        clean_exit_count,
        vm_timeout_count,
        durations_ms,
        tool_calls_total,
        tool_calls_max_per_arm,
        friction: state.friction,
        specialist_tools: state.specialist_totals,
        affected_by_signal,
        evidence_snippets: state.snippets,
        trajectories: state.trajectories,
        warnings: state.warnings,
    }
}

pub fn render_json(d: &FrictionDigest) -> String {
    serde_json::to_string_pretty(d).expect("friction digest serializes") + "\n"
}

pub fn render_markdown(d: &FrictionDigest) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "# Session Friction Digest (`{}`)\n", d.schema);
    let _ = writeln!(
        o,
        "- **Arms:** {} (clean={}, timeouts={})",
        d.arm_count, d.clean_exit_count, d.vm_timeout_count
    );
    let _ = writeln!(
        o,
        "- **Tool calls:** {} (max/arm={})",
        d.tool_calls_total, d.tool_calls_max_per_arm
    );
    let _ = writeln!(
        o,
        "- **Friction:** perm_denied={}, dubious_ownership={}, localhost_dns={}, cmd_not_found={}, lease_402={}, max_turns={}, dsh_err={}",
        d.friction.permission_denied,
        d.friction.dubious_ownership,
        d.friction.go_localhost_dns,
        d.friction.command_not_found,
        d.friction.prxy_lease_budget_402,
        d.friction.claude_max_turns,
        d.friction.dsh_turn_error,
    );
    let _ = writeln!(
        o,
        "- **Specialist friction:** joern_scala_err={}, joern_cpg_err={}, cvc5_err={}, cargo_multi_target_arms={}, emit_helper_reads={}, sandbox_probes={}, posthoc_backfill_arms={}, outbox_rejected={}",
        d.friction.joern_scala_compile_err,
        d.friction.joern_cpg_build_err,
        d.friction.cvc5_parse_or_dialect_err,
        d.friction.cargo_multi_target_dir_arms,
        d.friction.emit_helper_source_reads,
        d.friction.sandbox_env_probes,
        d.friction.posthoc_tool_backfill_arms,
        d.friction.outbox_rejected,
    );
    let _ = writeln!(o, "- **Evidence snippets:** {}", d.evidence_snippets.len());

    if !d.specialist_tools.is_empty() {
        let _ = writeln!(o, "\n## Specialist Tools\n");
        let _ = writeln!(o, "| tool | arms | calls | errors | error_pct | zero_hit |");
        let _ = writeln!(o, "| --- | ---: | ---: | ---: | ---: | ---: |");
        for (tool, s) in &d.specialist_tools {
            let pct = if s.calls > 0 {
                format!("{:.1}%", (s.errors as f64) * 100.0 / (s.calls as f64))
            } else {
                "0.0%".to_string()
            };
            let _ = writeln!(
                o,
                "| {} | {} | {} | {} | {} | {} |",
                tool, s.arms, s.calls, s.errors, pct, s.zero_hit
            );
        }
    }

    let flagged: Vec<&ArmTrajectory> = d
        .trajectories
        .iter()
        .filter(|t| {
            t.posthoc_tool_backfill
                || t.cargo_target_dirs.len() >= CARGO_MULTI_TARGET_DIR_THRESHOLD
                || t.outbox_rejected > 0
        })
        .collect();
    if !flagged.is_empty() {
        let _ = writeln!(o, "\n## Arm Anomalies\n");
        for t in flagged {
            let mut flags = Vec::new();
            if t.posthoc_tool_backfill {
                flags.push(format!(
                    "posthoc_tool_backfill(finding_seq={})",
                    t.first_finding_seq
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| "?".to_string())
                ));
            }
            if t.cargo_target_dirs.len() >= CARGO_MULTI_TARGET_DIR_THRESHOLD {
                flags.push(format!("cargo_target_dirs={}", t.cargo_target_dirs.len()));
            }
            if t.outbox_rejected > 0 {
                flags.push(format!("outbox_rejected={}", t.outbox_rejected));
            }
            let _ = writeln!(o, "- `{}`: {}", t.events_path, flags.join(", "));
        }
    }

    o
}
