//! `manifest.json` (spec §6, the dataset contract) plus the internal
//! `state.json` sidecar used for incremental re-scan bookkeeping.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use grindstone::diagnostics::Severity;
use grindstone::format::Version;

#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub dataset: String,
    pub schema_version: String,
    pub generator: Generator,
    pub generated_at: String,
    pub local_tz: String,
    pub config: Config,
    pub coverage: Coverage,
    pub sources: Vec<Source>,
    pub tables: BTreeMap<String, TableStats>,
    pub unknown_types: BTreeMap<String, u64>,
    pub incomplete_sessions: Vec<String>,
    /// The adapters this build reads the agent's transcripts with, and the
    /// CLI versions the dataset's sessions name (schema 1.5.0).
    #[serde(default)]
    pub formats: Formats,
    /// Every diagnostic (kind, detail) over all sessions, warnings first.
    #[serde(default)]
    pub diagnostics: Vec<DiagnosticSummary>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Formats {
    pub adapters: Vec<AdapterInfo>,
    /// CLI version → the sessions that name it and how it fits.
    pub cli_versions: BTreeMap<String, CliVersionStats>,
    /// Sessions that name no CLI version at all.
    pub sessions_without_version: u64,
    /// Session fit (`verified` | `newer` | `older` | `unknown`, the worst
    /// over its versions) → sessions, each counted once.
    #[serde(default)]
    pub sessions_by_fit: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterInfo {
    pub id: String,
    pub verified_min: String,
    pub verified_max: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CliVersionStats {
    pub sessions: u64,
    /// The adapter this build picks for the version, and how it fits it:
    /// `verified` | `newer` | `older` | `unknown`.
    pub adapter: String,
    pub fit: String,
    /// Sessions of this version whose transcripts differ from the adapter's
    /// spec (a diagnostic of a [`grindstone::diagnostics::DRIFT`] kind).
    pub sessions_with_drift: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticSummary {
    pub severity: String,
    pub kind: String,
    pub detail: String,
    pub sessions: u64,
    pub count: u64,
    /// `<source path>:<line>` of the first occurrence in the first session.
    pub first: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Generator {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    /// `claude-code` | `codex`: one dataset holds one tool's transcripts.
    #[serde(default = "claude_code")]
    pub agent: String,
    pub idle_threshold_ms: i64,
    #[serde(default)]
    pub queue_wait_threshold_ms: i64,
    pub include_text: bool,
    pub tool_category_map_version: String,
    pub denial_patterns_version: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Coverage {
    pub start: Option<String>,
    pub end: Option<String>,
    pub projects: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    /// Path relative to the scan root.
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub rows_emitted: u64,
    pub skipped_lines: u64,
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct TableStats {
    pub rows: i64,
    pub files: u64,
}

fn claude_code() -> String {
    grindstone::session::AGENT_CLAUDE_CODE.to_string()
}

impl Manifest {
    pub fn load(out_dir: &Path) -> Result<Option<Manifest>> {
        let p = out_dir.join("manifest.json");
        if !p.exists() {
            return Ok(None);
        }
        let data = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
        Ok(Some(
            serde_json::from_slice(&data).context("parsing manifest.json")?,
        ))
    }

    /// `<adapter> (verified <min>–<max>); sessions: <n> verified, <n> newer,
    /// …` for the scan summary and `check`.
    pub fn format_line(&self) -> String {
        if self.formats.adapters.is_empty() {
            return "not recorded (dataset written before schema 1.5.0)".into();
        }
        let adapters: Vec<String> = self
            .formats
            .adapters
            .iter()
            .map(|a| format!("{} (verified {}–{})", a.id, a.verified_min, a.verified_max))
            .collect();
        let by_fit = &self.formats.sessions_by_fit;
        let fits: Vec<String> = ["verified", "newer", "older", "unknown"]
            .iter()
            .filter_map(|f| by_fit.get(*f).map(|n| format!("{n} {f}")))
            .collect();
        format!(
            "{}; sessions: {}",
            adapters.join(", "),
            if fits.is_empty() {
                "none".into()
            } else {
                fits.join(", ")
            }
        )
    }

    /// What the dataset's format checks found, most important first: CLI
    /// versions outside the verified ranges, then the diagnostics other than
    /// version findings, at most `limit` per severity.
    pub fn format_findings(&self, limit: usize) -> Vec<(Severity, String)> {
        let agent = &self.config.agent;
        let range = |id: &str| {
            self.formats
                .adapters
                .iter()
                .find(|a| a.id == id)
                .map_or_else(String::new, |a| {
                    format!(" ({}–{})", a.verified_min, a.verified_max)
                })
        };
        let mut out = Vec::new();
        let mut versions: Vec<(&String, &CliVersionStats)> =
            self.formats.cli_versions.iter().collect();
        versions.sort_by_key(|(v, _)| Version::parse(v));
        for (v, st) in versions {
            let (n, adapter) = (st.sessions, &st.adapter);
            match st.fit.as_str() {
                "older" => out.push((
                    Severity::Warning,
                    format!(
                        "{n} session(s) by {agent} {v}, older than {adapter} is verified for{}; \
                         its format may differ in ways the checks do not see",
                        range(adapter)
                    ),
                )),
                "newer" if st.sessions_with_drift > 0 => out.push((
                    Severity::Warning,
                    format!(
                        "{n} session(s) by {agent} {v}, newer than {adapter} is verified for{}; \
                         {} of them differ from its format (diagnostics below)",
                        range(adapter),
                        st.sessions_with_drift
                    ),
                )),
                "newer" => out.push((
                    Severity::Info,
                    format!(
                        "{n} session(s) by {agent} {v}, newer than {adapter} is verified for{}; \
                         no format change found",
                        range(adapter)
                    ),
                )),
                "unknown" => out.push((
                    Severity::Warning,
                    format!("{n} session(s) name CLI version {v:?}, which does not parse"),
                )),
                _ => {}
            }
        }
        if self.formats.sessions_without_version > 0 {
            out.push((
                Severity::Warning,
                format!(
                    "{} session(s) name no CLI version; read with the newest adapter",
                    self.formats.sessions_without_version
                ),
            ));
        }
        for severity in [Severity::Warning, Severity::Info] {
            let ds: Vec<&DiagnosticSummary> = self
                .diagnostics
                .iter()
                .filter(|d| d.severity == severity.as_str() && !d.kind.starts_with("version_"))
                .collect();
            for d in ds.iter().take(limit) {
                let detail = if d.detail.is_empty() {
                    String::new()
                } else {
                    format!(" {}", d.detail)
                };
                out.push((
                    severity,
                    format!(
                        "{}{detail}: {}× in {} session(s), first at {}",
                        d.kind, d.count, d.sessions, d.first
                    ),
                ));
            }
            if ds.len() > limit {
                out.push((
                    severity,
                    format!(
                        "… and {} more {} diagnostic(s) in manifest.json",
                        ds.len() - limit,
                        severity.as_str()
                    ),
                ));
            }
        }
        out
    }

    pub fn save(&self, out_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(out_dir)?;
        let p = out_dir.join("manifest.json");
        std::fs::write(&p, serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("writing {}", p.display()))?;
        Ok(())
    }
}

/// Internal incremental-scan state (not part of the §6 contract): per-session
/// spans for `overlap_sessions`, per-source unknown-type tallies, and the
/// parquet files each session emitted (so re-emits can clean up stale files).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ScanState {
    pub sessions: BTreeMap<String, SessionState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    pub project: String,
    /// Span of the session row; absent for a file without timestamped entries.
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    /// Set for a Codex subagent or review thread; such sessions do not count
    /// towards other sessions' `overlap_sessions`.
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub unknown_types: BTreeMap<String, u64>,
    #[serde(default)]
    pub emitted_files: Vec<String>,
    /// [`grindstone::format::FormatSummary`] of the session.
    #[serde(default)]
    pub format_adapter: String,
    #[serde(default)]
    pub format_fit: String,
    #[serde(default)]
    pub cli_versions: Vec<String>,
    /// The session's diagnostics, for the manifest's summary.
    #[serde(default)]
    pub diagnostics: Vec<SessionDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDiagnostic {
    pub severity: String,
    pub kind: String,
    pub detail: String,
    pub count: u64,
    /// `<source path>:<line>`
    pub first: String,
}

impl ScanState {
    pub fn load(out_dir: &Path) -> Result<ScanState> {
        let p = out_dir.join("state.json");
        if !p.exists() {
            return Ok(ScanState::default());
        }
        let data = std::fs::read(&p)?;
        serde_json::from_slice(&data).context("parsing state.json")
    }

    pub fn save(&self, out_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(out_dir)?;
        std::fs::write(out_dir.join("state.json"), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
}
