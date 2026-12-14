//! Format adapters: one parser per transcript format version, chosen by the
//! CLI version a transcript declares.
//!
//! Each agent has a registry of [`Adapter`]s, oldest first. An adapter is a
//! module named after the CLI line whose format it reads
//! (`claude_code_2_1`, `codex_0_158`) with a `derive` function and the
//! [`FormatSpec`] it was verified against.
//! [`derive_session`] and [`derive_codex_session`] read the CLI version,
//! [`select`] the adapter, run it with a [`FormatCheck`] and attach the
//! check's findings to the output.
//!
//! When a CLI release changes its transcripts:
//!
//! - Fields or types are added and mean nothing new for the rows: the
//!   transcripts raise `version_newer` plus `unknown_field` /
//!   `unknown_type` / `unknown_variant`. Add the names to the adapter's spec
//!   and move its `verified_max` to the checked version.
//! - Something the parser reads changes meaning or place: copy the adapter
//!   module to one named after that release, change the copy, give it a spec
//!   whose `verified_min` is that release, and append it to the registry. The
//!   old adapter keeps reading the older transcripts unchanged.

pub mod antigravity_1_5;
pub mod claude_code_2_1;
pub mod codex_0_158;
pub mod kai_1;
pub mod sdk_stream;

pub use kai_1::KaiInput;

use crate::compression::{Decoded, Decoder};
use crate::format::{select, Adapter, FormatCheck, FormatSpec};
use crate::session::{
    self, lines, trim_ascii, whole_file, SessionInput, SessionOutput, Subagent, SubagentInput,
    TranscriptFile,
};

/// Which tool wrote a set of transcripts. It decides where the files of a
/// session lie ([`crate::layout`]) and which adapters read them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Agent {
    /// Claude Code: `~/.claude/projects/<project>/<session>.jsonl` plus `subagents/`
    ClaudeCode,
    /// Codex: `~/.codex/{sessions,archived_sessions}/**/rollout-*.jsonl[.zst]`
    Codex,
    /// Antigravity: `~/.gemini/antigravity/brain/<session>/.system_generated/logs/transcript_full.jsonl[.zst]`
    Antigravity,
    /// Kai microVM agent sessions: `kai-agent-session/1` `events.jsonl[.zst]`
    Kai,
}

impl Agent {
    /// `sessions.agent`: `claude-code` | `codex` | `antigravity` | `kai`
    pub fn name(self) -> &'static str {
        match self {
            Agent::ClaudeCode => session::AGENT_CLAUDE_CODE,
            Agent::Codex => session::AGENT_CODEX,
            Agent::Antigravity => session::AGENT_ANTIGRAVITY,
            Agent::Kai => session::AGENT_KAI,
        }
    }

    /// The format specs of this build's adapters for the agent, oldest first.
    pub fn formats(self) -> Vec<&'static FormatSpec> {
        match self {
            Agent::ClaudeCode => CLAUDE_CODE.iter().map(|a| a.spec).collect(),
            Agent::Codex => CODEX.iter().map(|a| a.spec).collect(),
            Agent::Antigravity => ANTIGRAVITY.iter().map(|a| a.spec).collect(),
            Agent::Kai => KAI.iter().map(|a| a.spec).collect(),
        }
    }

    /// The format spec of the adapter this build picks for a CLI version.
    pub fn format_for(self, version: &str) -> &'static FormatSpec {
        match self {
            Agent::ClaudeCode => select(CLAUDE_CODE, Some(version)).spec,
            Agent::Codex => select(CODEX, Some(version)).spec,
            Agent::Antigravity => select(ANTIGRAVITY, Some(version)).spec,
            Agent::Kai => select(KAI, Some(version)).spec,
        }
    }
}

