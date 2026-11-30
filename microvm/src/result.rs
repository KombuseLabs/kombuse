//! How a run went: `microvm-result/1`, the same for every backend
//! (`contracts/microvm-result-1.md`), written as `result.json` into the run
//! directory. A value nobody recorded is absent, never 0.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::TreeRecord;
use crate::backend::BackendId;
use crate::error::{At as _, Result};

/// The format a result names.
pub const RESULT_FORMAT: &str = "microvm-result/1";

/// The file a result is written to, in the run directory.
pub const RESULT_FILE: &str = "result.json";

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// The command ended by itself; `exit_code` says how.
    Exited,
    /// A signal ended the command; `signal` names it.
    Signalled,
    /// The guest ended the command at its time limit.
    TimedOut,
    /// The init completed a requested stop and unmounted the writable state.
    Stopped,
    /// The caller cancelled the run, and it was stopped and cleaned up.
    Cancelled,
    /// The VM did not end in time, and the host killed it.
    Killed,
    /// The VM ended without a status from its init: the init, the kernel or
    /// the VMM failed.
    GuestFailed,
    /// The VM did not start; `reason` says why.
    LaunchFailed,
}

impl Outcome {
    /// Whether the command decided the outcome; otherwise the run, not the
    /// command, failed or was stopped.
    pub fn is_the_commands(self) -> bool {
        matches!(
            self,
            Outcome::Exited | Outcome::Signalled | Outcome::TimedOut
        )
    }
}

/// What the command wrote to one of its streams, as kept in the run
/// directory.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Stream {
    /// The file in the run directory, relative to it.
    pub file: String,
    /// Bytes kept.
    pub bytes: u64,
    /// SHA-256 of the bytes kept.
    pub sha256: String,
    /// Whether that is all the command wrote; false when a bound cut it.
    pub complete: bool,
}

/// What went through a run's egress.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EgressRecord {
    /// Connections let through.
    pub allowed: u64,
    /// Connections refused.
    pub refused: u64,
    /// Each `host:port` refused, with how often.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refused_targets: BTreeMap<String, u64>,
    /// In learn mode, connections let through that no rule names; absent
    /// outside learn mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_deny: Option<u64>,
    /// In learn mode, each `host:port` no rule names, with how often.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub would_deny_targets: BTreeMap<String, u64>,
}

/// `result.json`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunResult {
    /// [`RESULT_FORMAT`].
    pub format: String,
    /// The backend that ran it.
    pub backend: BackendId,
    /// How it ended.
    pub outcome: Outcome,
    /// The command's exit status; only for [`Outcome::Exited`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The signal that ended the command; only for [`Outcome::Signalled`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// Why the run, not the command, failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Standard output, when it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<Stream>,
    /// Standard error, when it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<Stream>,
    /// The tree as the command left it, in `out/tree` of the run directory,
    /// when the spec asked for it and it came back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<Vec<TreeRecord>>,
    /// Its digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_sha256: Option<String>,
    /// Whether what the command wrote outside its tree was kept as a layer;
    /// absent when the spec did not ask for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_upper: Option<bool>,
    /// What went through the egress, counted from its ledger; absent without
    /// an egress, and when the ledger could not be counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<EgressRecord>,
    /// Milliseconds from the VM's start to its end, on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    /// Milliseconds the command ran, measured in the guest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_ms: Option<u64>,
    /// The SHA-256 of every pinned file the backend booted or loaded, by
    /// the backend's name for it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pins: BTreeMap<String, String>,
}

impl RunResult {
    /// A result of `outcome` by `backend`, with nothing else recorded.
    pub fn new(backend: BackendId, outcome: Outcome) -> RunResult {
        RunResult {
            format: RESULT_FORMAT.into(),
            backend,
            outcome,
            exit_code: None,
            signal: None,
            reason: None,
            stdout: None,
            stderr: None,
            tree: None,
            tree_sha256: None,
            kept_upper: None,
            egress: None,
            wall_ms: None,
            command_ms: None,
            pins: BTreeMap::new(),
        }
    }

    /// Writes it to [`RESULT_FILE`] in `dir`, replacing nothing.
    pub fn write(&self, dir: &Path) -> Result<()> {
        let path = dir.join(RESULT_FILE);
        let mut json = serde_json::to_vec_pretty(self)
            .map_err(std::io::Error::other)
            .at(&path)?;
        json.push(b'\n');
        crate::file::write_new(&path, &json, 0o644)
    }

    /// Reads [`RESULT_FILE`] in `dir`.
    pub fn read(dir: &Path) -> Result<RunResult> {
        let path = dir.join(RESULT_FILE);
        let bytes = std::fs::read(&path).at(&path)?;
        serde_json::from_slice(&bytes)
            .map_err(std::io::Error::other)
            .at(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unrecorded_value_is_absent_and_outcomes_are_kebab_case() {
        let r = RunResult::new(BackendId::Firecracker, Outcome::TimedOut);
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(
            json,
            r#"{"format":"microvm-result/1","backend":"firecracker","outcome":"timed-out"}"#
        );
        assert!(Outcome::TimedOut.is_the_commands());
        assert!(!Outcome::Cancelled.is_the_commands());
    }

    #[test]
    fn a_result_is_written_once_and_reads_back() {
        let temp = tempfile::tempdir().unwrap();
        let mut r = RunResult::new(BackendId::Libkrun, Outcome::Exited);
        r.exit_code = Some(0);
        r.write(temp.path()).unwrap();
        assert_eq!(RunResult::read(temp.path()).unwrap(), r);
        assert!(r.write(temp.path()).is_err());
    }

    #[test]
    fn the_contract_example_reads_and_validates() {
        let example: RunResult =
            serde_json::from_str(include_str!("../contracts/microvm-result-1.example.json"))
                .unwrap();
        assert_eq!(example.format, RESULT_FORMAT);
    }
}
