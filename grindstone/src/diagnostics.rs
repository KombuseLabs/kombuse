//! Diagnostics: input grindstone read but could not use, or did not expect.
//!
//! Each finding is aggregated per session by kind and detail, with a count,
//! the first occurrence as evidence and a severity. `warning` means rows may
//! be missing or wrong because of it; `info` means the input differs from
//! what the parser knows without a known effect on the rows (a new field, a
//! CLI version newer than the adapter was verified on).

use std::collections::HashMap;

use serde::Serialize;

use crate::session::{DiagnosticRow, Provenance};

/// A compressed file that could not be decompressed (detail: the compression
/// and why); it was read as empty.
pub const UNDECODABLE: &str = "undecodable";
/// A line that is not a JSON object grindstone can read (detail: error class).
pub const MALFORMED_LINE: &str = "malformed_line";
/// An entry type the adapter has never seen (detail: the type).
pub const UNKNOWN_TYPE: &str = "unknown_type";
/// A modeled entry without a usable timestamp (detail: the type).
pub const MISSING_TIMESTAMP: &str = "missing_timestamp";
/// A tool result whose tool call is not in the transcript.
pub const ORPHAN_TOOL_RESULT: &str = "orphan_tool_result";
/// A subagent's `meta.json` is not the expected JSON object.
pub const MALFORMED_META: &str = "malformed_meta";
/// A subagent names a spawning tool call that no transcript of the session holds.
pub const UNRESOLVED_SPAWN: &str = "unresolved_spawn";
/// A Codex rollout without its own `session_meta` first line.
pub const MISSING_SESSION_META: &str = "missing_session_meta";
/// A Codex `turn_trigger` grindstone does not classify yet (detail: the trigger).
pub const UNKNOWN_TRIGGER: &str = "unknown_trigger";

/// A field the adapter's spec does not list for that object (detail:
/// `<object path>.<field>`). Severity comes from the spec: `warning` where an
/// unknown field may hold something the parser should count (usage).
pub const UNKNOWN_FIELD: &str = "unknown_field";
/// A discriminating tag value the spec does not list (detail:
/// `<path>=<value>`), for example a new content block type.
pub const UNKNOWN_VARIANT: &str = "unknown_variant";
/// A field the parser relies on is absent (detail: `<object path>.<field>`).
pub const MISSING_FIELD: &str = "missing_field";
/// A field the parser reads as a count holds something else (detail:
/// `<object path>.<field>`); it was counted as 0.
pub const UNEXPECTED_VALUE: &str = "unexpected_value";
/// Usage the transcript reports but the adapter cannot attribute to calls
/// (detail: where it was reported), for example a Codex rollout whose
/// running totals grew without any `token_usage_record`.
pub const USAGE_NOT_RECORDED: &str = "usage_not_recorded";

/// Written by a CLI older than the adapter was verified on (detail: version).
pub const VERSION_OLDER: &str = "version_older";
/// Written by a CLI newer than the adapter was verified on (detail: version).
pub const VERSION_NEWER: &str = "version_newer";
/// No entry of the transcript names the CLI version that wrote it.
pub const VERSION_MISSING: &str = "version_missing";
/// A CLI version that is not `MAJOR.MINOR.PATCH[-PRE]` (detail: as written).
pub const VERSION_UNPARSABLE: &str = "version_unparsable";
/// One session holds versions that different adapters read (detail:
/// `<version> -> <adapter>`); it was read with the adapter of its first version.
pub const ADAPTER_MISMATCH: &str = "adapter_mismatch";

/// Kinds that mean a transcript differs from its adapter's format spec:
/// the schema changed, or the parser's assumptions do not hold.
pub const DRIFT: &[&str] = &[
    UNKNOWN_TYPE,
    UNKNOWN_FIELD,
    UNKNOWN_VARIANT,
    MISSING_FIELD,
    UNEXPECTED_VALUE,
    USAGE_NOT_RECORDED,
];

/// How much a diagnostic matters for the rows grindstone derived.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// The input differs from what the parser knows; no known effect on rows.
    Info,
    /// Rows may be missing or wrong because of it.
    Warning,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
        }
    }
}

/// Severity of a diagnostic kind unless the format spec says otherwise.
pub fn default_severity(kind: &str) -> Severity {
    match kind {
        UNKNOWN_FIELD | UNKNOWN_VARIANT | VERSION_NEWER | UNKNOWN_TRIGGER => Severity::Info,
        _ => Severity::Warning,
    }
}

/// One session's diagnostics keyed by (kind, detail), in first-seen order.
#[derive(Default)]
pub(crate) struct Diagnostics {
    rows: Vec<DiagnosticRow>,
    index: HashMap<(&'static str, String), usize>,
}

impl Diagnostics {
    pub(crate) fn note(&mut self, kind: &'static str, detail: &str, at: &Provenance) {
        self.note_as(kind, detail, default_severity(kind), at);
    }

    pub(crate) fn note_as(
        &mut self,
        kind: &'static str,
        detail: &str,
        severity: Severity,
        at: &Provenance,
    ) {
        if let Some(&i) = self.index.get(&(kind, detail.to_string())) {
            self.rows[i].count += 1;
            return;
        }
        self.index
            .insert((kind, detail.to_string()), self.rows.len());
        self.rows.push(DiagnosticRow {
            session_id: String::new(),
            kind,
            detail: detail.to_string(),
            count: 1,
            first: at.clone(),
            severity: severity.as_str(),
        });
    }

    /// The rows, each naming the session they belong to.
    pub(crate) fn into_rows(self, session_id: &str) -> Vec<DiagnosticRow> {
        let mut rows = self.rows;
        for r in &mut rows {
            r.session_id = session_id.to_string();
        }
        rows
    }
}