/// How a Claude Code adapter derives a session.
pub type ClaudeCodeDerive = fn(&SessionInput<'_>, &mut FormatCheck) -> SessionOutput;
/// How a Codex adapter derives a rollout.
pub type CodexDerive = fn(&CodexInput<'_>, &mut FormatCheck) -> SessionOutput;
/// How an Antigravity adapter derives a conversation.
pub type AntigravityDerive = fn(&AntigravityInput<'_>, &mut FormatCheck) -> SessionOutput;
/// How a Kai adapter derives a microVM agent run.
pub type KaiDerive = fn(&KaiInput<'_>, &mut FormatCheck) -> SessionOutput;

/// Claude Code adapters, oldest first.
pub static CLAUDE_CODE: &[Adapter<ClaudeCodeDerive>] = &[Adapter {
    spec: &claude_code_2_1::FORMAT,
    derive: claude_code_2_1::derive,
}];

/// Codex adapters, oldest first.
pub static CODEX: &[Adapter<CodexDerive>] = &[Adapter {
    spec: &codex_0_158::FORMAT,
    derive: codex_0_158::derive,
}];

/// Antigravity adapters, oldest first.
pub static ANTIGRAVITY: &[Adapter<AntigravityDerive>] = &[Adapter {
    spec: &antigravity_1_5::FORMAT,
    derive: antigravity_1_5::derive,
}];

/// Kai adapters, oldest first.
pub static KAI: &[Adapter<KaiDerive>] = &[Adapter {
    spec: &kai_1::FORMAT,
    derive: kai_1::derive,
}];

/// Parse and derive one Claude Code session with the adapter for the CLI
/// version its transcript declares (the first `version` of the main
/// transcript, else of a subagent transcript). The output's `format` and
/// diagnostics say which adapter read it and what did not match.
///
/// Any of the files may be zstd-compressed ([`crate::compression`]).
pub fn derive_session(input: &SessionInput<'_>) -> SessionOutput {
    let mut decoder = Decoder::default();
    let main = decoder.file(input.transcript);
    let decoded: Vec<Subagent<Decoded<'_>>> = input
        .subagents
        .iter()
        .map(|s| Subagent {
            transcript: decoder.file(s.transcript),
            meta: s.meta.map(|m| decoder.file(m)),
        })
        .collect();
    let subagents: Vec<SubagentInput<'_>> = decoded
        .iter()
        .map(|s| Subagent {
            transcript: s.transcript.as_file(),
            meta: s.meta.as_ref().map(Decoded::as_file),
        })
        .collect();
    let input = &SessionInput {
        transcript: main.as_file(),
        subagents: &subagents,
        ..*input
    };

    let version = claude_code_version(input);
    let adapter = select(CLAUDE_CODE, version.as_deref());
    let mut check = FormatCheck::new(adapter.spec, origin(&input.transcript));
    decoder.report(&mut check);
    let mut out = (adapter.derive)(input, &mut check);
    check.mixed_adapters(|v| select(CLAUDE_CODE, Some(v)).spec.id);
    check.finish(&mut out);
    out
}

/// One Codex rollout, as written (`.jsonl`) or compressed (`.jsonl.zst`).
#[derive(Clone, Copy, Debug)]
pub struct CodexInput<'a> {
    pub transcript: TranscriptFile<'a>,
    /// Reported as the session id only if the rollout has no `session_meta`
    /// (for example the UUID in its file name); the content's id wins.
    pub session_id_hint: &'a str,
    /// Also produce `texts` and `tool_inputs` rows and the raw paths of file
    /// touches and file reads.
    pub include_text: bool,
}

/// Parse and derive one Codex rollout with the adapter for the CLI version
/// of its `session_meta` (`cli_version`). See [`derive_session`].
pub fn derive_codex_session(input: &CodexInput<'_>) -> SessionOutput {
    let mut decoder = Decoder::default();
    let transcript = decoder.file(input.transcript);
    let input = &CodexInput {
        transcript: transcript.as_file(),
        ..*input
    };

    let version = codex_version(input.transcript.bytes);
    let adapter = select(CODEX, version.as_deref());
    let mut check = FormatCheck::new(adapter.spec, origin(&input.transcript));
    decoder.report(&mut check);
    let mut out = (adapter.derive)(input, &mut check);
    check.mixed_adapters(|v| select(CODEX, Some(v)).spec.id);
    check.finish(&mut out);
    out
}

/// One Antigravity conversation (`brain/<id>/.system_generated/logs/transcript_full.jsonl[.zst]`),
/// its optional subagent descriptor written by the parent, and its persisted
/// step outputs.
#[derive(Clone, Copy, Debug)]
pub struct AntigravityInput<'a> {
    pub session_id: &'a str,
    /// Parent conversation id, when this conversation was spawned as a subagent.
    pub parent_session_id: Option<&'a str>,
    /// Optional working directory (or `file://` URI), supplied by callers that
    /// read external metadata such as `conversation_summaries.db`. Takes
    /// precedence over `subagent_meta`'s `workspaceUris`.
    pub cwd: Option<&'a str>,
    pub transcript: TranscriptFile<'a>,
    /// `brain/<parent>/.system_generated/subagents/<session_id>.json`, if present.
    pub subagent_meta: Option<TranscriptFile<'a>>,
    /// `brain/<session_id>/.system_generated/steps/<step>/output.txt` files.
    pub step_outputs: &'a [TranscriptFile<'a>],
    /// Also produce `texts` and `tool_inputs` rows and the raw paths of file
    /// touches and file reads.
    pub include_text: bool,
}

/// Parse and derive one Antigravity conversation. Any of the files may be
/// zstd-compressed ([`crate::compression`]).
pub fn derive_antigravity_session(input: &AntigravityInput<'_>) -> SessionOutput {
    let mut decoder = Decoder::default();
    let transcript = decoder.file(input.transcript);
    let subagent_meta = input.subagent_meta.map(|m| decoder.file(m));
    let decoded_steps: Vec<Decoded<'_>> = input
        .step_outputs
        .iter()
        .map(|s| decoder.file(*s))
        .collect();
    let step_outputs: Vec<TranscriptFile<'_>> =
        decoded_steps.iter().map(Decoded::as_file).collect();
    let input = &AntigravityInput {
        transcript: transcript.as_file(),
        subagent_meta: subagent_meta.as_ref().map(Decoded::as_file),
        step_outputs: &step_outputs,
        ..*input
    };

    let adapter = select(ANTIGRAVITY, None);
    let mut check = FormatCheck::new(adapter.spec, origin(&input.transcript));
    decoder.report(&mut check);
    let mut out = (adapter.derive)(input, &mut check);
    check.mixed_adapters(|v| select(ANTIGRAVITY, Some(v)).spec.id);
    check.finish(&mut out);
    out
}

/// Parse and derive one Kai microVM agent session (`kai-agent-session/1`).
/// Any of the files may be zstd-compressed ([`crate::compression`]).
pub fn derive_kai_session(input: &KaiInput<'_>) -> SessionOutput {
    let mut decoder = Decoder::default();
    let transcript = decoder.file(input.transcript);
    let agent_meta = input.agent_meta.map(|m| decoder.file(m));
    let vm_result = input.vm_result.map(|m| decoder.file(m));
    let burst_meta = input.burst_meta.map(|m| decoder.file(m));
    let manifest_meta = input.manifest_meta.map(|m| decoder.file(m));
    let input = &KaiInput {
        transcript: transcript.as_file(),
        agent_meta: agent_meta.as_ref().map(Decoded::as_file),
        vm_result: vm_result.as_ref().map(Decoded::as_file),
        burst_meta: burst_meta.as_ref().map(Decoded::as_file),
        manifest_meta: manifest_meta.as_ref().map(Decoded::as_file),
        ..*input
    };

    let version = kai_format_version(input.transcript.bytes);
    let adapter = select(KAI, version.as_deref());
    let mut check = FormatCheck::new(adapter.spec, origin(&input.transcript));
    decoder.report(&mut check);
    let mut out = (adapter.derive)(input, &mut check);
    check.mixed_adapters(|v| select(KAI, Some(v)).spec.id);
    check.finish(&mut out);
    out
}

/// Format major version from the first record's `"format": "kai-agent-session/<N>"`,
/// mapped to `<N>.0.0` for adapter selection.
fn kai_format_version(bytes: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Rec {
        format: Option<String>,
    }
    let line = lines(bytes).find(|l| !trim_ascii(l.bytes).is_empty())?;
    let rec: Rec = serde_json::from_slice(trim_ascii(line.bytes)).ok()?;
    let ver = rec.format?.strip_prefix("kai-agent-session/")?.to_string();
    if !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("{ver}.0.0"))
    } else {
        None
    }
}

fn origin(file: &TranscriptFile<'_>) -> crate::session::Provenance {
    whole_file(file.path, file.bytes)
}

/// The first `version` a Claude Code entry names. Every format so far puts
/// the CLI release on (almost) every entry; some entry types never carry it.
fn claude_code_version(input: &SessionInput<'_>) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        version: Option<String>,
    }
    let files =
        std::iter::once(input.transcript).chain(input.subagents.iter().map(|s| s.transcript));
    for file in files {
        for line in lines(file.bytes) {
            let trimmed = trim_ascii(line.bytes);
            if let Ok(Entry { version: Some(v) }) = serde_json::from_slice(trimmed) {
                return Some(v);
            }
        }
    }
    None
}

/// `cli_version` of a rollout's first record, its `session_meta`.
fn codex_version(bytes: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Meta {
        cli_version: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Rec {
        payload: Option<Meta>,
    }
    let line = lines(bytes).find(|l| !trim_ascii(l.bytes).is_empty())?;
    let rec: Rec = serde_json::from_slice(trim_ascii(line.bytes)).ok()?;
    rec.payload?.cli_version
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{FormatSpec, Version};

    fn registries() -> [Vec<&'static FormatSpec>; 4] {
        [
            CLAUDE_CODE.iter().map(|a| a.spec).collect(),
            CODEX.iter().map(|a| a.spec).collect(),
            ANTIGRAVITY.iter().map(|a| a.spec).collect(),
            KAI.iter().map(|a| a.spec).collect(),
        ]
    }

    #[test]
    fn spec_lists_are_sorted_and_unique() {
        for spec in registries().into_iter().flatten() {
            for (name, list) in spec.lists() {
                assert!(
                    list.windows(2).all(|w| w[0] < w[1]),
                    "{name} must be sorted and free of duplicates: {list:?}"
                );
            }
            let mut paths: Vec<&str> = spec.objects.iter().map(|o| o.path).collect();
            paths.extend(spec.variants.iter().map(|v| v.path));
            let n = paths.len();
            paths.sort_unstable();
            paths.dedup();
            assert_eq!(paths.len(), n, "{}: a path is listed twice", spec.id);
        }
    }

    #[test]
    fn registries_are_ordered_by_verified_versions() {
        for specs in registries() {
            let range = |s: &FormatSpec| {
                let min = Version::parse(s.verified_min).expect("verified_min parses");
                let max = Version::parse(s.verified_max).expect("verified_max parses");
                assert!(min <= max, "{}: verified_min > verified_max", s.id);
                (min, max)
            };
            for w in specs.windows(2) {
                assert!(
                    range(w[0]).1 < range(w[1]).0,
                    "{} must end before {} starts",
                    w[0].id,
                    w[1].id
                );
            }
            for s in &specs {
                range(s);
                for t in s.modeled {
                    assert!(!s.known.contains(t), "{}: {t} is modeled and skipped", s.id);
                }
            }
        }
    }
}
